//! Credential scan: plans, build diffs and branches before they're pushed.
//! Pattern-based (known key formats, private keys, .env and tfstate files),
//! so it catches the common leaks, not every secret. Values are never stored
//! or shown: findings carry the kind, file, line and a masked preview.

use regex::Regex;
use serde::Serialize;
use std::sync::OnceLock;

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Finding {
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    /// e.g. `AKIA…[masked]`
    pub preview: String,
}

fn patterns() -> &'static [(&'static str, Regex)] {
    static P: OnceLock<Vec<(&'static str, Regex)>> = OnceLock::new();
    P.get_or_init(|| {
        [
            ("private key", r"-----BEGIN (?:RSA |EC |DSA |OPENSSH |PGP |ENCRYPTED )?PRIVATE KEY(?: BLOCK)?-----"),
            ("AWS access key", r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b"),
            ("AWS secret key", r#"(?i)aws_?secret_?access_?key\s*[:=]\s*["']?[A-Za-z0-9/+=]{40}\b"#),
            ("GCP service account", r#""type"\s*:\s*"service_account""#),
            ("Google API key", r"\bAIza[0-9A-Za-z_\-]{35}\b"),
            ("GitHub token", r"\b(?:gh[pousr]_[A-Za-z0-9]{36,}|github_pat_[A-Za-z0-9_]{40,})\b"),
            ("Anthropic key", r"\bsk-ant-[A-Za-z0-9_\-]{20,}"),
            ("OpenAI key", r"\bsk-(?:proj-|svcacct-)?[A-Za-z0-9_\-]{40,}"),
            ("Slack token", r"\bxox[baprse]-[A-Za-z0-9-]{10,}"),
            ("Stripe live key", r"\b(?:sk|rk)_live_[A-Za-z0-9]{20,}"),
            ("hard-coded secret", r#"(?i)\b(?:password|passwd|secret|api_?key|access_?token|auth_?token|client_?secret)\b["']?\s*[:=]\s*["']([^"'\s]{16,})["']"#),
        ]
        .into_iter()
        .map(|(k, r)| (k, Regex::new(r).expect("secret pattern")))
        .collect()
    })
}

const PLACEHOLDERS: &[&str] = &["example", "dummy", "placeholder", "changeme", "your_", "your-", "xxxx", "<", "${", "{{", "test", "fake", "redacted", "process.env", "os.environ"];

fn looks_real(value: &str) -> bool {
    let l = value.to_ascii_lowercase();
    if PLACEHOLDERS.iter().any(|p| l.contains(p)) {
        return false;
    }
    let letters = value.chars().any(|c| c.is_ascii_alphabetic());
    let digits = value.chars().any(|c| c.is_ascii_digit());
    letters && digits
}

pub fn mask(s: &str) -> String {
    let head: String = s.chars().take(4).collect();
    format!("{head}…[masked]")
}

/// Byte ranges of credentials in `text`, with their kind.
fn find(text: &str) -> Vec<(&'static str, std::ops::Range<usize>)> {
    let mut out: Vec<(&'static str, std::ops::Range<usize>)> = Vec::new();
    for (kind, re) in patterns() {
        for c in re.captures_iter(text) {
            let whole = c.get(0).unwrap();
            let m = c.get(1).unwrap_or(whole);
            if *kind == "OpenAI key" && m.as_str().starts_with("sk-ant-") {
                continue;
            }
            if *kind == "hard-coded secret" && !looks_real(m.as_str()) {
                continue;
            }
            if out.iter().any(|(_, r)| r.start < m.end() && m.start() < r.end) {
                continue; // already covered by a more specific pattern
            }
            out.push((kind, m.range()));
        }
    }
    out.sort_by_key(|(_, r)| r.start);
    out
}

/// Findings in free text (a plan).
pub fn scan_text(text: &str) -> Vec<Finding> {
    find(text).into_iter().map(|(k, r)| Finding { kind: k.into(), file: None, line: Some(text[..r.start].lines().count().max(1)), preview: mask(&text[r]) }).collect()
}

/// The text with every credential replaced by its masked preview.
pub fn redact(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    for (_, r) in find(text) {
        out.push_str(&text[at..r.start]);
        out.push_str(&mask(&text[r.clone()]));
        at = r.end;
    }
    out.push_str(&text[at..]);
    out
}

/// Files that shouldn't be committed at all, whatever is in them.
pub fn risky_file(path: &str) -> Option<&'static str> {
    let name = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    let template = [".example", ".sample", ".template", ".dist"].iter().any(|s| name.ends_with(s));
    if name.ends_with(".tfstate") || name.ends_with(".tfstate.backup") {
        Some("terraform state file")
    } else if (name == ".env" || name.starts_with(".env.")) && !template {
        Some(".env file")
    } else if name.ends_with(".pem") || name.ends_with(".p12") || name.ends_with(".pfx") || name == "id_rsa" || name == "id_ed25519" {
        Some("key file")
    } else {
        None
    }
}

/// `@@ -a[,b] +c[,d] @@` → (b, c, d); a missing count is 1.
fn hunk_header(h: &str) -> Option<(usize, usize, usize)> {
    let mut parts = h.strip_prefix("@@ -")?.splitn(2, " +");
    let old = parts.next()?;
    let new = parts.next()?.split(" @@").next()?;
    let count = |r: &str| -> Option<(usize, usize)> {
        let mut it = r.splitn(2, ',');
        let start = it.next()?.parse().ok()?;
        let n = match it.next() { Some(n) => n.parse().ok()?, None => 1 };
        Some((start, n))
    };
    let ((_, b), (c, d)) = (count(old)?, count(new)?);
    Some((b, c, d))
}

/// Findings in the lines a unified diff adds (`git diff` / `git log -p`
/// output). Hunks are read by their line counts, so a line inside one is
/// content whatever it looks like (an added "++ x" after a removed "-- y"
/// reads like a file header, but isn't one); `---`/`+++` are headers only
/// after a `diff --git` line, outside any hunk.
pub fn scan_diff(diff: &str) -> Vec<Finding> {
    let mut out = Vec::new();
    let mut file: Option<String> = None;
    let mut line = 0usize;
    let mut flagged_file = false;
    // Lines of the current hunk still to come: (old side, new side).
    let mut left = (0usize, 0usize);
    // Between `diff --git` and its first hunk; `Some(true)` right after `--- `.
    let mut header: Option<bool> = None;
    let added = |text: &str, file: &Option<String>, line: usize, flagged_file: &mut bool, out: &mut Vec<Finding>| {
        if let (Some(f), false) = (file, *flagged_file) {
            if let Some(kind) = risky_file(f) {
                out.push(Finding { kind: kind.into(), file: Some(f.clone()), line: Some(line), preview: "(whole file)".into() });
                *flagged_file = true;
            }
        }
        let text = &*wide(text);
        for (kind, r) in find(text) {
            out.push(Finding { kind: kind.into(), file: file.clone(), line: Some(line), preview: mask(&text[r]) });
        }
    };
    for l in diff.lines() {
        if left.0 > 0 || left.1 > 0 {
            // Inside a hunk: content, counted.
            if let Some(text) = l.strip_prefix('+') {
                added(text, &file, line, &mut flagged_file, &mut out);
                left.1 = left.1.saturating_sub(1);
                line += 1;
            } else if l.starts_with('-') {
                left.0 = left.0.saturating_sub(1);
            } else if l.starts_with('\\') {
                // "\ No newline at end of file"
            } else {
                left = (left.0.saturating_sub(1), left.1.saturating_sub(1));
                line += 1;
            }
            continue;
        }
        if let Some(names) = l.strip_prefix("diff --git ") {
            // The file names (both sides) are part of what's sent.
            out.extend(scan_names(&[names.to_string()]));
            header = Some(false);
            file = None;
            flagged_file = false;
            continue;
        }
        if let Some(h) = l.strip_prefix("@@") {
            match hunk_header(&format!("@@{h}")) {
                Some((b, c, d)) => { left = (b, d); line = c; }
                // Not a hunk git would write: read everything after it as added.
                None => { left = (usize::MAX, usize::MAX); line = 1; }
            }
            header = None;
            continue;
        }
        if header.is_some() {
            if l.starts_with("--- ") {
                header = Some(true);
                continue;
            }
            if let (Some(rest), Some(true)) = (l.strip_prefix("+++ "), header) {
                file = rest.strip_prefix("b/").map(str::to_string).or_else(|| (rest != "/dev/null").then(|| rest.to_string()));
                header = Some(false);
                continue;
            }
        }
        // Outside any hunk ("commit …", "index …", mode lines). Nothing git
        // writes here starts with '+'; if something does, check it anyway.
        if let Some(text) = l.strip_prefix('+') {
            added(text, &file, line, &mut flagged_file, &mut out);
        }
    }
    dedup(out)
}

/// Text as it would read with NUL bytes gone: UTF-16 (either byte order)
/// or UTF-32 text that git printed as bytes, so an ASCII key in it reads as
/// one. Byte-order marks and bytes that weren't UTF-8 go too.
pub fn wide(text: &str) -> std::borrow::Cow<'_, str> {
    if text.contains('\0') || text.starts_with(['\u{feff}', '\u{fffe}']) {
        text.chars().filter(|c| !matches!(c, '\0' | '\u{feff}' | '\u{fffe}' | '\u{fffd}')).collect::<String>().into()
    } else {
        text.into()
    }
}

/// Findings in file names (a path holding a key is sent too).
pub fn scan_names(names: &[String]) -> Vec<Finding> {
    let mut out = Vec::new();
    for n in names {
        let n = wide(n);
        for (kind, r) in find(&n) {
            out.push(Finding { kind: kind.into(), file: Some("(file name)".into()), line: None, preview: mask(&n[r]) });
        }
    }
    out
}

/// Findings in a commit object as stored (`git cat-file commit`): the
/// author and committer lines, any other header (a merged tag's message, a
/// signature), and the message.
pub fn scan_commit(raw: &str) -> Vec<Finding> {
    let raw = wide(raw);
    let (head, msg) = raw.split_once("\n\n").unwrap_or((&raw, ""));
    let mut out = Vec::new();
    for l in head.lines() {
        // A continuation line (" …") belongs to the header above it.
        let what = if l.starts_with("author ") || l.starts_with("committer ") { "(commit author)" } else { "(commit header)" };
        for (kind, r) in find(l) {
            out.push(Finding { kind: kind.into(), file: Some(what.into()), line: None, preview: mask(&l[r]) });
        }
    }
    out.extend(scan_text(msg).into_iter().map(|mut f| { f.file = Some("(commit message)".into()); f }));
    out
}

/// Everything a history sends, scanned: its patch (`git log -p`), the
/// names of the files it touches, and its commit objects. Each finding once.
pub fn scan_history(patch: &str, names: &[String], commits: &[String]) -> Vec<Finding> {
    let mut out = scan_diff(patch);
    out.extend(scan_names(names));
    for c in commits {
        out.extend(scan_commit(c));
    }
    dedup(out)
}

/// Drops repeats (the same kind, place and preview), keeping the first.
pub fn dedup(v: Vec<Finding>) -> Vec<Finding> {
    let mut seen = std::collections::HashSet::new();
    v.into_iter().filter(|f| seen.insert((f.kind.clone(), f.file.clone(), f.line, f.preview.clone()))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    // Built at runtime so this file doesn't itself look like it holds keys.
    fn k(parts: &[&str]) -> String {
        parts.concat()
    }

    #[test]
    fn known_formats() {
        let aws = k(&["AKIA", "IOSFODNN7", "EXAMPLE"]);
        let gh = k(&["ghp_", &"a1".repeat(18)]);
        let ant = k(&["sk-", "ant-api03-", &"Zx9".repeat(10)]);
        let oai = k(&["sk-", "proj-", &"Ab3".repeat(15)]);
        let pk = k(&["-----BEGIN ", "RSA PRIVATE KEY-----"]);
        let text = format!("one {aws}\ntwo {gh}\nthree {ant}\nfour {oai}\n{pk}\n");
        let f = scan_text(&text);
        let kinds: Vec<&str> = f.iter().map(|x| x.kind.as_str()).collect();
        assert_eq!(kinds, ["AWS access key", "GitHub token", "Anthropic key", "OpenAI key", "private key"]);
        assert_eq!(f[1].line, Some(2));
        let red = redact(&text);
        for secret in [&aws, &gh, &ant, &oai] {
            assert!(!red.contains(secret.as_str()), "{secret} left in {red}");
        }
        assert!(red.contains("AKIA…[masked]"));
        assert!(f.iter().all(|x| x.preview.ends_with("[masked]")));
    }

    #[test]
    fn assignments_need_a_real_looking_value() {
        let real = k(&["api_key = \"", "q8Zr2", "LmW4x9Tt7Kp", "\""]);
        assert_eq!(scan_text(&real).len(), 1);
        for fine in ["api_key = \"your_api_key_here_123\"", "password = \"changeme12345678\"", "token: \"${GITHUB_TOKEN}\"", "secret = \"short1\"", "password = os.environ['DB_PASSWORD_VALUE']"] {
            assert!(scan_text(fine).is_empty(), "{fine}");
        }
        assert!(scan_text("plain prose about passwords and tokens").is_empty());
    }

    #[test]
    fn diffs_only_added_lines() {
        let aws = k(&["AKIA", "ABCDEFGHIJ", "KLMNOP"]);
        let diff = format!(concat!(
            "diff --git a/app.py b/app.py\n--- a/app.py\n+++ b/app.py\n@@ -10,2 +10,3 @@\n",
            " keep = 1\n-old = \"{aws}\"\n+new = \"{aws}\"\n context\n",
            "diff --git a/.env b/.env\nnew file mode 100644\n--- /dev/null\n+++ b/.env\n@@ -0,0 +1,2 @@\n+A=1\n+B=2\n",
            "diff --git a/.env.example b/.env.example\n--- /dev/null\n+++ b/.env.example\n@@ -0,0 +1 @@\n+A=\n",
            "diff --git a/infra/prod.tfstate b/infra/prod.tfstate\n--- /dev/null\n+++ b/infra/prod.tfstate\n@@ -0,0 +1 @@\n+{{}}\n",
        ), aws = aws);
        let f = scan_diff(&diff);
        let got: Vec<(&str, &str, usize)> = f.iter().map(|x| (x.kind.as_str(), x.file.as_deref().unwrap(), x.line.unwrap())).collect();
        assert_eq!(got, [("AWS access key", "app.py", 11), (".env file", ".env", 1), ("terraform state file", "infra/prod.tfstate", 1)]);
        assert!(scan_diff("diff --git a/x.rs b/x.rs\n--- a/x.rs\n+++ b/x.rs\n@@ -1 +1 @@\n-removed AKIAABCDEFGHIJKLMNOP\n").is_empty());
    }

    #[test]
    fn hunk_lines_that_look_like_headers_are_content() {
        let aws = k(&["AKIA", "ABCDEFGHIJ", "KLMNOP"]);
        // "-- sig" removed and "++ <key>" added render as "--- sig" / "+++ <key>".
        let disguised = format!("commit 1111\n\ndiff --git a/notes.md b/notes.md\nindex 1..2 100644\n--- a/notes.md\n+++ b/notes.md\n@@ -1 +1 @@\n--- sig\n+++ {aws}\n");
        let f = scan_diff(&disguised);
        assert_eq!(f.len(), 1, "{f:?}");
        assert_eq!((f[0].kind.as_str(), f[0].file.as_deref(), f[0].line), ("AWS access key", Some("notes.md"), Some(1)));
        // A "+++ .env" inside a hunk doesn't make the next lines a new file, and
        // "@@" inside a hunk doesn't restart the count.
        let inner = format!("diff --git a/a.md b/a.md\n--- a/a.md\n+++ b/a.md\n@@ -1,2 +1,4 @@\n ctx\n--- x\n+++ b/.env\n+@@ -9 +9 @@\n+{aws}\n");
        let f = scan_diff(&inner);
        assert_eq!(f.iter().map(|x| (x.kind.as_str(), x.file.as_deref().unwrap(), x.line.unwrap())).collect::<Vec<_>>(), [("AWS access key", "a.md", 4)]);
        // Counts without ",n", the next file after a hunk, no-newline markers.
        let two = format!(concat!("diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -0,0 +1 @@\n+x\n\\ No newline at end of file\n",
                                   "diff --git a/b.env b/.env\nnew file mode 100644\n--- /dev/null\n+++ b/.env\n@@ -0,0 +1,2 @@\n+A=1\n+K={aws}\n"), aws = aws);
        let f = scan_diff(&two);
        let got: Vec<(&str, &str, usize)> = f.iter().map(|x| (x.kind.as_str(), x.file.as_deref().unwrap(), x.line.unwrap())).collect();
        assert_eq!(got, [(".env file", ".env", 1), ("AWS access key", ".env", 2)]);
        // A "+++" line with no "diff --git" before it isn't a header.
        assert_eq!(scan_diff(&format!("--- a\n+++ {aws}\n"))[0].kind, "AWS access key");
        assert_eq!(hunk_header("@@ -3,0 +4,2 @@ fn x()"), Some((0, 4, 2)));
        assert_eq!(hunk_header("@@ -3 +4 @@"), Some((1, 4, 1)));
        assert_eq!(hunk_header("@@ junk"), None);
    }

    #[test]
    fn wide_text_names_and_commits() {
        let aws = k(&["AKIA", "ABCDEFGHIJ", "KLMNOP"]);
        // UTF-16LE and BE as git prints them with --text: a NUL after or before each byte.
        let le: String = aws.chars().flat_map(|c| [c, '\0']).collect();
        let be: String = aws.chars().flat_map(|c| ['\0', c]).collect();
        let diff = format!("diff --git a/u.txt b/u.txt\n--- a/u.txt\n+++ b/u.txt\n@@ -0,0 +1,2 @@\n+\u{fffd}\u{fffd}{le}\n+{be}\n");
        let f = scan_diff(&diff);
        assert_eq!(f.iter().map(|x| (x.kind.as_str(), x.line.unwrap())).collect::<Vec<_>>(), [("AWS access key", 1), ("AWS access key", 2)], "{f:?}");
        assert_eq!(wide("plain"), "plain");
        assert_eq!(wide("\u{feff}a\0b"), "ab");
        // A key in a file name, in the diff header: once, not once per side.
        let named = format!("diff --git a/{aws}.txt b/{aws}.txt\nnew file mode 100644\nindex 0000000..e69de29\n");
        let f = scan_diff(&named);
        assert_eq!(f.len(), 1, "{f:?}");
        assert_eq!((f[0].file.as_deref(), f[0].line), (Some("(file name)"), None));
        assert_eq!(scan_names(&[format!("dir/{aws}/x"), "fine.rs".into()]).len(), 1);
        // A commit: author, other headers, message.
        let raw = format!("tree 1\nparent 2\nauthor A <{aws}@x.invalid> 1 +0000\ncommitter C <c@x> 1 +0000\nmergetag object 3\n type commit\n tag v1\n \n note {aws}\n\nsubject\n\nbody {aws}\n");
        let f = scan_commit(&raw);
        assert_eq!(f.iter().map(|x| (x.file.as_deref().unwrap(), x.line)).collect::<Vec<_>>(),
                   [("(commit author)", None), ("(commit header)", None), ("(commit message)", Some(3))], "{f:?}");
        // Seen in the patch, the names and the commits: once per place.
        let all = scan_history(&named, &[format!("{aws}.txt")], &[raw.clone(), raw]);
        assert_eq!(all.len(), 4, "{all:?}");
    }
}
