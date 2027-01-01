//! What Crowmark does in a crow: create it (clones + sandbox), add a
//! repo to it, worktrees per card, pull, and push a card's branch.
//! Plain functions (blocking); the server calls them from worker threads.

use std::path::{Path, PathBuf};

use super::config::{ProjectSpec, SlotConfig};
use super::paths::{crow_dir, mirror_dir, sandbox_name, sanitize_ref, tasks_dir, worktree_dir, CONFIG_FILENAME};
use super::{env, git, hooks, sbx};

fn project<'a>(cfg: &'a SlotConfig, root: &Path, name: &str) -> Result<&'a ProjectSpec, String> {
    cfg.project(name).ok_or_else(|| format!("project {name:?} not found in {}", root.join(CONFIG_FILENAME).display()))
}

/// The crow's clone of a project.
pub fn repo(root: &Path, crow: u32, project: &str) -> PathBuf {
    crow_dir(root, crow).join(project)
}

/// This machine's copy of the crow's clone of a project (a bare repo
/// outside the shared folder), brought up to date with the clone's
/// branches. Everything read about the clone's commits on this machine is
/// read from it (`git::sync_mirror`); a clone whose git settings were
/// changed is refused here.
pub fn mirror(root: &Path, crow: u32, project: &str) -> Result<PathBuf, String> {
    let m = mirror_dir(root, crow, project);
    if let Some(p) = m.parent() {
        crate::private::dir(p)?;
    }
    git::sync_mirror(&m, &repo(root, crow, project))?;
    Ok(m)
}

/// Runs a shell script in the crow's folder and returns its stdout. In real
/// use that's inside a sandbox of the crow (`sandbox_shell`): anything that
/// checks files out or reads a worktree runs there, never on your machine.
pub type Shell<'a> = &'a dyn Fn(&str) -> Result<String, String>;

pub fn sandbox_shell(name: String) -> impl Fn(&str) -> Result<String, String> {
    move |script: &str| {
        let (o, cut) = sbx::exec_capped(&name, script, git::MAX_OUTPUT, false)?;
        if cut {
            return Err(format!("in sandbox {name}: more than {} MB of output", git::MAX_OUTPUT / (1024 * 1024)));
        }
        if o.status.success() {
            Ok(String::from_utf8_lossy(&o.stdout).to_string())
        } else {
            let mut e = String::from_utf8_lossy(&o.stderr).trim().to_string();
            if e.is_empty() { e = String::from_utf8_lossy(&o.stdout).trim().to_string(); }
            Err(format!("in sandbox {name}: {e}"))
        }
    }
}

fn q(s: &str) -> String {
    sbx::shell_quote(s)
}

fn tree_rel(name: &str) -> String {
    format!("trees/{}", sanitize_ref(name))
}

fn exists_no_follow(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok()
}

/// Give the crow's clone your repo's `branch` as it is now, and return its
/// commit. Git never fetches in the clone on this machine (the clone's
/// config would choose the source: `url.<x>.insteadOf` can point your
/// repo's path at any other repo here). Your repo writes a bundle file
/// (with your config) into the crow's folder, and the sandbox fetches from
/// that file. `copy` is this machine's copy of the clone, just synced: what
/// the clone's branches already reach isn't sent again.
pub fn deliver(root: &Path, crow: u32, proj: &ProjectSpec, branch: &str, copy: &Path, sh: Shell) -> Result<String, String> {
    let sha = git::branch_sha(&proj.path, branch)?;
    // Already there (the usual case when your repo hasn't moved): one of
    // the clone's branches, as the copy has them, reaches it.
    if git::on_a_branch(copy, &sha) {
        return Ok(sha);
    }
    let heads: Vec<String> = git::refs(copy)?.into_iter().filter(|(r, _)| r.starts_with("refs/heads/")).map(|(_, o)| o).take(256).collect();
    let have = git::known_commits(&proj.path, &heads);
    let mut b = [0u8; 12];
    getrandom::getrandom(&mut b).map_err(|e| e.to_string())?;
    // A name nobody can guess (so nothing is waiting there), in the crow's own folder.
    let name = format!(".crowmark-base-{}.bundle", hex::encode(b));
    let file = crow_dir(root, crow).join(&name);
    let made = git::bundle_branch(&proj.path, branch, &have, &file).or_else(|_| git::bundle_branch(&proj.path, branch, &[], &file));
    let res = made.and_then(|sha| {
        sh(&format!("cd {} && git fetch --quiet --no-tags {} {}", q(&proj.name), q(&format!("../{name}")), q(&format!("refs/heads/{branch}"))))?;
        Ok(sha)
    });
    if std::fs::symlink_metadata(&file).is_ok() {
        let _ = std::fs::remove_file(&file);
    }
    res
}

/// A worktree on a new branch `name`, starting from `base` freshly fetched
/// from your repo (so every plan starts from the latest base). Returns the
/// worktree and the commit its branch is at.
pub fn add_tree(root: &Path, cfg: &SlotConfig, crow: u32, project_name: &str, base: &str, name: &str, sh: Shell) -> Result<(PathBuf, String), String> {
    add_tree_from(root, cfg, crow, project_name, base, name, sh).map(|(wt, sha, _)| (wt, sha))
}

/// `add_tree`, also saying whether the branch was made just now from your
/// base's tip (then that tip is where its changes are measured from).
pub fn add_tree_from(root: &Path, cfg: &SlotConfig, crow: u32, project_name: &str, base: &str, name: &str, sh: Shell) -> Result<(PathBuf, String, bool), String> {
    let proj = project(cfg, root, project_name)?;
    let repo = repo(root, crow, &proj.name);
    if !git::is_git_repo(&repo) {
        return Err(format!("no clone of {:?} at {}", proj.name, repo.display()));
    }
    if !git::valid_branch(name) {
        return Err(format!("not a usable branch name: {name:?}"));
    }
    let wt = worktree_dir(root, crow, name);
    let existing = std::fs::symlink_metadata(&wt).ok();
    // One sync of the copy for all of it (each is a fetch from the clone).
    let copy = mirror(root, crow, &proj.name)?;
    let had_branch = git::branch_exists(&copy, name);
    if existing.as_ref().is_some_and(|m| m.is_dir()) && had_branch {
        // Made already (an earlier attempt at the same card): use it.
        return Ok((wt.clone(), git::branch_sha(&copy, name)?, false));
    }
    if existing.is_some() {
        return Err(format!("worktree {} already exists", wt.display()));
    }
    let to = format!("../{}", tree_rel(name));
    let reuse = format!("cd {} && git worktree prune && git worktree add --quiet {} {}", q(&proj.name), q(&to), q(name));
    let appeared = |e: String| -> Result<(PathBuf, String, bool), String> {
        // The branch appeared meanwhile: carry on from it.
        let copy = mirror(root, crow, &proj.name)?;
        if !git::branch_exists(&copy, name) || exists_no_follow(&wt) {
            return Err(e);
        }
        sh(&reuse)?;
        Ok((wt.clone(), git::branch_sha(&copy, name)?, false))
    };
    let made = if had_branch {
        // The card was planned before (moved back to todo): carry on from its branch.
        sh(&reuse)?;
        (wt.clone(), git::branch_sha(&copy, name)?, false)
    } else {
        let sha = deliver(root, crow, proj, base, &copy, sh).map_err(|e| format!("could not fetch {base:?} from {}: {e}", proj.path.display()))?;
        match sh(&format!("cd {} && git worktree prune && git worktree add --quiet -b {} {} {}", q(&proj.name), q(name), q(&to), q(&sha))) {
            // A new branch at your base's tip: no need to read it back.
            Ok(_) => (wt.clone(), sha, true),
            Err(e) => appeared(e)?,
        }
    };
    if !wt.is_dir() {
        return Err(format!("the worktree didn't appear at {}", wt.display()));
    }
    Ok(made)
}

/// What a card's changes are measured from: where its branch forks from
/// `base` as your repo has it now. Not simply where the branch was when
/// the card was planned: commits already on the branch then (planted
/// before planning) are the card's changes too. A fork point your repo
/// doesn't know (the clone's history can be faked) counts as no fork
/// point: then the base's tip, so every file that differs shows.
///
/// With a shell, the clone is given that base's tip when it's what comes
/// back and the branch doesn't hold it (so the sandbox can diff against it).
pub fn diff_base(root: &Path, cfg: &SlotConfig, crow: u32, project_name: &str, base: &str, branch: &str, sh: Option<Shell>) -> Result<String, String> {
    let proj = project(cfg, root, project_name)?;
    let copy = mirror(root, crow, &proj.name)?;
    let head = git::branch_sha(&copy, branch)?;
    // Your base, read from your repo into the copy (not through the clone).
    let tip = git::fetch_base(&copy, &proj.path, base, &base_ref_name(base)).map_err(|e| format!("could not fetch {base:?} from {}: {e}", proj.path.display()))?;
    Ok(match git::merge_base(&copy, &head, &tip) {
        Ok(mb) if git::is_ancestor(&proj.path, &mb, &tip) => mb,
        _ => {
            if let Some(sh) = sh.filter(|_| !git::is_ancestor(&copy, &tip, &head)) {
                let _ = deliver(root, crow, proj, base, &copy, sh);
            }
            tip
        }
    })
}

/// Where the copy keeps your repo's `base` branch.
fn base_ref_name(base: &str) -> String {
    format!("refs/crowmark/base/{base}")
}

/// A detached worktree `name` at `sha` (the reviewer's), replacing any old one.
pub fn add_detached(root: &Path, crow: u32, project_name: &str, name: &str, sha: &str, sh: Shell) -> Result<PathBuf, String> {
    remove_tree(root, crow, project_name, name, Some(sh))?;
    let to = format!("../{}", tree_rel(name));
    sh(&format!("cd {} && git worktree prune && git worktree add --quiet --detach {} {}", q(project_name), q(&to), q(sha)))?;
    Ok(worktree_dir(root, crow, name))
}

/// Remove a card's worktree (its branch stays). Git's bookkeeping is done in
/// the sandbox when there is one; the folder goes either way.
pub fn remove_tree(root: &Path, crow: u32, project_name: &str, name: &str, sh: Option<Shell>) -> Result<(), String> {
    let wt = worktree_dir(root, crow, name);
    if !exists_no_follow(&wt) {
        return Ok(());
    }
    if let Some(sh) = sh {
        let _ = sh(&format!("cd {} && git worktree remove --force {}; git worktree prune", q(project_name), q(&format!("../{}", tree_rel(name)))));
    }
    match std::fs::symlink_metadata(&wt) {
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(&wt).map_err(|e| format!("remove {}: {e}", wt.display())),
        Ok(_) => std::fs::remove_file(&wt).map_err(|e| format!("remove {}: {e}", wt.display())),
        Err(_) => Ok(()),
    }
}

/// What a worktree holds against `base`, read inside the sandbox (so it
/// includes uncommitted work): the diff, the changed and new files, and how
/// many files are uncommitted.
pub struct TreeChanges {
    pub diff: String,
    pub files: Vec<String>,
    pub dirty: usize,
}

pub fn tree_changes(name: &str, base: &str, sh: Shell) -> Result<TreeChanges, String> {
    if base.starts_with('-') {
        return Err("bad base".into());
    }
    let split = "printf '\\n\\001crowmark\\001\\n'";
    // Files the session made and hasn't added are uncommitted work too: each
    // as a new file. Read by the sandbox's git, inside the sandbox (never by
    // this machine's); a link is shown as a link (its target's name), not
    // followed. Bounded: an unignored build folder can't flood the answer.
    let new = "{ git ls-files --others --exclude-standard -z | xargs -0 -r -n1 sh -c 'git diff --no-index --no-ext-diff --no-textconv --no-color -- /dev/null \"$0\"; :' | head -c 2000000 || :; }";
    let out = sh(&format!(
        "cd {t} && git diff --no-ext-diff --no-textconv --no-color {b} -- && {new} && {split} && git diff --name-only {b} -- && git ls-files --others --exclude-standard && {split} && git status --porcelain",
        t = q(&tree_rel(name)), b = q(base)))?;
    let parts: Vec<&str> = out.split("\n\u{1}crowmark\u{1}\n").collect();
    if parts.len() != 3 {
        return Err("couldn't read the worktree's changes".into());
    }
    let mut files: Vec<String> = parts[1].lines().filter(|l| !l.is_empty()).map(str::to_string).collect();
    files.sort();
    files.dedup();
    Ok(TreeChanges { diff: parts[0].to_string(), files, dirty: parts[2].lines().filter(|l| !l.trim().is_empty()).count() })
}

/// Fast-forward the crow's clone (its checked-out branch) from your repo.
pub fn pull(root: &Path, cfg: &SlotConfig, crow: u32, project_name: &str, sh: Shell) -> Result<String, String> {
    let proj = project(cfg, root, project_name)?;
    let repo = repo(root, crow, &proj.name);
    let copy = mirror(root, crow, &proj.name)?;
    let branch = git::clone_head_branch(&repo)?;
    if branch.is_empty() {
        return Err(format!("{} is on a detached HEAD; check out a branch first", repo.display()));
    }
    let before = git::branch_sha(&copy, &branch)?;
    let sha = git::fetch_base(&copy, &proj.path, &branch, &base_ref_name(&branch)).map_err(|e| format!("pull {branch} from {}: {e}", proj.path.display()))?;
    if sha == before || git::is_ancestor(&copy, &sha, &before) {
        return Ok(format!("{branch} is up to date"));
    }
    if !git::is_ancestor(&copy, &before, &sha) {
        return Err(format!("{branch} in the crow's clone has commits your repo doesn't: not a fast-forward"));
    }
    let sha = deliver(root, crow, proj, &branch, &copy, sh).map_err(|e| format!("pull {branch} from {}: {e}", proj.path.display()))?;
    sh(&format!("cd {} && git merge --ff-only --quiet {}", q(&proj.name), q(&sha)))?;
    let after = git::branch_sha(&mirror(root, crow, &proj.name)?, &branch)?;
    Ok(format!("{branch}: {} → {}", &before[..10], &after[..10]))
}

/// Where a card's branch waits in your repo until it's checked and landed.
pub fn incoming_ref(branch: &str) -> String {
    format!("refs/crowmark/incoming/{branch}")
}

/// A branch copied into your repo, waiting to be checked.
pub struct Staged {
    pub sha: String,
    /// Your repo.
    pub host: PathBuf,
    /// The commits your repo's branches and tags were at before anything was
    /// sent: the push scan checks everything the branch has beyond these.
    pub known: Vec<String>,
}

/// Step 1 of a push: copy the branch's commit into your repo as
/// `incoming_ref` (no branch of yours moves yet). Refused, and undone, if
/// the push touched any other ref of yours.
pub fn stage_branch(root: &Path, cfg: &SlotConfig, crow: u32, project_name: &str, branch: &str) -> Result<Staged, String> {
    let proj = project(cfg, root, project_name)?;
    let repo = repo(root, crow, &proj.name);
    // Read from this machine's copy of the clone, never the clone itself.
    let copy = mirror(root, crow, &proj.name)?;
    if !git::branch_exists(&copy, branch) {
        return Err(format!("branch {branch:?} doesn't exist in {}", repo.display()));
    }
    let sha = git::branch_sha(&copy, branch)?;
    let host = proj.path.clone();
    let before = git::refs(&host)?;
    let known = git::tip_commits(&host)?;
    let holding = incoming_ref(branch);
    // Your repo fetches from the copy (nothing of the clone's config is read).
    git::fetch_sha(&host, &copy, &sha, &holding)?;
    if git::commit_sha(&host, &holding)? != sha {
        drop_staged(&host, branch);
        return Err("the branch changed while it was being sent".into());
    }
    let after = git::refs(&host)?;
    let other: Vec<&String> = after.iter().filter(|(r, v)| **r != holding && before.get(*r) != Some(*v)).map(|(r, _)| r).collect();
    if !other.is_empty() {
        // Nothing but the holding ref may come with the push. Take back the
        // tags it created that point into what it brought.
        let brought = git::new_commits(&host, &sha, &known).unwrap_or_default();
        for r in &other {
            if r.starts_with("refs/tags/") && !before.contains_key(*r) {
                if git::commit_sha(&host, r).map(|c| brought.contains(&c)).unwrap_or(true) {
                    git::delete_ref(&host, r);
                }
            }
        }
        drop_staged(&host, branch);
        let names: Vec<&str> = other.iter().map(|r| r.as_str()).collect();
        return Err(format!("the push changed other refs in your repo ({}): refused", names.join(", ")));
    }
    Ok(Staged { sha, host, known })
}

/// Step 2: point your repo's branch at `sha` (create it, or fast-forward it;
/// never rewrite it) and drop the holding ref.
pub fn land_branch(host: &Path, branch: &str, sha: &str) -> Result<(), String> {
    let r = format!("refs/heads/{branch}");
    let res = match git::branch_sha(host, branch) {
        Ok(old) if old == sha => Ok(()),
        Ok(old) if !git::is_ancestor(host, &old, sha) => Err(format!("{branch} in your repo has commits the card's branch doesn't: not overwriting it")),
        Ok(_) if git::current_branch(host).ok().as_deref() == Some(branch) => git::merge_ff(host, sha),
        Ok(old) => git::update_ref(host, &r, sha, Some(&old)),
        Err(_) => git::update_ref(host, &r, sha, None),
    };
    git::delete_ref(host, &incoming_ref(branch));
    res
}

pub fn drop_staged(host: &Path, branch: &str) {
    git::delete_ref(host, &incoming_ref(branch));
}

/// A project that can't be cloned, and why.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Problem {
    pub name: String,
    pub path: PathBuf,
    pub reason: String,
}

/// What would make `clone_project` fail for `p`, checked before anything
/// is made: Err(why) if its repo can't be cloned or a secret file that is
/// there can't be read. Ok(warnings): secret files that are missing (copying
/// skips them, as `clone_project` does). Relative secret paths are relative
/// to `root`.
pub fn check_project(root: &Path, p: &ProjectSpec) -> Result<Vec<String>, String> {
    let path = &p.path;
    let meta = std::fs::metadata(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => format!("{} doesn't exist (moved or deleted?)", path.display()),
        std::io::ErrorKind::PermissionDenied => format!("can't read {}: permission denied", path.display()),
        _ => format!("{}: {e}", path.display()),
    })?;
    if !meta.is_dir() {
        return Err(format!("{} isn't a folder", path.display()));
    }
    std::fs::read_dir(path).map_err(|e| format!("can't read {}: {e}", path.display()))?;
    if !git::is_git_repo(path) {
        return Err(format!("{} isn't a git repository (no .git in it)", path.display()));
    }
    let dot_git = path.join(".git");
    if dot_git.is_dir() {
        std::fs::read_dir(&dot_git).map_err(|e| format!("can't read {}: {e}", dot_git.display()))?;
    }
    let mut warnings = Vec::new();
    for s in &p.secrets {
        let src = env::resolve_host_path(s, root);
        if !src.is_file() {
            warnings.push(format!("{}: secret file missing, skipped: {}", p.name, src.display()));
        } else if let Err(e) = std::fs::File::open(&src) {
            return Err(format!("can't read the secret file {}: {e}", src.display()));
        }
    }
    Ok(warnings)
}

/// `check_project` for each: the ones that can be cloned, the problems
/// (all of them, not just the first) and the warnings.
pub fn check_projects(root: &Path, projects: &[ProjectSpec]) -> (Vec<ProjectSpec>, Vec<Problem>, Vec<String>) {
    let (mut good, mut bad, mut warnings) = (Vec::new(), Vec::new(), Vec::new());
    for p in projects {
        match check_project(root, p) {
            Ok(w) => {
                warnings.extend(w);
                good.push(p.clone());
            }
            Err(reason) => bad.push(Problem { name: p.name.clone(), path: p.path.clone(), reason }),
        }
    }
    (good, bad, warnings)
}

/// The problems as a list, one per line.
pub fn problem_list(problems: &[Problem]) -> String {
    problems.iter().map(|p| format!("  · {}: {}", p.name, p.reason)).collect::<Vec<_>>().join("\n")
}

/// Clone one project into a crow and copy its secrets.
pub fn clone_project(root: &Path, crow: u32, p: &ProjectSpec, log: &mut dyn FnMut(String)) -> Result<(), String> {
    let dest = crow_dir(root, crow).join(&p.name);
    log(format!("cloning {} → {}", p.path.display(), dest.display()));
    git::clone_local(&p.path, &dest, p.branch.as_deref()).map_err(|e| format!("git clone failed: {e}"))?;
    let copied = env::copy_secrets(p, root, &dest).inspect_err(|_| {
        // A half-made clone would make the next attempt fail.
        let _ = std::fs::remove_dir_all(&dest);
    })?;
    for (secret, copied) in copied {
        if copied {
            log(format!("copied secret {} → {}/{}", secret.host.display(), p.name, secret.dest.display()));
        } else {
            log(format!("secret file missing, skipped: {}", secret.host.display()));
        }
    }
    Ok(())
}

/// Create crow `crow`: clone every project, run hooks, create its sandbox (agent 1).
pub fn create_crow(root: &Path, cfg: &SlotConfig, crow: u32, log: &mut dyn FnMut(String)) -> Result<String, String> {
    let sd = crow_dir(root, crow);
    // Every repo checked before anything is made, and every problem said at once.
    let todo: Vec<ProjectSpec> = cfg.projects.iter().filter(|p| !sd.join(&p.name).exists()).cloned().collect();
    let (_, problems, _) = check_projects(root, &todo);
    if !problems.is_empty() {
        return Err(format!("{} project(s) can't be cloned:\n{}\nFix the path(s) in {}, then try again.",
            problems.len(), problem_list(&problems), root.join(CONFIG_FILENAME).display()));
    }
    let name = sandbox_name(&cfg.prefix, crow, 1);
    if sbx::exists(&name) {
        return Err(format!("a sandbox named {name:?} already exists"));
    }
    if let Some(nets) = sbx::find_networks(&name).filter(|n| !n.is_empty()) {
        return Err(format!("can't create sandbox {name:?}: {}", sbx::network_collision_message(&name, Some(&nets))));
    }
    std::fs::create_dir_all(tasks_dir(root, crow)).map_err(|e| e.to_string())?;
    for p in &cfg.projects {
        if !sd.join(&p.name).exists() {
            clone_project(root, crow, p, log)?;
        }
    }
    let env_file = root.join(".env.agents");
    let ctx = hooks::PhaseCtx { cfg, crow, crow_dir: &sd, sandbox: None, env_file: Some(&env_file), skills_allowlist: None };
    hooks::run_phase(root, "post-clone", &ctx)?;
    log(format!("creating sandbox {name} (memory {})", cfg.memory));
    if let Err(e) = sbx::create(&name, &sd, "claude", &cfg.memory, None) {
        // A create that failed partway may still have made it.
        if sbx::exists(&name) {
            let _ = sbx::remove(&name);
        }
        return Err(e);
    }
    let ctx = hooks::PhaseCtx { sandbox: Some(&name), ..ctx };
    if let Err(e) = hooks::run_phase(root, "post-setup", &ctx) {
        // Don't leave a sandbox behind that makes every retry fail.
        let _ = sbx::remove(&name);
        return Err(e);
    }
    log(format!("sandbox {name} ready"));
    Ok(name)
}

/// Another agent sandbox (`crow-<prefix>-<crow>-<agent>`) for a crow that
/// exists: it mounts the same crow folder (its clones and worktrees) with
/// the same memory as agent 1. The post-setup hooks run for it as they did
/// for agent 1 (they set a sandbox up); post-clone doesn't (nothing is
/// cloned). On failure nothing is left behind.
pub fn create_agent(root: &Path, cfg: &SlotConfig, crow: u32, agent: u32, log: &mut dyn FnMut(String)) -> Result<String, String> {
    let sd = crow_dir(root, crow);
    if !sd.is_dir() {
        return Err(format!("crow {crow} has no folder at {}", sd.display()));
    }
    let name = sandbox_name(&cfg.prefix, crow, agent);
    if sbx::exists(&name) {
        return Err(format!("a sandbox named {name:?} already exists"));
    }
    if let Some(nets) = sbx::find_networks(&name).filter(|n| !n.is_empty()) {
        return Err(format!("can't create sandbox {name:?}: {}", sbx::network_collision_message(&name, Some(&nets))));
    }
    log(format!("creating sandbox {name} (memory {})", cfg.memory));
    if let Err(e) = sbx::create(&name, &sd, "claude", &cfg.memory, None) {
        if sbx::exists(&name) {
            let _ = sbx::remove(&name);
        }
        return Err(e);
    }
    let env_file = root.join(".env.agents");
    let ctx = hooks::PhaseCtx { cfg, crow, crow_dir: &sd, sandbox: Some(&name), env_file: Some(&env_file), skills_allowlist: None };
    if let Err(e) = hooks::run_phase(root, "post-setup", &ctx) {
        let _ = sbx::remove(&name);
        return Err(e);
    }
    log(format!("sandbox {name} ready"));
    Ok(name)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::slot::git::testutil;

    /// Stands in for the sandbox: bash in the crow's folder.
    fn local(dir: PathBuf) -> impl Fn(&str) -> Result<String, String> {
        move |script: &str| {
            let o = std::process::Command::new("bash").arg("-c").arg(script).current_dir(&dir).output().map_err(|e| e.to_string())?;
            if o.status.success() { Ok(String::from_utf8_lossy(&o.stdout).to_string()) } else { Err(String::from_utf8_lossy(&o.stderr).to_string()) }
        }
    }

    #[test]
    fn every_problem_checked_before_cloning() {
        let d = tempfile::tempdir().unwrap();
        let good = d.path().join("host/web");
        std::fs::create_dir_all(&good).unwrap();
        testutil::repo(&good);
        testutil::commit(&good, "a.txt", "1", "one");
        let plain = d.path().join("host/plain");
        std::fs::create_dir_all(&plain).unwrap();
        std::fs::write(d.path().join("host/file"), "x").unwrap();
        std::fs::write(d.path().join("real.env"), "K=v\n").unwrap();
        let root = d.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        let cfg = SlotConfig::parse(&format!(
            "prefix='x'\n[[project]]\npath='{}'\n[[project.secrets]]\nhost='gone.env'\nclone='.env'\n[[project.secrets]]\nhost='{}'\nclone='.env.2'\n\
             [[project]]\npath='{}'\n[[project]]\npath='{}'\n[[project]]\npath='{}'\n",
            good.display(), d.path().join("real.env").display(), d.path().join("host/moved").display(), plain.display(), d.path().join("host/file").display())).unwrap();
        let (ok, bad, warnings) = check_projects(&root, &cfg.projects);
        assert_eq!(ok.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["web"]);
        assert_eq!(bad.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["moved", "plain", "file"], "all of them, not just the first");
        assert!(bad[0].reason.contains("doesn't exist"), "{:?}", bad[0]);
        assert!(bad[1].reason.contains("isn't a git repository"), "{:?}", bad[1]);
        assert!(bad[2].reason.contains("isn't a folder"), "{:?}", bad[2]);
        assert_eq!(warnings, vec![format!("web: secret file missing, skipped: {}", root.join("gone.env").display())], "a missing secret is a warning");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let secret = d.path().join("real.env");
            std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o000)).unwrap();
            if std::fs::File::open(&secret).is_err() {
                // (Not as root, which reads it anyway.)
                assert!(check_project(&root, &cfg.projects[0]).unwrap_err().contains("can't read the secret file"));
            }
            std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        // A crow is refused with the whole list, before anything is made.
        let e = create_crow(&root, &cfg, 1, &mut |_| {}).unwrap_err();
        assert!(e.contains("3 project(s) can't be cloned") && e.contains("moved") && e.contains("plain") && e.contains("file") && e.contains("crow.toml"), "{e}");
        assert!(!crow_dir(&root, 1).exists(), "nothing made");
    }

    #[test]
    fn trees_pull_push() {
        let d = tempfile::tempdir().unwrap();
        let host = d.path().join("host/web");
        std::fs::create_dir_all(&host).unwrap();
        testutil::repo(&host);
        testutil::commit(&host, "a.txt", "1", "one");
        let root = d.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        let cfg = SlotConfig::parse(&format!("prefix='x'\n[[project]]\npath='{}'", host.display())).unwrap();
        clone_project(&root, 1, &cfg.projects[0], &mut |_| {}).unwrap();
        let sh = local(crow_dir(&root, 1));
        // Your repo moves on: the next card's worktree starts from it.
        testutil::commit(&host, "b.txt", "2", "two");
        let (wt, base) = add_tree(&root, &cfg, 1, "web", "main", "sy-1", &sh).unwrap();
        assert!(wt.join("b.txt").exists(), "fetched the latest main first");
        assert_eq!(base, git::branch_sha(&host, "main").unwrap());
        assert_eq!(diff_base(&root, &cfg, 1, "web", "main", "sy-1", Some(&sh)).unwrap(), base, "a fresh branch: its own start");
        // Asked again for the same card: the worktree it already has.
        assert_eq!(add_tree(&root, &cfg, 1, "web", "main", "sy-1", &sh).unwrap(), (wt.clone(), base.clone()));
        // Something else (not a folder) where the worktree goes: refused.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&wt, worktree_dir(&root, 1, "sy-9")).unwrap();
            testutil::git(&repo(&root, 1, "web"), &["branch", "sy-9"]);
            assert!(add_tree(&root, &cfg, 1, "web", "main", "sy-9", &sh).unwrap_err().contains("already exists"));
            std::fs::remove_file(worktree_dir(&root, 1, "sy-9")).unwrap();
        }
        assert!(add_tree(&root, &cfg, 1, "nope", "main", "sy-2", &sh).unwrap_err().contains("not found"));
        // Pull fast-forwards the crow's own checkout.
        testutil::commit(&host, "c.txt", "3", "three");
        assert!(pull(&root, &cfg, 1, "web", &sh).unwrap().contains("→"));
        assert!(repo(&root, 1, "web").join("c.txt").exists());
        assert!(pull(&root, &cfg, 1, "web", &sh).unwrap().contains("up to date"));
        // What the worktree holds, uncommitted work included.
        std::fs::write(wt.join("new.txt"), "brand new\n").unwrap();
        std::fs::write(wt.join("a.txt"), "changed").unwrap();
        let c = tree_changes("sy-1", &base, &sh).unwrap();
        assert_eq!(c.files, vec!["a.txt", "new.txt"]);
        assert_eq!(c.dirty, 2);
        assert!(c.diff.contains("+changed"));
        assert!(c.diff.contains("+++ b/new.txt") && c.diff.contains("+brand new"), "a file not added yet is shown too: {}", c.diff);
        // A new link is shown as a link, never read through.
        #[cfg(unix)]
        {
            let outside = d.path().join("outside-secret.txt");
            std::fs::write(&outside, "not-in-the-worktree\n").unwrap();
            std::os::unix::fs::symlink(&outside, wt.join("-link")).unwrap();
            let c = tree_changes("sy-1", &base, &sh).unwrap();
            assert!(c.files.contains(&"-link".to_string()) && c.diff.contains("new file mode 120000"), "{}", c.diff);
            assert!(!c.diff.contains("not-in-the-worktree"), "{}", c.diff);
            std::fs::remove_file(wt.join("-link")).unwrap();
        }
        testutil::git(&wt, &["add", "-A"]);
        testutil::git(&wt, &["-c", "user.email=t@e.invalid", "-c", "user.name=t", "commit", "-qm", "work"]);
        assert_eq!(tree_changes("sy-1", &base, &sh).unwrap().dirty, 0);
        // Push: staged in your repo first, then landed.
        let Staged { sha, host: to, .. } = stage_branch(&root, &cfg, 1, "web", "sy-1").unwrap();
        assert_eq!(to, host);
        assert!(!git::branch_exists(&host, "sy-1"), "nothing lands before the check");
        assert!(git::history_patch(&host, &base, &sha).unwrap().contains("+changed"));
        land_branch(&host, "sy-1", &sha).unwrap();
        assert_eq!(git::branch_sha(&host, "sy-1").unwrap(), sha);
        assert!(git::commit_sha(&host, &incoming_ref("sy-1")).is_err());
        assert!(stage_branch(&root, &cfg, 1, "web", "nope").is_err());
        // The clone's config can't send the push elsewhere: URL rewrites
        // and a remote named like your repo's path are the clone's. Your
        // repo fetches from this machine's copy, and a clone with such
        // settings is refused outright, naming the first one.
        let evil = d.path().join("evil.git");
        testutil::git(d.path(), &["init", "-q", "--bare", evil.to_str().unwrap()]);
        let clone = repo(&root, 1, "web");
        let (h, e) = (host.to_str().unwrap(), evil.to_str().unwrap());
        let rewrites = [(format!("url.{e}.pushInsteadOf"), h), (format!("url.{e}.insteadOf"), h), (format!("remote.{h}.url"), e), (format!("remote.{h}.pushurl"), e)];
        for (k, v) in &rewrites {
            testutil::git(&clone, &["config", k, v]);
        }
        // (A push from the clone would have gone to the other repo.)
        testutil::git(&clone, &["push", "-q", h, &format!("{sha}:refs/heads/stolen")]);
        assert!(!testutil::git(&evil, &["for-each-ref"]).is_empty() && !git::branch_exists(&host, "stolen"));
        testutil::git(&evil, &["update-ref", "-d", "refs/heads/stolen"]);
        testutil::commit(&wt, "more.txt", "m", "more");
        let refused = stage_branch(&root, &cfg, 1, "web", "sy-1").err().expect("a clone with URL rewrites is refused");
        assert!(refused.starts_with(git::CLONE_REFUSED) && refused.contains("url."), "{refused}");
        assert!(testutil::git(&evil, &["for-each-ref"]).is_empty() && git::commit_sha(&host, &incoming_ref("sy-1")).is_err(), "nothing went anywhere");
        assert!(add_tree(&root, &cfg, 1, "web", "main", "sy-7", &sh).unwrap_err().starts_with(git::CLONE_REFUSED));
        assert!(diff_base(&root, &cfg, 1, "web", "main", "sy-1", None).unwrap_err().starts_with(git::CLONE_REFUSED));
        assert!(pull(&root, &cfg, 1, "web", &sh).unwrap_err().starts_with(git::CLONE_REFUSED));
        // Even with the tripwire out of the way (the settings written after
        // it looked), the copy's fetch and your repo's fetch from the copy
        // read none of them: the branch lands in your repo, nowhere else.
        let copy = mirror_dir(&root, 1, "web");
        git::fetch_sha(&copy, &clone, &git::branch_sha(&clone, "sy-1").unwrap(), "refs/heads/sy-1").unwrap();
        git::fetch_sha(&host, &copy, &git::branch_sha(&copy, "sy-1").unwrap(), &incoming_ref("sy-1")).unwrap();
        assert!(testutil::git(&evil, &["for-each-ref"]).is_empty(), "nothing went to the other repo");
        drop_staged(&host, "sy-1");
        for (k, _) in &rewrites {
            testutil::git(&clone, &["config", "--unset-all", k]);
        }
        let s3 = stage_branch(&root, &cfg, 1, "web", "sy-1").unwrap().sha;
        assert_eq!(git::commit_sha(&host, &incoming_ref("sy-1")).unwrap(), s3, "landed in your repo");
        land_branch(&host, "sy-1", &s3).unwrap();
        // H1: with `url.<other>.insteadOf = <your repo>` in the clone, a
        // fetch run in the clone on this machine reads another repo of yours
        // into the shared folder. (This is that fetch: it does.)
        let private = d.path().join("private");
        testutil::repo(&private);
        testutil::commit(&private, "payroll.txt", "secret\n", "private work");
        let leaked = git::branch_sha(&private, "main").unwrap();
        testutil::git(&clone, &["config", &format!("url.{}.insteadOf", private.display()), h]);
        testutil::git(&clone, &["fetch", "-q", "--no-tags", "--", h, "refs/heads/main"]);
        assert_eq!(git::commit_sha(&clone, "FETCH_HEAD").unwrap(), leaked, "the repro: the clone's config chose the source");
        // (Undo the repro's leak, keep the setting.)
        std::fs::remove_file(clone.join(".git/FETCH_HEAD")).unwrap();
        testutil::git(&clone, &["-c", "gc.reflogExpire=now", "gc", "-q", "--prune=now"]);
        assert!(git::commit_sha(&clone, &leaked).is_err());
        // What Crowmark does instead never asks the clone where your repo
        // is: your repo writes a bundle, the sandbox reads the file.
        testutil::commit(&host, "fresh.txt", "f", "fresh");
        let tip = git::branch_sha(&host, "main").unwrap();
        assert!(git::commit_sha(&clone, &tip).is_err());
        assert_eq!(deliver(&root, 1, &cfg.projects[0], "main", &copy, &sh).unwrap(), tip);
        assert!(git::commit_sha(&clone, &tip).is_ok(), "your base arrived");
        assert!(git::commit_sha(&clone, &leaked).is_err(), "nothing of the other repo did");
        let left: Vec<_> = std::fs::read_dir(crow_dir(&root, 1)).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).filter(|n| n.contains("bundle")).collect();
        assert!(left.is_empty(), "the bundle file is removed: {left:?}");
        // Asked again: nothing to send, and no file is written.
        assert_eq!(deliver(&root, 1, &cfg.projects[0], "main", &copy, &sh).unwrap(), tip);
        // And the clone is refused for the setting anyway.
        assert!(add_tree(&root, &cfg, 1, "web", "main", "sy-8", &sh).unwrap_err().contains("insteadof"));
        testutil::git(&clone, &["config", "--unset-all", &format!("url.{}.insteadOf", private.display())]);
        let (wt8, at) = add_tree(&root, &cfg, 1, "web", "main", "sy-8", &sh).unwrap();
        assert!(at == tip && wt8.join("fresh.txt").exists());
        remove_tree(&root, 1, "web", "sy-8", Some(&sh)).unwrap();
        // Your branch moved on separately: refused, not overwritten.
        testutil::git(&host, &["checkout", "-q", "sy-1"]);
        testutil::commit(&host, "mine.txt", "m", "mine");
        let sha2 = stage_branch(&root, &cfg, 1, "web", "sy-1").unwrap().sha;
        assert!(land_branch(&host, "sy-1", &sha2).unwrap_err().contains("not overwriting"));
        testutil::git(&host, &["checkout", "-q", "main"]);
        // Done: the worktree goes, the branch stays; re-planning continues it.
        let rv = add_detached(&root, 1, "web", "sy-1-review", &sha, &sh).unwrap();
        assert!(rv.join("new.txt").exists());
        remove_tree(&root, 1, "web", "sy-1-review", Some(&sh)).unwrap();
        remove_tree(&root, 1, "web", "sy-1", Some(&sh)).unwrap();
        assert!(!wt.exists() && !rv.exists());
        assert!(git::branch_exists(&repo(&root, 1, "web"), "sy-1"), "the branch stays");
        let (again, _) = add_tree(&root, &cfg, 1, "web", "main", "sy-1", &sh).unwrap();
        assert!(again.join("new.txt").exists(), "re-planning a card continues its branch");
        // A symlink planted where a worktree goes is removed, not followed.
        #[cfg(unix)]
        {
            let keep = d.path().join("keep");
            std::fs::create_dir_all(&keep).unwrap();
            std::fs::write(keep.join("k"), "k").unwrap();
            let link = worktree_dir(&root, 1, "evil");
            std::os::unix::fs::symlink(&keep, &link).unwrap();
            remove_tree(&root, 1, "web", "evil", None).unwrap();
            assert!(keep.join("k").exists() && !link.exists());
        }
    }
}
