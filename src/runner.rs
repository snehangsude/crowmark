//! The dispatcher's hands in a workspace: worktrees and headless Claude Code
//! runs, through the in-process sandbox modules (`crate::slot`).

use serde_json::Value;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use crate::config::Workspace;
use crate::slot::{config::SlotConfig, headless, ops, paths};

pub fn tree_name(task_id: &str) -> String {
    let short: String = task_id.chars().filter(|c| c.is_ascii_alphanumeric()).take(12).collect();
    format!("cm-{}", short.to_ascii_lowercase())
}

pub fn tree_path(ws: &Workspace, tree: &str) -> PathBuf {
    paths::worktree_dir(&ws.root, ws.crow, tree)
}

pub fn run_dir(ws: &Workspace, run_id: &str) -> PathBuf {
    paths::runs_dir(&ws.root).join(run_id)
}

pub fn valid_run_id(id: &str) -> bool {
    headless::valid_run_id(id)
}

pub fn new_run_id(kind: &str) -> String {
    headless::new_run_id(&format!("cm-{kind}"))
}

/// Agent 1 of the workspace's crow (the sandbox `crowmark add` creates).
pub fn agent1(ws: &Workspace) -> Result<String, String> {
    let cfg = SlotConfig::load(&ws.root)?;
    Ok(paths::sandbox_name(&cfg.prefix, ws.crow, 1))
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T, String> + Send + 'static) -> Result<T, String> {
    tokio::task::spawn_blocking(f).await.map_err(|e| e.to_string())?
}

/// The branch cards start from: the workspace's `base_ref`, else the
/// project's `branch` in crow.toml, else the branch the crow's clone is on
/// if your repo has a branch of that name, else the branch your repo is on.
/// (The clone's HEAD is the agent's to move: it never names a base your
/// repo doesn't have.)
pub fn base_ref(ws: &Workspace, cfg: &SlotConfig, project: &str) -> String {
    use crate::slot::git;
    if !ws.base_ref.is_empty() {
        return ws.base_ref.clone();
    }
    let spec = cfg.project(project);
    if let Some(b) = spec.and_then(|p| p.branch.clone()) {
        return b;
    }
    let yours = spec.map(|p| p.path.clone());
    let has = |b: &String| yours.as_ref().is_some_and(|y| git::branch_exists(y, b));
    git::clone_head_branch(&ops::repo(&ws.root, ws.crow, project)).ok().filter(|b| !b.is_empty() && has(b))
        .or_else(|| yours.as_ref().and_then(|y| git::current_branch(y).ok()).filter(|b| !b.is_empty()))
        .unwrap_or_else(|| "main".into())
}

/// Make sure the task's worktree exists (a new branch named after the card,
/// from the latest base in your repo). Returns its branch's commit, and the
/// commit its changes are measured from (`ops::diff_base`).
pub async fn ensure_tree(ws: &Workspace, project: &str, tree: &str, sandbox: &str) -> Result<(String, String), String> {
    let (ws2, project, tree, sb) = (ws.clone(), project.to_string(), tree.to_string(), sandbox.to_string());
    blocking(move || {
        let cfg = SlotConfig::load(&ws2.root)?;
        let base = base_ref(&ws2, &cfg, &project);
        let sh = ops::sandbox_shell(sb);
        let (head, fresh) = if tree_path(&ws2, &tree).is_dir() {
            (crate::slot::git::branch_sha(&ops::mirror(&ws2.root, ws2.crow, &project)?, &tree)?, false)
        } else {
            let (_, head, fresh) = ops::add_tree_from(&ws2.root, &cfg, ws2.crow, &project, &base, &tree, &sh)?;
            (head, fresh)
        };
        if fresh {
            // Made just now at your base's tip: its changes are measured from there.
            return Ok((head.clone(), head));
        }
        Ok((head, ops::diff_base(&ws2.root, &cfg, ws2.crow, &project, &base, &tree, Some(&sh))?))
    }).await.map_err(|e| format!("could not add worktree: {e}"))
}

/// Remove a finished card's worktrees (the build's and the reviewer's); the branch stays.
pub async fn remove_trees(ws: &Workspace, project: &str, tree: &str, sandbox: Option<String>) -> Result<(), String> {
    let (root, crow, project, tree) = (ws.root.clone(), ws.crow, project.to_string(), tree.to_string());
    blocking(move || {
        // Only in a running sandbox: a command would start a stopped one again.
        // The folders still go; git's records of them are pruned next time.
        let sh = sandbox.filter(|s| crate::slot::sbx::running(s)).map(ops::sandbox_shell);
        let sh: Option<ops::Shell> = sh.as_ref().map(|f| f as ops::Shell);
        ops::remove_tree(&root, crow, &project, &format!("{tree}-review"), sh)?;
        ops::remove_tree(&root, crow, &project, &tree, sh)
    }).await
}

/// The commit a card's branch is at (read from this machine's copy of the clone).
pub async fn branch_head(ws: &Workspace, project: &str, tree: &str) -> Result<String, String> {
    let (ws, p, t) = (ws.clone(), project.to_string(), tree.to_string());
    blocking(move || crate::slot::git::branch_sha(&ops::mirror(&ws.root, ws.crow, &p)?, &t)).await
}

#[derive(Debug, Default, Clone)]
pub struct Outcome {
    pub exit_code: i32,
    pub timed_out: bool,
    pub cancelled: bool,
    pub session_id: Option<String>,
    pub result_text: Option<String>,
    pub cost_usd: Option<f64>,
    pub num_turns: Option<u64>,
    pub is_error: bool,
    pub stderr_tail: String,
    /// What stopped it for you, if anything (see `blocks`): a refused tool
    /// from the result, or a network block in its own errors. A headless
    /// build's watcher can set it earlier, from the stream.
    pub block: Option<crate::blocks::Block>,
}

pub struct RunSpec<'a> {
    pub ws: &'a Workspace,
    /// The agent sandbox to run in (the card's).
    pub sandbox: &'a str,
    pub run_id: &'a str,
    pub tree: Option<&'a str>,
    pub prompt: &'a str,
    pub timeout_s: u64,
    pub claude_args: Vec<String>,
    /// Set it to stop the run (the process inside the sandbox is killed).
    pub cancel: Arc<AtomicBool>,
    /// Shell lines before claude starts (env exports), see `headless::export_env`.
    pub prelude: Vec<String>,
    /// Watches the stream for a block (see `blocks::Watch`); the first one
    /// stops the run. It sees each event on the thread that reads the run,
    /// before that thread next checks `cancel`, so a block found is always
    /// acted on: the run is stopped, or it had already ended, and either way
    /// `found` holds the block when `run` returns.
    pub watch: Option<Arc<std::sync::Mutex<crate::blocks::Watch>>>,
}

/// A headless run in the workspace's sandbox; `on_event` sees every
/// stream-json object as it arrives.
pub async fn run(spec: RunSpec<'_>, mut on_event: impl FnMut(&Value)) -> Result<Outcome, String> {
    let sandbox = spec.sandbox.to_string();
    let dir = run_dir(spec.ws, spec.run_id);
    let (run_id, prompt, timeout, args, cancel, prelude, watch) = (spec.run_id.to_string(), spec.prompt.to_string(), spec.timeout_s, spec.claude_args, spec.cancel, spec.prelude, spec.watch);
    let stop = cancel.clone();
    let subdir = spec.tree.map(|t| format!("trees/{}", paths::sanitize_ref(t)));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let dir2 = dir.clone();
    let job = tokio::task::spawn_blocking(move || {
        headless::run(headless::RunSpec {
            sandbox: &sandbox, prompt: &prompt, run_dir: &dir2, run_id: &run_id, subdir: subdir.as_deref(),
            timeout: Some(timeout).filter(|t| *t > 0), resume: None, extra_args: &args, prelude: &prelude,
        }, Some(cancel), move |v| {
            if watch.as_ref().is_some_and(|w| w.lock().unwrap().see(v)) {
                stop.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            let _ = tx.send(v.clone());
        })
    });
    while let Some(v) = rx.recv().await {
        on_event(&v);
    }
    let r = job.await.map_err(|e| e.to_string())??;
    let result = r.result.clone().unwrap_or(Value::Null);
    let err = file_tail(&dir.join("stderr.log"), 64 << 10);
    let tail: Vec<&str> = err.lines().rev().take(20).collect();
    let failed = r.exit_code != Some(0) || result.get("is_error").and_then(Value::as_bool).unwrap_or(false);
    // A network block that stopped Claude Code itself: its own stderr only.
    // (Not the reply's text: that's the agent's prose, and may quote one.)
    let block = crate::blocks::from_result(&result).or_else(|| {
        failed.then(|| crate::blocks::network_block(&err, None)).flatten().map(crate::blocks::Block::Network)
    });
    Ok(Outcome {
        exit_code: r.exit_code.unwrap_or(-1),
        timed_out: r.timed_out,
        cancelled: r.cancelled,
        // What the run says its conversation is: kept only if it's an id
        // (it ends up after `--resume` on a command line).
        session_id: r.session_id.filter(|s| crate::slot::sessions::plain_id(s)),
        result_text: result.get("result").and_then(Value::as_str).map(str::to_string),
        cost_usd: result.get("total_cost_usd").and_then(Value::as_f64),
        num_turns: result.get("num_turns").and_then(Value::as_u64),
        is_error: result.get("is_error").and_then(Value::as_bool).unwrap_or(false),
        stderr_tail: tail.into_iter().rev().collect::<Vec<_>>().join("\n"),
        block,
    })
}

/// The last `max` bytes of a file (agent stderr can be any size), lossily decoded.
fn file_tail(path: &std::path::Path, max: u64) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(path) else { return String::new() };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let _ = f.seek(SeekFrom::Start(len.saturating_sub(max)));
    let mut b = Vec::new();
    let _ = f.take(max).read_to_end(&mut b);
    String::from_utf8_lossy(&b).into_owned()
}

/// Stop a run a previous Crowmark process left behind. True if it was still going.
pub async fn kill_orphan(sandbox: &str, run_id: &str) -> bool {
    let (sb, run) = (sandbox.to_string(), run_id.to_string());
    tokio::task::spawn_blocking(move || headless::kill_in_sandbox(&sb, &run)).await.unwrap_or(false)
}

/// The project repo a task's worktree belongs to (crow N's clone).
pub fn project_repo(ws: &Workspace, project: &str) -> PathBuf {
    paths::crow_dir(&ws.root, ws.crow).join(project)
}

/// Result of one plan check, run inside the sandbox in the task's worktree.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CheckResult {
    pub cmd: String,
    pub exit_code: i32,
    pub passed: bool,
    pub seconds: u64,
    /// Last few KB of combined output.
    pub output: String,
}

impl CheckResult {
    /// The command, how it exited and what it printed, for the user and the builder.
    /// A silent failure says so: `grep` finding nothing exits 1 without a word.
    pub fn describe(&self) -> String {
        let how = match self.exit_code {
            124 => "timed out (exit 124)".to_string(),
            -1 => "couldn't run".to_string(),
            n => format!("exited {n}"),
        };
        let out = self.output.trim_end();
        if out.is_empty() {
            format!("$ {}\n{how}, no output", self.cmd)
        } else {
            format!("$ {}\n{how}:\n{out}", self.cmd)
        }
    }
}

/// Runs with `pipefail`, so `pytest | tail` fails when pytest does. Its
/// pidfile is named after `id`; setting `cancel` stops it inside the sandbox
/// (`timeout` passes the signal on to everything the check started, and kills
/// what ignores it), and it returns once it's over.
pub async fn run_check(sandbox: &str, tree: &str, cmd: &str, timeout_s: u64, id: &str, cancel: &AtomicBool) -> CheckResult {
    let sb = sandbox.to_string();
    let (tree, cmd_s) = (paths::sanitize_ref(tree), cmd.to_string());
    let pidfile = headless::pidfile_command(&headless::pidfile_path(id));
    let started = std::time::Instant::now();
    let mut job = tokio::task::spawn_blocking(move || {
        let q = crate::slot::sbx::shell_quote;
        let script = format!("cd {} && {pidfile} && exec timeout --signal=TERM --kill-after=5 {timeout_s} bash -o pipefail -c {} 2>&1", q(&format!("trees/{tree}")), q(&cmd_s));
        // (Longer than the check's own limit: that one ends it in the sandbox.)
        crate::slot::sbx::exec_capped_for(&sb, &script, 64 * 1024, true, std::time::Duration::from_secs(timeout_s + 60)).map(|(o, _)| o)
    });
    let res = loop {
        tokio::select! {
            r = &mut job => break r,
            _ = tokio::time::sleep(std::time::Duration::from_millis(200)) => {
                if cancel.load(std::sync::atomic::Ordering::SeqCst) {
                    // (Again until it's over: it may not have written its pidfile yet.)
                    kill_orphan(sandbox, id).await;
                }
            }
        }
    }.map_err(|e| e.to_string()).and_then(|r| r);
    let seconds = started.elapsed().as_secs();
    match res {
        Ok(o) => {
            let mut out = String::from_utf8_lossy(&o.stdout).to_string();
            out.push_str(&String::from_utf8_lossy(&o.stderr));
            let tail: String = { let c: Vec<char> = out.chars().collect(); c[c.len().saturating_sub(4000)..].iter().collect() };
            let code = o.status.code().unwrap_or(-1);
            CheckResult { cmd: cmd.into(), exit_code: code, passed: code == 0, seconds, output: tail }
        }
        Err(e) => CheckResult { cmd: cmd.into(), exit_code: -1, passed: false, seconds, output: e },
    }
}

/// What a card changed since `base`: the worktree's diff and files as the
/// sandbox reports them (uncommitted work included), plus the committed
/// files read on this machine, which the sandbox can't misreport. If the
/// sandbox can't be reached, only committed work is shown. `secrets` is the
/// credential scan of the diff, of the committed changes read on this
/// machine (binary and UTF-16 files as text), and of the file names. (The
/// push scans more: every new commit's patch, author and message.)
pub struct Changes {
    pub diff: String,
    pub files: Vec<String>,
    pub dirty: Option<usize>,
    pub secrets: Vec<crate::secrets::Finding>,
}

pub async fn changes(ws: &Workspace, project: &str, tree: &str, base: &str, sandbox: Option<String>) -> Result<Changes, String> {
    let (ws2, p, t, b) = (ws.clone(), project.to_string(), tree.to_string(), base.to_string());
    blocking(move || {
        use crate::slot::git;
        // This machine's copy of the clone: host git never opens the clone itself.
        let repo = ops::mirror(&ws2.root, ws2.crow, &p)?;
        let head = git::branch_sha(&repo, &t)?;
        let committed: Vec<String> = git::diff_commits(&repo, &b, &head, true)?.lines().filter(|l| !l.is_empty()).map(str::to_string).collect();
        let inside = sandbox.map(ops::sandbox_shell).and_then(|sh| ops::tree_changes(&t, &b, &sh).ok());
        // Committed work as it reads on this machine, binary and UTF-16 files as text.
        let committed_text = git::diff_text(&repo, &b, &head)?;
        let mut c = match inside {
            Some(c) => {
                let mut files = c.files;
                files.extend(committed);
                files.sort();
                files.dedup();
                Changes { diff: c.diff, files, dirty: Some(c.dirty), secrets: vec![] }
            }
            None => Changes { diff: git::diff_commits(&repo, &b, &head, false)?, files: committed, dirty: None, secrets: vec![] },
        };
        // The worktree's diff (uncommitted work), committed work, file names.
        let mut found = crate::secrets::scan_diff(&c.diff);
        found.extend(crate::secrets::scan_diff(&committed_text));
        found.extend(crate::secrets::scan_names(&c.files));
        c.secrets = crate::secrets::dedup(found);
        Ok(c)
    }).await
}

pub fn cap_text(t: String, cap: usize) -> String {
    if t.len() > cap { format!("{}\n… (diff truncated at {cap} bytes)", &t[..t.floor_char_boundary(cap)]) } else { t }
}

/// A fresh detached worktree for the reviewer at the build branch's commit,
/// so the reviewer never shares (or edits) the builder's tree.
pub async fn review_tree(ws: &Workspace, project: &str, tree: &str, sandbox: &str) -> Result<(String, String), String> {
    let (ws2, project, name, sb) = (ws.clone(), project.to_string(), format!("{tree}-review"), sandbox.to_string());
    let tree = tree.to_string();
    blocking(move || {
        let head = crate::slot::git::branch_sha(&ops::mirror(&ws2.root, ws2.crow, &project)?, &tree)?;
        let sh = ops::sandbox_shell(sb);
        ops::add_detached(&ws2.root, ws2.crow, &project, &name, &head, &sh)?;
        Ok((name, head))
    }).await
}

#[cfg(test)]
mod tests {
    #[test]
    fn stderr_tail_reads_only_the_end() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("stderr.log");
        std::fs::write(&p, format!("{}\nlast line", "x".repeat(10_000))).unwrap();
        assert_eq!(super::file_tail(&p, 11), "x\nlast line");
        assert_eq!(super::file_tail(&d.path().join("missing"), 12), "");
    }

    /// H1: the clone's HEAD is the agent's; it never names a base your repo doesn't have.
    #[test]
    fn base_is_a_branch_of_your_repo() {
        use crate::slot::git::testutil;
        let d = tempfile::tempdir().unwrap();
        let host = d.path().join("host/web");
        std::fs::create_dir_all(&host).unwrap();
        testutil::repo(&host);
        testutil::git(&host, &["branch", "release"]);
        let root = d.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        let toml = format!("prefix='x'\n[[project]]\npath='{}'\n", host.display().to_string().replace('\\', "/"));
        std::fs::write(root.join("crow.toml"), &toml).unwrap();
        let cfg = super::SlotConfig::load(&root).unwrap();
        crate::slot::ops::clone_project(&root, 1, &cfg.projects[0], &mut |_| {}).unwrap();
        let mut ws = crate::workspaces::from_project(&root, 1).unwrap();
        let clone = super::ops::repo(&ws.root, 1, "web");
        assert_eq!(super::base_ref(&ws, &cfg, "web"), "main", "the branch the clone is on");
        // The clone moved to another branch your repo has: that one.
        std::fs::write(clone.join(".git/HEAD"), "ref: refs/heads/release\n").unwrap();
        assert_eq!(super::base_ref(&ws, &cfg, "web"), "release");
        // To a branch only the clone has (the agent made it): your repo's branch.
        std::fs::write(clone.join(".git/HEAD"), "ref: refs/heads/planted\n").unwrap();
        assert_eq!(super::base_ref(&ws, &cfg, "web"), "main");
        std::fs::write(clone.join(".git/HEAD"), "ref: refs/heads/--upload-pack=touch\n").unwrap();
        assert_eq!(super::base_ref(&ws, &cfg, "web"), "main");
        testutil::git(&host, &["checkout", "-q", "release"]);
        assert_eq!(super::base_ref(&ws, &cfg, "web"), "release", "follows the branch your repo is on");
        // What you set wins.
        ws.base_ref = "develop".into();
        assert_eq!(super::base_ref(&ws, &cfg, "web"), "develop");
    }

    #[test]
    fn failed_checks_say_how_they_exited() {
        let r = |code, out: &str| super::CheckResult { cmd: "grep -n v0.3.1 README.md".into(), exit_code: code, passed: false, seconds: 0, output: out.into() };
        assert_eq!(r(1, "").describe(), "$ grep -n v0.3.1 README.md\nexited 1, no output");
        assert_eq!(r(1, "\n").describe(), "$ grep -n v0.3.1 README.md\nexited 1, no output");
        assert_eq!(r(2, "FAILED test_x\n").describe(), "$ grep -n v0.3.1 README.md\nexited 2:\nFAILED test_x");
        assert!(r(124, "").describe().contains("timed out (exit 124), no output"));
    }
}
