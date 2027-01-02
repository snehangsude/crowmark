//! Projects and their sandboxes: add a project (a new repo, a repo into an
//! existing workspace, another crow of a project, or an import from the
//! slot tool), update it from your repo, push a card's branch, show a card's
//! changes, stop a crow's sandboxes.

use serde::Deserialize;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::app::{ApiError, App};
use crate::config::Workspace;
use crate::runner;
use crate::slot::config::{ProjectSpec, SlotConfig};
use crate::slot::{git, ops, paths, sbx};
use crate::state::Status;
use crate::{import, workspaces};

#[derive(Debug, Deserialize, Default)]
pub struct AddProject {
    /// A git repo on this machine: a new project (its own folder and
    /// sandbox), or one more repo in `workspace`.
    #[serde(default)]
    pub repo: Option<PathBuf>,
    /// Name (default: the repo folder's name).
    #[serde(default)]
    pub name: Option<String>,
    /// Add `repo` to this existing workspace instead (every crow of its project).
    #[serde(default)]
    pub workspace: Option<String>,
    /// With `workspace` (and no repo): add another crow to its project.
    #[serde(default)]
    pub new_crow: bool,
    /// Or: a folder of the slot tool (or its sandbox.toml) to import. Only read.
    #[serde(default)]
    pub import: Option<PathBuf>,
    /// Sandbox memory for a new project, e.g. "4g".
    #[serde(default)]
    pub memory: Option<String>,
}

fn bad(m: impl Into<String>) -> ApiError {
    ApiError::Bad(m.into())
}

/// A clone Crowmark won't run git on (`git::check_clone`) is yours to fix: 409.
pub(crate) fn clone_refused(e: String) -> ApiError {
    if e.contains(git::CLONE_REFUSED) { ApiError::Conflict(e, json!({"clone_refused": true})) } else { ApiError::Internal(e) }
}

fn conflict(m: impl Into<String>) -> ApiError {
    ApiError::Conflict(m.into(), json!({}))
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T, String> + Send + 'static) -> Result<T, ApiError> {
    tokio::task::spawn_blocking(f).await.map_err(|e| ApiError::Internal(e.to_string()))?.map_err(ApiError::Internal)
}

fn valid_name(n: &str) -> bool {
    !n.is_empty() && n.len() <= 60 && n.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)) && !n.starts_with('.')
}

fn repo_path(p: &Path) -> Result<PathBuf, ApiError> {
    if !p.is_absolute() {
        return Err(bad("repo: give the full path (it's read on the machine Crowmark runs on)"));
    }
    let p = p.canonicalize().map_err(|e| bad(format!("repo {}: {e}", p.display())))?;
    if !git::is_git_repo(&p) {
        return Err(bad(format!("{} isn't a git repository", p.display())));
    }
    Ok(p)
}

/// A new project folder at `root` with crow 1 (clones, secrets, hooks,
/// sandbox). `write` makes crow.toml (and anything else) first. On failure
/// nothing is left that would block a retry (`Made::undo`). On success, the
/// way to undo it if what comes next fails.
async fn make_project(root: PathBuf, write: impl FnOnce(&mut dyn FnMut(String)) -> Result<(), String> + Send + 'static) -> Result<(Vec<String>, Made), ApiError> {
    let mut made = Made { existed: root.exists(), had_config: root.join(paths::CONFIG_FILENAME).exists(), root: root.clone(), crow: 1, sandbox: None };
    let root2 = root.clone();
    let r = blocking(move || {
        let mut lines = Vec::new();
        write(&mut |l| lines.push(l))?;
        let cfg = SlotConfig::load(&root2)?;
        let sandbox = ops::create_crow(&root2, &cfg, 1, &mut |l| lines.push(l))?;
        Ok((lines, sandbox))
    }).await;
    match r {
        Ok((lines, sandbox)) => {
            made.sandbox = Some(sandbox);
            Ok((lines, made))
        }
        Err(e) => {
            made.undo();
            Err(e)
        }
    }
}

/// A project folder (or a crow of one) that was made, to take back if
/// registering it fails.
struct Made {
    root: PathBuf,
    crow: u32,
    existed: bool,
    had_config: bool,
    sandbox: Option<String>,
}

impl Made {
    /// Leave nothing that would block a retry: the sandbox, and the folder if
    /// this made it, else the crow (and crow.toml, if this wrote it).
    fn undo(&self) {
        if let Some(name) = &self.sandbox {
            let _ = sbx::remove(name);
        }
        if self.existed {
            if !self.had_config {
                let _ = std::fs::remove_file(self.root.join(paths::CONFIG_FILENAME));
            }
            let _ = std::fs::remove_dir_all(paths::crow_dir(&self.root, self.crow));
        } else {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
}

impl App {
    /// Save the list (registry = everything not from crowmark.toml) and use it.
    fn commit_workspaces(&self, mut list: Vec<Workspace>) -> Result<Vec<String>, ApiError> {
        let log = workspaces::map_projects(&mut list, &self.board.0.store).map_err(ApiError::Bad)?;
        let from_toml: Vec<&str> = self.cfg.workspaces.iter().map(|w| w.id.as_str()).collect();
        let registry: Vec<Workspace> = list.iter().filter(|w| !from_toml.contains(&w.id.as_str())).cloned().collect();
        workspaces::save_registry(&self.cfg.data_dir, &registry).map_err(ApiError::Internal)?;
        self.set_workspaces(list);
        self.board.0.touched();
        Ok(log)
    }

    /// The workspace an import of this slot folder made, if any.
    pub fn imported_as(&self, src: &Path) -> Option<String> {
        let src = import::read_source(src).ok()?.0;
        self.workspaces().into_iter().find(|w| w.imported_from.as_deref() == Some(src.as_path())).map(|w| w.id)
    }

    pub async fn add_project(self: &Arc<Self>, req: AddProject, actor: &str) -> Result<Value, ApiError> {
        let _guard = self.ws_edit.lock().await;
        let mut list = self.workspaces();
        let mut log: Vec<String> = Vec::new();
        let ws_id;
        // Import: projects left out, and warnings (missing secret files).
        let mut skipped: Vec<Value> = Vec::new();
        let mut warnings: Vec<String> = Vec::new();
        // A new project folder, to take back if registering it fails.
        let mut made: Option<Made> = None;
        if let Some(from) = &req.import {
            // The slot tool's folder: read it, make a project of our own.
            if req.repo.is_some() || req.workspace.is_some() || req.new_crow {
                return Err(bad("import: give only the slot folder"));
            }
            if !from.is_absolute() {
                return Err(bad("import: give the full path (it's read on the machine Crowmark runs on)"));
            }
            let (src, cfg) = import::read_source(from).map_err(ApiError::Bad)?;
            if let Some(w) = list.iter().find(|w| w.imported_from.as_deref() == Some(src.as_path())) {
                return Err(conflict(format!("{} is already imported, as workspace {:?}", src.display(), w.id)));
            }
            let id = workspaces::workspace_id(&cfg.prefix, 1);
            if list.iter().any(|w| w.id == id) {
                return Err(conflict(format!("a workspace named {id:?} already exists")));
            }
            let root = self.cfg.defaults.projects_dir.join(&id);
            if import::inside(&root, &src) {
                return Err(bad(format!("{} is inside the slot folder {}: set another projects folder (CROWMARK_PROJECTS)", root.display(), src.display())));
            }
            // Every project checked before anything is made: the broken ones
            // are left out (and said), and if none is left, nothing is made.
            let plan = import::plan(&src, cfg).map_err(ApiError::Bad)?;
            if root.exists() {
                if let Some(w) = list.iter().find(|w| workspaces::same_root(&w.root, &root)) {
                    return Err(conflict(format!("{} already exists: it's workspace {:?}", root.display(), w.id)));
                }
                if !import::is_same_import(&root, &src) {
                    return Err(conflict(format!("{} already exists", root.display())));
                }
                // Left by an earlier import of this folder that didn't finish: start over.
                let (r, s) = (root.clone(), src.clone());
                log.extend(blocking(move || {
                    let mut l = Vec::new();
                    import::clear_leftover(&r, &s, &mut |x| l.push(x))?;
                    Ok(l)
                }).await.map_err(|e| match e { ApiError::Internal(m) => conflict(m), e => e })?);
            }
            let gb = workspaces::parse_memory_gb(&plan.cfg.memory).unwrap_or(4.0);
            let (root2, src2, cfg2, skipped2) = (root.clone(), src.clone(), plan.cfg.clone(), plan.skipped.clone());
            let (lines, m) = make_project(root.clone(), move |l| import::write_project(&root2, &src2, &cfg2, &skipped2, l)).await?;
            log.extend(lines);
            let mut ws = workspaces::from_project(&root, 1).map_err(|e| { m.undo(); ApiError::Internal(e) })?;
            ws.memory = workspaces::memory_for(gb);
            ws.imported_from = Some(src.clone());
            ws_id = ws.id.clone();
            skipped = plan.skipped.iter().map(|p| json!({"name": p.name, "path": p.path, "reason": p.reason, "fix": import::fix_hint(p, &src, &ws_id)})).collect();
            warnings = plan.warnings;
            made = Some(m);
            list.push(ws);
        } else if req.new_crow {
            // Another crow of a project: its own clones and sandbox.
            if req.repo.is_some() {
                return Err(bad("new_crow: give the workspace only, not a repo"));
            }
            let wid = req.workspace.clone().ok_or_else(|| bad("new_crow: which workspace?"))?;
            let ws = list.iter().find(|w| w.id == wid).cloned().ok_or_else(|| ApiError::NotFound(format!("no workspace {wid}")))?;
            let n = workspaces::next_crow(&ws.root, &list);
            let cfg = SlotConfig::load(&ws.root).map_err(ApiError::Internal)?;
            let id = workspaces::workspace_id(&cfg.prefix, n);
            if list.iter().any(|w| w.id == id) {
                return Err(conflict(format!("a workspace named {id:?} already exists")));
            }
            let root = ws.root.clone();
            let (lines, sandbox) = blocking(move || {
                let mut lines = Vec::new();
                let sandbox = ops::create_crow(&root, &cfg, n, &mut |l| lines.push(l)).inspect_err(|_| {
                    let _ = std::fs::remove_dir_all(paths::crow_dir(&root, n));
                })?;
                Ok((lines, sandbox))
            }).await?;
            log.extend(lines);
            let m = Made { root: ws.root.clone(), crow: n, existed: true, had_config: true, sandbox: Some(sandbox) };
            let mut nw = workspaces::from_project(&ws.root, n).map_err(|e| { m.undo(); ApiError::Internal(e) })?;
            made = Some(m);
            nw.memory = ws.memory.clone();
            nw.mode_cap = ws.mode_cap.clone();
            nw.base_ref = ws.base_ref.clone();
            nw.count_external_sessions = ws.count_external_sessions;
            nw.max_sandboxes = ws.max_sandboxes;
            ws_id = nw.id.clone();
            list.push(nw);
        } else if let Some(repo) = &req.repo {
            let repo = repo_path(repo)?;
            let name = req.name.clone().filter(|n| !n.trim().is_empty())
                .unwrap_or_else(|| repo.file_name().and_then(|n| n.to_str()).unwrap_or("project").to_string());
            if !valid_name(&name) {
                return Err(bad("name: letters, digits, - _ . (up to 60)"));
            }
            if let Some(wid) = &req.workspace {
                // One more repo in an existing project: cloned into each of its
                // crows (their sandboxes see it at once).
                let ws = list.iter().find(|w| &w.id == wid).cloned().ok_or_else(|| ApiError::NotFound(format!("no workspace {wid}")))?;
                let existing = SlotConfig::load(&ws.root).map_err(ApiError::Internal)?;
                if existing.project(&name).is_some() || existing.projects.iter().any(|p| p.path == repo) {
                    return Err(conflict(format!("{name:?} is already in workspace {wid}")));
                }
                let mut crows = paths::crows(&ws.root);
                crows.extend(list.iter().filter(|w| workspaces::same_root(&w.root, &ws.root)).map(|w| w.crow));
                crows.sort();
                crows.dedup();
                let (root, repo2, name2) = (ws.root.clone(), repo.clone(), name.clone());
                let lines = blocking(move || {
                    let mut cfg = SlotConfig::load(&root)?;
                    if cfg.project(&name2).is_some() {
                        return Err(format!("{name2:?} is already in {}", root.join(paths::CONFIG_FILENAME).display()));
                    }
                    let spec = ProjectSpec { path: repo2, name: name2, branch: None, skills: None, secrets: vec![] };
                    let mut lines = Vec::new();
                    let mut made = Vec::new();
                    for n in &crows {
                        if let Err(e) = ops::clone_project(&root, *n, &spec, &mut |l| lines.push(l)) {
                            // Don't leave clones behind that would block a retry.
                            for d in made {
                                let _ = std::fs::remove_dir_all(d);
                            }
                            return Err(e);
                        }
                        made.push(ops::repo(&root, *n, &spec.name));
                    }
                    cfg.projects.push(spec);
                    cfg.save(&root)?;
                    Ok(lines)
                }).await?;
                log.extend(lines);
                ws_id = ws.id;
            } else {
                // A new project: its own folder, crow 1 and sandbox.
                let memory = req.memory.clone().unwrap_or_else(|| "4g".into());
                let gb = workspaces::parse_memory_gb(&memory).filter(|g| (1.0..=64.0).contains(g)).ok_or_else(|| bad("memory: e.g. 4g (1–64 GB)"))?;
                let id = paths::sanitize_prefix(&name);
                if list.iter().any(|w| w.id == id) {
                    return Err(conflict(format!("a workspace named {id:?} already exists: add the repo to it instead")));
                }
                let root = self.cfg.defaults.projects_dir.join(&id);
                if root.join(paths::CONFIG_FILENAME).exists() {
                    return Err(conflict(format!("{} already exists: pick another name", root.join(paths::CONFIG_FILENAME).display())));
                }
                if root.join(paths::SLOT_CONFIG_FILENAME).exists() {
                    return Err(conflict(format!("{} is a folder of the slot tool: import it (Import from slot), or pick another name", root.display())));
                }
                // A folder Crowmark didn't make is never written into
                // (whatever it is: a folder, a file, a link to somewhere).
                if root.symlink_metadata().is_ok() {
                    return Err(conflict(format!("{} already exists and Crowmark didn't make it: pick another name, or move it away", root.display())));
                }
                let (root2, repo2, name2) = (root.clone(), repo.clone(), name.clone());
                let (lines, m) = make_project(root.clone(), move |l| {
                    std::fs::create_dir_all(&root2).map_err(|e| format!("{}: {e}", root2.display()))?;
                    let q = |v: &str| toml::Value::String(v.to_string()).to_string();
                    let cfg = SlotConfig::parse(&format!("prefix = {}\nmemory = {}\n\n[[project]]\npath = {}\nname = {}\n",
                        q(&paths::sanitize_prefix(&name2)), q(&memory), q(&repo2.display().to_string()), q(&name2)))?;
                    cfg.save(&root2)?;
                    l(format!("wrote {}", root2.join(paths::CONFIG_FILENAME).display()));
                    Ok(())
                }).await?;
                log.extend(lines);
                let mut ws = workspaces::from_project(&root, 1).map_err(|e| { m.undo(); ApiError::Internal(e) })?;
                ws.memory = workspaces::memory_for(gb);
                ws_id = ws.id.clone();
                made = Some(m);
                list.push(ws);
            }
        } else {
            return Err(bad("give repo (a git repository path), workspace with new_crow, or import (a slot folder)"));
        }
        match self.commit_workspaces(list) {
            Ok(l) => log.extend(l),
            Err(e) => {
                if let Some(m) = &made {
                    m.undo();
                }
                return Err(e);
            }
        }
        self.refresh_agents(true).await;
        self.record(None, "project.added", actor, json!({"workspace": ws_id, "log": log, "skipped": skipped, "warnings": warnings})).map_err(ApiError::Internal)?;
        Ok(json!({"workspace": ws_id, "log": log, "skipped": skipped, "warnings": warnings}))
    }

    pub async fn set_mode_cap(&self, ws_id: &str, cap: &str, actor: &str) -> Result<(), ApiError> {
        if !matches!(cap, "manual" | "assisted" | "auto") {
            return Err(bad("mode_cap: manual, assisted or auto"));
        }
        let _guard = self.ws_edit.lock().await;
        if self.cfg.workspaces.iter().any(|w| w.id == ws_id) {
            return Err(conflict("this workspace is set in crowmark.toml: change mode_cap there"));
        }
        let mut list = self.workspaces();
        let ws = list.iter_mut().find(|w| w.id == ws_id).ok_or_else(|| ApiError::NotFound(format!("no workspace {ws_id}")))?;
        ws.mode_cap = cap.to_string();
        self.commit_workspaces(list)?;
        self.record(None, "workspace.mode_cap", actor, json!({"workspace": ws_id, "mode_cap": cap})).map_err(ApiError::Internal)?;
        Ok(())
    }

    /// How many agent sandboxes the crow may grow to (1–8). Refused for a
    /// workspace set in crowmark.toml (change it there).
    pub async fn set_max_sandboxes(&self, ws_id: &str, n: u32, actor: &str) -> Result<(), ApiError> {
        if !(1..=crate::config::MAX_SANDBOXES).contains(&n) {
            return Err(bad(format!("max_sandboxes: 1–{}", crate::config::MAX_SANDBOXES)));
        }
        let _guard = self.ws_edit.lock().await;
        if self.cfg.workspaces.iter().any(|w| w.id == ws_id) {
            return Err(conflict("this workspace is set in crowmark.toml: change max_sandboxes there"));
        }
        let mut list = self.workspaces();
        let ws = list.iter_mut().find(|w| w.id == ws_id).ok_or_else(|| ApiError::NotFound(format!("no workspace {ws_id}")))?;
        let was = ws.max_sandboxes;
        ws.max_sandboxes = n;
        self.commit_workspaces(list)?;
        self.record(None, "workspace.max_sandboxes", actor, json!({"workspace": ws_id, "max_sandboxes": n, "was": was})).map_err(ApiError::Internal)?;
        self.wake.notify_one();
        Ok(())
    }

    /// Update the crow's clones from your repos (fast-forward only).
    pub async fn pull(&self, ws_id: &str, actor: &str) -> Result<Value, ApiError> {
        let ws = self.workspace(ws_id).ok_or_else(|| ApiError::NotFound(format!("no workspace {ws_id}")))?;
        let (root, crow) = (ws.root.clone(), ws.crow);
        let sandbox = runner::agent1(&ws).map_err(ApiError::Internal)?;
        let results = blocking(move || {
            let cfg = SlotConfig::load(&root)?;
            let sh = ops::sandbox_shell(sandbox);
            Ok(cfg.projects.iter().map(|p| match ops::pull(&root, &cfg, crow, &p.name, &sh) {
                Ok(m) => json!({"project": p.name, "ok": true, "message": m}),
                Err(e) => json!({"project": p.name, "ok": false, "message": e}),
            }).collect::<Vec<_>>())
        }).await?;
        self.record(None, "project.pulled", actor, json!({"workspace": ws_id, "results": results})).map_err(ApiError::Internal)?;
        Ok(json!({"results": results}))
    }

    /// A card's changes against the base it was planned on (with uncommitted work).
    pub async fn diff(&self, id: &str) -> Result<Value, ApiError> {
        let t = self.state.lock().unwrap().tasks.get(id).cloned().ok_or_else(|| ApiError::NotFound(format!("no task {id}")))?;
        let ws = t.workspace.as_deref().and_then(|w| self.workspace(w)).ok_or_else(|| conflict("this card has no workspace"))?;
        let (Some(tree), Some(base), Some(project)) = (t.tree.clone(), t.diff_base.clone().or(t.base_sha.clone()), t.slot_project.clone()) else {
            return Err(conflict("no changes yet: the card hasn't been planned"));
        };
        const CAP: usize = 400_000;
        let path = runner::tree_path(&ws, &tree);
        let sandbox = if path.is_dir() { self.sandbox_of(&t).or_else(|| runner::agent1(&ws).ok()) } else { None };
        let c = runner::changes(&ws, &project, &tree, &base, sandbox).await.map_err(clone_refused)?;
        let (text, files, secrets) = (c.diff, c.files, c.secrets);
        let truncated = text.len() > CAP;
        let shown = if truncated { text[..text.floor_char_boundary(CAP)].to_string() } else { text };
        Ok(json!({"branch": tree, "base": base, "files": files, "diff": crate::secrets::redact(&shown), "truncated": truncated, "secrets": secrets}))
    }

    /// Send the card's branch to your repo. Refused if the changes look like
    /// they hold credentials, unless you say so explicitly.
    pub async fn push(&self, id: &str, allow_secrets: bool, actor: &str) -> Result<Value, ApiError> {
        let t = self.state.lock().unwrap().tasks.get(id).cloned().ok_or_else(|| ApiError::NotFound(format!("no task {id}")))?;
        if !matches!(t.status, Status::Ready | Status::Ended | Status::NeedsYou | Status::Done) {
            return Err(conflict(format!("task is {}: push once the build has stopped (Ready, ended or done)", format!("{:?}", t.status).to_lowercase())));
        }
        let ws = t.workspace.as_deref().and_then(|w| self.workspace(w)).ok_or_else(|| conflict("this card has no workspace"))?;
        let (Some(branch), Some(project)) = (t.tree.clone(), t.slot_project.clone()) else { return Err(conflict("nothing to push")) };
        // Stopped because the build changed terraform: that needs you in a manual session first.
        if t.status == Status::NeedsYou && t.question.as_ref().and_then(|q| q.get("source")).and_then(|v| v.as_str()) == Some("terraform") {
            return Err(conflict("the build changed terraform: take over (manual) and finish it there before pushing"));
        }
        let base = t.diff_base.clone().or(t.base_sha.clone()).ok_or_else(|| conflict("nothing to push"))?;
        // Uncommitted work isn't sent: say so rather than push half of it.
        if runner::tree_path(&ws, &branch).is_dir() {
            let sandbox = self.sandbox_of(&t).or_else(|| runner::agent1(&ws).ok());
            if let Ok(c) = runner::changes(&ws, &project, &branch, &base, sandbox).await {
                if let Some(dirty) = c.dirty.filter(|d| *d > 0) {
                    return Err(conflict(format!("{dirty} uncommitted file(s) in the worktree: commit them first (open a session), then push")));
                }
            }
        }
        // Copy the branch into your repo under a holding ref, check every
        // commit of it there (not the sandbox's word), then land it.
        let (root, crow, project2, branch2) = (ws.root.clone(), ws.crow, project.clone(), branch.clone());
        let ops::Staged { sha, host, known } = blocking(move || {
            let cfg = SlotConfig::load(&root)?;
            ops::stage_branch(&root, &cfg, crow, &project2, &branch2)
        }).await.map_err(|e| match e { ApiError::Internal(m) => conflict(format!("push failed: {m}")), e => e })?;
        // Everything the push brings that your repo didn't have before it,
        // not just base..head: commits planted on the branch before the card
        // was planned count too.
        let (h2, s2) = (host.clone(), sha.clone());
        let hist = blocking(move || Ok((git::new_history(&h2, &s2, &known)?, git::new_files(&h2, &s2, &known)?))).await;
        let ((patch, commits), files) = match hist {
            Ok(p) => p,
            Err(e) => { ops::drop_staged(&host, &branch); return Err(conflict(format!("push failed: can't read the branch's history: {}", match e { ApiError::Internal(m) => m, e => format!("{e:?}") }))); }
        };
        // Terraform only goes out after a session you drove (manual, or taken
        // over), wherever on the branch it is: commits planted on it before
        // planning or after the build's own checks count too. A background
        // build since that session means another look by you.
        let tf: Vec<&String> = files.iter().filter(|f| crate::auto::is_terraform_path(f)).collect();
        if !tf.is_empty() && !t.driven {
            ops::drop_staged(&host, &branch);
            return Err(ApiError::Conflict("the branch changes terraform files: take over (manual) and check them there before pushing".into(), json!({"files": tf})));
        }
        if patch.trim().is_empty() {
            // Nothing new for your repo: fine if it already has this branch's
            // work (pushing again), else there's nothing to push.
            let (h3, b3, s3) = (host.clone(), base.clone(), sha.clone());
            let changed = blocking(move || git::diff_commits(&h3, &b3, &s3, true)).await.map(|d| !d.trim().is_empty()).unwrap_or(false);
            if !changed {
                ops::drop_staged(&host, &branch);
                return Err(conflict("no committed changes on this branch yet"));
            }
        }
        // The patches, file names, authors and messages: all of it is sent.
        let found = crate::secrets::scan_history(&patch, &files, &commits);
        if !found.is_empty() && !allow_secrets {
            ops::drop_staged(&host, &branch);
            return Err(ApiError::Conflict("these changes look like they contain credentials; remove them, or push anyway if they're not real".into(), json!({"secrets": found})));
        }
        let (h3, br3, s3) = (host.clone(), branch.clone(), sha.clone());
        blocking(move || ops::land_branch(&h3, &br3, &s3)).await.map_err(|e| match e { ApiError::Internal(m) => conflict(format!("push failed: {m}")), e => e })?;
        let to = host.display().to_string();
        let data = json!({"branch": branch, "sha": sha, "to": to, "at": crate::journal::now_rfc3339(), "secrets_overridden": !found.is_empty()});
        self.record(Some(id), "branch.pushed", actor, data.clone()).map_err(ApiError::Internal)?;
        Ok(data)
    }

    /// Stop every agent sandbox of the workspace's crow. Refused while Crowmark runs something in it.
    /// The workspace is held: nothing new starts in it (which would wake the
    /// sandbox) until you start it again (`start_sandboxes`).
    pub async fn stop_sandboxes(&self, ws_id: &str, actor: &str) -> Result<Value, ApiError> {
        let ws = self.workspace(ws_id).ok_or_else(|| ApiError::NotFound(format!("no workspace {ws_id}")))?;
        let busy = |n: usize| conflict(format!("{n} card(s) are planning or building here: cancel them or wait"));
        let running = self.state.lock().unwrap().running_in(ws_id);
        if running > 0 {
            return Err(busy(running));
        }
        let was_held = self.state.lock().unwrap().is_held(Some(ws_id));
        if !was_held {
            self.record(None, "workspace.held", actor, json!({"workspace": ws_id})).map_err(ApiError::Internal)?;
        }
        // Something may have started between the check and the hold.
        let running = self.state.lock().unwrap().running_in(ws_id);
        if running > 0 {
            if !was_held {
                self.record(None, "workspace.released", "crowmark", json!({"workspace": ws_id, "reason": "a card started"})).map_err(ApiError::Internal)?;
            }
            return Err(busy(running));
        }
        // A cancelled run may still be stopping its process inside the
        // sandbox; that would start the sandbox again after we stop it.
        // Wait until every run of this workspace has finished.
        // So must a usage sample (`sample_agents`) being taken in one of them.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let sandboxes: Vec<String> = self.agents_of(&ws).into_iter().map(|a| a.sandbox).collect();
        while self.runs_in_flight(ws_id) > 0 || self.sampling_any(&sandboxes) {
            if std::time::Instant::now() > deadline {
                if !was_held {
                    self.record(None, "workspace.released", "crowmark", json!({"workspace": ws_id, "reason": "runs still stopping"})).map_err(ApiError::Internal)?;
                }
                return Err(conflict("a cancelled run is still stopping in the sandbox: try again in a minute"));
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        let names: Vec<String> = self.agents_of(&ws).into_iter().map(|a| a.sandbox).collect();
        let n2 = names.clone();
        if let Err(e) = blocking(move || { for n in &n2 { sbx::stop(n)?; } Ok(()) }).await {
            // Not stopped (sbx's daemon needs a restart): don't hold its cards either.
            if !was_held {
                self.record(None, "workspace.released", "crowmark", json!({"workspace": ws_id, "reason": "stop failed"})).map_err(ApiError::Internal)?;
            }
            return Err(match e { ApiError::Internal(m) => conflict(m), e => e });
        }
        names.iter().for_each(|n| self.forget_sample(n));
        self.refresh_agents(true).await;
        self.record(None, "sandbox.stopped", actor, json!({"workspace": ws_id, "sandboxes": names})).map_err(ApiError::Internal)?;
        Ok(json!({"stopped": names}))
    }

    /// Headless runs (plans, builds, reviews) of this workspace that haven't
    /// returned yet, cancelled ones included: a run is registered until it
    /// has finished, including stopping its process inside the sandbox. So
    /// are step jobs (they use the sandbox between runs too: checks, git).
    fn runs_in_flight(&self, ws_id: &str) -> usize {
        let steps: Vec<String> = self.steps.lock().unwrap().iter().cloned().collect();
        let runs: Vec<String> = self.cancels.lock().unwrap().keys().cloned().collect();
        let st = self.state.lock().unwrap();
        steps.iter().filter(|id| st.tasks.get(*id).is_some_and(|t| t.workspace.as_deref() == Some(ws_id))).count()
            + runs.iter().filter(|r| st.tasks.values().any(|t| t.workspace.as_deref() == Some(ws_id) && t.runs.iter().any(|x| x == *r))).count()
    }

    /// Lift the hold `stop_sandboxes` put on a workspace. The sandboxes start
    /// again on their next use (sbx starts a stopped sandbox on exec).
    pub fn start_sandboxes(&self, ws_id: &str, actor: &str) -> Result<Value, ApiError> {
        self.workspace(ws_id).ok_or_else(|| ApiError::NotFound(format!("no workspace {ws_id}")))?;
        let held = self.state.lock().unwrap().is_held(Some(ws_id));
        if held {
            self.record(None, "workspace.released", actor, json!({"workspace": ws_id})).map_err(ApiError::Internal)?;
            self.wake.notify_one();
        }
        Ok(json!({"released": held}))
    }

    /// Projects, their sandboxes and clones, for the UI and `crowmark status`.
    pub async fn projects_status(&self) -> Value {
        let mut out = Vec::new();
        for ws in self.workspaces() {
            let agents: Vec<Value> = {
                let st = self.state.lock().unwrap();
                self.agents_of(&ws).iter().map(|a| self.agent_view(&ws, a, &st)).collect()
            };
            let ws2 = ws.clone();
            let repos = tokio::task::spawn_blocking(move || {
                let Ok(cfg) = SlotConfig::load(&ws2.root) else { return vec![] };
                cfg.projects.iter().map(|p| {
                    let clone = ops::repo(&ws2.root, ws2.crow, &p.name);
                    let board = ws2.projects.iter().find(|(_, n)| *n == &p.name).map(|(id, _)| id.clone());
                    json!({"name": p.name, "repo": p.path, "board_project": board, "cloned": git::is_git_repo(&clone),
                           "branch": git::clone_head_branch(&clone).ok(), "base": runner::base_ref(&ws2, &cfg, &p.name)})
                }).collect::<Vec<_>>()
            }).await.unwrap_or_default();
            let (running, held) = {
                let st = self.state.lock().unwrap();
                (st.running_in(&ws.id), st.is_held(Some(&ws.id)))
            };
            out.push(json!({
                "id": ws.id, "root": ws.root, "crow": ws.crow, "mode_cap": ws.mode_cap, "imported_from": ws.imported_from,
                "from_config": self.cfg.workspaces.iter().any(|w| w.id == ws.id),
                "memory": ws.memory, "agents": agents, "projects": repos,
                "running": running, "held": held, "max_sandboxes": ws.max_sandboxes, "growing": self.growing(&ws.id).is_some(),
            }));
        }
        json!({"workspaces": out, "projects_dir": self.cfg.defaults.projects_dir})
    }
}
