//! Pre-trusting Crowmark's own folders in Claude Code, inside a sandbox.
//!
//! An interactive `claude` started in a folder it hasn't been told to trust
//! opens with "Trust this repository? ❯ No, exit / Yes, I trust this
//! repository". Every card's worktree is a new folder, so every manual
//! session (a manual build, Take over, Reopen, `crowmark start --card`)
//! would stop there. Claude Code records the answer in its user config
//! (`~/.claude.json`, or `$CLAUDE_CONFIG_DIR/.claude.json`; an older
//! non-empty `.config.json` in its config folder wins over both) as
//! `projects["<absolute path>"].hasTrustDialogAccepted = true`. From a
//! git worktree it asks about, and records, the main clone the worktree
//! belongs to ("Opened from …/trees/<card>"); older versions key it by the
//! folder it was started in. So Crowmark marks both: the card's worktree and
//! its project's clone, the folders it made itself from your repos. Headless
//! runs (`claude -p`) never ask.
//!
//! The file is read through `sbx exec`, merged here (only those entries
//! change, everything else is kept), and written back inside the sandbox to
//! a temporary file that replaces it, only if it hasn't changed since it was
//! read (else read again). A file that isn't valid JSON is left alone.

use serde_json::{Map, Value};

use super::sbx::{self, shell_quote};

const BEGIN: &str = "CROWMARK-TRUST-BEGIN";
const CONFIG: &str = "CROWMARK-TRUST-CONFIG";
/// Larger configs aren't touched (they're a few hundred KB at most).
const MAX_CONFIG: usize = 32 << 20;
/// The write script's exit code when the file changed since it was read.
const CHANGED: i32 = 75;

/// Which file Claude Code keeps its user config in, and a checksum of it
/// (`missing` if there's none yet). Shell, run inside the sandbox.
const FIND_CONFIG: &str = r#"cfgdir="${CLAUDE_CONFIG_DIR:-$HOME/.claude}"
if [ -s "$cfgdir/.config.json" ]; then f="$cfgdir/.config.json"; else f="${CLAUDE_CONFIG_DIR:-$HOME}/.claude.json"; fi
if [ -L "$f" ]; then f=$(readlink -f "$f") || { echo "can't follow the link $f" >&2; exit 1; }; fi"#;

const SUM: &str = r#"sum() { if [ ! -e "$1" ]; then echo missing; elif command -v sha256sum >/dev/null 2>&1; then sha256sum < "$1"; elif command -v cksum >/dev/null 2>&1; then cksum < "$1"; else wc -c < "$1"; fi; }"#;

/// The folders a card's session needs trusted, relative to the crow's
/// folder: its worktree and (if its name is a plain folder name) its clone.
pub fn card_dirs(tree: &str, project: Option<&str>) -> Vec<String> {
    let mut v = vec![format!("trees/{}", super::paths::sanitize_ref(tree))];
    if let Some(p) = project.filter(|p| plain_name(p)) {
        v.push(p.to_string());
    }
    v
}

fn plain_name(p: &str) -> bool {
    !p.is_empty() && p != "." && p != ".." && !p.contains(['/', '\\', '\n', '\t', '\0'])
}

/// What `trust` did.
#[derive(Debug, PartialEq)]
pub struct Trusted {
    /// The folders, as absolute paths inside the sandbox.
    pub dirs: Vec<String>,
    /// The config file it read (and wrote, if `written`).
    pub file: String,
    /// False if they were all trusted already.
    pub written: bool,
}

/// The script that prints the folders' absolute paths, the config file's
/// path and checksum, then its contents.
pub fn read_script(dirs: &[String]) -> String {
    let list: Vec<String> = dirs.iter().map(|d| shell_quote(d)).collect();
    format!(
        "set -u\necho {BEGIN}\n{FIND_CONFIG}\n{SUM}\n\
         for d in {}; do p=$(cd -- \"$d\" 2>/dev/null && pwd -P) || {{ echo \"no folder $d\" >&2; exit 3; }}; printf 'dir\\t%s\\n' \"$p\"; done\n\
         printf 'file\\t%s\\n' \"$f\"\nprintf 'sum\\t%s\\n' \"$(sum \"$f\")\"\necho {CONFIG}\n\
         if [ -e \"$f\" ]; then cat -- \"$f\" || exit 1; fi\nexit 0\n",
        list.join(" ")
    )
}

/// The script that replaces `file` with its stdin, if its checksum is still `sum`.
pub fn write_script(file: &str, sum: &str) -> String {
    format!(
        "set -u\n{SUM}\nf={}\n\
         if [ \"$(sum \"$f\")\" != {} ]; then echo 'it changed meanwhile' >&2; exit {CHANGED}; fi\n\
         mkdir -p \"$(dirname \"$f\")\" || exit 1\numask 077\n\
         tmp=$(mktemp \"$f.crowmark-XXXXXX\" 2>/dev/null) || {{ tmp=\"$f.crowmark-$$\"; : > \"$tmp\" || exit 1; }}\n\
         if cat > \"$tmp\"; then\n\
         if [ -e \"$f\" ]; then chmod \"$(stat -c %a \"$f\" 2>/dev/null || echo 600)\" \"$tmp\" 2>/dev/null; fi\n\
         mv -f \"$tmp\" \"$f\" && exit 0\nfi\nrm -f \"$tmp\"\nexit 1\n",
        shell_quote(file),
        shell_quote(sum)
    )
}

/// Run `script` in a login shell, as the session's `bash -lc` does (so a
/// CLAUDE_CONFIG_DIR set in a profile counts).
pub(crate) fn login(script: &str) -> String {
    format!("exec bash -lc {}", shell_quote(script))
}

/// What the read script printed.
#[derive(Debug, PartialEq)]
pub struct Read {
    pub dirs: Vec<String>,
    pub file: String,
    pub sum: String,
    /// None: no config file yet.
    pub config: Option<String>,
}

pub fn parse_read(out: &[u8], want: usize) -> Result<Read, String> {
    let text = std::str::from_utf8(out).map_err(|_| "Claude Code's config isn't UTF-8 text".to_string())?;
    // Anything a login profile printed comes before the marker.
    let start = text.find(&format!("{BEGIN}\n")).ok_or("no answer from the sandbox")? + BEGIN.len() + 1;
    let rest = &text[start..];
    let split = rest.find(&format!("{CONFIG}\n")).ok_or("the sandbox's answer was cut short")?;
    let (head, config) = (&rest[..split], &rest[split + CONFIG.len() + 1..]);
    let (mut dirs, mut file, mut sum) = (Vec::new(), None, None);
    for line in head.lines() {
        match line.split_once('\t') {
            Some(("dir", p)) => dirs.push(p.to_string()),
            Some(("file", p)) => file = Some(p.to_string()),
            Some(("sum", s)) => sum = Some(s.to_string()),
            _ => return Err(format!("unexpected line from the sandbox: {line:?}")),
        }
    }
    let (file, sum) = (file.ok_or("no config path")?, sum.ok_or("no checksum")?);
    if dirs.len() != want || dirs.iter().any(|d| !d.starts_with('/')) {
        return Err("couldn't resolve the folders".into());
    }
    let config = (sum != "missing").then(|| config.to_string());
    Ok(Read { dirs, file, sum, config })
}

/// The config with each of `dirs` marked trusted; None if they all were.
/// Everything else in it stays as it was.
pub fn merge(config: Option<&str>, dirs: &[String]) -> Result<Option<String>, String> {
    let mut v: Value = match config.map(str::trim) {
        None | Some("") => Value::Object(Map::new()),
        Some(c) => serde_json::from_str(c).map_err(|e| format!("Claude Code's config isn't valid JSON ({e}): left alone"))?,
    };
    let root = v.as_object_mut().ok_or("Claude Code's config isn't a JSON object: left alone")?;
    let projects = root.entry("projects").or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut().ok_or("its \"projects\" isn't an object: left alone")?;
    let mut changed = false;
    for d in dirs {
        let p = projects.entry(d.clone()).or_insert_with(|| Value::Object(Map::new()))
            .as_object_mut().ok_or_else(|| format!("its entry for {d} isn't an object: left alone"))?;
        if p.get("hasTrustDialogAccepted") != Some(&Value::Bool(true)) {
            p.insert("hasTrustDialogAccepted".into(), Value::Bool(true));
            changed = true;
        }
    }
    Ok(changed.then(|| serde_json::to_string_pretty(&v).expect("json") + "\n"))
}

fn failure(o: &std::process::Output) -> String {
    let e = String::from_utf8_lossy(&o.stderr).trim().to_string();
    if e.is_empty() { format!("exit status {:?}", o.status.code()) } else { e }
}

/// Mark `dirs` (relative to the crow's folder) trusted in Claude Code's
/// config inside `sandbox`. Blocking (it runs `sbx exec`).
pub fn trust(sandbox: &str, dirs: &[String]) -> Result<Trusted, String> {
    if dirs.is_empty() || dirs.iter().any(|d| d.is_empty() || d.starts_with('/') || d.split('/').any(|c| c == ".." || c.is_empty())) {
        return Err("not a folder of the crow".into());
    }
    for _ in 0..4 {
        let (o, cut) = sbx::exec_capped(sandbox, &login(&read_script(dirs)), MAX_CONFIG, false)?;
        if cut {
            return Err("Claude Code's config is too large: left alone".into());
        }
        if !o.status.success() {
            return Err(failure(&o));
        }
        let r = parse_read(&o.stdout, dirs.len())?;
        let Some(new) = merge(r.config.as_deref(), &r.dirs)? else {
            return Ok(Trusted { dirs: r.dirs, file: r.file, written: false });
        };
        let (o, _) = sbx::exec_input(sandbox, &login(&write_script(&r.file, &r.sum)), new.as_bytes(), 64 * 1024)?;
        if o.status.success() {
            return Ok(Trusted { dirs: r.dirs, file: r.file, written: true });
        }
        if o.status.code() != Some(CHANGED) {
            return Err(failure(&o));
        }
        // Claude Code wrote it meanwhile: read it again.
    }
    Err("Claude Code's config kept changing while Crowmark wrote it".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dirs_of_a_card() {
        assert_eq!(card_dirs("cm-ab12", Some("web")), vec!["trees/cm-ab12", "web"]);
        assert_eq!(card_dirs("feature/x y", None), vec!["trees/feature-x-y"]);
        for bad in ["", ".", "..", "a/b", "../x", "a\\b"] {
            assert_eq!(card_dirs("t", Some(bad)), vec!["trees/t"], "{bad}");
        }
    }

    #[test]
    fn merging_keeps_everything_else() {
        let dirs = vec!["/w/crow-1/trees/cm-1".to_string(), "/w/crow-1/slot".to_string()];
        let cfg = r#"{"numStartups": 7, "oauthAccount": {"x": 1}, "projects": {"/other": {"hasTrustDialogAccepted": true, "allowedTools": ["Bash"]}, "/w/crow-1/slot": {"allowedTools": ["Read"], "hasTrustDialogAccepted": false}}, "big": 12345678901234, "f": 0.1}"#;
        let out: Value = serde_json::from_str(&merge(Some(cfg), &dirs).unwrap().unwrap()).unwrap();
        let mut want: Value = serde_json::from_str(cfg).unwrap();
        want["projects"]["/w/crow-1/slot"]["hasTrustDialogAccepted"] = Value::Bool(true);
        want["projects"]["/w/crow-1/trees/cm-1"] = serde_json::json!({"hasTrustDialogAccepted": true});
        assert_eq!(out, want);
        // Already trusted: nothing to write.
        assert_eq!(merge(Some(&serde_json::to_string(&want).unwrap()), &dirs).unwrap(), None);
        // No file yet, or an empty one.
        for none in [None, Some(""), Some("  \n")] {
            let v: Value = serde_json::from_str(&merge(none, &dirs[..1]).unwrap().unwrap()).unwrap();
            assert_eq!(v, serde_json::json!({"projects": {"/w/crow-1/trees/cm-1": {"hasTrustDialogAccepted": true}}}));
        }
        // Anything unexpected is left alone.
        for bad in ["{not json", "[1]", r#"{"projects": []}"#, r#"{"projects": {"/w/crow-1/slot": true}}"#] {
            assert!(merge(Some(bad), &dirs).unwrap_err().contains("left alone"), "{bad}");
        }
    }

    #[test]
    fn reading_the_answer() {
        let out = b"Welcome to the sandbox!\nCROWMARK-TRUST-BEGIN\ndir\t/w/trees/a b\ndir\t/w/slot\nfile\t/home/agent/.claude.json\nsum\tabc  -\nCROWMARK-TRUST-CONFIG\n{\"a\": 1}\n";
        let r = parse_read(out, 2).unwrap();
        assert_eq!(r, Read { dirs: vec!["/w/trees/a b".into(), "/w/slot".into()], file: "/home/agent/.claude.json".into(), sum: "abc  -".into(), config: Some("{\"a\": 1}\n".into()) });
        let none = parse_read(b"CROWMARK-TRUST-BEGIN\ndir\t/w/t\nfile\t/h/.claude.json\nsum\tmissing\nCROWMARK-TRUST-CONFIG\n", 1).unwrap();
        assert_eq!(none.config, None);
        assert!(parse_read(b"CROWMARK-TRUST-BEGIN\ndir\t/w/t\nfile\t/h\nsum\tx\nCROWMARK-TRUST-CONFIG\n", 2).is_err(), "a folder missing");
        assert!(parse_read(b"CROWMARK-TRUST-BEGIN\ndir\trel\nfile\t/h\nsum\tx\nCROWMARK-TRUST-CONFIG\n", 1).is_err(), "not absolute");
        assert!(parse_read(b"CROWMARK-TRUST-BEGIN\ndir\t/w/t\n", 1).is_err(), "cut short");
        assert!(parse_read(b"hello", 1).is_err());
    }

    #[test]
    fn refuses_folders_outside_the_crow() {
        for bad in [vec![], vec!["".to_string()], vec!["/etc".into()], vec!["trees/../..".into()], vec!["a//b".into()]] {
            assert!(trust("nope", &bad).is_err(), "{bad:?}");
        }
    }

    /// The scripts against a real shell, with a temporary HOME standing in for the sandbox's.
    #[cfg(unix)]
    #[test]
    fn scripts_in_a_shell() {
        use std::process::{Command, Stdio};
        let d = tempfile::tempdir().unwrap();
        let (home, crow) = (d.path().join("home"), d.path().join("crow it's"));
        std::fs::create_dir_all(crow.join("trees/cm-1")).unwrap();
        std::fs::create_dir_all(crow.join("slot")).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let run = |script: &str, input: Option<&[u8]>, env: &[(&str, &std::path::Path)]| {
            let mut c = Command::new("bash");
            c.args(["-c", script]).current_dir(&crow).env("HOME", &home).env_remove("CLAUDE_CONFIG_DIR")
                .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped());
            for (k, v) in env { c.env(k, v); }
            let mut ch = c.spawn().unwrap();
            if let Some(i) = input { use std::io::Write; ch.stdin.take().unwrap().write_all(i).unwrap(); }
            ch.wait_with_output().unwrap()
        };
        let dirs = card_dirs("cm-1", Some("slot"));
        // No config yet.
        let o = run(&read_script(&dirs), None, &[]);
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let r = parse_read(&o.stdout, 2).unwrap();
        let real = crow.canonicalize().unwrap();
        assert_eq!(r.dirs, vec![real.join("trees/cm-1").to_string_lossy().to_string(), real.join("slot").to_string_lossy().to_string()]);
        assert_eq!((r.file.as_str(), r.sum.as_str(), r.config.as_deref()), (home.join(".claude.json").to_str().unwrap(), "missing", None));
        let new = merge(None, &r.dirs).unwrap().unwrap();
        let o = run(&write_script(&r.file, &r.sum), Some(new.as_bytes()), &[]);
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        assert_eq!(std::fs::read_to_string(home.join(".claude.json")).unwrap(), new);
        // Changed since it was read: refused, untouched.
        std::fs::write(home.join(".claude.json"), "{\"numStartups\": 3}").unwrap();
        let o = run(&write_script(&r.file, &r.sum), Some(b"{}"), &[]);
        assert_eq!(o.status.code(), Some(CHANGED));
        assert_eq!(std::fs::read_to_string(home.join(".claude.json")).unwrap(), "{\"numStartups\": 3}");
        // Read again: the file's mode is kept, and nothing is left behind.
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(home.join(".claude.json"), std::fs::Permissions::from_mode(0o640)).unwrap();
        let r = parse_read(&run(&read_script(&dirs), None, &[]).stdout, 2).unwrap();
        assert_eq!(r.config.as_deref(), Some("{\"numStartups\": 3}"));
        let new = merge(r.config.as_deref(), &r.dirs).unwrap().unwrap();
        assert!(run(&write_script(&r.file, &r.sum), Some(new.as_bytes()), &[]).status.success());
        let v: Value = serde_json::from_str(&std::fs::read_to_string(home.join(".claude.json")).unwrap()).unwrap();
        assert_eq!(v["numStartups"], 3);
        assert_eq!(v["projects"][&r.dirs[1]]["hasTrustDialogAccepted"], true);
        assert_eq!(std::fs::metadata(home.join(".claude.json")).unwrap().permissions().mode() & 0o777, 0o640);
        assert_eq!(std::fs::read_dir(&home).unwrap().count(), 1, "no temporary file left");
        // CLAUDE_CONFIG_DIR, and an older non-empty .config.json there, win.
        let cc = d.path().join("cc");
        std::fs::create_dir_all(&cc).unwrap();
        let r = parse_read(&run(&read_script(&dirs), None, &[("CLAUDE_CONFIG_DIR", &cc)]).stdout, 2).unwrap();
        assert_eq!(r.file, cc.join(".claude.json").to_str().unwrap());
        std::fs::write(cc.join(".config.json"), "{}").unwrap();
        let r = parse_read(&run(&read_script(&dirs), None, &[("CLAUDE_CONFIG_DIR", &cc)]).stdout, 2).unwrap();
        assert_eq!(r.file, cc.join(".config.json").to_str().unwrap());
        // A folder that isn't there.
        let o = run(&read_script(&card_dirs("cm-2", None)), None, &[]);
        assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("no folder trees/cm-2"));
    }
}
