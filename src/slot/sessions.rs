//! Claude Code conversations inside a sandbox: is one still there to
//! resume, fresh ids for new ones, and where a prompt goes on a command line.
//!
//! Checked against Claude Code 2.1.358 (see tests/fakes/claude_contract.py):
//!
//! - Every conversation, headless (`claude -p`) or interactive, is written
//!   to `${CLAUDE_CONFIG_DIR:-~/.claude}/projects/<cwd slug>/<id>.jsonl`
//!   (the slug: the folder's path with everything but letters and digits
//!   turned into `-`).
//! - `claude --resume <id>` finds one started in the folder it runs in or
//!   in a worktree of that repository git still lists; not one from another
//!   repository, a removed worktree, or another sandbox (another HOME).
//!   Not found: "No conversation found with session ID: <id>", exit 1,
//!   headless too. So Crowmark looks first, the same way (`exists`), and
//!   starts a fresh conversation with a brief when it isn't there.
//! - `claude --continue` and the `/resume` picker skip the ones `claude -p`
//!   started (their entrypoint is `sdk-cli`). So Crowmark resumes by id, and
//!   the first time it opens a headless conversation interactively it forks
//!   it (`--fork-session --session-id <new>`): the copy is an interactive
//!   conversation with the whole history, which `/resume` lists.
//! - `--allowedTools`, `--disallowedTools` and `--tools` take every argument
//!   up to the next option: a prompt right after one is read as another
//!   tool rule, and the session starts with no prompt. After `--` it is the
//!   prompt (`push_prompt`).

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

/// An id that's safe in a file name, a shell glob and on claude's command
/// line: letters, digits, `-` and `_`, starting with a letter or a digit
/// (never a `-`: it comes from what a run printed, and `--resume <id>` must
/// not read it as an option).
pub fn plain_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 100 && id.starts_with(|c: char| c.is_ascii_alphanumeric()) && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Add the prompt to an interactive claude's arguments so that it is the
/// prompt: after `--`, whatever options come before it (see the module's
/// notes on options that take several values).
pub fn push_prompt(args: &mut Vec<String>, prompt: String) {
    args.push("--".into());
    args.push(prompt);
}

/// The script that prints `found` if `claude --resume <id>`, run in
/// `subdir` of the crow's folder, would find conversation `id`: one started
/// in that folder or in a worktree of its repository that git still lists
/// and that is still there. Else `missing`.
pub fn exists_script(id: &str, subdir: &str) -> String {
    format!(
        "d=\"${{CLAUDE_CONFIG_DIR:-$HOME/.claude}}/projects\"\n\
         cd {} 2>/dev/null || {{ echo missing; exit 0; }}\n\
         {{ pwd -P; git worktree list --porcelain 2>/dev/null | sed -n 's/^worktree //p'; }} | while IFS= read -r p; do\n\
         [ -d \"$p\" ] || continue\n\
         s=$(printf '%s' \"$p\" | LC_ALL=C sed 's/[^A-Za-z0-9]/-/g')\n\
         if [ -s \"$d/$s/\"{}.jsonl ]; then echo found; fi\n\
         done | grep -q found && echo found || echo missing\n",
        shell_quote(subdir), shell_quote(id)
    )
}

/// Whether `claude --resume <id>` would find the conversation when run in
/// `subdir` (relative to the crow's folder) of `sandbox`, as the session's
/// login shell sees it (so a CLAUDE_CONFIG_DIR set in a profile counts).
/// Err: couldn't tell.
pub fn exists(sandbox: &str, id: &str, subdir: &str) -> Result<bool, String> {
    if !plain_id(id) {
        return Err(format!("{id:?} isn't a conversation id Crowmark can look for"));
    }
    if subdir.starts_with('/') || subdir.split('/').any(|c| c == "..") {
        return Err("not a folder of the crow".into());
    }
    let (o, _) = sbx::exec_capped_for(sandbox, &super::trust::login(&exists_script(id, subdir)), 64 * 1024, true, sbx::QUICK_LIMIT)?;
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
        for option in ["-p", "--dangerously-skip-permissions", "--model", "-", "_x", "a b", "a\nb", "a;b"] {
            assert!(!plain_id(option), "{option:?}");
        }
    }

    /// What Claude Code does with a command line (2.1.358): an option
    /// with `<values...>` takes every argument up to the next option; `--`
    /// ends the options. → the prompt it would get.
    fn prompt_claude_gets(argv: &[String]) -> Option<String> {
        const MANY: &[&str] = &["--allowedTools", "--disallowedTools", "--tools"];
        const ONE: &[&str] = &["--resume", "--session-id", "--model", "--permission-mode", "--max-turns", "--max-budget-usd", "--output-format"];
        let (mut i, mut rest) = (0, Vec::new());
        while i < argv.len() {
            let a = argv[i].as_str();
            i += 1;
            if a == "--" {
                rest.extend(argv[i..].iter().cloned());
                break;
            }
            if !a.starts_with('-') {
                rest.push(a.to_string());
            } else if MANY.contains(&a) {
                while i < argv.len() && !argv[i].starts_with('-') { i += 1; }
            } else if ONE.contains(&a) {
                i += 1;
            }
        }
        rest.into_iter().next()
    }

    #[test]
    fn the_prompt_is_the_prompt() {
        let base: Vec<String> = ["--resume", "abc", "--fork-session", "--session-id", "x", "--model", "claude-opus-5-5", "--disallowedTools", "Bash(git push:*)"].iter().map(|s| s.to_string()).collect();
        // (How it went wrong: the prompt after a several-values option is one more value.)
        let mut eaten = base.clone();
        eaten.push("Your plan was approved.".into());
        assert_eq!(prompt_claude_gets(&eaten), None);
        for prompt in ["Your plan was approved. Build it now.", "-starts with a dash", "--model", "two\nlines", ""] {
            let mut args = base.clone();
            push_prompt(&mut args, prompt.to_string());
            assert_eq!(prompt_claude_gets(&args).as_deref(), Some(prompt), "{args:?}");
            assert_eq!(args[..base.len()], base[..], "the options are as they were");
        }
    }

    #[cfg(unix)]
    #[test]
    fn looking_for_one() {
        let dir = std::env::temp_dir().join(format!("crowmark-sessions-{}", new_id()));
        let dir = { std::fs::create_dir_all(&dir).unwrap(); dir.canonicalize().unwrap() };
        // A crow's folder: a clone, a worktree of it git lists, one it listed and that's gone, another repo.
        let crow = dir.join("crow-1");
        let git = |cwd: &std::path::Path, args: &[&str]| assert!(std::process::Command::new("git").current_dir(cwd).args(args).output().unwrap().status.success(), "git {args:?}");
        for repo in ["web", "other"] {
            std::fs::create_dir_all(crow.join(repo)).unwrap();
            git(&crow.join(repo), &["init", "-q", "-b", "main"]);
            git(&crow.join(repo), &["-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-q", "--allow-empty", "-m", "init"]);
        }
        for tree in ["cm-x", "cm-y", "cm-gone"] {
            git(&crow.join("web"), &["worktree", "add", "-q", "-b", tree, &format!("../trees/{tree}")]);
        }
        std::fs::remove_dir_all(crow.join("trees/cm-gone")).unwrap();
        let slug = |p: &std::path::Path| p.to_str().unwrap().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect::<String>();
        let convo = |folder: &std::path::Path, id: &str, text: &str| {
            let proj = dir.join(".claude/projects").join(slug(folder));
            std::fs::create_dir_all(&proj).unwrap();
            std::fs::write(proj.join(format!("{id}.jsonl")), text).unwrap();
        };
        convo(&crow.join("trees/cm-x"), "abc-1", "{}\n");
        convo(&crow.join("trees/cm-x"), "empty", "");
        convo(&crow.join("trees/cm-y"), "in-y", "{}\n");
        convo(&crow.join("web"), "in-clone", "{}\n");
        convo(&crow.join("trees/cm-gone"), "in-gone", "{}\n");
        convo(&crow.join("other"), "in-other", "{}\n");
        convo(&crow, "in-crow", "{}\n");
        let run = |id: &str, subdir: &str, cfg: Option<&str>| {
            let mut c = std::process::Command::new("bash");
            c.args(["-c", &exists_script(id, subdir)]).current_dir(&crow).env("HOME", &dir).env_remove("CLAUDE_CONFIG_DIR");
            if let Some(v) = cfg {
                c.env("CLAUDE_CONFIG_DIR", v);
            }
            parse_exists(&c.output().unwrap().stdout)
        };
        let x = "trees/cm-x";
        assert_eq!(run("abc-1", x, None), Some(true), "started in this folder");
        assert_eq!(run("abc-2", x, None), Some(false));
        assert_eq!(run("empty", x, None), Some(false), "an empty file isn't a conversation");
        assert_eq!(run("in-y", x, None), Some(true), "another worktree of the same repository");
        assert_eq!(run("in-clone", x, None), Some(true), "the main clone is one of its worktrees");
        assert_eq!(run("abc-1", "web", None), Some(true), "and from the clone, its worktrees'");
        assert_eq!(run("in-gone", x, None), Some(false), "a worktree that was removed");
        assert_eq!(run("in-other", x, None), Some(false), "another repository");
        assert_eq!(run("in-crow", x, None), Some(false), "a folder above");
        assert_eq!(run("abc-1", "other", None), Some(false));
        assert_eq!(run("abc-1", "trees/nope", None), Some(false), "a folder that isn't there");
        assert_eq!(run("abc-1", x, Some("/nowhere")), Some(false), "CLAUDE_CONFIG_DIR moves them");
        assert_eq!(run("abc-1", x, Some(dir.join(".claude").to_str().unwrap())), Some(true));
        assert!(exists("box", "abc-1", "../x").is_err() && exists("box", "abc-1", "/etc").is_err() && exists("box", "a*", x).is_err());
        assert_eq!(parse_exists(b"motd\nfound\n"), Some(true));
        assert_eq!(parse_exists(b"oops"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
