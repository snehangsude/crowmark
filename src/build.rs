//! Manual-mode builds: an interactive Claude Code session in a terminal
//! Crowmark runs (see `term`), inside the task's worktree, resuming the
//! planning session so the plan is already in context. You drive it from the
//! UI (or the API).

use serde_json::{json, Value};
use std::sync::Arc;

use crate::app::{ApiError, App};
use crate::model::Binding;
use crate::state::{Status, Task};
use crate::term::Pane;

pub const MAX_INPUT: usize = 20_000;

/// How an interactive session starts.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Start {
    /// First manual session: resumes the planning session with the build brief.
    New,
    /// After it exited: `--continue` the latest session in the worktree.
    Reopen,
    /// You take over a headless build: resumes its session, no brief.
    TakeOver,
}

impl App {
    /// Start manual sessions for approved tasks, as admission allows.
    pub async fn schedule_builds(self: &Arc<Self>) {
        self.schedule_headless().await;
        let ready: Vec<Task> = {
            let st = self.state.lock().unwrap();
            if st.paused {
                return;
            }
            let mut v: Vec<Task> = st.tasks.values()
                .filter(|t| t.status == Status::Approved && t.approval.as_ref().map(|b| b.mode.as_str()) == Some("manual"))
                .filter(|t| !st.is_held(t.workspace.as_deref()))
                .cloned().collect();
            v.sort_by_key(|t| t.queued_seq);
            v
        };
        for t in ready {
            if let Err(e) = self.open_session(&t, Start::New).await {
                // Fail loudly rather than retry every tick; move the card to todo to plan again.
                let _ = self.record(Some(&t.id), "build.failed_to_start", "crowmark", json!({"error": e}));
                let _ = self.finish_inner(&t.id, "failed", Some(&format!("couldn't open the session: {e}")), "crowmark", true).await;
            }
        }
    }

    /// Open the session. Returns Ok(false) if admission said not yet.
    pub(crate) async fn open_session(self: &Arc<Self>, t: &Task, start: Start) -> Result<bool, String> {
        let ws = self.workspace(t.workspace.as_deref().unwrap_or("")).ok_or("its workspace was removed")?;
        let sandbox = self.sandbox_of(t).ok_or("no sandbox for this task")?;
        // Stopped with Stop sandbox: nothing starts there until you start it.
        if self.state.lock().unwrap().is_held(Some(&ws.id)) {
            return if start == Start::New { Ok(false) } else { Err(crate::app::HELD.to_string()) };
        }
        if self.room_on(&ws, &sandbox).is_err() {
            return Ok(false);
        }
        let reopen = start == Start::Reopen;
        let binding = t.approval.clone().ok_or("approved without a binding")?;
        let tree = t.tree.clone().ok_or("no worktree")?;
        let mut claude: Vec<String> = Vec::new();
        if reopen {
            // Most recent session in this worktree = this task's build session.
            claude.push("--continue".into());
        } else if start == Start::TakeOver {
            if let Some(s) = t.session_id.as_ref().or(t.plan_session.as_ref()) {
                claude.extend(["--resume".into(), s.clone()]);
            }
        } else if let Some(s) = &t.plan_session {
            claude.extend(["--resume".into(), s.clone()]);
        }
        claude.extend(["--model".into(), binding.models.build.clone()]);
        // Agents don't push; Crowmark does (Push branch), after a credential scan.
        claude.extend(["--disallowedTools".into(), "Bash(git push:*)".into()]);
        if start == Start::New {
            claude.push(build_prompt(t, &binding, t.plan_session.is_some()));
        }
        // Claude in the card's worktree, inside its sandbox (cwd: the crow folder the sandbox mounts).
        // It records its pid inside the sandbox: stopping the local `sbx exec`
        // doesn't stop Claude there, so stopping the session kills that pid too.
        let session_run = crate::slot::headless::new_run_id("session");
        let pidfile = crate::slot::headless::pidfile_path(&session_run);
        let argv = crate::slot::sbx::subdir_argv(&sandbox, &format!("trees/{}", crate::slot::paths::sanitize_ref(&tree)), &claude, Some(&pidfile));
        let crow_dir = crate::slot::paths::crow_dir(&ws.root, ws.crow);
        self.pre_trust(t, &sandbox, &tree).await;
        let (sb, run) = (sandbox.clone(), session_run.clone());
        let cleanup: crate::term::Cleanup = Box::new(move || { crate::slot::headless::kill_in_sandbox(&sb, &run); });
        let pane = self.term.open_with_cleanup(&crow_dir, &argv, Some(cleanup)).await?;
        self.record(Some(&t.id), "build.started", "crowmark", json!({
            "mode": binding.mode, "pane": pane, "window": tree, "session_run": session_run, "reopen": reopen, "take_over": start == Start::TakeOver,
            "resumed_plan_session": !reopen && t.plan_session.is_some(), "model": binding.models.build, "sandbox": sandbox,
        }))?;
        if self.open_in_terminal() {
            let (me, id) = (self.clone(), t.id.clone());
            tokio::spawn(async move { me.auto_open_terminal(&id).await });
        }
        Ok(true)
    }

    /// Mark the card's worktree and its clone trusted in Claude Code inside
    /// the sandbox, so the session doesn't open on its trust dialog (see
    /// `slot::trust`). If that fails the session still starts (the dialog
    /// can be answered in it), and the failure is journaled.
    async fn pre_trust(&self, t: &Task, sandbox: &str, tree: &str) {
        let dirs = crate::slot::trust::card_dirs(tree, t.slot_project.as_deref());
        let sb = sandbox.to_string();
        let r = tokio::task::spawn_blocking(move || crate::slot::trust::trust(&sb, &dirs)).await.unwrap_or_else(|e| Err(e.to_string()));
        let _ = match r {
            Ok(r) if r.written => self.record(Some(&t.id), "session.trusted", "crowmark", json!({"folders": r.dirs, "config": r.file})),
            Ok(_) => return,
            Err(e) => self.record(Some(&t.id), "session.trust_failed", "crowmark", json!({"error": e})),
        };
    }

    /// Notice sessions that exited (or whose window was closed).
    pub async fn check_sessions(self: &Arc<Self>) {
        let live: Vec<(String, String)> = {
            let st = self.state.lock().unwrap();
            st.tasks.values().filter(|t| t.status == Status::Building).filter_map(|t| Some((t.id.clone(), t.pane.clone()?))).collect()
        };
        for (id, pane) in live {
            if self.term.closing() {
                return; // shutting down: the next start reports these as closed
            }
            let data = match self.term.pane(&pane).await {
                Pane::Alive => continue,
                Pane::Dead { status } => json!({"exit_status": status, "reason": match status {
                    Some(0) => "the session exited".to_string(),
                    Some(n) => format!("the session exited with status {n}"),
                    None => "the session exited".to_string(),
                }}),
                Pane::Gone => json!({"exit_status": null, "reason": "the session closed when Crowmark restarted: reopen to continue it"}),
            };
            // Re-check under the journal: a cancel may have landed meanwhile.
            if self.state.lock().unwrap().tasks.get(&id).map(|t| t.status) == Some(Status::Building) {
                let _ = self.record(Some(&id), "build.ended", "crowmark", data);
                self.wake.notify_one();
            }
        }
    }

    fn task_in(&self, id: &str, want: &[Status]) -> Result<Task, ApiError> {
        let t = self.state.lock().unwrap().tasks.get(id).cloned().ok_or_else(|| ApiError::NotFound(format!("no task {id}")))?;
        if !want.contains(&t.status) {
            let names: Vec<String> = want.iter().map(|s| format!("{s:?}").to_lowercase()).collect();
            return Err(ApiError::Conflict(format!("task is {}, needs to be {}", format!("{:?}", t.status).to_lowercase(), names.join(" or ")), json!({})));
        }
        Ok(t)
    }

    /// Type into the live session (the UI's prompt box). You only; never the master agent.
    pub async fn send(&self, id: &str, text: &str) -> Result<(), ApiError> {
        let t = self.task_in(id, &[Status::Building])?;
        let text = text.trim_end_matches(['\n', '\r']);
        if text.trim().is_empty() {
            return Err(ApiError::Bad("nothing to send".into()));
        }
        if text.chars().count() > MAX_INPUT {
            return Err(ApiError::Bad(format!("message is over {MAX_INPUT} characters")));
        }
        if text.chars().any(|c| c.is_control() && c != '\n' && c != '\t') {
            return Err(ApiError::Bad("message contains control characters".into()));
        }
        let pane = t.pane.clone().ok_or_else(|| ApiError::Internal("building without a pane".into()))?;
        if self.term.pane(&pane).await != Pane::Alive {
            return Err(ApiError::Conflict("the session has exited".into(), json!({})));
        }
        self.term.send(&pane, text).await.map_err(ApiError::Internal)?;
        let shown: String = text.chars().take(2000).collect();
        self.record(Some(id), "build.input", "you", json!({"text": shown, "chars": text.chars().count()})).map_err(ApiError::Internal)?;
        Ok(())
    }

    /// A card's live session that a terminal can attach to (`crowmark
    /// attach`, Open in terminal): the card and its session id. Anything
    /// else is refused, saying why.
    pub async fn attachable(&self, id: &str) -> Result<(Task, String), ApiError> {
        let t = self.state.lock().unwrap().tasks.get(id).cloned().ok_or_else(|| ApiError::NotFound(format!("no task {id}")))?;
        let status = format!("{:?}", t.status).to_lowercase();
        let pane = match (t.status, t.pane.clone()) {
            (Status::Building, Some(p)) => p,
            (Status::Building, None) => return Err(ApiError::Conflict(
                "this card builds on its own (assisted or auto): it has no terminal session. Take over to drive it yourself, then attach".into(), json!({}))),
            (Status::Ended, _) => return Err(ApiError::Conflict("the card's session has exited: reopen it first (Reopen session)".into(), json!({}))),
            _ => return Err(ApiError::Conflict(format!(
                "card is {status}: only a live manual session can be attached (approve it in manual mode, or take over a build)"), json!({}))),
        };
        match self.term.pane(&pane).await {
            Pane::Alive => Ok((t, pane)),
            Pane::Dead { .. } => Err(ApiError::Conflict("the card's session has exited: reopen it first (Reopen session)".into(), json!({}))),
            Pane::Gone => Err(ApiError::Conflict("the card's session is gone (Crowmark restarted): reopen it first".into(), json!({}))),
        }
    }

    /// `crowmark attach <card>` against this server, for a terminal Crowmark opens.
    fn attach_command(&self, card: &str) -> Result<crate::opener::Attach, String> {
        if !crate::opener::valid_card(card) {
            return Err(format!("{card:?} isn't a card id"));
        }
        let exe = std::env::current_exe().map_err(|e| format!("can't find this program's path: {e}"))?;
        let token_file = crate::auth::env_token("admin").is_none().then(|| crate::auth::token_path(&self.cfg.data_dir, "admin").to_string_lossy().to_string());
        Ok(crate::opener::Attach { exe: exe.to_string_lossy().to_string(), card: card.into(), url: self.cfg.local_url(), token_file })
    }

    async fn open_terminal_for(&self, card: &str) -> Result<crate::opener::Opened, String> {
        let a = self.attach_command(card)?;
        let dir = self.cfg.data_dir.clone();
        tokio::task::spawn_blocking(move || crate::opener::open(&a, &dir, crate::auth::env_token("admin").as_deref())).await.map_err(|e| e.to_string())
    }

    /// Open in terminal: your terminal app, attached to the card's live
    /// session; or, where Crowmark can't open one (no desktop, the Docker
    /// image), the command to paste.
    pub async fn open_terminal(&self, id: &str, actor: &str) -> Result<Value, ApiError> {
        let (t, _) = self.attachable(id).await?;
        match self.open_terminal_for(&t.id).await.map_err(ApiError::Internal)? {
            crate::opener::Opened::Yes { terminal } => {
                self.record(Some(&t.id), "session.terminal_opened", actor, json!({"terminal": terminal})).map_err(ApiError::Internal)?;
                Ok(json!({"opened": true, "terminal": terminal}))
            }
            crate::opener::Opened::Paste { command, why } => Ok(json!({"opened": false, "command": command, "why": why})),
        }
    }

    /// "Open manual sessions in my terminal" is on and a session started.
    async fn auto_open_terminal(&self, id: &str) {
        if self.attachable(id).await.is_err() {
            return;
        }
        let (kind, data) = match self.open_terminal_for(id).await {
            Ok(crate::opener::Opened::Yes { terminal }) => ("session.terminal_opened", json!({"terminal": terminal, "auto": true})),
            Ok(crate::opener::Opened::Paste { command, why }) => ("session.terminal_not_opened", json!({"why": why, "command": command, "auto": true})),
            Err(e) => ("session.terminal_not_opened", json!({"why": e, "auto": true})),
        };
        let _ = self.record(Some(id), kind, "crowmark", data);
    }

    /// Open manual sessions in your terminal: the UI's switch, else the config's default.
    pub fn open_in_terminal(&self) -> bool {
        self.state.lock().unwrap().open_in_terminal.unwrap_or(self.cfg.defaults.open_sessions_in_terminal)
    }

    pub fn set_open_in_terminal(&self, on: bool, actor: &str) -> Result<(), String> {
        self.record(None, "settings.changed", actor, json!({"open_sessions_in_terminal": on})).map(|_| ())
    }

    /// The session's screen, as text (also works after it exited).
    pub async fn screen(&self, id: &str, lines: u32) -> Result<Value, ApiError> {
        let t = self.task_in(id, &[Status::Building, Status::Ended])?;
        let pane = t.pane.clone().ok_or_else(|| ApiError::NotFound("no session screen for this task".into()))?;
        let state = self.term.pane(&pane).await;
        if state == Pane::Gone {
            return Err(ApiError::NotFound("the session is gone (Crowmark restarted): reopen to continue it".into()));
        }
        let text = self.term.capture(&pane, lines.clamp(10, 5000)).await.map_err(ApiError::Internal)?;
        let (rows, cols) = self.term.size(&pane).unwrap_or((crate::term::ROWS, crate::term::COLS));
        // Terminals attached (`crowmark attach`) and the size they gave it.
        Ok(json!({"text": text, "alive": state == Pane::Alive, "status": t.status, "rows": rows, "cols": cols, "attached": self.term.viewers(&pane)}))
    }

    pub async fn reopen(self: &Arc<Self>, id: &str) -> Result<Value, ApiError> {
        let t = self.task_in(id, &[Status::Ended])?;
        if self.state.lock().unwrap().paused {
            return Err(ApiError::Conflict("paused: no new cards start".into(), json!({})));
        }
        if let Some(old) = &t.pane {
            self.term.stop(old).await;
        }
        match self.open_session(&t, Start::Reopen).await {
            Ok(true) => Ok(json!({"ok": true})),
            Ok(false) => Err(ApiError::Conflict(self.admission_reason(&t).unwrap_or("no room".into()), json!({}))),
            Err(e) => Err(ApiError::Internal(e)),
        }
    }

    pub async fn finish(self: &Arc<Self>, id: &str, outcome: &str, note: Option<&str>) -> Result<(), ApiError> {
        if !matches!(outcome, "done" | "failed") {
            return Err(ApiError::Bad("outcome must be done or failed".into()));
        }
        self.finish_with(id, outcome, note, "you", true).await
    }

    /// Mark done/failed (from the UI, the API or a board drag), with the same checks.
    pub(crate) async fn finish_with(self: &Arc<Self>, id: &str, outcome: &str, note: Option<&str>, actor: &str, move_card: bool) -> Result<(), ApiError> {
        let t = self.task_in(id, &[Status::Ended, Status::NeedsYou, Status::Ready])?;
        if outcome == "done" && t.status == Status::NeedsYou && t.question.as_ref().and_then(|q| q.get("source")).and_then(|v| v.as_str()) == Some("terraform") {
            return Err(ApiError::Conflict("terraform changes need a manual session before they can be marked done: take over first".into(), json!({})));
        }
        self.finish_inner(id, outcome, note, actor, move_card).await
    }

    pub(crate) async fn finish_inner(self: &Arc<Self>, id: &str, outcome: &str, note: Option<&str>, actor: &str, move_card: bool) -> Result<(), ApiError> {
        let t = self.state.lock().unwrap().tasks.get(id).cloned();
        self.record(Some(id), "task.finished", actor, json!({"outcome": outcome, "note": note})).map_err(ApiError::Internal)?;
        if let Some(p) = t.as_ref().and_then(|t| t.pane.clone()) {
            self.term.stop(&p).await;
        }
        // Done: its worktrees go (the branch stays, pushed or not). Failed: kept to look at.
        if outcome == "done" {
            if let Some(t) = &t {
                if let (Some(ws), Some(p), Some(tree)) = (t.workspace.as_deref().and_then(|w| self.workspace(w)), &t.slot_project, &t.tree) {
                    match crate::runner::remove_trees(&ws, p, tree, self.sandbox_of(t).or_else(|| crate::runner::agent1(&ws).ok())).await {
                        Ok(()) => { let _ = self.record(Some(id), "tree.removed", "crowmark", json!({"tree": tree})); }
                        Err(e) => { let _ = self.record(Some(id), "tree.remove_failed", "crowmark", json!({"tree": tree, "error": e})); }
                    }
                }
            }
        }
        if move_card {
            let me = self.clone();
            let id2 = id.to_string();
            let col = if outcome == "done" { "done" } else { "backlog" };
            let res = tokio::task::spawn_blocking(move || me.board.move_task(&id2, col)).await.map_err(|e| ApiError::Internal(e.to_string()))?;
            if let Err(e) = res {
                let _ = self.record(Some(id), "board.update_failed", "crowmark", json!({"error": e}));
            }
        }
        self.wake.notify_one();
        Ok(())
    }

    pub fn admission_reason(&self, t: &Task) -> Option<String> {
        let ws = self.workspace(t.workspace.as_deref()?)?;
        self.room_on(&ws, &self.sandbox_of(t)?).err()
    }
}

pub fn build_prompt(t: &Task, b: &Binding, plan_in_context: bool) -> String {
    let mut p = String::new();
    p.push_str("Your plan was approved. Build it now, in this worktree.\n\n");
    p.push_str("Mode: manual. The user is watching and approves each action, so ask them about anything outside the plan.\n");
    if !plan_in_context {
        if let Some(plan) = &t.plan {
            p.push_str("\nThe approved plan:\n\n");
            p.push_str(&plan.text);
            p.push('\n');
        }
    }
    if let Some(plan) = &t.plan {
        if !plan.checks.is_empty() {
            p.push_str("\nWhen you're done, run these checks and report the results (a check passes only when it exits 0):\n");
            for c in &plan.checks {
                p.push_str(&format!("- {c}\n"));
            }
        }
    }
    p.push_str(&format!("\nCommit on this worktree's branch. Approval: {} (budget: {}).\n",
        &b.plan_hash[..12.min(b.plan_hash.len())], b.budget.describe()));
    p
}
