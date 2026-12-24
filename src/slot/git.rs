//! Every git call Crowmark makes on your machine goes through here.
//!
//! The crows' clones live in the sandbox's mount, so an agent can write
//! their `.git/config`, hooks and attributes. Git reads those, and some
//! settings run programs (hooks, fsmonitor, filters, diff drivers). So on the
//! host Crowmark only reads commits and refs, never a worktree (no checkout,
//! status or worktree diff: those run inside the sandbox, see `ops`), and
//! every call carries `HARDEN`, which switches off the settings that run
//! programs for the commands used here.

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
    ] {
        c.arg("-c").arg(kv);
    }
    // Replace refs (which an agent can write) don't change what a commit is.
    c.env("GIT_NO_REPLACE_OBJECTS", "1");
    c.env("GIT_TERMINAL_PROMPT", "0").env("GIT_PAGER", "cat").env_remove("GIT_DIR").env_remove("GIT_WORK_TREE");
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

fn need_repo(p: &Path, what: &str) -> Result<(), String> {
    if is_git_repo(p) { Ok(()) } else { Err(format!("{what}: {}", p.display())) }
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

/// Bring `branch` from `source` (your repo) into the crow's clone `repo`, and
/// return the commit it's at in your repo. The clone's own branch of that
/// name is moved too unless it's checked out there (then only the objects
/// come over: moving a checkout is the sandbox's job). Never rewrites it.
pub fn fetch_branch(repo: &Path, source: &Path, branch: &str) -> Result<String, String> {
    need_repo(repo, "Not a git repository")?;
    need_repo(source, "Source is not a git repository")?;
    need_branch(branch)?;
    let sha = branch_sha(source, branch)?;
    let s = source.to_string_lossy().to_string();
    let spec = if current_branch(repo)? == branch { format!("refs/heads/{branch}") } else { format!("refs/heads/{branch}:refs/heads/{branch}") };
    git_c(repo, &["fetch", "--quiet", "--no-tags", "--", &s, &spec])?;
    Ok(sha)
}

/// Bring commit `sha` (and its history) from the crow's clone `src` into
/// `repo` (your repo) as `dest_ref`; any existing value is replaced.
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
        let sha = fetch_branch(&slot, &real, "main").unwrap();
        assert_eq!(sha, branch_sha(&real, "main").unwrap());
        assert_eq!(commit_sha(&slot, "HEAD").unwrap(), before, "checkout untouched");
        assert!(commit_sha(&slot, &sha).is_ok(), "objects arrived");
        // A branch that isn't checked out there moves.
        git(&real, &["branch", "side"]);
        fetch_branch(&slot, &real, "side").unwrap();
        assert_eq!(branch_sha(&slot, "side").unwrap(), sha);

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

    #[test]
    fn repo_config_cannot_run_programs() {
        let d = tempfile::tempdir().unwrap();
        let real = d.path().join("real");
        repo(&real);
        let slot = d.path().join("slot");
        clone_local(&real, &slot, None).unwrap();
        let pwned = d.path().join("pwned");
        let cmd = format!("touch {}", pwned.display());
        // What an agent could write into the clone's .git.
        for (k, v) in [("core.fsmonitor", cmd.as_str()), ("diff.external", cmd.as_str()), ("core.alternateRefsCommand", cmd.as_str()),
                       ("core.pager", cmd.as_str()), ("diff.x.textconv", cmd.as_str()), ("diff.x.command", cmd.as_str())] {
            Command::new("git").arg("-C").arg(&slot).args(["config", k, v]).status().unwrap();
        }
        std::fs::write(slot.join(".gitattributes"), "* diff=x\n").unwrap();
        let hook = slot.join(".git/hooks/reference-transaction");
        std::fs::write(&hook, format!("#!/bin/sh\n{cmd}\n")).unwrap();
        #[cfg(unix)]
        { use std::os::unix::fs::PermissionsExt; std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap(); }
        commit(&real, "b.txt", "b", "two");
        let sha = fetch_branch(&slot, &real, "main").unwrap();
        let base = commit_sha(&slot, "HEAD").unwrap();
        diff_commits(&slot, &base, &sha, false).unwrap();
        history_patch(&slot, &base, &sha).unwrap();
        current_branch(&slot).unwrap();
        fetch_sha(&real, &slot, &sha, "refs/crowmark/incoming/x").unwrap();
        assert!(!pwned.exists(), "a setting in the clone's config ran a program");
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
