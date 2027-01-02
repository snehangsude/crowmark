//! Plans, models, budgets, and the approval binding.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Models {
    pub plan: String,
    pub build: String,
    pub sub: String,
    pub auto: String,
    pub review: String,
}

impl Default for Models {
    fn default() -> Self {
        Models {
            plan: "claude-opus-5-5".into(),
            build: "claude-sonnet-5-5".into(),
            sub: "claude-haiku-5-5".into(),
            auto: "claude-haiku-5-5".into(),
            review: "claude-opus-5-5".into(),
        }
    }
}

/// Optional limits for a card's whole build. `None` = no limit (the default).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Budget {
    #[serde(default)]
    pub turns: Option<u32>,
    #[serde(default)]
    pub minutes: Option<u32>,
    #[serde(default)]
    pub dollars: Option<f64>,
}

impl Budget {
    pub fn describe(&self) -> String {
        let mut v = vec![];
        if let Some(t) = self.turns { v.push(format!("{t} turns")); }
        if let Some(m) = self.minutes { v.push(format!("{m} min")); }
        if let Some(d) = self.dollars { v.push(format!("${d:.2}")); }
        if v.is_empty() { "no limit".into() } else { v.join(", ") }
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// A plan: markdown with a small YAML-style front-matter block.
///
/// ```text
/// ---
/// title: Fix login redirect
/// risk: low
/// touches:
///   - src/auth.py
/// checks:
///   - pytest -q tests/test_auth.py
/// ---
/// ## Steps
/// ...
/// ```
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Plan {
    pub text: String,
    pub hash: String,
    pub title: Option<String>,
    pub risk: Option<String>,
    pub touches: Vec<String>,
    pub checks: Vec<String>,
}

impl Plan {
    /// Bind the plan's hash to the card text it was written for, so an
    /// approval of it is void once the card is edited (even if the new plan
    /// reads the same).
    pub fn for_card(mut self, title: &str, body: &str) -> Plan {
        let mut b = Vec::new();
        for part in [self.hash.as_str(), title, body] {
            b.extend_from_slice(&(part.len() as u64).to_le_bytes());
            b.extend_from_slice(part.as_bytes());
        }
        self.hash = sha256_hex(&b);
        self
    }

    pub fn criteria_hash(&self) -> String {
        sha256_hex(self.checks.join("\n").as_bytes())
    }

    /// Shown with the plan; it changes nothing about the mode.
    pub fn touches_terraform(&self) -> bool {
        let file_hit = self.touches.iter().any(|t| {
            let t = t.to_ascii_lowercase();
            t.ends_with(".tf") || t.ends_with(".tfvars") || t.ends_with(".tf.json") || t.ends_with(".tofu") || t.ends_with(".tofu.json")
                || t.ends_with(".tfvars.json") || t.contains("terraform")
        });
        let check_hit = self.checks.iter().any(|c| mentions_terraform(c));
        file_hit || check_hit || mentions_terraform(&self.text)
    }
}

/// Terraform (or tofu, terragrunt) is named in it: Crowmark never runs such a check itself.
pub fn mentions_terraform(s: &str) -> bool {
    let s = s.to_ascii_lowercase();
    s.contains("terraform") || s.contains("tofu") || s.contains("terragrunt")
}

fn unquote(s: &str) -> String {
    let s = s.trim();
    if s.len() >= 2 && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\''))) {
        s[1..s.len() - 1].to_string()
    } else {
        s.to_string()
    }
}

/// Pull the plan out of the planner's final message. Tolerates prose or a
/// code fence around it: the plan starts at the first line that is exactly `---`.
pub fn parse_plan(raw: &str) -> Result<Plan, String> {
    let lines: Vec<&str> = raw.lines().collect();
    let start = lines.iter().position(|l| l.trim_end() == "---").ok_or("no front-matter: the plan must start with a `---` line")?;
    let end = lines[start + 1..].iter().position(|l| l.trim_end() == "---").map(|i| i + start + 1)
        .ok_or("front-matter is not closed with a `---` line")?;
    let mut plan = Plan::default();
    let mut current_list: Option<&str> = None;
    for line in &lines[start + 1..end] {
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        if let Some(item) = line.trim_start().strip_prefix("- ") {
            match current_list {
                Some("touches") => plan.touches.push(unquote(item)),
                Some("checks") => plan.checks.push(unquote(item)),
                Some(_) => {}
                None => return Err(format!("list item outside a list: {line:?}")),
            }
            continue;
        }
        let (key, value) = line.split_once(':').ok_or_else(|| format!("front-matter line is not `key: value`: {line:?}"))?;
        let key = key.trim();
        let value = value.trim();
        current_list = None;
        match (key, value.is_empty()) {
            ("title", false) => plan.title = Some(unquote(value)),
            ("risk", false) => plan.risk = Some(unquote(value)),
            ("touches" | "checks", true) => current_list = Some(if key == "touches" { "touches" } else { "checks" }),
            ("touches" | "checks", false) => {
                // inline form: checks: [a, b]  or a single value
                let v = value.trim_start_matches('[').trim_end_matches(']');
                let items = v.split(',').map(unquote).filter(|s| !s.is_empty());
                if key == "touches" { plan.touches.extend(items) } else { plan.checks.extend(items) }
            }
            (_, true) => current_list = Some("ignored"),
            _ => {}
        }
    }
    let body: String = lines[start..].join("\n");
    let body = body.trim_end().trim_end_matches("```").trim_end().to_string();
    if lines[end + 1..].iter().all(|l| l.trim().is_empty() || l.trim() == "```") {
        return Err("the plan has front-matter but no steps".into());
    }
    plan.hash = sha256_hex(body.as_bytes());
    plan.text = body;
    Ok(plan)
}

/// Everything the user agreed to. Any change to any field voids the approval.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Binding {
    pub task_id: String,
    pub plan_hash: String,
    pub base_sha: String,
    pub mode: String,
    pub criteria_hash: String,
    pub budget: Budget,
    pub models: Models,
}

impl Binding {
    pub fn digest(&self) -> String {
        sha256_hex(serde_json::to_string(self).expect("binding serializes").as_bytes())
    }
}

/// The mode a run actually gets, and why it differs from what was asked.
pub fn effective_mode(requested: &str, cap: &str, plan: &Plan) -> (String, Vec<String>) {
    use crate::config::mode_rank;
    let mut why = Vec::new();
    let mut mode = requested.to_string();
    if mode_rank(&mode) > mode_rank(cap) {
        why.push(format!("this workspace allows up to {cap}"));
        mode = cap.to_string();
    }
    if mode == "auto" && !plan.checks.iter().any(|c| is_real_check(c) && !mentions_terraform(c)) {
        why.push("auto needs at least one real check in the plan (a command that can fail, e.g. the test suite)".into());
        mode = "assisted".into();
    }
    (mode, why)
}

/// A plausible Claude model id (`claude-…`, letters, digits, - and .).
pub fn is_model_id(v: &str) -> bool {
    v.starts_with("claude-") && v.len() <= 64 && v.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
}

/// A check that can actually fail. `true`, `:`, `exit 0` and bare `echo`s don't count.
pub fn is_real_check(c: &str) -> bool {
    let c = c.trim();
    if c.is_empty() || c.len() > 2000 {
        return false;
    }
    let segs = shell_segments(c);
    let Some((_, last)) = segs.last() else { return false };
    // Exit status of what runs last is the check's: `pytest; true`, `pytest | cat`.
    if trivial(last) {
        return false;
    }
    // `pytest &` (backgrounded) always succeeds; a trap can rewrite the exit status.
    if c.ends_with('&') && !c.ends_with("&&") || segs.iter().any(|(_, s)| first_word(s) == "trap") {
        return false;
    }
    // `x || true` always passes, whatever x is.
    if segs.iter().any(|(op, s)| *op == "||" && trivial(s)) {
        return false;
    }
    !segs.iter().all(|(_, s)| trivial(s))
}

/// Said next to a check auto mode won't count (`is_real_check`, the same
/// function the auto gate uses).
pub const NOT_REAL: &str = "This check can\u{2019}t fail (it always passes), so it doesn\u{2019}t count as a real check: auto needs one";

pub const NOT_RUN: &str = "Crowmark never runs terraform: run this check yourself. It doesn\u{2019}t count as a real check";

/// One short line when a check isn't a real one (it can't fail), or looks
/// like it relies on what it prints rather than its exit code (Crowmark only
/// looks at the exit code). Shown next to the check on the approval card; it
/// never blocks approval.
pub fn check_warning(c: &str) -> Option<&'static str> {
    if !is_real_check(c) {
        return Some(NOT_REAL);
    }
    if mentions_terraform(c) {
        return Some(NOT_RUN);
    }
    let (cmd, comment) = split_comment(c);
    let comment = comment.map(|s| s.to_ascii_lowercase());
    let wants_nothing = comment.as_deref().is_some_and(|s| ["nothing", "no output", "no match", "empty", "no result", "0 match", "zero"].iter().any(|w| s.contains(w)));
    let bare_grep = shell_segments(cmd).iter().any(|(_, s)| {
        let w = command_words(s);
        let is_grep = w.first().is_some_and(|f| matches!(f.rsplit('/').next().unwrap_or(f), "grep" | "egrep" | "fgrep" | "rg"));
        is_grep && !w.iter().any(|x| {
            *x == "--quiet" || *x == "--silent"
                || (x.starts_with('-') && !x.starts_with("--") && x.len() > 1 && x[1..].chars().all(|ch| ch.is_ascii_alphabetic()) && x.contains('q'))
        })
    });
    if bare_grep && wants_nothing {
        return Some("This check passes only if grep finds something: use `! grep -q …` to require no match");
    }
    if bare_grep {
        return Some("This check passes only if grep finds something");
    }
    let expects = comment.as_deref()
        .is_some_and(|s| ["should", "expect", "print", "output", "return", "nothing", "empty", "=>", "->"].iter().any(|w| s.contains(w)));
    expects.then_some("Only the exit code counts: the comment\u{2019}s expected output isn\u{2019}t checked")
}

/// A check without its trailing `# comment` (a `#` after a blank, outside quotes).
fn split_comment(c: &str) -> (&str, Option<&str>) {
    let (mut sq, mut dq, mut prev_blank) = (false, false, true);
    for (i, ch) in c.char_indices() {
        match ch {
            '\'' if !dq => sq = !sq,
            '"' if !sq => dq = !dq,
            '#' if !sq && !dq && prev_blank => return (c[..i].trim_end(), Some(c[i..].trim())),
            _ => {}
        }
        prev_blank = ch.is_whitespace() || ch == ';';
    }
    (c, None)
}

/// A shell command split at `;`, newlines, `&&`, `||`, `|` and `&`, each part
/// with the operator before it. Quotes aren't parsed: a split inside one only
/// makes a check look less real, never more.
fn shell_segments(c: &str) -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    let (mut op, mut cur) = ("", String::new());
    let mut it = c.chars().peekable();
    while let Some(ch) = it.next() {
        let next = match ch {
            ';' | '\n' => Some(";"),
            '|' if it.peek() == Some(&'|') => { it.next(); Some("||") }
            '&' if it.peek() == Some(&'&') => { it.next(); Some("&&") }
            '|' => Some("|"),
            '&' => Some("&"),
            _ => None,
        };
        match next {
            Some(o) => {
                let s = strip_group(&cur);
                if !s.is_empty() {
                    out.push((op, s));
                }
                op = o;
                cur.clear();
            }
            None => cur.push(ch),
        }
    }
    let s = strip_group(&cur);
    if !s.is_empty() {
        out.push((op, s));
    }
    out
}

/// Without surrounding `( )`, `{ }`, a leading `then`/`else`/`do` and blanks.
fn strip_group(s: &str) -> String {
    let mut s = s.trim();
    loop {
        let before = s;
        s = s.trim_start_matches(['(', '{']).trim_end_matches([')', '}']).trim();
        for kw in ["then ", "else ", "do "] {
            if let Some(r) = s.strip_prefix(kw) {
                s = r.trim();
            }
        }
        if s == before {
            return s.to_string();
        }
    }
}

fn strip_quotes(s: &str) -> &str {
    let s = s.trim();
    for q in ['\'', '"'] {
        if s.len() >= 2 && s.starts_with(q) && s.ends_with(q) {
            return &s[1..s.len() - 1];
        }
    }
    s
}

/// The command a segment runs (path and `env`/`command`/`exec` wrappers dropped).
fn command_words(s: &str) -> Vec<&str> {
    let mut w: Vec<&str> = s.split_whitespace().collect();
    while let Some(first) = w.first() {
        let base = first.rsplit('/').next().unwrap_or(first);
        if matches!(base, "env" | "command" | "builtin" | "exec" | "time" | "nohup") || (first.contains('=') && !first.starts_with('=')) {
            w.remove(0);
        } else {
            break;
        }
    }
    w
}

fn first_word(s: &str) -> String {
    command_words(s).first().map(|f| f.rsplit('/').next().unwrap_or(f).to_string()).unwrap_or_default()
}

/// A segment that can't fail (or says nothing about the change).
fn trivial(s: &str) -> bool {
    let s = s.trim();
    if s.is_empty() || s.starts_with('#') {
        return true;
    }
    if ["test 1", "[ 1 ]", "test -n 1", "[ -n 1 ]"].contains(&s) {
        return true;
    }
    let w = command_words(s);
    let Some(first) = w.first() else { return true };
    let cmd = first.rsplit('/').next().unwrap_or(first);
    let rest = s.splitn(2, first).nth(1).unwrap_or("").trim();
    match cmd {
        // `! false`, `! exit 1`
        "!" => {
            let inner = command_words(rest);
            let c2 = inner.first().map(|f| f.rsplit('/').next().unwrap_or(f)).unwrap_or("");
            inner.is_empty() || c2 == "false" || (c2 == "exit" && inner.get(1).is_some_and(|n| n.parse::<i32>().is_ok_and(|n| n != 0)))
        }
        "exit" => w.len() == 1 || w.get(1) == Some(&"0"),
        "sh" | "bash" | "dash" | "zsh" | "ksh" if w.get(1) == Some(&"-c") => {
            let inner = rest.trim_start().strip_prefix("-c").unwrap_or("");
            !is_real_check(strip_quotes(inner))
        }
        _ if (cmd.starts_with("python") && w.get(1) == Some(&"-c")) || (cmd == "node" && matches!(w.get(1), Some(&"-e") | Some(&"-p"))) => {
            let code = strip_quotes(rest.trim_start().get(2..).unwrap_or("")).trim();
            matches!(code, "" | "pass" | "0" | "1" | "None" | "True" | "exit()" | "exit(0)" | "quit()" | "sys.exit(0)" | "process.exit(0)" | "null" | "true")
                || code.starts_with("print(") || code.starts_with("console.log(")
        }
        _ => matches!(cmd, "true" | ":" | "echo" | "printf" | "sleep" | "cd" | "ls" | "pwd" | "yes" | "head" | "tail" | "cat" | "wc" | "date" | "whoami" | "wait" | "fi" | "done" | "esac"),
    }
}

/// A question the agent stopped on: `QUESTION [product|technical]: …`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Question {
    /// "product" or "technical", as the agent labelled it (unlabelled → product).
    pub kind: String,
    pub text: String,
    /// Bounded: answerable from the plan and the code, so auto mode may answer it.
    pub bounded: bool,
}

/// Words that make a question a product call whatever the agent labelled it.
const PRODUCT_WORDS: &[&str] = &[
    "product", "pricing", "price", "customer", "user-facing", "users see", "copy", "wording", "brand", "design", "ux",
    "legal", "privacy", "consent", "gdpr", "delete data", "drop table", "migration of production", "launch", "release",
    "scope", "should we", "which feature", "business", "budget", "production", "prod ", "secret", "credential",
];

pub fn parse_questions(text: &str) -> Vec<Question> {
    let re = regex::Regex::new(r"(?mi)^\s*(?:\*\*)?QUESTION(?:\s*\[(product|technical)\])?(?:\*\*)?\s*:\s*(.+?)\s*$").unwrap();
    re.captures_iter(text).map(|c| {
        let kind = c.get(1).map(|m| m.as_str().to_ascii_lowercase()).unwrap_or_else(|| "product".into());
        let text = c[2].trim().to_string();
        let lower = text.to_ascii_lowercase();
        let productish = PRODUCT_WORDS.iter().any(|w| lower.contains(w));
        Question { bounded: kind == "technical" && !productish, kind, text }
    }).collect()
}

/// The auto-answerer's reply: Some(answer), or None to escalate.
pub fn parse_auto_answer(text: &str) -> Option<String> {
    let t = text.trim();
    if t.lines().any(|l| l.trim_start().to_ascii_uppercase().starts_with("ESCALATE")) {
        return None;
    }
    let ans = t.lines().find_map(|l| l.trim_start().strip_prefix("ANSWER:").map(|a| a.trim().to_string()))?;
    (!ans.is_empty()).then_some(ans)
}

/// The reviewer's verdict: `VERDICT: approve` or `VERDICT: changes`, then notes.
pub fn parse_verdict(text: &str) -> Result<(bool, String), String> {
    let re = regex::Regex::new(r"(?mi)^\s*(?:\*\*)?VERDICT(?:\*\*)?\s*:\s*(?:\*\*)?\s*(approve|approved|changes|request changes)\b").unwrap();
    let c = re.captures(text).ok_or("the reviewer's reply has no `VERDICT: approve|changes` line")?;
    let ok = c[1].to_ascii_lowercase().starts_with("approve");
    let notes = text[c.get(0).unwrap().end()..].trim().to_string();
    Ok((ok, notes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn real_checks() {
        for good in ["pytest -q", "cargo test", "npm test && npm run lint", "echo hi && make test", "test -f out.txt", "! grep -rq TODO src",
                     "{ pytest; }", "bash -c 'pytest -q'", "python -c 'import app'", "cd web && npm test", "PYTHONPATH=. pytest"] {
            assert!(is_real_check(good), "{good}");
        }
        for bad in ["", "true", ":", "exit 0", "echo done", "echo a; true", "# nothing", "/bin/true", "pytest || true", "false ||  true",
                    "make test || exit 0", "exit", "sleep 0", "ls", "cd .", "(true)", "[ 1 ]", "env true", "yes | head -1",
                    "pytest; true", "pytest; exit 0", "pytest | cat", "pytest || /usr/bin/true", "pytest || echo failed", "pytest ||(true)",
                    "! false", "python -c pass", "sh -c 'exit 0'", "pytest\ntrue", "pytest &", "trap 'exit 0' EXIT; pytest",
                    "python3 -c 'pass'", "bash -c true", "node -e 0", "pytest || { true; }", "if pytest; then :; fi", "command true",
                    "pytest || exit 0; make lint", "! /bin/false", "pytest |& cat"] {
            assert!(!is_real_check(bad), "{bad}");
        }
        let p = parse_plan("---\nchecks:\n  - echo ok\n---\nsteps").unwrap();
        let (m, why) = effective_mode("auto", "auto", &p);
        assert_eq!(m, "assisted");
        assert!(why[0].contains("real check"));
    }

    #[test]
    fn checks_that_rely_on_output() {
        let w = check_warning(r#"grep -n "v0.3.1" README.md # should print nothing"#).unwrap();
        assert!(w.contains("only if grep finds something") && w.contains("! grep -q"), "{w}");
        assert_eq!(check_warning("grep -c 'X' f"), Some("This check passes only if grep finds something"));
        assert_eq!(check_warning("grep -rn TODO src"), Some("This check passes only if grep finds something"));
        assert!(check_warning("make build && grep -n foo out.txt").is_some());
        assert!(check_warning("python3 tool.py --version # expect 1.2").unwrap().contains("exit code"));
        assert!(check_warning("ls dist # should list app.js").is_some());
        for ok in ["pytest -q", "! grep -q 'v0.3.1' README.md", "grep -q foo f", "grep -nq foo f", "grep --quiet foo f",
                   r#"test "$(grep -c 'X' f)" -eq 1"#, "[ \"$(grep -c X f)\" = 1 ]", "! grep -rn TODO src", "cargo test # unit tests",
                   "grep -q '#' f", "echo 'a # should print' | grep -q a"] {
            assert_eq!(check_warning(ok), None, "{ok}");
        }
        // What the auto gate won't count is said too (one function decides both).
        for unreal in ["true", "pytest || true", "pytest &", "echo ok", "echo 'a # should print' | wc -l", ""] {
            assert!(!is_real_check(unreal), "{unreal}");
            assert_eq!(check_warning(unreal), Some(NOT_REAL), "{unreal}");
        }
    }

    #[test]
    fn questions_and_classifier() {
        let q = parse_questions("Did most of it.\n\nQUESTION [technical]: Use the existing retry helper or add a new one?\nQUESTION [product]: Should the banner say Sign in or Log in?\nQUESTION: What colour?\n**QUESTION [technical]**: Which test runner config should be used for the production build?");
        assert_eq!(q.len(), 4);
        assert!(q[0].bounded && q[0].kind == "technical");
        assert!(!q[1].bounded, "product calls always escalate");
        assert!(!q[2].bounded && q[2].kind == "product", "unlabelled counts as product");
        assert!(!q[3].bounded, "a technical label with product words escalates");
        assert!(parse_questions("No questions. I asked QUESTION: inline mid-sentence").is_empty());
        assert_eq!(parse_auto_answer("ANSWER: use the existing helper"), Some("use the existing helper".into()));
        assert_eq!(parse_auto_answer("ESCALATE: needs the user"), None);
        assert_eq!(parse_auto_answer("I think so"), None);
        assert_eq!(parse_auto_answer("ANSWER:   "), None);
    }

    #[test]
    fn verdicts() {
        assert_eq!(parse_verdict("VERDICT: approve\nLooks good").unwrap(), (true, "Looks good".into()));
        let (ok, notes) = parse_verdict("Summary\n**VERDICT:** changes\n- missing test for empty input").unwrap();
        assert!(!ok && notes.contains("missing test"));
        assert!(parse_verdict("seems fine").is_err());
    }

    const PLAN: &str = "Here is the plan.\n\n---\ntitle: \"Fix login\"\nrisk: low\ntouches:\n  - src/auth.py\nchecks:\n  - pytest -q tests/test_auth.py\n  - ruff check .\n---\n## Steps\n1. Do it\n";

    #[test]
    fn parses_front_matter_and_hashes_from_the_fence() {
        let p = parse_plan(PLAN).unwrap();
        assert_eq!(p.title.as_deref(), Some("Fix login"));
        assert_eq!(p.risk.as_deref(), Some("low"));
        assert_eq!(p.touches, vec!["src/auth.py"]);
        assert_eq!(p.checks, vec!["pytest -q tests/test_auth.py", "ruff check ."]);
        assert!(p.text.starts_with("---\ntitle"));
        // Prose before the plan doesn't change the hash.
        assert_eq!(p.hash, parse_plan(&PLAN.replace("Here is the plan.", "Sure!")).unwrap().hash);
        assert_ne!(p.hash, parse_plan(&PLAN.replace("Do it", "Do it well")).unwrap().hash);
    }

    #[test]
    fn inline_lists_and_code_fences() {
        let p = parse_plan("```markdown\n---\nchecks: [a, 'b']\n---\nsteps\n```").unwrap();
        assert_eq!(p.checks, vec!["a", "b"]);
        assert!(!p.text.contains("```"));
    }

    #[test]
    fn rejects_bad_plans() {
        assert!(parse_plan("just prose").is_err());
        assert!(parse_plan("---\ntitle: x\n").is_err());
        assert!(parse_plan("---\ntitle: x\n---\n").is_err(), "no steps");
        assert!(parse_plan("---\n- orphan\n---\nsteps").is_err());
    }

    #[test]
    fn mode_rules() {
        let mut p = parse_plan(PLAN).unwrap();
        assert_eq!(effective_mode("auto", "auto", &p).0, "auto");
        assert_eq!(effective_mode("auto", "assisted", &p).0, "assisted");
        assert_eq!(effective_mode("assisted", "auto", &p).0, "assisted");
        p.checks.clear();
        let (m, why) = effective_mode("auto", "auto", &p);
        assert_eq!(m, "assisted");
        assert!(why[0].contains("real check"));
        let tf = parse_plan("---\ntouches:\n  - infra/main.tf\nchecks:\n  - make test\n---\nsteps").unwrap();
        assert!(tf.touches_terraform());
        assert_eq!(effective_mode("auto", "auto", &tf), ("auto".into(), vec![]), "a mode like any other plan's");
        let tf2 = parse_plan("---\nchecks:\n  - make test\n---\nRun terraform plan first").unwrap();
        assert!(tf2.touches_terraform());
        assert_eq!(effective_mode("assisted", "auto", &tf2).0, "assisted");
        let only = parse_plan("---\nchecks:\n  - terraform validate\n---\nsteps").unwrap();
        assert_eq!(effective_mode("auto", "auto", &only).0, "assisted", "a check that's never run is no check");
    }

    #[test]
    fn binding_digest_changes_with_any_field() {
        let b = Binding {
            task_id: "t".into(), plan_hash: "p".into(), base_sha: "s".into(), mode: "assisted".into(),
            criteria_hash: "c".into(), budget: Budget { turns: Some(40), minutes: Some(25), dollars: Some(2.0) }, models: Models::default(),
        };
        let d = b.digest();
        let mut b2 = b.clone();
        b2.budget.dollars = Some(2.01);
        assert_ne!(d, b2.digest());
        b2.budget.dollars = None;
        assert_ne!(d, b2.digest());
        let mut b3 = b.clone();
        b3.models.build = "claude-haiku-5-5".into();
        assert_ne!(d, b3.digest());
        assert_eq!(d, b.clone().digest());
    }
}
