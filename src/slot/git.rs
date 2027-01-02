//! Every git call Crowmark makes on your machine goes through here.
//!
//! The crows' clones live in the sandbox's mount, so an agent can write
//! their `.git/config`, hooks and attributes. Git reads those, and some
//! settings run programs (hooks, fsmonitor, filters, diff drivers). So on the
//! host Crowmark only reads commits and refs, never a worktree (no checkout,
//! status or worktree diff: those run inside the sandbox, see `ops`), and
//! every call carries `HARDEN`, which switches off the settings that run
//! programs for the commands used here.
//!
//! Three layers, because a list of "settings that run programs" is never
//! complete (a promisor remote's `uploadpack` ran on a lazy fetch):
//!
//! 1. `harden`: the `-c` overrides and environment on every call, with lazy
//!    fetching off (`GIT_NO_LAZY_FETCH`): a missing object is an error, never
//!    a fetch from a remote the clone's config names.
//! 2. A copy only this machine writes (`sync_mirror`): a bare repo outside
//!    the shared folder that fetches the clone's branches. Diffs, logs and
//!    the push read the copy, so host git never opens the clone as its
//!    repository: on the clone's side only `git upload-pack` runs, which git
//!    designs for repos you don't trust.
//! 3. A tripwire (`check_clone`): before that fetch, the clone's config is
//!    read as a plain file and anything outside a short allowlist refuses
//!    the clone (fail closed, naming the key). The check and the fetch are
//!    two steps, so this is the alarm, not the lock: 1 and 2 are the locks.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

/// A hooks directory that doesn't exist (random name), so no hook runs.
fn no_hooks() -> &'static PathBuf {
    static P: OnceLock<PathBuf> = OnceLock::new();
    P.get_or_init(|| {
        let mut b = [0u8; 12];
        let _ = getrandom::getrandom(&mut b);
        std::env::temp_dir().join(format!("crowmark-no-hooks-{}", hex::encode(b)))
    })
}

fn harden(c: &mut Command) {
    let hooks = format!("core.hooksPath={}", no_hooks().display());
    for kv in [
        hooks.as_str(), "core.fsmonitor=false", "core.untrackedCache=false", "diff.external=", "core.pager=cat",
        "core.alternateRefsCommand=true", "core.sshCommand=false", "core.askPass=", "credential.helper=",
        "protocol.allow=never", "protocol.file.allow=always", "fetch.recurseSubmodules=false",
        "push.recurseSubmodules=no", "push.followTags=false", "submodule.recurse=false", "gc.auto=0", "maintenance.auto=false",
        "fetch.writeCommitGraph=false", "fetch.fsckObjects=true", "transfer.fsckObjects=true",
        "core.gitProxy=", "core.editor=true", "sequence.editor=true", "diff.textconv=", "uploadpack.packObjectsHook=", "fetch.negotiationAlgorithm=default",
        "remote.origin.uploadpack=git-upload-pack", "remote.origin.receivepack=git-receive-pack",
        "core.sparseCheckout=false", "fetch.bundleURI=", "transfer.bundleURI=false", "fetch.showForcedUpdates=false",
    ] {
        c.arg("-c").arg(kv);
    }
    // Replace refs (which an agent can write) don't change what a commit is.
    c.env("GIT_NO_REPLACE_OBJECTS", "1");
    // A missing object is an error, never a fetch: with `extensions.partialClone`
    // and a promisor remote in the clone's config, a lazy fetch runs that
    // remote's `uploadpack` (any command) on this machine.
    c.env("GIT_NO_LAZY_FETCH", "1");
    c.env("GIT_TERMINAL_PROMPT", "0").env("GIT_PAGER", "cat").env("GIT_ASKPASS", "").env("SSH_ASKPASS", "");
    for k in ["GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES",
              "GIT_NAMESPACE", "GIT_EXTERNAL_DIFF", "GIT_SSH", "GIT_SSH_COMMAND", "GIT_PROXY_COMMAND", "GIT_EXEC_PATH", "GIT_TEMPLATE_DIR"] {
        c.env_remove(k);
    }
}

fn command(args: &[&str], cwd: Option<&Path>) -> Command {
    let mut c = Command::new("git");
    harden(&mut c);
    c.args(args).stdin(Stdio::null());
    if let Some(d) = cwd {
        c.current_dir(d);
    }
    c
}

fn run(args: &[&str], cwd: Option<&Path>) -> Result<String, String> {
    let out = command(args, cwd).output().map_err(|e| format!("git: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(format!("git command failed: git {}\n{err}", args.join(" ")).trim_end().to_string());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn git_c(repo: &Path, args: &[&str]) -> Result<String, String> {
    let r = repo.to_string_lossy().to_string();
    let mut all = vec!["-C", r.as_str()];
    all.extend_from_slice(args);
    run(&all, None)
}

/// Most output Crowmark reads from one git command (a diff or a history).
pub const MAX_OUTPUT: usize = 64 * 1024 * 1024;

/// Like `git_c` but keeps the output as is (patches need their whitespace),
/// and stops at `MAX_OUTPUT` (an error, not a silent cut: callers scan it).
fn git_raw(repo: &Path, args: &[&str]) -> Result<String, String> {
    git_raw_in(repo, args, None)
}

/// `git_raw` with `input` on stdin (e.g. revisions for `--stdin`).
fn git_raw_in(repo: &Path, args: &[&str], input: Option<String>) -> Result<String, String> {
    git_bytes_in(repo, args, input).map(|b| String::from_utf8_lossy(&b).to_string())
}

/// `git_raw_in`, as bytes.
fn git_bytes_in(repo: &Path, args: &[&str], input: Option<String>) -> Result<Vec<u8>, String> {
    use std::io::{Read, Write};
    let r = repo.to_string_lossy().to_string();
    let mut all = vec!["-C", r.as_str()];
    all.extend_from_slice(args);
    let mut c = command(&all, None);
    c.stdout(Stdio::piped()).stderr(Stdio::piped());
    if input.is_some() {
        c.stdin(Stdio::piped());
    }
    let mut child = c.spawn().map_err(|e| format!("git: {e}"))?;
    if let (Some(text), Some(mut pipe)) = (input, child.stdin.take()) {
        // In a thread: git may fill stdout before it has read all of stdin.
        std::thread::spawn(move || { let _ = pipe.write_all(text.as_bytes()); });
    }
    let mut err_pipe = child.stderr.take().unwrap();
    let errs = std::thread::spawn(move || { let mut v = Vec::new(); let _ = (&mut err_pipe).take(64 * 1024).read_to_end(&mut v); v });
    let mut out = Vec::new();
    child.stdout.take().unwrap().take(MAX_OUTPUT as u64 + 1).read_to_end(&mut out).map_err(|e| e.to_string())?;
    if out.len() > MAX_OUTPUT {
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!("more than {} MB of output: too big to check", MAX_OUTPUT / (1024 * 1024)));
    }
    let st = child.wait().map_err(|e| e.to_string())?;
    let err = errs.join().unwrap_or_default();
    if !st.success() {
        return Err(format!("git {}: {}", args.join(" "), String::from_utf8_lossy(&err).trim()));
    }
    Ok(out)
}

fn ok(repo: &Path, args: &[&str]) -> bool {
    let r = repo.to_string_lossy().to_string();
    let mut all = vec!["-C", r.as_str()];
    all.extend_from_slice(args);
    let mut c = command(&all, None);
    c.stdout(Stdio::null()).stderr(Stdio::null());
    c.status().map(|s| s.success()).unwrap_or(false)
}

pub fn available() -> bool {
    Command::new("git").arg("--version").stdout(Stdio::null()).stderr(Stdio::null()).status().map(|s| s.success()).unwrap_or(false)
}

pub fn is_git_repo(p: &Path) -> bool {
    p.join(".git").exists()
}

/// A checkout, or a bare repo (the copies `sync_mirror` keeps).
fn need_repo(p: &Path, what: &str) -> Result<(), String> {
    if is_git_repo(p) || (p.join("HEAD").is_file() && p.join("objects").is_dir()) { Ok(()) } else { Err(format!("{what}: {}", p.display())) }
}

/// Branch and ref names we pass to git: no option look-alikes, nothing git rejects.
pub fn valid_branch(b: &str) -> bool {
    !b.is_empty() && !b.starts_with('-') && !b.starts_with('/') && !b.ends_with('/') && !b.ends_with(".lock") && !b.contains("..")
        && !b.contains("@{") && !b.contains("//")
        && b.chars().all(|c| !c.is_control() && !matches!(c, ' ' | '~' | '^' | ':' | '?' | '*' | '[' | '\\'))
}

fn need_branch(b: &str) -> Result<(), String> {
    if valid_branch(b) { Ok(()) } else { Err(format!("not a usable branch name: {b:?}")) }
}

/// "" for a detached HEAD.
pub fn current_branch(repo: &Path) -> Result<String, String> {
    let b = git_c(repo, &["rev-parse", "--abbrev-ref", "HEAD"])?;
    Ok(if b == "HEAD" { String::new() } else { b })
}

pub fn branch_exists(repo: &Path, branch: &str) -> bool {
    valid_branch(branch) && ok(repo, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")])
}

/// The commit a ref (or sha) names.
pub fn commit_sha(repo: &Path, r: &str) -> Result<String, String> {
    if r.starts_with('-') {
        return Err(format!("bad ref {r:?}"));
    }
    git_c(repo, &["rev-parse", "--verify", "--quiet", &format!("{r}^{{commit}}")]).map_err(|_| format!("no commit {r:?} in {}", repo.display()))
}

/// The commit a branch points at.
pub fn branch_sha(repo: &Path, branch: &str) -> Result<String, String> {
    need_branch(branch)?;
    commit_sha(repo, &format!("refs/heads/{branch}"))
}

/// A private copy of your repo (no hard links: the sandbox can write the
/// copy's object files, and must not reach yours through them).
pub fn clone_local(src: &Path, dest: &Path, branch: Option<&str>) -> Result<(), String> {
    need_repo(src, "Not a git repository")?;
    if dest.exists() {
        return Err(format!("Destination already exists: {}", dest.display()));
    }
    if let Some(p) = dest.parent() {
        std::fs::create_dir_all(p).map_err(|e| e.to_string())?;
    }
    let mut a = vec!["clone", "--no-hardlinks", "--quiet"];
    if let Some(b) = branch {
        need_branch(b)?;
        a.extend(["--branch", b]);
    }
    let (s, d) = (src.to_string_lossy().to_string(), dest.to_string_lossy().to_string());
    a.extend(["--", s.as_str(), d.as_str()]);
    run(&a, None).map(|_| ())
}

/// How every refusal by `check_clone` starts (callers turn it into a 409).
pub const CLONE_REFUSED: &str = "this clone's git settings were changed in a way Crowmark won't run on your machine";

fn refused(clone: &Path, what: &str, fix: &str) -> String {
    let shown: String = what.chars().filter(|c| !c.is_control()).take(120).collect();
    let name = clone.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    format!("{CLONE_REFUSED}: {shown}. To reset it: {fix} inside the sandbox (in {name}/), or re-create the crow.")
}

/// Is this setting one a clone Crowmark made, or one that ordinary work in
/// it writes (husky's `core.hooksPath`, `git lfs install --local`, `git
/// submodule init`, everyday preferences)? Keys as `git config --list`
/// prints them: section and variable in lowercase, the subsection as written.
///
/// The measure: this machine's git never opens the clone as its repository.
/// The one program that reads the clone's config here is `git upload-pack`,
/// serving the fetch into Crowmark's own copy. So a setting is allowed when
/// upload-pack (and the pack-objects it starts) never acts on it: hooks,
/// filters, editors, aliases and the rest only matter to git run inside
/// the sandbox. What upload-pack, a transport or repository set-up does
/// read stays refused: other `extensions.*`, `uploadpack.*`, `remote.*`'s
/// programs and promisor settings, `url.*`, includes, `core.fsmonitor`,
/// `core.sshcommand`, `core.gitproxy`, `core.alternaterefscommand`,
/// `core.worktree`, `credential.*`, `http.*`, `protocol.*`, and any filter
/// but lfs.
pub fn config_key_allowed(key: &str, value: &str) -> bool {
    let Some((section, rest)) = key.split_once('.') else { return false };
    let (sub, var) = match rest.rsplit_once('.') {
        Some((s, v)) => (Some(s), v),
        None => (None, rest),
    };
    match (section, sub, var) {
        // 1 only so that `extensions.objectformat` (a sha256 repo) can be
        // there; the extensions themselves are listed below.
        ("core", None, "repositoryformatversion") => matches!(value, "0" | "1"),
        ("core", None, "filemode" | "bare" | "logallrefupdates" | "ignorecase" | "precomposeunicode" | "symlinks" | "autocrlf" | "eol") => true,
        ("user", None, "name" | "email") => true,
        // Where the sandbox's git looks for hooks (husky sets it on `npm
        // install`). No hook runs here: upload-pack has none.
        ("core", None, "hookspath" | "editor") => true,
        ("branch", Some(_), "remote" | "merge" | "rebase" | "description" | "pushremote") => true,
        ("remote", Some(_), "url" | "fetch" | "pushurl" | "tagopt") => true,
        ("gc", None, "auto") => true,
        ("init", None, "defaultbranch") => true,
        ("pull", None, _) => true,
        ("push", None, "default" | "autosetupremote" | "followtags") => true,
        ("commit", None, "gpgsign" | "template") => true,
        ("fetch", None, "prune") => true,
        ("merge", None, "conflictstyle") => true,
        // `git lfs install --local`, `git submodule init`.
        ("filter", Some("lfs"), "clean" | "smudge" | "process" | "required") => true,
        ("lfs" | "submodule", _, _) => true,
        ("rerere" | "color" | "alias" | "rebase" | "advice", _, _) => true,
        ("extensions", None, "worktreeconfig" | "objectformat") => true,
        ("safe", None, _) => true,
        _ => false,
    }
}

/// The settings in one config file, read as a plain file: no repository is
/// opened and no include is followed.
fn config_entries(file: &Path) -> Result<Vec<(String, String)>, String> {
    let f = file.to_string_lossy().to_string();
    let mut c = command(&["config", "--file", &f, "--no-includes", "--list", "-z"], Some(&std::env::temp_dir()));
    let out = c.output().map_err(|e| format!("git: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&out.stdout).split('\0').filter(|e| !e.is_empty()).map(|e| match e.split_once('\n') {
        Some((k, v)) => (k.to_string(), v.to_string()),
        None => (e.to_string(), String::new()),
    }).collect())
}

/// The tripwire: refuse a crow's clone whose `.git` isn't shaped like one
/// Crowmark made, or whose config (and worktree configs) has a setting
/// outside `config_key_allowed`. An agent can write all of it; this names
/// what it changed. It can change it again right after the check, so
/// nothing relies on this alone (see the module's notes).
pub fn check_clone(clone: &Path) -> Result<(), String> {
    let dot = clone.join(".git");
    let real_dir = |p: &Path| std::fs::symlink_metadata(p).map(|m| m.is_dir()).unwrap_or(false);
    let real_file = |p: &Path| std::fs::symlink_metadata(p).map(|m| m.is_file()).unwrap_or(false);
    let there = |p: &Path| std::fs::symlink_metadata(p).is_ok();
    if !real_dir(&dot) {
        return Err(refused(clone, ".git isn't a folder (a link or a gitdir file)", "restore the clone's .git folder"));
    }
    for d in ["objects", "refs"] {
        if !real_dir(&dot.join(d)) {
            return Err(refused(clone, &format!(".git/{d} isn't a folder"), &format!("restore .git/{d}")));
        }
    }
    for f in ["config", "HEAD"] {
        if !real_file(&dot.join(f)) {
            return Err(refused(clone, &format!(".git/{f} isn't a plain file"), &format!("restore .git/{f}")));
        }
    }
    // Objects borrowed from somewhere else on this machine, or a shared .git.
    for f in ["commondir", "objects/info/alternates", "objects/info/http-alternates"] {
        let p = dot.join(f);
        if there(&p) && std::fs::symlink_metadata(&p).map(|m| !m.is_file() || m.len() > 0).unwrap_or(true) {
            return Err(refused(clone, &format!(".git/{f}"), &format!("delete .git/{f}")));
        }
    }
    let mut files = vec![dot.join("config")];
    if there(&dot.join("config.worktree")) {
        files.push(dot.join("config.worktree"));
    }
    if let Ok(rd) = std::fs::read_dir(dot.join("worktrees")) {
        files.extend(rd.flatten().map(|e| e.path().join("config.worktree")).filter(|p| there(p)));
    }
    for f in files {
        if !real_file(&f) {
            return Err(refused(clone, &format!("{} isn't a plain file", f.strip_prefix(clone).unwrap_or(&f).display()), "restore it"));
        }
        let entries = config_entries(&f).map_err(|_| refused(clone, &format!("{} can't be read as git config", f.strip_prefix(clone).unwrap_or(&f).display()), "fix it"))?;
        if let Some((k, _)) = entries.iter().find(|(k, v)| !config_key_allowed(k, v)) {
            return Err(refused(clone, k, &format!("run `git config --unset-all {}`", shell_word(k))));
        }
    }
    Ok(())
}

/// A config key as one shell word, for the hint (keys are agent-written).
fn shell_word(k: &str) -> String {
    let k: String = k.chars().filter(|c| !c.is_control()).take(120).collect();
    if k.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')) { k } else { format!("'{}'", k.replace('\'', "'\\''")) }
}

/// One sync of a copy at a time (two fetches into it would fight over refs).
fn mirror_lock(mirror: &Path) -> std::sync::Arc<std::sync::Mutex<()>> {
    static LOCKS: OnceLock<std::sync::Mutex<std::collections::HashMap<PathBuf, std::sync::Arc<std::sync::Mutex<()>>>>> = OnceLock::new();
    LOCKS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner()).entry(mirror.to_path_buf()).or_default().clone()
}

/// The copy's own fetch from the clone, without the tripwire (so the tests
/// can show that this alone runs nothing the clone's config names).
fn mirror_fetch(mirror: &Path, clone: &Path) -> Result<(), String> {
    if !mirror.join("HEAD").is_file() {
        if let Some(p) = mirror.parent() {
            std::fs::create_dir_all(p).map_err(|e| format!("{}: {e}", p.display()))?;
        }
        let m = mirror.to_string_lossy().to_string();
        // The same object format as the clone (the plain file says which).
        let sha256 = config_entries(&clone.join(".git/config")).map(|e| e.iter().any(|(k, v)| k == "extensions.objectformat" && v == "sha256")).unwrap_or(false);
        let mut a = vec!["init", "--quiet", "--bare", "--initial-branch=crowmark-unused"];
        if sha256 {
            a.push("--object-format=sha256");
        }
        a.extend(["--", m.as_str()]);
        run(&a, Some(&std::env::temp_dir()))?;
    }
    // An absolute path, so it can't be read as a remote's name.
    let src = std::path::absolute(clone).map_err(|e| e.to_string())?.to_string_lossy().to_string();
    git_c(mirror, &["-c", "protocol.version=2", "fetch", "--quiet", "--no-tags", "--prune", "--force", "--no-write-fetch-head", "--no-recurse-submodules",
                    "--no-auto-gc", "--no-auto-maintenance", "--", &src, "+refs/heads/*:refs/heads/*"]).map(|_| ())
}

/// Bring the copy this machine keeps of a crow's clone (`mirror`, a bare
/// repo outside the shared folder) up to date with the clone's branches,
/// after `check_clone`. Everything Crowmark reads about the clone's commits
/// it reads from the copy. A clone with objects missing or broken fails
/// here (the transfer is checked), which is the point.
pub fn sync_mirror(mirror: &Path, clone: &Path) -> Result<(), String> {
    need_repo(clone, "Not a git repository")?;
    check_clone(clone)?;
    let lock = mirror_lock(mirror);
    let _held = lock.lock().unwrap_or_else(|e| e.into_inner());
    mirror_fetch(mirror, clone).map_err(|e| format!("could not read the crow's clone {}: {e}", clone.display()))
}

/// The branch the clone has checked out, read from its `.git/HEAD` as a
/// plain file (git isn't run in the clone). "" for a detached HEAD.
pub fn clone_head_branch(clone: &Path) -> Result<String, String> {
    let p = clone.join(".git/HEAD");
    let m = std::fs::symlink_metadata(&p).map_err(|e| format!("{}: {e}", p.display()))?;
    if !m.is_file() || m.len() > 1024 {
        return Err(format!("{} isn't a HEAD file", p.display()));
    }
    let text = std::fs::read_to_string(&p).map_err(|e| format!("{}: {e}", p.display()))?;
    Ok(match text.trim().strip_prefix("ref: refs/heads/") {
        Some(b) if valid_branch(b) => b.to_string(),
        _ => String::new(),
    })
}

/// Which of `shas` are commits `repo` has.
pub fn known_commits(repo: &Path, shas: &[String]) -> Vec<String> {
    let ok: Vec<&String> = shas.iter().filter(|s| s.len() >= 40 && s.chars().all(|c| c.is_ascii_hexdigit())).collect();
    if ok.is_empty() {
        return vec![];
    }
    let input: String = ok.iter().map(|s| format!("{s}\n")).collect();
    let out = git_raw_in(repo, &["cat-file", "--batch-check=%(objectname) %(objecttype)"], Some(input)).unwrap_or_default();
    out.lines().filter_map(|l| l.strip_suffix(" commit").map(str::to_string)).collect()
}

/// Does a branch of `repo` reach commit `sha`? (False too when `repo` doesn't have it.)
pub fn on_a_branch(repo: &Path, sha: &str) -> bool {
    sha.len() >= 40 && sha.chars().all(|c| c.is_ascii_hexdigit())
        && git_c(repo, &["for-each-ref", "--count=1", "--format=%(refname)", "--contains", sha, "refs/heads/"]).map(|o| !o.trim().is_empty()).unwrap_or(false)
}

/// Write `branch` of `repo` (your repo) as a bundle file at `dest`, leaving
/// out what the commits in `have` already reach. Returns the commit the
/// bundle holds for the branch. Runs in your repo with your config; the
/// crow's clone isn't involved (it reads the file inside the sandbox).
pub fn bundle_branch(repo: &Path, branch: &str, have: &[String], dest: &Path) -> Result<String, String> {
    need_repo(repo, "Not a git repository")?;
    need_branch(branch)?;
    let d = dest.to_string_lossy().to_string();
    let r = format!("refs/heads/{branch}");
    let mut a = vec!["bundle".to_string(), "create".into(), "--quiet".into(), d.clone(), r.clone()];
    a.extend(have.iter().filter(|h| h.len() >= 40 && h.chars().all(|c| c.is_ascii_hexdigit())).map(|h| format!("^{h}")));
    let a: Vec<&str> = a.iter().map(String::as_str).collect();
    git_c(repo, &a)?;
    let heads = git_c(repo, &["bundle", "list-heads", &d])?;
    heads.lines().filter_map(|l| l.split_once(' ')).find(|(_, name)| *name == r).map(|(sha, _)| sha.to_string())
        .ok_or_else(|| format!("the bundle doesn't hold {branch}"))
}

/// Copy `branch` from `source` (your repo) into `repo` (the copy this
/// machine keeps) as `dest_ref`, and return its commit. Your repo's config
/// decides nothing here either: the path is absolute and only its
/// `git upload-pack` runs.
pub fn fetch_base(repo: &Path, source: &Path, branch: &str, dest_ref: &str) -> Result<String, String> {
    need_repo(source, "Source is not a git repository")?;
    need_branch(branch)?;
    let sha = branch_sha(source, branch)?;
    fetch_sha(repo, source, &sha, dest_ref)?;
    Ok(sha)
}

/// Bring commit `sha` (and its history) from `src` into `repo` as
/// `dest_ref`; any existing value is replaced. For a push, `src` is the copy
/// this machine keeps of the crow's clone and `repo` is your repo.
///
/// Your repo fetches; the clone doesn't push. A push runs in the clone and
/// reads its config, which an agent can write: `url.<x>.pushInsteadOf`,
/// `url.<x>.insteadOf` or a remote named like your repo's path would send
/// it somewhere else. A fetch runs in your repo, with your config; on the
/// clone's side only `git upload-pack` runs, which git designs to be safe
/// in a repo you don't trust (and it gets `HARDEN` too). Only the one
/// commit is asked for, without tags; the caller checks what arrived.
pub fn fetch_sha(repo: &Path, src: &Path, sha: &str, dest_ref: &str) -> Result<(), String> {
    need_repo(repo, "Not a git repository")?;
    need_repo(src, "Source is not a git repository")?;
    if !sha.chars().all(|c| c.is_ascii_hexdigit()) || sha.len() < 40 {
        return Err(format!("bad sha {sha:?}"));
    }
    if !dest_ref.starts_with("refs/") || dest_ref.contains("..") || dest_ref.chars().any(|c| c.is_control() || matches!(c, ' ' | ':' | '~' | '^' | '?' | '*' | '[' | '\\')) {
        return Err(format!("bad ref {dest_ref:?}"));
    }
    // An absolute path, so it can't be read as a remote's name.
    let s = std::path::absolute(src).map_err(|e| e.to_string())?.to_string_lossy().to_string();
    git_c(repo, &["-c", "uploadpack.allowAnySHA1InWant=true", "-c", "protocol.version=2",
                  "fetch", "--quiet", "--no-tags", "--no-write-fetch-head", "--no-recurse-submodules", "--no-auto-gc", "--no-auto-maintenance",
                  "--no-prune", "--", &s, &format!("+{sha}:{dest_ref}")]).map(|_| ())
}

/// Every ref of `repo` and the object it points at.
pub fn refs(repo: &Path) -> Result<std::collections::BTreeMap<String, String>, String> {
    let out = git_c(repo, &["for-each-ref", "--format=%(objectname) %(refname)"])?;
    Ok(out.lines().filter_map(|l| l.split_once(' ')).map(|(o, r)| (r.to_string(), o.to_string())).collect())
}

/// The commits `repo`'s branches and tags point at (tags peeled). What the
/// push scan takes as already known; read before anything is sent, so
/// nothing the push brings can widen it.
pub fn tip_commits(repo: &Path) -> Result<Vec<String>, String> {
    let out = git_c(repo, &["for-each-ref", "--format=%(objectname) %(objecttype) %(*objectname) %(*objecttype)", "refs/heads", "refs/tags"])?;
    let mut v: Vec<String> = out.lines().filter_map(|l| {
        let f: Vec<&str> = l.split(' ').collect();
        match f.as_slice() {
            [o, "commit", ..] => Some(o.to_string()),
            [_, "tag", p, "commit"] => Some(p.to_string()),
            _ => None, // a tag of a tree, a blob or another tag: not counted (scans more, not less)
        }
    }).collect();
    v.sort();
    v.dedup();
    Ok(v)
}

/// Commits reachable from `head` but from none of `known`.
pub fn new_commits(repo: &Path, head: &str, known: &[String]) -> Result<Vec<String>, String> {
    if head.starts_with('-') {
        return Err("bad revision".into());
    }
    let out = git_raw_in(repo, &["rev-list", "--stdin", head, "--"], Some(not_input(known)?))?;
    Ok(out.lines().map(str::to_string).collect())
}

fn not_input(known: &[String]) -> Result<String, String> {
    if known.iter().any(|k| k.len() < 40 || !k.chars().all(|c| c.is_ascii_hexdigit())) {
        return Err("bad sha".into());
    }
    Ok(known.iter().map(|k| format!("^{k}\n")).collect())
}

/// True if `a` is `b` or an ancestor of it.
pub fn is_ancestor(repo: &Path, a: &str, b: &str) -> bool {
    !a.starts_with('-') && !b.starts_with('-') && ok(repo, &["merge-base", "--is-ancestor", a, b])
}

/// The best common ancestor of two commits.
pub fn merge_base(repo: &Path, a: &str, b: &str) -> Result<String, String> {
    if a.starts_with('-') || b.starts_with('-') {
        return Err("bad revision".into());
    }
    git_c(repo, &["merge-base", a, b])
}

/// Point `r` at `new`; with `old`, only if it still points there.
pub fn update_ref(repo: &Path, r: &str, new: &str, old: Option<&str>) -> Result<(), String> {
    let mut a = vec!["update-ref", "--no-deref", r, new];
    if let Some(o) = old {
        a.push(o);
    }
    git_c(repo, &a).map(|_| ())
}

pub fn delete_ref(repo: &Path, r: &str) {
    let _ = git_c(repo, &["update-ref", "-d", r]);
}

/// Fast-forward `repo`'s checkout (your own repo, never a crow's clone) to `sha`.
pub fn merge_ff(repo: &Path, sha: &str) -> Result<(), String> {
    git_c(repo, &["merge", "--ff-only", "--quiet", sha]).map(|_| ())
}

/// The changes between two commits (objects only: no worktree, no drivers).
pub fn diff_commits(repo: &Path, base: &str, head: &str, name_only: bool) -> Result<String, String> {
    let mut a = vec!["diff", "--no-ext-diff", "--no-textconv", "--no-color"];
    if name_only {
        a.push("--name-only");
    }
    a.extend([base, head, "--"]);
    if base.starts_with('-') || head.starts_with('-') {
        return Err("bad revision".into());
    }
    git_raw(repo, &a)
}

/// The changes between two commits with every file as text (binary and
/// UTF-16 ones too), for the credential scan.
pub fn diff_text(repo: &Path, base: &str, head: &str) -> Result<String, String> {
    if base.starts_with('-') || head.starts_with('-') {
        return Err("bad revision".into());
    }
    git_raw(repo, &["diff", "--text", "--no-renames", "--no-ext-diff", "--no-textconv", "--no-color", base, head, "--"])
}

/// Every commit's patch in `base..head`, for the credential scan.
pub fn history_patch(repo: &Path, base: &str, head: &str) -> Result<String, String> {
    if base.starts_with('-') || head.starts_with('-') {
        return Err("bad revision".into());
    }
    git_raw(repo, &["log", "-p", "--text", "--no-renames", "--diff-merges=first-parent", "--no-ext-diff", "--no-textconv", "--no-color",
                    "--format=commit %H", &format!("{base}..{head}"), "--"])
}

/// What `head` would bring into `repo` that none of the `known` commits
/// (its branch and tag tips, read before the push: `tip_commits`) has,
/// whatever base the card claims: every commit's patch (binary files as
/// text, merges against their first parent, renames as delete + add) and
/// every commit object as stored (author, committer, any other header such
/// as a merged tag's message, and the message). For the push scan.
pub fn new_history(repo: &Path, head: &str, known: &[String]) -> Result<(String, Vec<String>), String> {
    if head.starts_with('-') {
        return Err("bad revision".into());
    }
    let input = not_input(known)?;
    let mut a = vec!["log", "-p", "--text", "--no-renames", "--diff-merges=first-parent", "--no-ext-diff", "--no-textconv", "--no-color", "--format=commit %H"];
    a.extend([head, "--stdin", "--"]);
    let patch = git_raw_in(repo, &a, Some(input))?;
    let commits = new_commits(repo, head, known)?;
    Ok((patch, commit_objects(repo, &commits)?))
}

/// The raw text of each commit (`git cat-file commit`), in one call.
fn commit_objects(repo: &Path, shas: &[String]) -> Result<Vec<String>, String> {
    if shas.is_empty() {
        return Ok(vec![]);
    }
    let input: String = shas.iter().map(|s| format!("{s}\n")).collect();
    let out = git_bytes_in(repo, &["cat-file", "--batch"], Some(input))?;
    // "<sha> commit <size>\n<size bytes>\n", one after another.
    let (mut v, mut at) = (Vec::new(), 0usize);
    while at < out.len() {
        let nl = out[at..].iter().position(|b| *b == b'\n').ok_or("cat-file: no header")? + at;
        let head = String::from_utf8_lossy(&out[at..nl]).to_string();
        let f: Vec<&str> = head.split(' ').collect();
        let [_, "commit", size] = f.as_slice() else { return Err(format!("cat-file: not a commit: {head}")) };
        let size: usize = size.parse().map_err(|_| format!("cat-file: bad size: {head}"))?;
        let body = out.get(nl + 1..nl + 1 + size).ok_or("cat-file: cut short")?;
        v.push(String::from_utf8_lossy(body).to_string());
        at = nl + 2 + size;
    }
    if v.len() != shas.len() {
        return Err("cat-file: missing commits".into());
    }
    Ok(v)
}

/// Every file the commits of `new_history` add, change or delete.
pub fn new_files(repo: &Path, head: &str, known: &[String]) -> Result<Vec<String>, String> {
    if head.starts_with('-') {
        return Err("bad revision".into());
    }
    let out = git_raw_in(repo, &["log", "--name-only", "--no-renames", "--diff-merges=first-parent", "--format=", head, "--stdin", "--"], Some(not_input(known)?))?;
    let mut files: Vec<String> = out.lines().filter(|l| !l.is_empty()).map(str::to_string).collect();
    files.sort();
    files.dedup();
    Ok(files)
}

#[cfg(test)]
pub mod testutil {
    use super::*;
    pub fn repo(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        run(&["init", "-q", "-b", "main"], Some(dir)).unwrap();
        run(&["config", "user.email", "t@example.invalid"], Some(dir)).unwrap();
        run(&["config", "user.name", "t"], Some(dir)).unwrap();
        commit(dir, "README.md", "hello\n", "init");
    }
    pub fn commit(dir: &Path, file: &str, text: &str, msg: &str) {
        std::fs::write(dir.join(file), text).unwrap();
        run(&["add", file], Some(dir)).unwrap();
        run(&["-c", "user.email=t@example.invalid", "-c", "user.name=t", "commit", "-qm", msg], Some(dir)).unwrap();
    }
    pub fn git(dir: &Path, args: &[&str]) -> String {
        run(args, Some(dir)).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::testutil::*;
    use super::*;

    #[test]
    fn clone_fetch_push() {
        let d = tempfile::tempdir().unwrap();
        let real = d.path().join("real");
        repo(&real);
        assert!(is_git_repo(&real) && !is_git_repo(d.path()));
        assert_eq!(current_branch(&real).unwrap(), "main");

        let slot = d.path().join("slot");
        clone_local(&real, &slot, Some("main")).unwrap();
        assert!(clone_local(&real, &slot, None).unwrap_err().contains("already exists"));
        assert!(clone_local(d.path(), &d.path().join("z"), None).unwrap_err().contains("Not a git"));
        // No object file is shared with your repo.
        #[cfg(unix)]
        for e in walk(&slot.join(".git/objects")) {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(std::fs::metadata(&e).unwrap().nlink(), 1, "{} is hard-linked", e.display());
        }

        // Your repo moves on; the clone's checked-out main gets the objects, not a checkout.
        commit(&real, "b.txt", "b", "two");
        let before = commit_sha(&slot, "HEAD").unwrap();
        // (As a bundle file the sandbox reads: git never fetches in the clone here.)
        let bundle = d.path().join("base.bundle");
        let sha = bundle_branch(&real, "main", &[before.clone()], &bundle).unwrap();
        assert_eq!(sha, branch_sha(&real, "main").unwrap());
        git(&slot, &["fetch", "-q", "--no-tags", bundle.to_str().unwrap(), "refs/heads/main"]);
        assert_eq!(commit_sha(&slot, "HEAD").unwrap(), before, "checkout untouched");
        assert!(commit_sha(&slot, &sha).is_ok(), "objects arrived");
        // Only what the clone lacks is in it; nothing to send is an error.
        assert!(std::fs::metadata(&bundle).unwrap().len() < 2000);
        assert!(bundle_branch(&real, "main", &[sha.clone()], &bundle).is_err(), "an empty bundle");
        assert!(bundle_branch(&real, "nope", &[], &bundle).is_err());
        assert_eq!(known_commits(&real, &[sha.clone(), "0".repeat(40), "junk".into()]), [sha.clone()]);

        // Work in the clone goes back to a holding ref, then lands.
        git(&slot, &["checkout", "-qb", "feat", &sha]);
        commit(&slot, "f.txt", "secret-ish", "feat");
        let f = branch_sha(&slot, "feat").unwrap();
        fetch_sha(&real, &slot, &f, "refs/crowmark/incoming/feat").unwrap();
        assert_eq!(commit_sha(&real, "refs/crowmark/incoming/feat").unwrap(), f);
        assert!(history_patch(&real, &sha, &f).unwrap().contains("+secret-ish"));
        assert_eq!(diff_commits(&real, &sha, &f, true).unwrap().trim(), "f.txt");
        assert!(is_ancestor(&real, &sha, &f) && !is_ancestor(&real, &f, &sha));
        update_ref(&real, "refs/heads/feat", &f, None).unwrap();
        delete_ref(&real, "refs/crowmark/incoming/feat");
        assert!(commit_sha(&real, "refs/crowmark/incoming/feat").is_err());
        assert!(branch_exists(&real, "feat"));
        // Checked out in your repo: fast-forward.
        git(&real, &["checkout", "-q", "feat"]);
        commit(&slot, "g.txt", "g", "more");
        let g = branch_sha(&slot, "feat").unwrap();
        fetch_sha(&real, &slot, &g, "refs/crowmark/incoming/feat").unwrap();
        merge_ff(&real, &g).unwrap();
        assert!(real.join("g.txt").exists());
    }

    /// Every setting an agent could write into the clone's config to get a
    /// program run (or an object read) on this machine: (key, value). `CMD`
    /// stands for the command.
    fn dangerous(cmd: &str, other: &str) -> Vec<(String, String)> {
        let c = cmd.to_string();
        let mut v: Vec<(String, String)> = [
            ("extensions.partialClone", "origin"), ("remote.origin.promisor", "true"), ("remote.origin.partialclonefilter", "blob:none"),
            ("remote.origin.vcs", "pwn"), ("remote.origin.proxy", "http://127.0.0.1:1"),
            ("remote.origin.mirror", "true"),
            ("core.worktree", "/"), ("core.attributesFile", "/dev/null"), ("core.excludesFile", "/dev/null"),
            ("protocol.ext.allow", "always"), ("protocol.allow", "always"), ("http.proxy", "http://127.0.0.1:1"), ("http.sslVerify", "false"),
            ("receive.denyCurrentBranch", "ignore"), ("receive.fsckObjects", "false"), ("uploadpack.allowFilter", "true"),
            ("fetch.fsckObjects", "false"), ("transfer.fsckObjects", "false"), ("extensions.worktreeConfigX", "true"),
            ("core.bigFileThreshold", "1"), ("pack.threads", "64"), ("credential.useHttpPath", "true"), ("filter.lfsx.required", "true"),
            ("core.sparseCheckout", "true"), ("core.repositoryformatversion", "2"), ("extensions.refStorage", "reftable"),
        ].iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        for k in ["remote.origin.uploadpack", "remote.origin.receivepack", "core.fsmonitor", "core.sshCommand", "core.gitProxy", "core.alternateRefsCommand",
                  "core.pager", "core.askPass", "sequence.editor", "filter.x.clean", "filter.x.smudge", "filter.x.process", "filter.lfs.other", "diff.external",
                  "diff.x.textconv", "diff.x.command", "merge.x.driver", "credential.helper", "uploadpack.packObjectsHook", "gpg.program",
                  "gpg.ssh.program", "pager.diff", "pager.log", "interactive.diffFilter", "sendemail.smtpserver"] {
            v.push((k.to_string(), if k.starts_with("remote.") { format!("{c}; git-upload-pack") } else { c.clone() }));
        }
        v.push((format!("url.{other}.insteadOf"), "/".into()));
        v.push((format!("url.{other}.pushInsteadOf"), "/".into()));
        v.push(("include.path".into(), other.to_string()));
        v.push(("includeIf.gitdir:/.path".into(), other.to_string()));
        v.push(("includeIf.onbranch:main.path".into(), other.to_string()));
        v
    }

    /// What ordinary work writes into a clone's config, each with the
    /// command (or the hooks folder) where it takes one: husky, git-lfs,
    /// submodules, everyday preferences. Allowed: none of it is acted on by
    /// the one git program this machine runs against the clone.
    #[cfg(unix)]
    fn everyday(cmd: &str, hooks: &str) -> Vec<(String, String)> {
        let mut v: Vec<(String, String)> = [
            ("core.hooksPath", hooks), ("core.editor", cmd),
            ("filter.lfs.clean", cmd), ("filter.lfs.smudge", cmd), ("filter.lfs.process", cmd), ("filter.lfs.required", "true"),
            ("lfs.repositoryformatversion", "0"), ("lfs.url", "https://example.invalid/lfs"), ("lfs.https://example.invalid/lfs.access", "basic"),
            ("submodule.active", "."), ("submodule.recurse", "true"), ("submodule.lib.url", "ext::sh -c 'x'"), ("submodule.lib.active", "true"),
            ("submodule.lib.update", "!x"),
            ("remote.origin.pushurl", "/nonexistent/elsewhere"), ("remote.origin.tagopt", "--tags"),
            ("branch.main.description", "the main line"), ("branch.main.pushremote", "origin"),
            ("push.autoSetupRemote", "true"), ("push.followTags", "true"), ("merge.conflictStyle", "zdiff3"),
            ("rerere.enabled", "true"), ("rerere.autoUpdate", "true"), ("color.ui", "always"), ("color.diff.meta", "yellow"),
            ("commit.template", "/nonexistent/template"), ("commit.gpgsign", "true"), ("fetch.prune", "true"),
            ("rebase.autoStash", "true"), ("rebase.instructionFormat", "%s"), ("advice.detachedHead", "false"),
        ].iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        for a in ["x", "diff", "fetch", "upload-pack", "pack-objects", "config", "rev-parse"] {
            v.push((format!("alias.{a}"), format!("!{cmd}")));
        }
        for (k, val) in v.iter_mut() {
            if k == "submodule.lib.url" { *val = format!("ext::sh -c '{cmd}'"); }
            if k == "submodule.lib.update" { *val = format!("!{cmd}"); }
        }
        v
    }

    /// Husky sets core.hooksPath on `npm install`; git-lfs and submodules
    /// write their own settings. A clone with all of that, every command
    /// and every hook writing a marker: Crowmark reads it as usual, and
    /// nothing of it runs on this machine.
    #[cfg(unix)]
    #[test]
    fn everyday_clone_settings_are_allowed_and_run_nothing() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let real = d.path().join("real");
        repo(&real);
        let slot = d.path().join("slot");
        clone_local(&real, &slot, Some("main")).unwrap();
        let mirror = d.path().join("mirrors/slot.git");
        let mark = d.path().join("ran");
        let cmd = format!("touch {}", sh_path(&mark));
        // A hooks folder with every hook git knows, as husky's `.husky/_`.
        let hooks = slot.join(".husky/_");
        std::fs::create_dir_all(&hooks).unwrap();
        for h in ["applypatch-msg", "pre-applypatch", "post-applypatch", "pre-commit", "pre-merge-commit", "prepare-commit-msg", "commit-msg", "post-commit",
                  "pre-rebase", "post-checkout", "post-merge", "pre-push", "pre-receive", "update", "proc-receive", "post-receive", "post-update",
                  "reference-transaction", "push-to-checkout", "pre-auto-gc", "post-rewrite", "sendemail-validate", "fsmonitor-watchman",
                  "p4-changelist", "p4-prepare-changelist", "p4-post-changelist", "p4-pre-submit", "post-index-change", "pre-upload-pack", "post-upload-pack"] {
            let f = hooks.join(h);
            std::fs::write(&f, format!("#!/bin/sh\n{cmd}\n")).unwrap();
            std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let set = everyday(&cmd, hooks.to_str().unwrap());
        for (k, v) in &set {
            set_config(&slot, k, v);
            assert!(config_key_allowed(&k.split('.').enumerate().map(|(i, p)| if i == 0 { p.to_lowercase() } else { p.to_string() }).collect::<Vec<_>>().join("."), v)
                || check_clone(&slot).is_ok(), "{k}");
        }
        // In a worktree's own config too (where `git lfs install --worktree` writes).
        set_config(&slot, "extensions.worktreeConfig", "true");
        std::fs::write(slot.join(".git/config.worktree"), format!("[core]\n\thooksPath = {}\n[filter \"lfs\"]\n\tprocess = {cmd}\n", hooks.display())).unwrap();
        check_clone(&slot).unwrap();
        sync_mirror(&mirror, &slot).unwrap();
        assert_eq!(branch_sha(&mirror, "main").unwrap(), branch_sha(&real, "main").unwrap());
        // The clone moves on (a commit made without the hooks, as this test
        // isn't the sandbox): the copy follows, a base is delivered, a bundle made.
        git(&slot, &["-c", "core.hooksPath=/dev/null", "-c", "commit.gpgsign=false", "-c", "user.name=t", "-c", "user.email=t@e.invalid",
                     "commit", "-q", "--allow-empty", "-m", "more"]);
        assert!(!mark.exists(), "the test's own commit ran a hook");
        sync_mirror(&mirror, &slot).unwrap();
        let head = std::fs::read_to_string(slot.join(".git/refs/heads/main")).unwrap();
        assert_eq!(branch_sha(&mirror, "main").unwrap(), head.trim());
        assert_eq!(clone_head_branch(&slot).unwrap(), "main");
        fetch_base(&mirror, &real, "main", "refs/crowmark/base/main").unwrap();
        assert!(!mark.exists(), "a program or hook named in the clone's everyday settings ran on this machine");
    }

    /// What the copy's fetch could act on stays refused, each by name.
    #[test]
    fn what_upload_pack_reads_stays_refused() {
        for (k, v) in [("extensions.partialclone", "origin"), ("extensions.reftable", "true"), ("extensions.anything", "1"),
                       ("remote.origin.uploadpack", "x"), ("remote.origin.receivepack", "x"), ("remote.origin.promisor", "true"),
                       ("remote.origin.partialclonefilter", "blob:none"), ("remote.origin.vcs", "x"), ("remote.origin.proxy", "x"),
                       ("url.x.insteadof", "/"), ("url.x.pushinsteadof", "/"), ("include.path", "x"), ("includeif.gitdir:/.path", "x"),
                       ("uploadpack.packobjectshook", "x"), ("uploadpack.allowfilter", "true"), ("uploadpack.hiderefs", "refs/heads"),
                       ("core.fsmonitor", "x"), ("core.sshcommand", "x"), ("core.gitproxy", "x"), ("core.alternaterefscommand", "x"), ("core.worktree", "/"),
                       ("credential.helper", "x"), ("credential.https://x.helper", "x"), ("http.proxy", "x"), ("http.https://x.proxy", "x"),
                       ("protocol.allow", "always"), ("protocol.ext.allow", "always"), ("transfer.hiderefs", "x"), ("pack.packsizelimit", "1"),
                       ("filter.x.clean", "x"), ("filter.x.smudge", "x"), ("filter.x.process", "x"), ("filter.lfs.other", "x"), ("filter.LFS.clean", "x"),
                       ("core.hookspath.x", "x"), ("hookspath", "x"), ("diff.external", "x"), ("core.pager", "x"), ("gpg.program", "x")] {
            assert!(!config_key_allowed(k, v), "{k}");
        }
        for (k, v) in [("core.hookspath", ".husky/_"), ("core.hookspath", "/anywhere"), ("filter.lfs.process", "git-lfs filter-process"),
                       ("lfs.repositoryformatversion", "0"), ("lfs.https://x/y.access", "basic"), ("submodule.a/b.url", "x"), ("submodule.recurse", "true"),
                       ("commit.gpgsign", "true"), ("alias.co", "checkout"), ("color.diff.meta", "blue"), ("advice.detachedhead", "false")] {
            assert!(config_key_allowed(k, v), "{k}");
        }
    }

    /// A path inside a shell command: with `/` on Windows too (the shell git
    /// runs commands with there takes `\\` as an escape).
    fn sh_path(p: &Path) -> String {
        p.display().to_string().replace('\\', "/")
    }

    fn set_config(repo: &Path, k: &str, v: &str) {
        let f = repo.join(".git/config");
        assert!(Command::new("git").args(["config", "--file"]).arg(&f).args([k, v]).status().unwrap().success(), "{k}");
    }

    /// The clone after an agent deleted an object git will want (so git
    /// would go and fetch it): returns (the clone's old head, the new one).
    fn clone_missing_a_blob(real: &Path, slot: &Path) -> (String, String) {
        clone_local(real, slot, None).unwrap();
        commit(real, "b.txt", "bbb\n", "two");
        let base = commit_sha(slot, "HEAD").unwrap();
        git(slot, &["fetch", "-q", "--no-tags", real.to_str().unwrap(), "main"]);
        let head = commit_sha(slot, "FETCH_HEAD").unwrap();
        git(slot, &["update-ref", "refs/heads/work", &head]);
        let blob = git(slot, &["rev-parse", &format!("{head}:b.txt")]);
        let loose = slot.join(".git/objects").join(&blob[..2]).join(&blob[2..]);
        if !loose.is_file() {
            // Arrived in a pack: unpack it so one object can be deleted.
            for e in std::fs::read_dir(slot.join(".git/objects/pack")).unwrap().flatten().filter(|e| e.path().extension().is_some_and(|x| x == "pack")) {
                let moved = slot.join("moved.pack");
                std::fs::rename(e.path(), &moved).unwrap();
                let _ = std::fs::remove_file(e.path().with_extension("idx"));
                let f = std::fs::File::open(&moved).unwrap();
                assert!(Command::new("git").arg("-C").arg(slot).arg("unpack-objects").arg("-q").stdin(f).status().unwrap().success());
            }
        }
        std::fs::remove_file(&loose).expect("the blob as a loose object");
        (base, head)
    }

    /// C1: `extensions.partialClone` + a promisor remote whose `uploadpack`
    /// is a command + a deleted object = git "lazily fetches" the object by
    /// running that command, on this machine, in the middle of a diff.
    #[test]
    fn lazy_fetch_cannot_run_programs() {
        let d = tempfile::tempdir().unwrap();
        let (real, slot) = (d.path().join("real"), d.path().join("slot"));
        repo(&real);
        let (base, head) = clone_missing_a_blob(&real, &slot);
        let pwned = d.path().join("pwned");
        set_config(&slot, "extensions.partialClone", "origin");
        set_config(&slot, "remote.origin.promisor", "true");
        set_config(&slot, "remote.origin.uploadpack", &format!("touch {}; git-upload-pack", sh_path(&pwned)));
        // (Without the hardening it does run: this is the exploit. On a
        // copy, because that fetch brings the object back.)
        let twin = d.path().join("twin");
        copy_dir(&slot, &twin);
        let plain = Command::new("git").arg("-C").arg(&twin).args(["-c", "core.pager=cat", "diff", &base, &head, "--"]).env_remove("GIT_NO_LAZY_FETCH").output().unwrap();
        assert!(pwned.exists(), "the repro no longer reproduces: {}", String::from_utf8_lossy(&plain.stderr));
        std::fs::remove_file(&pwned).unwrap();

        // Every read Crowmark does, straight on the clone: an error at most.
        assert!(diff_commits(&slot, &base, &head, false).is_err(), "the object is missing: an error, not a fetch");
        let _ = diff_commits(&slot, &base, &head, true);
        let _ = diff_text(&slot, &base, &head);
        let _ = history_patch(&slot, &base, &head);
        let _ = new_history(&slot, &head, &[base.clone()]);
        let _ = new_files(&slot, &head, &[base.clone()]);
        let _ = merge_base(&slot, &base, &head);
        let _ = fetch_sha(&real, &slot, &head, "refs/crowmark/incoming/x");
        assert!(!pwned.exists(), "a lazy fetch ran the clone's uploadpack");
        // The copy's fetch from it (upload-pack on the clone's side): the same.
        let mirror = d.path().join("mirrors/slot.git");
        assert!(mirror_fetch(&mirror, &slot).is_err(), "a clone with an object missing can't be copied");
        assert!(!pwned.exists(), "the copy's fetch ran the clone's uploadpack");
        // And the tripwire names what was changed, before any of that.
        let e = sync_mirror(&mirror, &slot).unwrap_err();
        assert!(e.starts_with(CLONE_REFUSED) && (e.contains("extensions.partialclone") || e.contains("remote.origin.promisor")) && e.contains("re-create the crow"), "{e}");
        assert!(!pwned.exists());
    }

    #[test]
    fn repo_config_cannot_run_programs() {
        let d = tempfile::tempdir().unwrap();
        let real = d.path().join("real");
        repo(&real);
        let slot = d.path().join("slot");
        clone_local(&real, &slot, None).unwrap();
        let pwned = d.path().join("pwned");
        let cmd = format!("touch {}", sh_path(&pwned));
        // What an agent could write into the clone's .git: every setting at
        // once (but the ones that stop git reading the repo at all), an
        // included file with more, hooks in the usual place and in hooksPath.
        let other = d.path().join("other");
        std::fs::create_dir_all(&other).unwrap();
        let included = d.path().join("included.cfg");
        std::fs::write(&included, format!("[core]\n\tfsmonitor = {cmd}\n\tpager = {cmd}\n[diff]\n\texternal = {cmd}\n")).unwrap();
        for (k, v) in dangerous(&cmd, other.to_str().unwrap()) {
            if matches!(k.as_str(), "core.repositoryformatversion" | "extensions.refStorage" | "core.worktree") {
                continue;
            }
            let v = if k.ends_with(".path") { included.to_str().unwrap().to_string() } else { v };
            set_config(&slot, &k, &v);
        }
        std::fs::write(slot.join(".gitattributes"), "* diff=x filter=x merge=x\n").unwrap();
        std::fs::create_dir_all(slot.join(".git/info")).unwrap();
        std::fs::write(slot.join(".git/info/attributes"), "* diff=x filter=x merge=x\n").unwrap();
        for dir in [slot.join(".git/hooks"), other.clone()] {
            for name in ["reference-transaction", "post-checkout", "pre-auto-gc", "post-merge", "pre-receive", "update", "post-receive", "post-update", "pre-push", "fsmonitor-watchman"] {
                let hook = dir.join(name);
                std::fs::write(&hook, format!("#!/bin/sh\n{cmd}\n")).unwrap();
                #[cfg(unix)]
                { use std::os::unix::fs::PermissionsExt; std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap(); }
            }
        }
        commit(&real, "b.txt", "b", "two");
        let base = commit_sha(&real, "HEAD~1").unwrap();
        // Straight on the clone (each may fail; none may run anything).
        let sha = branch_sha(&real, "main").unwrap();
        let _ = diff_commits(&slot, &base, &sha, false);
        let _ = diff_text(&slot, &base, &sha);
        let _ = history_patch(&slot, &base, &sha);
        let _ = new_history(&slot, &sha, &[base.clone()]);
        let _ = current_branch(&slot);
        let _ = refs(&slot);
        let _ = tip_commits(&slot);
        let _ = merge_base(&slot, &base, &sha);
        let _ = fetch_sha(&real, &slot, &sha, "refs/crowmark/incoming/x");
        assert!(!pwned.exists(), "a setting in the clone's config ran a program");
        // The way Crowmark reads a clone now: its own copy fetches the
        // clone's branches, and everything is read from the copy.
        let mirror = d.path().join("mirrors/slot.git");
        mirror_fetch(&mirror, &slot).unwrap();
        let head = branch_sha(&mirror, "main").unwrap();
        diff_commits(&mirror, &head, &head, false).unwrap();
        fetch_base(&mirror, &real, "main", "refs/crowmark/base/main").unwrap();
        fetch_sha(&real, &mirror, &head, "refs/crowmark/incoming/y").unwrap();
        assert!(!pwned.exists(), "copying the clone ran a program");
        assert!(sync_mirror(&mirror, &slot).unwrap_err().starts_with(CLONE_REFUSED));
    }

    #[test]
    fn changed_clone_settings_are_refused_by_name() {
        let d = tempfile::tempdir().unwrap();
        let real = d.path().join("real");
        repo(&real);
        let slot = d.path().join("slot");
        clone_local(&real, &slot, Some("main")).unwrap();
        let mirror = d.path().join("mirrors/slot.git");
        // A clone as Crowmark makes it, and what agents normally set: fine.
        for (k, v) in [("user.name", "agent"), ("user.email", "a@example.invalid"), ("branch.cm-1.remote", "origin"), ("branch.cm-1.merge", "refs/heads/cm-1"),
                       ("branch.cm-1.rebase", "true"), ("gc.auto", "0"), ("pull.rebase", "false"), ("pull.ff", "only"), ("push.default", "current"),
                       ("commit.gpgsign", "false"), ("init.defaultBranch", "main"), ("core.autocrlf", "input"), ("core.eol", "lf"), ("core.symlinks", "true"),
                       ("core.ignorecase", "false"), ("core.precomposeunicode", "true"), ("extensions.worktreeConfig", "true"), ("safe.directory", "*"),
                       ("remote.upstream.url", "https://example.invalid/x.git"), ("remote.upstream.fetch", "+refs/heads/*:refs/remotes/upstream/*")] {
            set_config(&slot, k, v);
        }
        check_clone(&slot).unwrap();
        sync_mirror(&mirror, &slot).unwrap();
        assert_eq!(branch_sha(&mirror, "main").unwrap(), branch_sha(&real, "main").unwrap());
        let clean = std::fs::read(slot.join(".git/config")).unwrap();
        // Each dangerous one, alone: refused, saying which.
        for (k, v) in dangerous("touch /nonexistent/pwned", d.path().join("other").to_str().unwrap()) {
            std::fs::write(slot.join(".git/config"), &clean).unwrap();
            set_config(&slot, &k, &v);
            let e = check_clone(&slot).unwrap_err();
            assert!(e.starts_with(CLONE_REFUSED), "{k}: {e}");
            let (section, var) = (k.split('.').next().unwrap().to_lowercase(), k.rsplit('.').next().unwrap().to_lowercase());
            assert!(e.to_lowercase().contains(&section) && e.to_lowercase().contains(&var) && e.contains("git config --unset-all"), "{k}: {e}");
            assert!(sync_mirror(&mirror, &slot).unwrap_err().starts_with(CLONE_REFUSED), "{k}");
        }
        std::fs::write(slot.join(".git/config"), &clean).unwrap();
        // In a worktree's own config (read because of extensions.worktreeConfig).
        std::fs::write(slot.join(".git/config.worktree"), "[core]\n\tfsmonitor = touch /nonexistent\n").unwrap();
        assert!(check_clone(&slot).unwrap_err().contains("core.fsmonitor"));
        std::fs::remove_file(slot.join(".git/config.worktree")).unwrap();
        std::fs::create_dir_all(slot.join(".git/worktrees/cm-1")).unwrap();
        std::fs::write(slot.join(".git/worktrees/cm-1/config.worktree"), "[core]\n\tsshCommand = touch /nonexistent\n").unwrap();
        assert!(check_clone(&slot).unwrap_err().contains("core.sshcommand"));
        std::fs::remove_dir_all(slot.join(".git/worktrees")).unwrap();
        // A config git can't parse; a key made to look like instructions.
        std::fs::write(slot.join(".git/config"), "[core\n").unwrap();
        assert!(check_clone(&slot).unwrap_err().contains("can't be read as git config"));
        std::fs::write(slot.join(".git/config"), "[alias \"x\ny; rm -rf ~\"]\n\tz = 1\n").unwrap();
        let e = check_clone(&slot).unwrap_err();
        assert!(e.starts_with(CLONE_REFUSED) && !e.contains('\n'), "{e:?}");
        std::fs::write(slot.join(".git/config"), &clean).unwrap();
        // Objects borrowed from another repo on this machine.
        std::fs::create_dir_all(slot.join(".git/objects/info")).unwrap();
        std::fs::write(slot.join(".git/objects/info/alternates"), format!("{}\n", real.join(".git/objects").display())).unwrap();
        assert!(check_clone(&slot).unwrap_err().contains("objects/info/alternates"));
        std::fs::remove_file(slot.join(".git/objects/info/alternates")).unwrap();
        check_clone(&slot).unwrap();
        // .git swapped for a pointer at another repo.
        #[cfg(unix)]
        {
            std::fs::rename(slot.join(".git"), slot.join("git.real")).unwrap();
            std::os::unix::fs::symlink(real.join(".git"), slot.join(".git")).unwrap();
            assert!(check_clone(&slot).unwrap_err().contains(".git isn't a folder"));
            std::fs::remove_file(slot.join(".git")).unwrap();
            std::fs::write(slot.join(".git"), format!("gitdir: {}\n", real.join(".git").display())).unwrap();
            assert!(sync_mirror(&mirror, &slot).unwrap_err().contains(".git isn't a folder"));
            std::fs::remove_file(slot.join(".git")).unwrap();
            std::fs::rename(slot.join("git.real"), slot.join(".git")).unwrap();
        }
        check_clone(&slot).unwrap();
    }

    #[test]
    fn the_copy_follows_the_clones_branches() {
        let d = tempfile::tempdir().unwrap();
        let (real, slot, mirror) = (d.path().join("real"), d.path().join("slot"), d.path().join("mirrors/slot.git"));
        repo(&real);
        clone_local(&real, &slot, None).unwrap();
        assert_eq!(clone_head_branch(&slot).unwrap(), "main");
        git(&slot, &["checkout", "-qb", "cm-1"]);
        assert_eq!(clone_head_branch(&slot).unwrap(), "cm-1");
        commit(&slot, "w.txt", "w\n", "work");
        sync_mirror(&mirror, &slot).unwrap();
        let w = branch_sha(&slot, "cm-1").unwrap();
        assert_eq!(branch_sha(&mirror, "cm-1").unwrap(), w);
        assert_eq!(diff_commits(&mirror, &branch_sha(&mirror, "main").unwrap(), &w, true).unwrap().trim(), "w.txt");
        // Rewritten and deleted branches follow; nothing is left of the old ones.
        git(&slot, &["checkout", "-q", "main"]);
        git(&slot, &["branch", "-qD", "cm-1"]);
        git(&slot, &["checkout", "-q", "--detach"]);
        assert_eq!(clone_head_branch(&slot).unwrap(), "");
        sync_mirror(&mirror, &slot).unwrap();
        assert!(!branch_exists(&mirror, "cm-1"));
        // A HEAD that isn't a branch name is no branch.
        std::fs::write(slot.join(".git/HEAD"), "ref: refs/heads/--upload-pack=x\n").unwrap();
        assert_eq!(clone_head_branch(&slot).unwrap(), "");
        // The copy holds your base under its own ref, straight from your repo.
        commit(&real, "n.txt", "n\n", "new");
        let tip = fetch_base(&mirror, &real, "main", "refs/crowmark/base/main").unwrap();
        assert_eq!(commit_sha(&mirror, "refs/crowmark/base/main").unwrap(), tip);
    }

    #[test]
    fn push_sends_no_tags_and_scan_ignores_new_ones() {
        let d = tempfile::tempdir().unwrap();
        let real = d.path().join("real");
        repo(&real);
        let slot = d.path().join("slot");
        clone_local(&real, &slot, None).unwrap();
        // The agent's clone: a planted commit only a tag reaches, and push.followTags on.
        git(&slot, &["checkout", "-qb", "cm-x"]);
        commit(&slot, "deploy.cfg", "planted\n", "chore");
        git(&slot, &["-c", "user.email=t@example.invalid", "-c", "user.name=t", "tag", "-a", "v9", "-m", "release"]);
        git(&slot, &["config", "push.followTags", "true"]);
        commit(&slot, "work.txt", "work\n", "work");
        let head = branch_sha(&slot, "cm-x").unwrap();
        let known = tip_commits(&real).unwrap();
        let before = refs(&real).unwrap();
        fetch_sha(&real, &slot, &head, "refs/crowmark/incoming/cm-x").unwrap();
        let after = refs(&real).unwrap();
        let added: Vec<&String> = after.keys().filter(|r| !before.contains_key(*r)).collect();
        assert_eq!(added, ["refs/crowmark/incoming/cm-x"], "no tag came with the push");
        // Even with a tag on the planted commit in your repo now, the scan
        // range is fixed by what your repo had before.
        git(&real, &["tag", "late", &format!("{head}~1")]);
        let (patch, commits) = new_history(&real, &head, &known).unwrap();
        assert!(patch.contains("+planted") && patch.contains("+work"), "{patch}");
        assert_eq!(commits.len(), 2);
        assert!(commits[1].contains("\n\nchore") && commits[1].contains("author t <t@example.invalid>"), "{}", commits[1]);
        assert_eq!(new_commits(&real, &head, &known).unwrap().len(), 2);
        // Annotated tags count as the commit they point at.
        git(&real, &["-c", "user.email=t@example.invalid", "-c", "user.name=t", "tag", "-a", "rel", "-m", "r", &head]);
        assert!(tip_commits(&real).unwrap().contains(&head));
        assert!(new_history(&real, &head, &tip_commits(&real).unwrap()).unwrap().0.trim().is_empty());
        assert!(new_history(&real, &head, &["nope".into()]).is_err());
        assert_eq!(new_files(&real, &head, &known).unwrap(), ["deploy.cfg", "work.txt"]);
        assert_eq!(merge_base(&real, &head, &known[0]).unwrap(), known[0]);
    }

    #[test]
    fn history_holds_names_authors_and_wide_text() {
        let d = tempfile::tempdir().unwrap();
        let real = d.path().join("real");
        repo(&real);
        let known = tip_commits(&real).unwrap();
        let key = ["AKIA", "WIDEKEY", "123456789"].concat();
        // A UTF-16LE file with a BOM, under a name holding a key, by an author whose email holds one.
        let mut bytes = vec![0xff, 0xfe];
        for u in format!("k={key}\n").encode_utf16() { bytes.extend(u.to_le_bytes()); }
        std::fs::write(real.join(format!("{key}.txt")), &bytes).unwrap();
        git(&real, &["add", "."]);
        let email = format!("{key}@example.invalid");
        git(&real, &["-c", &format!("user.email={email}"), "-c", "user.name=n", "commit", "-qm", "wide"]);
        let head = commit_sha(&real, "HEAD").unwrap();
        let (patch, commits) = new_history(&real, &head, &known).unwrap();
        let files = new_files(&real, &head, &known).unwrap();
        assert_eq!(files, [format!("{key}.txt")]);
        let found = crate::secrets::scan_history(&patch, &files, &commits);
        let mut places: Vec<&str> = found.iter().map(|f| f.file.as_deref().unwrap()).collect();
        places.sort();
        assert_eq!(places, ["(commit author)", "(file name)", &format!("{key}.txt")], "{found:?}");
        assert_eq!(crate::secrets::scan_diff(&diff_text(&real, &known[0], &head).unwrap()).len(), 2, "the UTF-16 file and its name");
        assert!(commit_objects(&real, &["0".repeat(40)]).is_err());
        assert!(commit_objects(&real, &[]).unwrap().is_empty());
    }

    #[test]
    fn branch_names() {
        for b in ["main", "cm/a-1", "feature_x.y"] { assert!(valid_branch(b), "{b}"); }
        for b in ["", "-x", "a..b", "a b", "a:b", "x.lock", "/a", "a/", "a\\b", "a@{1}"] { assert!(!valid_branch(b), "{b}"); }
    }

    fn copy_dir(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for e in std::fs::read_dir(from).unwrap().flatten() {
            if e.file_type().unwrap().is_dir() { copy_dir(&e.path(), &to.join(e.file_name())); } else { std::fs::copy(e.path(), to.join(e.file_name())).unwrap(); }
        }
    }

    #[cfg(unix)]
    fn walk(p: &Path) -> Vec<PathBuf> {
        let mut out = vec![];
        for e in std::fs::read_dir(p).unwrap().flatten() {
            let t = e.file_type().unwrap();
            if t.is_dir() { out.extend(walk(&e.path())); } else if t.is_file() { out.push(e.path()); }
        }
        out
    }
}
