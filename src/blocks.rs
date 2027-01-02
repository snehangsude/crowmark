//! When a build is stuck on something only you can do: the sbx firewall
//! blocked a host, a command waits for a login in a browser, or Claude Code
//! refused a tool the card isn't allowed.
//!
//! Headless build runs are watched as their stream-json arrives ([`Watch`]):
//! the first such block stops the run and the card stops for you, with what
//! to do (the host command to run on your machine, the link, or the tool to
//! allow). Manual sessions are scanned for network blocks only and get a
//! notice; their links are clickable in the terminal.
//!
//! Crowmark never runs `sbx policy` itself: that changes your machine's
//! security settings, so it only shows the command. A tool allowed for a card
//! is journaled and added to that card's `--allowedTools`; the hard denies
//! (git push, terraform/tofu/terragrunt) can't be allowed.

use regex::Regex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use crate::app::{ApiError, App};
use crate::state::Status;

fn re(s: &str) -> Regex {
    Regex::new(s).expect("valid regex")
}

/// A host as sbx names it: letters, digits, dots and dashes only (it ends up
/// in a command you paste into a shell on your machine).
static HOST: LazyLock<Regex> = LazyLock::new(|| re(r"^[A-Za-z0-9](?:[A-Za-z0-9-]{0,62})(?:\.[A-Za-z0-9](?:[A-Za-z0-9-]{0,62}))*$"));
static BLOCKED: LazyLock<Regex> = LazyLock::new(|| re(r"Blocked by network policy: domain ([A-Za-z0-9.\-]+)"));
static APPROVAL: LazyLock<Regex> = LazyLock::new(|| re(r"Approval required for ([A-Za-z0-9.\-]+)"));
static ORIGIN: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\borigin:\s*([a-z][a-z \-]{0,40}?policy)\b"));
static DETAIL: LazyLock<Regex> = LazyLock::new(|| re(r"(?m)\bdetail:\s*([^\r\n]+?)\s*$"));
/// The proxy refusing a CONNECT (HTTPS): curl and git say this, pip says the
/// tunnel failed. The body with sbx's explanation isn't shown then.
static PROXY_403: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)CONNECT tunnel failed, response 403|Received HTTP code 403 from proxy after CONNECT|Tunnel connection failed: 403"));
static URL: LazyLock<Regex> = LazyLock::new(|| re(r#"https?://[^\s"'<>`)\]}]+"#));
static PY_HOST: LazyLock<Regex> = LazyLock::new(|| re(r"host='([A-Za-z0-9.\-]+)'"));

static LOGIN_TEXT: LazyLock<Regex> = LazyLock::new(|| re(concat!(
    r"(?i)open (?:this|the following) (?:url|link)|one-time code|enter (?:the |this |your )?(?:user |device |verification )?code",
    r"|device (?:login|code|activation)|press enter to open [^\n]* in your browser|waiting for (?:the )?(?:browser|authentication|authorization|login)",
    r"|(?:log ?in|sign ?in|authenticate|authorize)[^\n]{0,60}in (?:your|a|the) (?:web )?browser",
)));
static CODE: LazyLock<Regex> = LazyLock::new(|| re(r"\b([A-Z0-9]{4}-[A-Z0-9]{4})\b"));
/// Commands that wait for a person to sign in (a browser or a device code),
/// at the start of a command (see `login_command`).
static LOGIN_CMD: LazyLock<Regex> = LazyLock::new(|| re(concat!(
    r"^(gh auth (?:login|refresh)|az login|gcloud auth (?:application-default )?login|aws sso login|npm (?:login|adduser)",
    r"|yarn npm login|firebase login|vercel login|netlify login|heroku login|fly(?:ctl)? auth login|wrangler login|docker login",
    r"|huggingface-cli login|claude (?:login|setup-token))(?:\s|$)",
)));
/// Words that only run the command after them.
const WRAPPERS: &[&str] = &["sudo", "env", "npx", "bunx", "pnpx", "command", "exec", "time", "nohup", "then", "do", "else", "!", "{"];
/// Programs that print what's in files (or what they're given): a block
/// message in their output is a quote, not a block.
const READERS: &[&str] = &["cat", "bat", "head", "tail", "less", "more", "grep", "egrep", "fgrep", "rg", "ag", "ack", "sed", "awk", "cut", "sort", "uniq", "wc", "tr",
    "echo", "printf", "ls", "find", "fd", "tree", "stat", "file", "diff", "cmp", "strings", "xxd", "hexdump", "od", "nl", "tac", "column", "jq", "yq", "tee", "cd", "pwd", "true", "test", "["];
static NON_INTERACTIVE: LazyLock<Regex> = LazyLock::new(|| re(r"--with-token|--password-stdin|--password[= ]|--service-principal|--identity"));

static REFUSED: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)requested permissions? to use|haven't granted it yet|permission to use \S+(?: [^\n]*)? has been denied|denied by (?:a |your )?permission (?:rule|settings)"));
/// git push and terraform/tofu/terragrunt anywhere in a command.
static HARD: LazyLock<Regex> = LazyLock::new(|| re(r"(?:^|[\s;&|(`]|\$\()(?:(git\b[^;&|\n]*\bpush)|(terraform|tofu|terragrunt))\b"));
static RULE: LazyLock<Regex> = LazyLock::new(|| re(r"^[A-Za-z][A-Za-z0-9_\-]{0,80}(?:\(([^()'\n\r]{1,180})\))?$"));
static WORD: LazyLock<Regex> = LazyLock::new(|| re(r"^[a-z][a-z0-9\-]*$"));

/// Shells: a rule for one allows any command line.
const SHELLS: &[&str] = &["sh", "bash", "zsh", "dash", "ksh", "fish", "ash", "busybox", "eval", "source", "."];
/// Programs that run the command that follows them (and the shells).
const RUNNERS: &[&str] = &["env", "sudo", "doas", "su", "exec", "command", "nohup", "time", "timeout", "nice", "ionice", "xargs", "watch", "setsid", "stdbuf", "strace",
    "sh", "bash", "zsh", "dash", "ksh", "fish", "ash", "busybox", "eval", "source", "."];
/// The commands the hard denies stand for (a rule covering any of them is refused).
const HARD_CMDS: &[&str] = &["git push", "terraform", "tofu", "terragrunt"];
pub const WHY_PUSH: &str = "Agents never push: Crowmark sends the branch when you click Send to my repo, after a credential scan.";
pub const WHY_TF: &str = "Terraform (and tofu/terragrunt) never runs in the background: run it yourself, or let Claude ask you for it in a session.";
pub const WHY_BROAD: &str = "That would also allow git push or terraform, which stay denied. Allow something narrower, like Bash(npm install:*).";

#[derive(Debug, Clone, PartialEq)]
pub struct NetBlock {
    pub host: String,
    /// sbx's `origin:` line (local policy, corporate policy, system policy…).
    pub origin: Option<String>,
    pub detail: Option<String>,
    /// "Approval required for <host>": a request waiting in `sbx policy approval ls`.
    pub approval: bool,
}

impl NetBlock {
    /// Blocked by your organisation or the system: `sbx policy allow` isn't yours to run.
    pub fn managed(&self) -> bool {
        self.origin.as_deref().map(|o| { let o = o.to_ascii_lowercase(); o.contains("corporate") || o.contains("system") }).unwrap_or(false)
    }

    /// What to run on your machine (nothing when it's managed).
    pub fn commands(&self) -> Vec<String> {
        if self.managed() {
            return vec![];
        }
        let mut v = vec![];
        if self.approval {
            v.push("sbx policy approval ls".to_string());
        }
        v.push(format!("sbx policy allow network {}", self.host));
        v
    }

    pub fn to_json(&self) -> Value {
        json!({"host": self.host, "origin": self.origin, "detail": self.detail, "approval": self.approval,
               "managed": self.managed(), "commands": self.commands()})
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Login {
    /// The sign-in link it printed (http/https only).
    pub url: Option<String>,
    /// A device code to type there, if it printed one.
    pub code: Option<String>,
    /// The command that waits for the login.
    pub command: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Refusal {
    pub tool: String,
    /// The command, URL or path it wanted (short, one line).
    pub what: String,
    /// The rule that would allow it (for `crowmark allow`).
    pub rule: String,
    /// Why it can't be allowed (a hard deny), if so.
    pub why: Option<&'static str>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Block {
    Network(NetBlock),
    Login(Login),
    Tool(Refusal),
}

fn clean_host(h: &str) -> Option<String> {
    let h = h.trim_end_matches('.').to_ascii_lowercase();
    (HOST.is_match(&h) && h.len() <= 253 && h.chars().any(|c| c.is_ascii_alphabetic() || c.is_ascii_digit())).then_some(h)
}

fn url_host(u: &str) -> Option<String> {
    let rest = u.split_once("://")?.1;
    let auth = rest.split(['/', '?', '#', '\\']).next()?;
    // No `user@host`: `https://github.com@evil.example/` reads as github.com and isn't.
    if auth.contains('@') {
        return None;
    }
    let hostport = auth;
    let host = if hostport.starts_with('[') { return None } else { hostport.split(':').next()? };
    clean_host(host)
}

fn first_url(s: &str) -> Option<String> {
    URL.find_iter(s).map(|m| m.as_str().trim_end_matches(['.', ',', ';', ':', '\'', '"']).to_string())
        .find(|u| u.len() <= 2000 && url_host(u).is_some())
}

/// Every network block sbx reported in `text` (one per host, in order).
/// `command` (the command that ran, if known) names the host when only the
/// proxy's 403 shows.
pub fn network_blocks(text: &str, command: Option<&str>) -> Vec<NetBlock> {
    let mut out: Vec<NetBlock> = vec![];
    let origin = ORIGIN.captures(text).map(|c| c[1].to_string());
    let detail = DETAIL.captures(text).map(|c| c[1].to_string());
    let add = |host: Option<String>, approval: bool, out: &mut Vec<NetBlock>| {
        let Some(host) = host else { return };
        if let Some(b) = out.iter_mut().find(|b| b.host == host) {
            b.approval |= approval;
            return;
        }
        out.push(NetBlock { host, origin: origin.clone(), detail: detail.clone(), approval });
    };
    for c in BLOCKED.captures_iter(text) {
        add(clean_host(&c[1]), false, &mut out);
    }
    for c in APPROVAL.captures_iter(text) {
        add(clean_host(&c[1]), true, &mut out);
    }
    if out.is_empty() && PROXY_403.is_match(text) {
        let host = PY_HOST.captures(text).and_then(|c| clean_host(&c[1]))
            .or_else(|| first_url(text).and_then(|u| url_host(&u)))
            .or_else(|| command.and_then(first_url).and_then(|u| url_host(&u)));
        add(host, false, &mut out);
    }
    out
}

pub fn network_block(text: &str, command: Option<&str>) -> Option<NetBlock> {
    network_blocks(text, command).into_iter().next()
}

/// Output of a command that's waiting for a sign-in in a browser.
pub fn login_output(text: &str) -> Option<Login> {
    if !LOGIN_TEXT.is_match(text) {
        return None;
    }
    let url = first_url(text);
    let code = CODE.captures(text).map(|c| c[1].to_string());
    (url.is_some() || code.is_some()).then_some(Login { url, code, command: None })
}

/// The commands in one shell line: split at `;`, `&`, `|`, `(`, `)` and
/// backquotes outside quotes, each with the words that only introduce it
/// (`sudo`, `env`, `VAR=x`, `npx`…) taken off. Text inside quotes stays
/// inside its command: it's an argument, not a command.
fn command_segments(line: &str) -> Vec<String> {
    let (mut segs, mut cur, mut quote, mut esc) = (Vec::new(), String::new(), None::<char>, false);
    for c in line.chars() {
        if esc {
            cur.push(c);
            esc = false;
            continue;
        }
        match (quote, c) {
            (None | Some('"'), '\\') => { esc = true; cur.push(c); }
            (Some(q), _) if c == q => { quote = None; cur.push(c); }
            (Some(_), _) => cur.push(c),
            (None, '\'' | '"') => { quote = Some(c); cur.push(c); }
            (None, ';' | '&' | '|' | '(' | ')' | '`' | '\n') => segs.push(std::mem::take(&mut cur)),
            (None, _) => cur.push(c),
        }
    }
    segs.push(cur);
    segs.iter().map(|s| {
        let mut words = s.split_whitespace().peekable();
        while words.peek().is_some_and(|w| WRAPPERS.contains(w) || (w.contains('=') && !w.starts_with(['\'', '"', '-'])) || (w.starts_with('-') && !w.contains('/'))) {
            words.next();
        }
        words.collect::<Vec<_>>().join(" ")
    }).filter(|s| !s.is_empty()).collect()
}

/// A command that waits for someone to sign in (e.g. `gh auth login`):
/// only when it's the command being run (the start of one of the line's
/// commands), not words in a commit message, a grep pattern or an echo.
pub fn login_command(cmd: &str) -> Option<String> {
    let first = cmd.lines().next().unwrap_or("");
    command_segments(first).iter().find_map(|seg| {
        let m = LOGIN_CMD.captures(seg)?;
        (!NON_INTERACTIVE.is_match(seg)).then(|| m[1].to_string())
    })
}

/// Does this command only print files or text (every command in it is a
/// reader: `cat notes.txt`, `grep -r x docs | head`)? Then what it printed
/// is what's in them, not something that happened to it.
pub fn only_reads(cmd: &str) -> bool {
    let segs: Vec<String> = cmd.lines().flat_map(command_segments).collect();
    !segs.is_empty() && segs.iter().all(|s| {
        let prog = s.split_whitespace().next().unwrap_or("");
        let prog = prog.rsplit('/').next().unwrap_or(prog);
        READERS.contains(&prog) || (prog == "git" && s.split_whitespace().nth(1).is_some_and(|sub| matches!(sub, "log" | "show" | "diff" | "grep" | "blame" | "status" | "cat-file")))
    })
}

fn one_line(s: &str, max: usize) -> String {
    let l = s.lines().next().unwrap_or("").trim();
    if l.chars().count() > max { format!("{}…", l.chars().take(max).collect::<String>()) } else { l.to_string() }
}

/// Why a command or rule can't be allowed, if it touches a hard deny.
pub fn hard_denied(text: &str) -> Option<&'static str> {
    let c = HARD.captures(text)?;
    Some(if c.get(1).is_some() { WHY_PUSH } else { WHY_TF })
}

/// The rule that would allow this tool call, narrow as it can be: the
/// command's program and subcommand for Bash, the domain for WebFetch.
pub fn suggest_rule(tool: &str, input: &Value) -> String {
    match tool {
        "Bash" => {
            let cmd = input.get("command").and_then(Value::as_str).unwrap_or("");
            let first = cmd.lines().next().unwrap_or("").split(['&', ';', '|']).next().unwrap_or("");
            let words: Vec<&str> = first.split_whitespace().skip_while(|w| w.contains('=') || *w == "sudo" || *w == "env").collect();
            match words.as_slice() {
                [] => "Bash".into(),
                [p] => format!("Bash({p}:*)"),
                [p, s, ..] if WORD.is_match(s) => format!("Bash({p} {s}:*)"),
                [p, ..] => format!("Bash({p}:*)"),
            }
        }
        "WebFetch" => input.get("url").and_then(Value::as_str).and_then(url_host).map(|h| format!("WebFetch(domain:{h})")).unwrap_or_else(|| "WebFetch".into()),
        t => t.to_string(),
    }
}

pub fn refusal(tool: &str, input: &Value) -> Refusal {
    let what = ["command", "url", "file_path", "path", "pattern", "query"].iter()
        .find_map(|k| input.get(*k).and_then(Value::as_str)).map(|s| one_line(s, 160)).unwrap_or_default();
    let rule = suggest_rule(tool, input);
    let why = if tool == "Bash" { hard_denied(&what).or_else(|| check_rule(&rule).err().and_then(|e| e.1)) } else { None };
    Refusal { tool: tool.into(), what, rule, why }
}

impl Refusal {
    pub fn label(&self) -> String {
        if self.what.is_empty() { self.tool.clone() } else { format!("{}({})", self.tool, self.what) }
    }
}

/// A rule `crowmark allow` takes. Err((message, Some(why))) for a hard deny.
pub fn check_rule(rule: &str) -> Result<(), (String, Option<&'static str>)> {
    let c = RULE.captures(rule).ok_or_else(|| (format!("{rule:?} isn't a tool rule: give a tool name, or Tool(pattern) like Bash(npm install:*)"), None))?;
    let name = &rule[..rule.find('(').unwrap_or(rule.len())];
    if name != "Bash" {
        return Ok(());
    }
    let inner = c.get(1).map(|m| m.as_str()).unwrap_or("");
    let denied = |why| Err((format!("{rule} would allow what's always denied"), Some(why)));
    // The pattern as the command it stands for: no quoting ("git" push),
    // no path before a program (/usr/bin/git), one space between words.
    let unquoted: String = inner.chars().filter(|c| !matches!(c, '"' | '\\')).collect();
    let p = unquoted.trim().trim_end_matches('*').trim_end_matches(':').trim();
    let words: Vec<&str> = p.split_whitespace().map(|w| if w.starts_with('/') || w.starts_with("./") || w.starts_with("~/") { w.rsplit('/').next().unwrap_or(w) } else { w }).collect();
    let p = words.join(" ");
    if let Some(why) = hard_denied(&p) {
        return denied(why);
    }
    // A wildcard anywhere but the end can stand for anything, the hard
    // denies included ("* push", "*erraform*").
    if p.contains('*') {
        return denied(WHY_BROAD);
    }
    // A prefix of a hard deny covers it ("git", "terra", or all of Bash).
    if HARD_CMDS.iter().any(|h| h.starts_with(&p)) {
        return denied(WHY_BROAD);
    }
    // Programs that run whatever they're given: allowing one (or anything
    // through one) allows every command.
    if words.first().is_some_and(|w| RUNNERS.contains(w)) {
        // A shell, or a wrapper with a shell or with no command after it.
        let after: Vec<&str> = words[1..].iter().copied().filter(|w| !w.contains('=') && !w.starts_with('-')).collect();
        if SHELLS.contains(&words[0]) || after.is_empty() || after.iter().any(|w| SHELLS.contains(w)) {
            return denied(WHY_BROAD);
        }
    }
    Ok(())
}

/// Is `rule` the rule a card stopped on, or a narrower one? The same rule;
/// the stopped tool with a pattern where the stop had none (`WebFetch` →
/// `WebFetch(domain:docs.rs)`); or, for a Bash prefix rule, a longer prefix
/// of the same command (`Bash(npm install:*)` → `Bash(npm install left-pad:*)`).
pub fn rule_within(rule: &str, stopped: &str) -> bool {
    if stopped.is_empty() {
        return false;
    }
    if rule == stopped {
        return true;
    }
    let split = |r: &str| -> (String, Option<String>) {
        match r.split_once('(') {
            Some((n, rest)) => (n.to_string(), Some(rest.trim_end_matches(')').to_string())),
            None => (r.to_string(), None),
        }
    };
    let ((tool, pat), (stool, spat)) = (split(rule), split(stopped));
    if tool != stool {
        return false;
    }
    match (pat, spat) {
        (Some(_), None) => true,
        (Some(p), Some(sp)) if tool == "Bash" => {
            let Some(prefix) = sp.strip_suffix(":*") else { return false };
            let p = p.strip_suffix(":*").unwrap_or(&p);
            !p.contains('*') && p.strip_prefix(prefix).is_some_and(|rest| rest.starts_with(' '))
        }
        _ => false,
    }
}

/// Single-quoted for a POSIX shell (rules have no quotes, see `check_rule`).
fn quoted(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn tool_result_text(p: &Value) -> String {
    match p.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(a)) => a.iter().filter_map(|x| x.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    }
}

/// The tool Claude Code was denied, from a run's `result` (`permission_denials`).
pub fn from_result(result: &Value) -> Option<Block> {
    let d = result.get("permission_denials")?.as_array()?.first()?;
    let tool = d.get("tool_name").and_then(Value::as_str)?;
    Some(Block::Tool(refusal(tool, d.get("tool_input").unwrap_or(&Value::Null))))
}

/// Watches a headless run's stream-json for the first block.
#[derive(Default)]
pub struct Watch {
    /// Tool calls waiting for their result: id → (tool, what it was asked,
    /// see `kept_input`). Bounded: at most `MAX_USES`, each a few KB.
    uses: HashMap<String, (String, Value)>,
    /// The ids in `uses`, oldest first.
    order: std::collections::VecDeque<String>,
    pub found: Option<Block>,
}

/// Tool calls remembered while their results are awaited (a run can make
/// any number; ones whose result never comes mustn't pile up).
const MAX_USES: usize = 256;
/// Longest value kept of a tool call's input.
const MAX_KEPT: usize = 4000;

/// What's needed of a tool call's input to judge its result: the command,
/// URL or path, cut short (a Write's content isn't kept).
fn kept_input(input: &Value) -> Value {
    let mut m = serde_json::Map::new();
    for k in ["command", "url", "file_path", "path", "pattern", "query"] {
        if let Some(s) = input.get(k).and_then(Value::as_str) {
            m.insert(k.into(), json!(s.chars().take(MAX_KEPT).collect::<String>()));
        }
    }
    Value::Object(m)
}

impl Watch {
    /// Looks at one event; true when it found the run's (first) block.
    pub fn see(&mut self, ev: &Value) -> bool {
        if self.found.is_some() {
            return false;
        }
        self.found = self.find(ev);
        self.found.is_some()
    }

    fn find(&mut self, ev: &Value) -> Option<Block> {
        let parts = || ev.pointer("/message/content").and_then(Value::as_array).into_iter().flatten();
        match ev.get("type").and_then(Value::as_str)? {
            "assistant" => {
                for p in parts() {
                    if p.get("type").and_then(Value::as_str) != Some("tool_use") {
                        continue;
                    }
                    let name = p.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                    let input = p.get("input").cloned().unwrap_or(Value::Null);
                    if name == "Bash" {
                        if let Some(c) = input.get("command").and_then(Value::as_str).and_then(login_command) {
                            return Some(Block::Login(Login { url: None, code: None, command: Some(c) }));
                        }
                    }
                    if let Some(id) = p.get("id").and_then(Value::as_str).filter(|id| id.len() <= 200) {
                        if self.uses.insert(id.to_string(), (name, kept_input(&input))).is_none() {
                            self.order.push_back(id.to_string());
                        }
                        while self.order.len() > MAX_USES {
                            if let Some(old) = self.order.pop_front() {
                                self.uses.remove(&old);
                            }
                        }
                    }
                }
                None
            }
            "user" => {
                for p in parts() {
                    if p.get("type").and_then(Value::as_str) != Some("tool_result") {
                        continue;
                    }
                    let text = tool_result_text(p);
                    // (Taken out: a result comes once.)
                    let (name, input) = p.get("tool_use_id").and_then(Value::as_str).and_then(|id| {
                        self.order.retain(|o| o != id);
                        self.uses.remove(id)
                    }).unwrap_or_else(|| (String::new(), Value::Null));
                    let is_error = p.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                    if is_error && REFUSED.is_match(&text) && !name.is_empty() {
                        return Some(Block::Tool(refusal(&name, &input)));
                    }
                    // Only what commands printed: a file that quotes these messages isn't a block.
                    if !matches!(name.as_str(), "Bash" | "WebFetch" | "") {
                        continue;
                    }
                    let cmd = input.get("command").or_else(|| input.get("url")).and_then(Value::as_str);
                    // Nor what a command read out of a file (`cat notes.txt`,
                    // `grep -r Blocked .`): the message must be the command's own.
                    if name == "Bash" && cmd.is_some_and(only_reads) {
                        continue;
                    }
                    if let Some(b) = network_block(&text, cmd) {
                        return Some(Block::Network(b));
                    }
                    if name == "Bash" {
                        if let Some(mut l) = login_output(&text) {
                            l.command = cmd.and_then(login_command);
                            return Some(Block::Login(l));
                        }
                    }
                }
                None
            }
            "result" => from_result(ev),
            _ => None,
        }
    }
}

impl Block {
    /// The card's stop: (source, text, details) for `question.asked`.
    pub fn question(&self, card: &str) -> (&'static str, String, Value) {
        match self {
            Block::Network(n) => ("network", format!("Network blocked: {}", n.host), n.to_json()),
            Block::Login(l) => ("login", "Login needed".to_string(), json!({
                "url": l.url, "code": l.code, "login_command": l.command, "attach": format!("crowmark attach {card}"),
            })),
            Block::Tool(r) => ("tool", format!("Tool not allowed: {}", r.label()), json!({
                "tool": r.tool, "what": r.what, "rule": r.rule, "allowable": r.why.is_none(), "why": r.why,
                "command": r.why.is_none().then(|| format!("crowmark allow {card} {}", quoted(&r.rule))),
            })),
        }
    }
}

/// How often live manual sessions are scanned for network blocks.
const SCAN_EVERY: Duration = Duration::from_secs(2);
static LAST_SCAN: Mutex<Option<Instant>> = Mutex::new(None);

impl App {
    /// The card's question source, when it stopped for you.
    fn stop_source(&self, id: &str) -> Result<(crate::state::Task, String), ApiError> {
        let t = self.state.lock().unwrap().tasks.get(id).cloned().ok_or_else(|| ApiError::NotFound(format!("no task {id}")))?;
        let src = t.question.as_ref().and_then(|q| q.get("source")).and_then(Value::as_str).unwrap_or("").to_string();
        Ok((t, src))
    }

    fn budget_ok(&self, t: &crate::state::Task) -> Result<(), ApiError> {
        if let Some(b) = &t.approval {
            if let Some(what) = crate::auto::budget_left(b, &t.spent, &t.extra_budget).exhausted() {
                return Err(ApiError::Conflict(format!("the budget's {what} are used up: answer with more budget to continue"), json!({"spent": t.spent})));
            }
        }
        Ok(())
    }

    /// Allow a tool for this card's headless runs (journaled). If the card
    /// stopped because that tool was refused, its build carries on; then
    /// only the rule it stopped on (or a narrower one) is taken, so a click
    /// on that stop can't allow something else.
    pub fn allow_tool(&self, id: &str, rule: &str, actor: &str) -> Result<Value, ApiError> {
        let rule = rule.trim();
        let (t, src) = self.stop_source(id)?;
        if t.status.is_terminal() {
            return Err(ApiError::Conflict(format!("task is {}", format!("{:?}", t.status).to_lowercase()), json!({})));
        }
        if let Err((msg, why)) = check_rule(rule) {
            return Err(match why {
                Some(w) => ApiError::Conflict(format!("{msg}: {w}"), json!({"why": w, "hard_deny": true})),
                None => ApiError::Bad(msg),
            });
        }
        let waiting = t.status == Status::NeedsYou && src == "tool";
        if waiting {
            if t.question.as_ref().and_then(|q| q.get("allowable")).and_then(Value::as_bool) == Some(false) {
                let why = t.question.as_ref().and_then(|q| q.get("why")).and_then(Value::as_str).unwrap_or(WHY_BROAD);
                return Err(ApiError::Conflict(format!("what it was refused can't be allowed: {why}"), json!({"why": why, "hard_deny": true})));
            }
            let stopped = t.question.as_ref().and_then(|q| q.get("rule")).and_then(Value::as_str).unwrap_or("");
            if !rule_within(rule, stopped) {
                return Err(ApiError::Conflict(format!("the card stopped on {stopped}: allow that (or something narrower), not {rule}"), json!({"stopped_on": stopped})));
            }
            self.budget_ok(&t)?;
        }
        let mut entries = Vec::new();
        if !t.allowed_tools.iter().any(|r| r == rule) {
            entries.push(("tool.allowed", actor, json!({"rule": rule, "continued": waiting})));
        }
        if waiting {
            entries.push(("build.continue", actor, json!({
                "prompt": format!("The user allowed {rule} for this card. Retry the step that needed it, and carry on with the plan."),
            })));
        }
        // Checked and journaled in one step: of two clicks (or a click and a
        // cancel, an answer, a take-over) one continues the build.
        let (was, asked) = (t.status, t.question.clone());
        self.record_if(Some(id), entries, |st| match st.tasks.get(id) {
            Some(n) if n.status == was && (!waiting || n.question == asked) => Ok(()),
            Some(n) => Err(ApiError::Conflict(format!("task is {}: the card moved on meanwhile, look again", format!("{:?}", n.status).to_lowercase()), json!({}))),
            None => Err(ApiError::NotFound(format!("no task {id}"))),
        })?;
        if waiting {
            self.wake.notify_one();
        }
        Ok(json!({"ok": true, "rule": rule, "continued": waiting}))
    }

    /// Retry after a network block (you allowed the host) or a login (you signed in).
    pub(crate) fn retry_blocked(&self, id: &str, actor: &str) -> Result<(), ApiError> {
        let (t, src) = self.stop_source(id)?;
        if t.status != Status::NeedsYou || !matches!(src.as_str(), "network" | "login") {
            return Err(ApiError::Conflict("only a card stopped by a network block or a login can be retried".into(), json!({})));
        }
        self.budget_ok(&t)?;
        let host = t.question.as_ref().and_then(|q| q.get("host")).and_then(Value::as_str).map(str::to_string);
        let prompt = match (src.as_str(), &host) {
            ("network", Some(h)) => format!("Network access to {h} was allowed; retry the step."),
            ("network", None) => "Network access was allowed; retry the step.".to_string(),
            _ => "The user completed the login; retry the step.".to_string(),
        };
        // One retry per stop: a second click finds the question gone.
        let asked = t.question.clone();
        self.record_if(Some(id), vec![
            ("block.retried", actor, json!({"source": src, "host": host})),
            ("build.continue", actor, json!({"prompt": prompt})),
        ], |st| match st.tasks.get(id) {
            Some(n) if n.status == Status::NeedsYou && n.question == asked => Ok(()),
            Some(n) => Err(ApiError::Conflict(format!("task is {}: it was retried or the card moved on meanwhile", format!("{:?}", n.status).to_lowercase()), json!({}))),
            None => Err(ApiError::NotFound(format!("no task {id}"))),
        })?;
        self.wake.notify_one();
        Ok(())
    }

    /// Note network blocks that show in live manual sessions (once per host
    /// per session). Nothing is stopped: you're driving.
    pub async fn scan_sessions(self: &Arc<Self>) {
        {
            let mut last = LAST_SCAN.lock().unwrap();
            if last.is_some_and(|l| l.elapsed() < SCAN_EVERY) {
                return;
            }
            *last = Some(Instant::now());
        }
        let live: Vec<(String, String, Vec<String>)> = {
            let st = self.state.lock().unwrap();
            st.tasks.values().filter(|t| t.status == Status::Building)
                .filter_map(|t| Some((t.id.clone(), t.pane.clone()?, t.session_blocks.iter().filter_map(|b| b.get("host").and_then(Value::as_str).map(str::to_string)).collect())))
                .collect()
        };
        for (id, pane, seen) in live {
            let Ok(text) = self.term.capture(&pane, 300).await else { continue };
            for b in network_blocks(&text, None) {
                if seen.contains(&b.host) {
                    continue;
                }
                let mut d = b.to_json();
                d["pane"] = json!(pane);
                if self.state.lock().unwrap().tasks.get(&id).map(|t| t.status == Status::Building && t.pane.as_deref() == Some(&pane)) == Some(true) {
                    let _ = self.record(Some(&id), "session.network_blocked", "crowmark", d);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SBX_DENY: &str = "Blocked by network policy: domain pypi.org\n  rule:   \"no-pypi\" (domain, deny)\n  origin: local policy\n  detail: no matching allow rule — blocked by default deny policy\n";
    const SBX_DEFAULT: &str = "Blocked by network policy: domain registry.npmjs.org\n  origin: local policy\n  detail: no matching allow rule — blocked by default deny policy";
    const SBX_CORP: &str = "Blocked by network policy: domain example.com\n  rule:   \"block-ext\" (domain, deny)\n  origin: corporate policy\n  detail: blocked by your organisation";
    const SBX_SYSTEM: &str = "Blocked by network policy: domain metadata.internal\n  origin: system policy\n  detail: reserved";
    const SBX_APPROVAL: &str = "Approval required for api.github.com\nRun `sbx policy approval ls` on the host to review pending requests.";

    #[test]
    fn sbx_block_messages() {
        let b = network_block(SBX_DEFAULT, None).unwrap();
        assert_eq!(b, NetBlock { host: "registry.npmjs.org".into(), origin: Some("local policy".into()),
            detail: Some("no matching allow rule — blocked by default deny policy".into()), approval: false });
        assert!(!b.managed());
        assert_eq!(b.commands(), ["sbx policy allow network registry.npmjs.org"]);
        let b = network_block(SBX_DENY, None).unwrap();
        assert_eq!((b.host.as_str(), b.origin.as_deref()), ("pypi.org", Some("local policy")));
        // Corporate and system policies: nothing for you to run.
        for (t, host) in [(SBX_CORP, "example.com"), (SBX_SYSTEM, "metadata.internal")] {
            let b = network_block(t, None).unwrap();
            assert!(b.managed() && b.commands().is_empty() && b.host == host, "{b:?}");
            assert_eq!(b.to_json()["managed"], true);
        }
        let b = network_block(SBX_APPROVAL, None).unwrap();
        assert!(b.approval && b.host == "api.github.com");
        assert_eq!(b.commands(), ["sbx policy approval ls", "sbx policy allow network api.github.com"]);
    }

    #[test]
    fn blocks_quoted_by_tools() {
        // curl printing the proxy's 403 body.
        let curl = format!("HTTP/1.1 403 Forbidden\n\n{SBX_DEFAULT}\n");
        assert_eq!(network_block(&curl, None).unwrap().host, "registry.npmjs.org");
        // npm quoting it, behind a prefix on each line.
        let npm = "npm error code E403\nnpm error 403 Forbidden - GET https://registry.npmjs.org/left-pad\nnpm error Blocked by network policy: domain registry.npmjs.org\nnpm error   origin: local policy";
        let b = network_block(npm, None).unwrap();
        assert_eq!(b.host, "registry.npmjs.org");
        // HTTPS through the proxy: only the 403 shows; the host comes from the output or the command.
        let git = "fatal: unable to access 'https://github.com/acme/lib.git/': CONNECT tunnel failed, response 403";
        assert_eq!(network_block(git, None).unwrap().host, "github.com");
        let curl = "curl: (56) CONNECT tunnel failed, response 403";
        assert_eq!(network_block(curl, Some("curl -fsSL https://deb.nodesource.com/setup_22.x | bash")).unwrap().host, "deb.nodesource.com");
        assert_eq!(network_block(curl, None), None, "no host to name");
        let pip = "WARNING: Retrying (Retry(total=4)) after connection broken by 'ProxyError('Cannot connect to proxy.', OSError('Tunnel connection failed: 403 Forbidden'))': /simple/requests/\nERROR: HTTPSConnectionPool(host='pypi.org', port=443)";
        assert_eq!(network_block(pip, None).unwrap().host, "pypi.org");
        // Several hosts, each once.
        let two = format!("{SBX_DEFAULT}\n{SBX_DENY}\n{SBX_DEFAULT}");
        assert_eq!(network_blocks(&two, None).iter().map(|b| b.host.as_str()).collect::<Vec<_>>(), ["registry.npmjs.org", "pypi.org"]);
        // Not blocks: a plain 403, prose.
        assert_eq!(network_block("npm error 403 Forbidden - GET https://registry.npmjs.org/@acme/private", None), None);
        assert_eq!(network_block("the network policy blocks nothing here", None), None);
        // Nothing that could run in your shell gets into the command.
        assert_eq!(network_block("Blocked by network policy: domain evil.com;rm -rf ~", None).unwrap().commands(), ["sbx policy allow network evil.com"]);
        assert_eq!(network_block("Blocked by network policy: domain -rf", None), None);
    }

    #[test]
    fn logins() {
        let gh = "! First copy your one-time code: 7A2B-C3D4\nOpen this URL to continue in your web browser: https://github.com/login/device\n";
        assert_eq!(login_output(gh), Some(Login { url: Some("https://github.com/login/device".into()), code: Some("7A2B-C3D4".into()), command: None }));
        let gcloud = "Go to the following link in your browser, and complete the sign-in prompts:\n\n    https://accounts.google.com/o/oauth2/auth?response_type=code&client_id=32555940559.apps.googleusercontent.com\n\nOnce finished, enter the verification code provided in your browser:";
        assert!(login_output(gcloud).unwrap().url.unwrap().starts_with("https://accounts.google.com/o/oauth2/auth?"));
        let az = "To sign in, use a web browser to open the page https://microsoft.com/devicelogin and enter the code ABCD-EFGH to authenticate.";
        let l = login_output(az).unwrap();
        assert_eq!((l.url.as_deref(), l.code.as_deref()), (Some("https://microsoft.com/devicelogin"), Some("ABCD-EFGH")));
        assert!(login_output("Open the following URL in your browser:\nhttp://localhost:8085/callback?state=x").is_some());
        assert_eq!(login_output("See https://docs.npmjs.com for details"), None);
        assert_eq!(login_output("Open this URL in your browser"), None, "nothing to open");
        assert_eq!(login_output("Open this URL: javascript:alert(1)"), None);
        // A link whose host isn't the one it shows first.
        assert_eq!(login_output("Open this URL in your browser: https://github.com@evil.example/login/device"), None);
        assert_eq!(login_output("Open this URL in your browser: https://github.com:pw@evil.example/x"), None);
        assert_eq!(url_host("https://github.com\\@evil.example/"), Some("github.com".into()), "what a browser opens too");
        assert_eq!(login_command("gh auth login --web"), Some("gh auth login".into()));
        assert_eq!(login_command("cd app && npx vercel login"), Some("vercel login".into()));
        assert_eq!(login_command("echo $T | gh auth login --with-token"), None);
        assert_eq!(login_command("echo $P | docker login -u me --password-stdin ghcr.io"), None);
        assert_eq!(login_command("grep -r 'gh auth login' docs"), None, "only a command in quotes");
        assert_eq!(login_command("ls"), None);
        // M7: only the command being run, not words in an argument.
        for quoted in [r#"git commit -m "docs: gh auth login""#, r#"git commit -m 'docs: run gh auth login first'"#, r#"echo "then run: gh auth login""#,
                       "echo run gh auth login", "rg 'az login' -n", r#"printf '%s\n' "docker login ghcr.io""#, "git log --grep 'npm login'",
                       r#"gh issue create --title "gh auth login fails" --body "x; gh auth login""#, "cat docs/vercel login.md", "man gh auth login"] {
            assert_eq!(login_command(quoted), None, "{quoted}");
        }
        for (run, want) in [("gh auth login", "gh auth login"), ("sudo docker login ghcr.io", "docker login"), ("CI=1 npm login", "npm login"),
                            ("cd app; gh auth refresh -s repo", "gh auth refresh"), ("test -f x || az login", "az login"), ("(gcloud auth login)", "gcloud auth login"),
                            (r#"echo "signing in" && gh auth login --web"#, "gh auth login"), ("env FOO=1 npx --yes vercel login", "vercel login"),
                            ("if true; then gh auth login; fi", "gh auth login")] {
            assert_eq!(login_command(run).as_deref(), Some(want), "{run}");
        }
        assert_eq!(login_command(r#"echo "$T" | gh auth login --with-token; echo "gh auth login""#), None);
    }

    #[test]
    fn rules_and_hard_denies() {
        let bash = |c: &str| json!({"command": c});
        assert_eq!(suggest_rule("Bash", &bash("npm install left-pad")), "Bash(npm install:*)");
        assert_eq!(suggest_rule("Bash", &bash("CI=1 sudo pip install -r requirements.txt")), "Bash(pip install:*)");
        assert_eq!(suggest_rule("Bash", &bash("python3 scripts/gen.py --all")), "Bash(python3:*)");
        assert_eq!(suggest_rule("Bash", &bash("make")), "Bash(make:*)");
        assert_eq!(suggest_rule("WebFetch", &json!({"url": "https://docs.rs/regex/latest"})), "WebFetch(domain:docs.rs)");
        assert_eq!(suggest_rule("WebSearch", &json!({"query": "x"})), "WebSearch");
        for ok in ["WebFetch", "Bash(npm install:*)", "WebFetch(domain:docs.rs)", "mcp__github__get_issue", "Bash(gitk:*)", "Bash(git status:*)"] {
            assert_eq!(check_rule(ok), Ok(()), "{ok}");
        }
        for (bad, why) in [("Bash(git push:*)", WHY_PUSH), ("Bash(git -C x push origin main)", WHY_PUSH), ("Bash(terraform apply:*)", WHY_TF), ("Bash(tofu:*)", WHY_TF),
                           ("Bash(cd infra && terragrunt plan:*)", WHY_TF), ("Bash", WHY_BROAD), ("Bash(*)", WHY_BROAD), ("Bash(git:*)", WHY_BROAD), ("Bash(git *)", WHY_BROAD), ("Bash(terra:*)", WHY_BROAD)] {
            assert_eq!(check_rule(bad).unwrap_err().1, Some(why), "{bad}");
        }
        // The same things said another way: a path, quotes, a wildcard
        // that isn't at the end, a shell or a wrapper that runs anything.
        for (bad, why) in [("Bash(/usr/bin/git push:*)", WHY_PUSH), ("Bash(\"git\" push:*)", WHY_PUSH), ("Bash(/usr/local/bin/terraform apply:*)", WHY_TF),
                           ("Bash(./terraform:*)", WHY_TF), ("Bash(g\\it push:*)", WHY_PUSH), ("Bash(* push)", WHY_BROAD), ("Bash(*erraform*)", WHY_BROAD),
                           ("Bash(g* push:*)", WHY_BROAD), ("Bash(*:*)", WHY_BROAD), ("Bash(sh:*)", WHY_BROAD), ("Bash(bash -c:*)", WHY_BROAD),
                           ("Bash(/bin/sh -c:*)", WHY_BROAD), ("Bash(env:*)", WHY_BROAD), ("Bash(env FOO=1 bash:*)", WHY_BROAD), ("Bash(sudo:*)", WHY_BROAD),
                           ("Bash(sudo -u root sh:*)", WHY_BROAD), ("Bash(xargs:*)", WHY_BROAD), ("Bash(eval:*)", WHY_BROAD), ("Bash(zsh:*)", WHY_BROAD),
                           ("Bash(env git push:*)", WHY_PUSH), ("Bash(bash -c git push)", WHY_PUSH), ("Bash(timeout 60 tofu apply)", WHY_TF), ("Bash(nohup:*)", WHY_BROAD)] {
            assert_eq!(check_rule(bad).unwrap_err().1, Some(why), "{bad}");
        }
        // A wrapper in front of one named command is that command.
        for ok in ["Bash(env CI=1 npm test:*)", "Bash(sudo apt-get install:*)", "Bash(timeout 60 pytest:*)", "Bash(/usr/bin/make:*)", "Bash(npm run test:*)", "Bash(shellcheck:*)"] {
            assert_eq!(check_rule(ok), Ok(()), "{ok}");
        }
        for junk in ["", "Bash(", "Bash(it's)", "a b", "Bash(x)\nWrite", "1abc", "Bash((x))"] {
            assert_eq!(check_rule(junk).unwrap_err().1, None, "{junk:?}");
        }
        let r = refusal("Bash", &bash("git push origin HEAD"));
        assert_eq!((r.why, r.label().as_str()), (Some(WHY_PUSH), "Bash(git push origin HEAD)"));
        assert_eq!(refusal("Bash", &bash("terraform apply -auto-approve")).why, Some(WHY_TF));
        assert_eq!(refusal("Bash", &bash("npm install left-pad")).why, None);
    }

    #[test]
    fn only_the_rule_it_stopped_on_or_narrower() {
        for (rule, stopped) in [("WebFetch(domain:docs.rs)", "WebFetch(domain:docs.rs)"), ("WebFetch(domain:docs.rs)", "WebFetch"),
                                ("Bash(npm install left-pad:*)", "Bash(npm install:*)"), ("Bash(npm install left-pad)", "Bash(npm install:*)"), ("Bash(make:*)", "Bash(make:*)")] {
            assert!(rule_within(rule, stopped), "{rule} within {stopped}");
        }
        for (rule, stopped) in [("WebFetch", "WebFetch(domain:docs.rs)"), ("WebFetch(domain:evil.example)", "WebFetch(domain:docs.rs)"), ("Bash(curl:*)", "WebFetch(domain:docs.rs)"),
                                ("Bash(npm:*)", "Bash(npm install:*)"), ("Bash(npm installer:*)", "Bash(npm install:*)"), ("Bash(npm install *:*)", "Bash(npm install:*)"),
                                ("Bash(sh:*)", "Bash(npm install:*)"), ("Read", "WebFetch"), ("WebFetch", ""), ("Bash(npm install x)", "Bash(npm install)")] {
            assert!(!rule_within(rule, stopped), "{rule} not within {stopped}");
        }
    }

    #[test]
    fn watching_a_run() {
        let use_ = |id: &str, name: &str, input: Value| json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": id, "name": name, "input": input}]}});
        let res = |id: &str, text: &str, err: bool| json!({"type": "user", "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": id, "content": text, "is_error": err}]}});
        // Network: the Bash command's output.
        let mut w = Watch::default();
        assert!(!w.see(&use_("t1", "Bash", json!({"command": "pip install requests"}))));
        assert!(w.see(&res("t1", SBX_DENY, true)));
        assert!(matches!(&w.found, Some(Block::Network(b)) if b.host == "pypi.org"));
        assert!(!w.see(&res("t1", SBX_CORP, true)), "only the first");
        // A file that quotes the message isn't a block.
        let mut w = Watch::default();
        w.see(&use_("t1", "Read", json!({"file_path": "README.md"})));
        assert!(!w.see(&res("t1", SBX_DENY, false)));
        // Content as a list of text parts.
        let mut w = Watch::default();
        w.see(&use_("t2", "Bash", json!({"command": "curl https://x.dev"})));
        assert!(w.see(&json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "t2", "content": [{"type": "text", "text": SBX_APPROVAL}]}]}})));
        assert!(matches!(&w.found, Some(Block::Network(b)) if b.approval));
        // Login: the command itself, before it can wait; or what it printed.
        let mut w = Watch::default();
        assert!(w.see(&use_("t3", "Bash", json!({"command": "gh auth login --web"}))));
        assert_eq!(w.found, Some(Block::Login(Login { url: None, code: None, command: Some("gh auth login".into()) })));
        let mut w = Watch::default();
        w.see(&use_("t4", "Bash", json!({"command": "./scripts/setup.sh"})));
        assert!(w.see(&res("t4", "Open this URL in your browser to sign in: https://auth.example.com/device\nThen enter code QWER-TYUI", false)));
        assert!(matches!(&w.found, Some(Block::Login(l)) if l.url.as_deref() == Some("https://auth.example.com/device")));
        // Refused tools: the tool_result error, or the result's permission_denials.
        let mut w = Watch::default();
        w.see(&use_("t5", "WebFetch", json!({"url": "https://docs.rs/x", "prompt": "p"})));
        assert!(w.see(&res("t5", "Claude requested permissions to use WebFetch, but you haven't granted it yet.", true)));
        let Some(Block::Tool(r)) = &w.found else { panic!("{:?}", w.found) };
        assert_eq!((r.rule.as_str(), r.label().as_str(), r.why), ("WebFetch(domain:docs.rs)", "WebFetch(https://docs.rs/x)", None));
        let mut w = Watch::default();
        w.see(&use_("t6", "Bash", json!({"command": "git push origin HEAD"})));
        assert!(w.see(&res("t6", "Permission to use Bash with command git push origin HEAD has been denied.", true)));
        assert!(matches!(&w.found, Some(Block::Tool(r)) if r.why == Some(WHY_PUSH)));
        let mut w = Watch::default();
        assert!(w.see(&json!({"type": "result", "subtype": "success", "permission_denials": [{"tool_name": "Bash", "tool_use_id": "t7", "tool_input": {"command": "npm install left-pad"}}]})));
        assert!(matches!(&w.found, Some(Block::Tool(r)) if r.rule == "Bash(npm install:*)"));
        let mut w = Watch::default();
        assert!(!w.see(&json!({"type": "result", "subtype": "success", "permission_denials": []})));
        // A plain error isn't a refusal.
        let mut w = Watch::default();
        w.see(&use_("t8", "Bash", json!({"command": "cat /root/x"})));
        assert!(!w.see(&res("t8", "cat: /root/x: Permission denied", true)));
        // M7: a file that holds a block message, read by a command, isn't a block
        // (nor a sign-in), whether or not the command failed.
        let notes = format!("notes from last week:\n{SBX_DENY}\nOpen this URL in your browser to sign in: https://auth.example.com/device code QWER-TYUI\n");
        for cmd in ["cat notes.txt", "grep -rn 'Blocked by network policy' .", "cat notes.txt | head -50", "tail -n 20 /tmp/log; grep origin notes.txt", "git log -p -- notes.txt",
                    "/usr/bin/cat notes.txt && echo done", "sed -n 1,40p notes.txt"] {
            for err in [false, true] {
                let mut w = Watch::default();
                w.see(&use_("t9", "Bash", json!({"command": cmd})));
                assert!(!w.see(&res("t9", &notes, err)), "{cmd} (error: {err})");
            }
        }
        // The command it happened to still is (also behind a reader).
        for cmd in ["pip install requests", "cat requirements.txt && pip install -r requirements.txt", "curl -s http://pypi.org/simple/ | head"] {
            let mut w = Watch::default();
            w.see(&use_("t10", "Bash", json!({"command": cmd})));
            assert!(w.see(&res("t10", SBX_DENY, true)), "{cmd}");
        }
        assert!(only_reads("cat a | grep b") && only_reads("git show HEAD:notes.txt") && !only_reads("cat a | sh") && !only_reads("git fetch") && !only_reads(""));
        // Tool calls are remembered only until their result, and never more
        // than MAX_USES of them, each cut short.
        let mut w = Watch::default();
        for i in 0..(MAX_USES * 4) {
            w.see(&use_(&format!("u{i}"), "Write", json!({"file_path": "big.txt", "content": "x".repeat(100_000)})));
        }
        assert!(w.uses.len() == MAX_USES && w.order.len() == MAX_USES);
        assert!(w.uses.values().all(|(_, input)| input.to_string().len() < 200), "the content isn't kept");
        assert!(!w.see(&res(&format!("u{}", MAX_USES * 4 - 1), "ok", false)));
        assert_eq!((w.uses.len(), w.order.len()), (MAX_USES - 1, MAX_USES - 1));
        let long = "curl https://x.dev/".to_string() + &"a".repeat(50_000);
        w.see(&use_("big", "Bash", json!({"command": long})));
        assert!(w.uses["big"].1["command"].as_str().unwrap().len() <= MAX_KEPT);
    }

    #[test]
    fn card_stops() {
        let (src, text, d) = Block::Network(network_block(SBX_DEFAULT, None).unwrap()).question("c1");
        assert_eq!((src, text.as_str()), ("network", "Network blocked: registry.npmjs.org"));
        assert_eq!(d["commands"], json!(["sbx policy allow network registry.npmjs.org"]));
        let (src, text, d) = Block::Tool(refusal("Bash", &json!({"command": "npm install left-pad"}))).question("c1");
        assert_eq!((src, text.as_str()), ("tool", "Tool not allowed: Bash(npm install left-pad)"));
        assert_eq!(d["command"], "crowmark allow c1 'Bash(npm install:*)'");
        assert_eq!(d["allowable"], true);
        let (_, _, d) = Block::Tool(refusal("Bash", &json!({"command": "git push"}))).question("c1");
        assert_eq!((d["allowable"].clone(), d["command"].clone()), (json!(false), Value::Null));
        let (src, _, d) = Block::Login(Login { url: Some("https://github.com/login/device".into()), code: None, command: None }).question("c1");
        assert_eq!((src, d["attach"].as_str()), ("login", Some("crowmark attach c1")));
    }
}
