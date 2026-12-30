//! Claude Code conversations inside a sandbox: is one still on disk, and
//! fresh ids for new ones.
//!
//! Claude Code (2.1.x) writes every conversation, headless (`claude -p`) or
//! interactive, to `${CLAUDE_CONFIG_DIR:-~/.claude}/projects/<cwd slug>/<id>.jsonl`.
//! `claude --resume <id>` finds one by id from any folder; `claude
//! --continue` and the `/resume` picker skip the ones `claude -p` started
//! (their entrypoint is `sdk-cli`): `--continue` after only headless runs
//! says "No conversation found to continue" and exits 1. So Crowmark resumes
//! by id, and the first time it opens a headless conversation interactively
//! it forks it (`--fork-session --session-id <new>`): the copy is an
//! interactive conversation with the whole history, which `/resume` lists.

use super::sbx::{self, shell_quote};

/// A new conversation id (a random UUID v4: `--session-id` wants a UUID).
pub fn new_id() -> String {
    let mut b = [0u8; 16];
    getrandom::getrandom(&mut b).expect("random");
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h = hex::encode(b);
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

/// An id that's safe in a file name and a shell glob.
pub fn plain_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 100 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// The script that prints `found` if conversation `id` is on disk (in any
/// project folder: `--resume <id>` looks in all of them), else `missing`.
pub fn exists_script(id: &str) -> String {
    format!(
        "d=\"${{CLAUDE_CONFIG_DIR:-$HOME/.claude}}/projects\"\n\
         for f in \"$d\"/*/{}.jsonl; do if [ -s \"$f\" ]; then echo found; exit 0; fi; done\necho missing\n",
        shell_quote(id)
    )
}

/// Whether conversation `id` is on disk in the sandbox, as the session's
/// login shell sees it (so a CLAUDE_CONFIG_DIR set in a profile counts).
/// Err: couldn't tell.
pub fn exists(sandbox: &str, id: &str) -> Result<bool, String> {
    if !plain_id(id) {
        return Err(format!("{id:?} isn't a conversation id Crowmark can look for"));
    }
    let o = sbx::exec(sandbox, &super::trust::login(&exists_script(id)))?;
    parse_exists(&o.stdout).ok_or_else(|| {
        let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
        format!("couldn't look for the conversation in {sandbox}: {}", if err.is_empty() { format!("exit {:?}", o.status.code()) } else { err })
    })
}

pub fn parse_exists(out: &[u8]) -> Option<bool> {
    match String::from_utf8_lossy(out).lines().rev().map(str::trim).find(|l| !l.is_empty()) {
        Some("found") => Some(true),
        Some("missing") => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids() {
        let a = new_id();
        assert_eq!(a.len(), 36);
        assert_eq!(a.as_bytes()[14], b'4');
        assert!(plain_id(&a) && a != new_id());
        assert!(plain_id("sess-build-1") && !plain_id("a*") && !plain_id("../x") && !plain_id(""));
    }

    #[test]
    fn looking_for_one() {
        let dir = std::env::temp_dir().join(format!("crowmark-sessions-{}", new_id()));
        let proj = dir.join(".claude/projects/-w-trees-cm-x");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(proj.join("abc-1.jsonl"), "{}\n").unwrap();
        std::fs::write(proj.join("empty.jsonl"), "").unwrap();
        let run = |id: &str, cfg: Option<&str>| {
            let mut c = std::process::Command::new("bash");
            c.args(["-c", &exists_script(id)]).env("HOME", &dir).env_remove("CLAUDE_CONFIG_DIR");
            if let Some(v) = cfg {
                c.env("CLAUDE_CONFIG_DIR", v);
            }
            parse_exists(&c.output().unwrap().stdout)
        };
        assert_eq!(run("abc-1", None), Some(true));
        assert_eq!(run("abc-2", None), Some(false));
        assert_eq!(run("empty", None), Some(false), "an empty file isn't a conversation");
        assert_eq!(run("abc-1", Some("/nowhere")), Some(false), "CLAUDE_CONFIG_DIR moves them");
        assert_eq!(run("abc-1", Some(dir.join(".claude").to_str().unwrap())), Some(true));
        assert_eq!(parse_exists(b"motd\nfound\n"), Some(true));
        assert_eq!(parse_exists(b"oops"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
