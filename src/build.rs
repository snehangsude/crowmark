//! Manual-mode builds: an interactive Claude Code session in a terminal
//! Crowmark runs (see `term`), inside the task's worktree, resuming the
//! planning session so the plan is already in context. You drive it from the
//! UI (or the API).
//!
//! Every session resumes the card's conversation by id (`--resume`, never
//! `--continue`); one a headless run started is forked into an interactive
//! one so Claude Code's `/resume` lists it. If it's gone, the session starts
//! fresh with a brief from the card, and says so.

use serde_json::{json, Value};
use std::sync::Arc;

use crate::app::{ApiError, App};
use crate::model::Binding;
use crate::state::{Status, Task};
use crate::term::Pane;

pub const MAX_INPUT: usize = 20_000;
/// Why a session wasn't opened: the card changed between the request and the open.
pub(crate) const MOVED_ON: &str = "the card moved on meanwhile: look again";
/// A session that fails sooner than this shows Claude's last words on the card.
const QUICK_EXIT: std::time::Duration = std::time::Duration::from_secs(20);

/// How long Reopen waits for a step it stopped to be out of the worktree.
const STEP_STOP_LIMIT: std::time::Duration = std::time::Duration::from_secs(45);
const STILL_STOPPING: &str = "the card's checks are still stopping in the sandbox: try again in a moment";

/// How an interactive session starts.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Start {
    /// First manual session: resumes the planning session with the build brief.
    New,
    /// After it exited: resumes the card's conversation, by id.
    Reopen,
    /// You take over a headless build: resumes its conversation, no brief.
    TakeOver,
}

/// The conversation a session holds, decided like Reopen does: the card's
/// conversation resumed by id; one a headless run (or a session still
/// running) holds is forked into a new interactive one; if it's gone from
/// the sandbox, a fresh session with a new id.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Conversation {
    pub resume: Option<String>,
    pub fork: bool,
    /// The id given to a fork or a fresh session.
    pub new_id: Option<String>,
    /// The conversation that should have been resumed but isn't in the sandbox.
    pub missing: Option<String>,
}

impl Conversation {
    /// `source` checked in the sandbox: Some(true) there, Some(false) gone, None couldn't tell (resume anyway).
    pub fn decide(source: Option<String>, found: Option<bool>, fork_it: bool) -> Conversation {
        let missing = source.clone().filter(|_| found == Some(false));
        let resume = source.filter(|_| missing.is_none());
        let fork = resume.is_some() && fork_it;
        let new_id = (resume.is_none() || fork).then(crate::slot::sessions::new_id);
        Conversation { resume, fork, new_id, missing }
    }

    /// claude's arguments for it.
    pub fn args(&self) -> Vec<String> {
        let mut v: Vec<String> = Vec::new();
        if let Some(s) = &self.resume {
            v.extend(["--resume".into(), s.clone()]);
            if self.fork {
                v.push("--fork-session".into());
            }
        }
        if let Some(id) = &self.new_id {
            v.extend(["--session-id".into(), id.clone()]);
        }
        v
    }

    /// The id the session holds.
    pub fn session_id(&self) -> Option<String> {
        self.new_id.clone().or(self.resume.clone())
    }

    pub fn notice(&self) -> Option<String> {
        self.missing.as_ref().map(|id| format!(
            "The card's earlier conversation ({id}) wasn't found in the sandbox: this is a fresh Claude Code session, briefed from the card."))
    }
}

/// The card's latest conversation, and whether a headless run holds it.
fn card_conversation(t: &Task) -> (Option<String>, bool) {
    match &t.session_id {
        Some(s) => (Some(s.clone()), t.session_headless),
        None => (t.plan_session.clone(), true),
    }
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
                .filter(|t| t.status == Status::Approved && !t.next_is_headless())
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
        // One open per card at a time, and for the card as it is now, not
        // as it was when the caller read it: two requests (the scheduler
        // and a click, two clicks) never open two terminals for one card.
        let Some(_opening) = self.claim_opening(&t.id) else {
            return if start == Start::New { Ok(false) } else { Err(MOVED_ON.to_string()) };
        };
        // Never two of them in the worktree: a step that was stopped for this is over first.
        if start == Start::Reopen {
            self.step_over(&t.id).await?;
        }
        let wants = |n: &Task| match start {
            Start::New => n.status == Status::Approved && !n.take_over && n.approval_digest == t.approval_digest,
            Start::Reopen => reopens_from(n) && n.status == t.status,
            Start::TakeOver => matches!(n.status, Status::Approved | Status::NeedsYou | Status::Ready | Status::Building) && n.status == t.status,
        };
        let t = &match self.state.lock().unwrap().tasks.get(&t.id).cloned() {
            Some(n) if wants(&n) => n,
            _ => return if start == Start::New { Ok(false) } else { Err(MOVED_ON.to_string()) },
        };
        // Stopped with Stop sandbox: nothing starts there until you start it.
        if self.state.lock().unwrap().is_held(Some(&ws.id)) {
            return if start == Start::New { Ok(false) } else { Err(crate::app::HELD.to_string()) };
        }
        if self.room_on(&ws, &sandbox).is_err() {
            return Ok(false);
        }
        let reopen = start == Start::Reopen;
        let binding = t.approval.clone().ok_or("approved without a binding")?;
        let tree = t.tree.clone().filter(|_| !t.tree_removed).ok_or("the card has no worktree (it was removed)")?;
        // The conversation to resume, always by id (`--continue` can't see
        // conversations `claude -p` started: see `slot::sessions`).
        let (source, headless) = match start {
            Start::New => (t.plan_session.clone(), true),
            _ => card_conversation(t),
        };
        let conv = self.conversation(t, &sandbox, &tree, source, headless).await;
        let mut claude = conv.args();
        claude.extend(["--model".into(), binding.models.build.clone()]);
        // Agents don't push; Crowmark does (Push branch), after a credential scan.
        claude.extend(["--disallowedTools".into(), "Bash(git push:*)".into()]);
        // (After `--`: --disallowedTools takes every argument up to the next option.)
        if start == Start::New {
            crate::slot::sessions::push_prompt(&mut claude, build_prompt(t, &binding, conv.resume.is_some()));
        } else if conv.resume.is_none() {
            crate::slot::sessions::push_prompt(&mut claude, recovery_prompt(t, conv.missing.is_some()));
        }
        let notice = conv.notice();
        let (resume, fork, new_id, missing) = (conv.resume.clone(), conv.fork, conv.new_id.clone(), conv.missing.clone());
        // Claude in the card's worktree, inside its sandbox (cwd: the crow folder the sandbox mounts).
        // It records its pid inside the sandbox: stopping the local `sbx exec`
        // doesn't stop Claude there, so stopping the session kills that pid too.
        let session_run = crate::slot::headless::new_run_id("session");
        let pidfile = crate::slot::headless::pidfile_path(&session_run);
        let banner = notice.as_ref().map(|n| format!("Crowmark: {n}"));
        let argv = crate::slot::sbx::subdir_argv(&sandbox, &format!("trees/{}", crate::slot::paths::sanitize_ref(&tree)), &claude, Some(&pidfile), banner.as_deref());
        let crow_dir = crate::slot::paths::crow_dir(&ws.root, ws.crow);
        self.pre_trust(t, &sandbox, &tree).await;
        let (sb, run) = (sandbox.clone(), session_run.clone());
        let cleanup: crate::term::Cleanup = Box::new(move || { crate::slot::headless::kill_in_sandbox(&sb, &run); });
        // Checked again under the journal's lock right before the terminal
        // opens (the lookups above take a while), and once more with the
        // entry itself: a card cancelled or finished meanwhile gets no
        // session, and a terminal opened for it is closed again.
        if !self.state.lock().unwrap().tasks.get(&t.id).is_some_and(wants) {
            return if start == Start::New { Ok(false) } else { Err(MOVED_ON.to_string()) };
        }
        let pane = self.term.open_with_cleanup(&crow_dir, &argv, Some(cleanup)).await?;
        let recorded = self.record_if(Some(&t.id), vec![("build.started", "crowmark", json!({
            "mode": binding.mode, "pane": pane, "window": tree, "session_run": session_run, "reopen": reopen, "take_over": start == Start::TakeOver,
            "resumed_plan_session": start == Start::New && resume.is_some(), "model": binding.models.build, "sandbox": sandbox,
            "session_id": new_id.clone().or(resume.clone()), "resumed": resume, "forked": fork, "session_missing": missing, "notice": notice,
        }))], |st| if st.tasks.get(&t.id).is_some_and(wants) { Ok(()) } else { Err(ApiError::Conflict(MOVED_ON.into(), json!({}))) });
        if let Err(e) = recorded {
            self.term.stop(&pane).await;
            return match e {
                ApiError::Conflict(..) if start == Start::New => Ok(false),
                e => Err(e.message().to_string()),
            };
        }
        if self.open_in_terminal() {
            let (me, id) = (self.clone(), t.id.clone());
            tokio::spawn(async move { me.auto_open_terminal(&id).await });
        }
        Ok(true)
    }

    /// Look for `source` where a session in the card's worktree `tree` would
    /// find it, in the sandbox, and decide the conversation (see [`Conversation`]).
    pub(crate) async fn conversation(&self, t: &Task, sandbox: &str, tree: &str, source: Option<String>, fork_it: bool) -> Conversation {
        // Only an id is ever resumed (older journals may hold what a run printed).
        let source = source.filter(|s| crate::slot::sessions::plain_id(s));
        let mut found = None;
        if let Some(s) = &source {
            let (sb, id, dir) = (sandbox.to_string(), s.clone(), format!("trees/{}", crate::slot::paths::sanitize_ref(tree)));
            match tokio::task::spawn_blocking(move || crate::slot::sessions::exists(&sb, &id, &dir)).await.unwrap_or_else(|e| Err(e.to_string())) {
                Ok(f) => found = Some(f),
                // Can't tell: resume anyway (Claude Code says so if it isn't there).
                Err(e) => { let _ = self.record(Some(&t.id), "session.check_failed", "crowmark", json!({"session": s, "error": e})); }
            }
        }
        Conversation::decide(source, found, fork_it)
    }

    /// `crowmark start --card`: Claude Code in the card's worktree, in your
    /// own terminal. The conversation is chosen as Reopen chooses it; while
    /// the card's build or session is running it's forked (that run keeps
    /// the original), and the session isn't made the card's. Otherwise a
    /// fork or fresh session becomes the card's conversation (journaled), so
    /// the next session resumes it instead of forking again.
    pub async fn terminal_session(&self, id: &str, sandbox: Option<&str>) -> Result<Value, ApiError> {
        let t = self.state.lock().unwrap().tasks.get(id).cloned().ok_or_else(|| ApiError::NotFound(format!("no task {id}")))?;
        let tree = t.tree.clone().ok_or_else(|| ApiError::Conflict("that card has no worktree yet (it's planned first)".into(), json!({})))?;
        if t.tree_removed {
            return Err(ApiError::Conflict(format!("that card's worktree was removed (its branch {tree} stays): move it to To do to plan it again"), json!({})));
        }
        self.workspace(t.workspace.as_deref().unwrap_or("")).ok_or_else(|| ApiError::Conflict("that card's workspace was removed".into(), json!({})))?;
        let sandbox = match sandbox {
            // Another agent sandbox of the crow (`--agent`): one Crowmark knows.
            Some(sb) => {
                let known = self.workspaces().iter().any(|w| self.agents_of(w).iter().any(|a| a.sandbox == sb));
                if !known {
                    return Err(ApiError::Bad(format!("{sb:?} isn't an agent sandbox of a project")));
                }
                sb.to_string()
            }
            None => self.sandbox_of(&t).ok_or_else(|| ApiError::Conflict("no sandbox for this card".into(), json!({})))?,
        };
        let in_use = t.status == Status::Building;
        let (source, headless) = card_conversation(&t);
        let conv = self.conversation(&t, &sandbox, &tree, source, headless || in_use).await;
        let mut claude = conv.args();
        if let Some(b) = &t.approval {
            claude.extend(["--model".into(), b.models.build.clone()]);
        }
        // Agents don't push; Crowmark does.
        claude.extend(["--disallowedTools".into(), "Bash(git push:*)".into()]);
        if conv.resume.is_none() {
            crate::slot::sessions::push_prompt(&mut claude, recovery_prompt(&t, conv.missing.is_some()));
        }
        let adopted = conv.new_id.is_some() && !in_use;
        self.record(Some(id), "session.terminal", "you", json!({
            "sandbox": sandbox, "tree": tree, "session_id": conv.session_id(), "resumed": conv.resume, "forked": conv.fork,
            "session_missing": conv.missing, "notice": conv.notice(), "adopted": adopted,
        })).map_err(ApiError::Internal)?;
        Ok(json!({"sandbox": sandbox, "tree": tree, "subdir": format!("trees/{}", crate::slot::paths::sanitize_ref(&tree)),
                  "claude": claude, "session_id": conv.session_id(), "notice": conv.notice(), "adopted": adopted}))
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
                Pane::Dead { status } => {
                    let mut reason = match status {
                        Some(0) => "the session exited".to_string(),
                        Some(n) => format!("the session exited with status {n}"),
                        None => "the session exited".to_string(),
                    };
                    // Over in a few seconds, with an error: what Claude said is the reason.
                    let quick = self.term.ran_for(&pane).map(|d| d < QUICK_EXIT).unwrap_or(false);
                    let mut tail = None;
                    if quick && status.map(|n| n != 0).unwrap_or(false) {
                        if let Ok(text) = self.term.capture(&pane, 40).await {
                            let lines = last_lines(&text, 5);
                            if let Some(last) = lines.last() {
                                reason = format!("Claude exited: {last} (status {})", status.unwrap_or(1));
                            }
                            tail = Some(lines);
                        }
                    }
                    // Claude left as asked (/exit, Ctrl+C or Ctrl+D twice: all
                    // exit 0): the checks and the review are next. Not when it
                    // failed, nor when Crowmark is closing it.
                    let check = status == Some(0) && !self.term.closing();
                    json!({"exit_status": status, "reason": reason, "screen_tail": tail, "check_next": check})
                }
                Pane::Gone => json!({"exit_status": null, "reason": "the session closed when Crowmark restarted: reopen to continue it", "check_next": false}),
            };
            // Re-check under the journal: a cancel may have landed meanwhile.
            let ended = self.record_if(Some(&id), vec![("build.ended", "crowmark", data)], |st| match st.tasks.get(&id) {
                Some(t) if t.status == Status::Building && t.pane.as_deref() == Some(&pane) => Ok(()),
                _ => Err(ApiError::Conflict(String::new(), json!({}))),
            });
            if ended.is_ok() {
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
        let pane = t.pane.clone().ok_or_else(|| ApiError::Conflict(
            "this card builds on its own (assisted or auto): it has no terminal session. Answer it when it stops, or take over".into(), json!({})))?;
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

    /// Open the card's session again: after it ended, or from where its
    /// checks and review left the card (stopped for you, or Ready). While a
    /// step of Crowmark's own runs (or waits to), that step is stopped first
    /// and the session opens once nothing of it is left in the worktree.
    pub async fn reopen(self: &Arc<Self>, id: &str) -> Result<Value, ApiError> {
        // (Again when its checks start, or end, under the request.)
        for _ in 0..5 {
            let t = self.state.lock().unwrap().tasks.get(id).cloned().ok_or_else(|| ApiError::NotFound(format!("no task {id}")))?;
            let stepping = matches!(t.status, Status::Approved | Status::Building) && t.pane.is_none() && t.had_session();
            if !stepping && !reopens_from(&t) {
                return Err(ApiError::Conflict(format!("task is {}: only a card whose session ended can be reopened", format!("{:?}", t.status).to_lowercase()), json!({})));
            }
            {
                let st = self.state.lock().unwrap();
                if st.paused {
                    return Err(ApiError::Conflict("paused: no new cards start".into(), json!({})));
                }
                if st.is_held(t.workspace.as_deref()) {
                    return Err(ApiError::Conflict(crate::app::HELD.into(), json!({})));
                }
            }
            // (A running step holds the place the session takes.)
            if t.status != Status::Building {
                if let Some(why) = self.admission_reason(&t) {
                    return Err(ApiError::Conflict(why, json!({})));
                }
            }
            let stopped = if stepping {
                let phase = t.phase.clone().or(t.resume.clone()).unwrap_or_else(|| "build".into());
                let same = |st: &crate::state::State| match st.tasks.get(id) {
                    Some(n) if n.status == t.status && n.pane.is_none() => Ok(()),
                    _ => Err(ApiError::Conflict(String::new(), json!({}))),
                };
                let mut now = None;
                match self.record_if(Some(id), vec![("step.stopped", "you", json!({"phase": phase, "reason": "you reopened the session"}))],
                    |st| { same(st)?; now = st.tasks.get(id).cloned(); Ok(()) }) {
                    Ok(_) => {}
                    Err(ApiError::Conflict(..)) => continue,
                    Err(e) => return Err(e),
                }
                self.stop_step_runs(now.as_ref().unwrap_or(&t));
                Some(phase)
            } else {
                None
            };
            if let Some(old) = &t.pane {
                self.term.stop(old).await;
            }
            let Some(now) = self.state.lock().unwrap().tasks.get(id).cloned() else { continue };
            let opened = self.open_session(&now, Start::Reopen).await;
            if matches!(opened, Ok(true)) {
                return Ok(json!({"ok": true}));
            }
            // No session after all: the checks that were stopped for it run again.
            if stopped.as_deref().is_some_and(|p| p == "checks" || p == "review") {
                let _ = self.record_if(Some(id), vec![("step.resumed", "crowmark", json!({"phase": "checks", "reason": "the session couldn't be reopened"}))], |st| match st.tasks.get(id) {
                    Some(n) if n.status == Status::Ended && !self.opening.lock().unwrap().contains(id) => Ok(()),
                    _ => Err(ApiError::Conflict(String::new(), json!({}))),
                });
                self.wake.notify_one();
            }
            match opened {
                Err(e) if e == MOVED_ON && stopped.is_none() && self.state.lock().unwrap().tasks.get(id).is_some_and(|n| n.pane.is_none() && n.status != t.status) => continue,
                Err(e) => return Err(session_error(e)),
                _ => return Err(ApiError::Conflict(self.admission_reason(&t).unwrap_or("no room".into()), json!({}))),
            }
        }
        Err(ApiError::Conflict(MOVED_ON.into(), json!({})))
    }

    /// Stop what a card's headless step is running (`t`: the card in that step).
    fn stop_step_runs(&self, t: &Task) {
        if let Some(run) = &t.current_run {
            let flag = self.cancels.lock().unwrap().get(run).cloned();
            if let Some(flag) = flag {
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
                let _ = self.record(Some(&t.id), "run.killed", "you", json!({"run_id": run, "reason": "session reopened"}));
            }
        }
        self.stop_check(t);
    }

    /// Wait until no step job of the card is left (see `App::steps`).
    async fn step_over(&self, id: &str) -> Result<(), String> {
        let end = std::time::Instant::now() + STEP_STOP_LIMIT;
        while self.steps.lock().unwrap().contains(id) {
            if std::time::Instant::now() > end {
                return Err(STILL_STOPPING.into());
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        Ok(())
    }

    pub async fn finish(self: &Arc<Self>, id: &str, outcome: &str, note: Option<&str>, actor: &str) -> Result<(), ApiError> {
        if !matches!(outcome, "done" | "failed") {
            return Err(ApiError::Bad("outcome must be done or failed".into()));
        }
        self.finish_with(id, outcome, note, actor, true).await
    }

    /// Mark done/failed (from the UI, the API or a board drag), with the same checks.
    pub(crate) async fn finish_with(self: &Arc<Self>, id: &str, outcome: &str, note: Option<&str>, actor: &str, move_card: bool) -> Result<(), ApiError> {
        // (For the right error to the right request; the same checks are
        // made again in the step that journals it.)
        const FROM: &[Status] = &[Status::Ended, Status::NeedsYou, Status::Ready];
        let t = self.task_in(id, FROM)?;
        if let Some(why) = finish_refused(&t, outcome) {
            return Err(ApiError::Conflict(why.into(), json!({})));
        }
        self.finish_from(id, outcome, note, actor, move_card, Some(FROM)).await
    }

    /// Finish a card whatever it's doing (Crowmark's own: a session that couldn't open).
    pub(crate) async fn finish_inner(self: &Arc<Self>, id: &str, outcome: &str, note: Option<&str>, actor: &str, move_card: bool) -> Result<(), ApiError> {
        self.finish_from(id, outcome, note, actor, move_card, None).await
    }

    /// `from`: the statuses it may be finished from (None: any, while it's active).
    async fn finish_from(self: &Arc<Self>, id: &str, outcome: &str, note: Option<&str>, actor: &str, move_card: bool, from: Option<&[Status]>) -> Result<(), ApiError> {
        // Checked and journaled in one step: a card is finished (or
        // cancelled) once, and only from where it may be: an answer or a
        // take-over that started a run between the request's own check and
        // this one isn't finished under.
        let mut t = None;
        self.record_if(Some(id), vec![("task.finished", actor, json!({"outcome": outcome, "note": note}))], |st| {
            let now = st.active_for(id).cloned().ok_or_else(|| ApiError::Conflict("the card was finished or cancelled meanwhile".into(), json!({})))?;
            if let Some(from) = from {
                if !from.contains(&now.status) {
                    return Err(ApiError::Conflict(format!("task is {}: it moved on meanwhile, look again", format!("{:?}", now.status).to_lowercase()), json!({})));
                }
                if let Some(why) = finish_refused(&now, outcome) {
                    return Err(ApiError::Conflict(why.into(), json!({})));
                }
            }
            t = Some(now);
            Ok(())
        })?;
        if let Some(p) = t.as_ref().and_then(|t| t.pane.clone()) {
            self.term.stop(&p).await;
        }
        // A run of its own still going (it shouldn't be, from these
        // statuses): stopped, and waited for, before its worktree goes.
        if let Some(run) = t.as_ref().and_then(|t| t.current_run.clone()) {
            let flag = self.cancels.lock().unwrap().get(&run).cloned();
            if let Some(flag) = flag {
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
                let _ = self.record(Some(id), "run.killed", actor, json!({"run_id": run, "reason": "card finished"}));
                let end = std::time::Instant::now() + std::time::Duration::from_secs(30);
                while self.cancels.lock().unwrap().contains_key(&run) && std::time::Instant::now() < end {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            }
        }
        // Done: its worktrees go (the branch stays, pushed or not). Failed: kept to look at.
        if outcome == "done" {
            if let Some(t) = &t {
                if let (Some(ws), Some(p), Some(tree)) = (t.workspace.as_deref().and_then(|w| self.workspace(w)), &t.slot_project, &t.tree) {
                    // Not while something is making or removing this worktree.
                    let lock = self.tree_lock(&ws.id, tree);
                    let _held = lock.lock().await;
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

/// May a session of yours be opened again from where the card is (nothing running)?
fn reopens_from(t: &Task) -> bool {
    matches!(t.status, Status::Ended | Status::NeedsYou | Status::Ready) && t.had_session()
}

/// Why a card can't be marked `outcome` as it is, if so.
fn finish_refused(t: &Task, outcome: &str) -> Option<&'static str> {
    let terraform = t.question.as_ref().and_then(|q| q.get("source")).and_then(|v| v.as_str()) == Some("terraform");
    (outcome == "done" && t.status == Status::NeedsYou && terraform)
        .then_some("terraform changes need a manual session before they can be marked done: take over first")
}

/// Why a session couldn't be opened, as an API error: what you can fix
/// (stopped sandboxes, a removed worktree, a removed workspace) is 409.
pub(crate) fn session_error(e: String) -> ApiError {
    let yours = e == crate::app::HELD || e == MOVED_ON || e == STILL_STOPPING || e.contains("worktree") || e.contains("workspace was removed");
    if yours { ApiError::Conflict(e, json!({})) } else { ApiError::Internal(e) }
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
    p.push_str("\nWhen the user ends the session, Crowmark runs the checks and a review.\n");
    p.push_str(&format!("\nCommit on this worktree's branch. Approval: {} (budget: {}).\n",
        &b.plan_hash[..12.min(b.plan_hash.len())], b.budget.describe()));
    p
}

/// The brief for a fresh session that should have resumed the card's
/// conversation (it's gone, or there never was one): what the card is, its
/// plan, and what happened last.
pub fn recovery_prompt(t: &Task, missing: bool) -> String {
    let mut p = String::new();
    if missing {
        p.push_str("Crowmark couldn't find this card's earlier Claude Code conversation, so this is a fresh session. Catch up from the card below and the worktree (git log, git status), then carry on with the user.\n\n");
    } else {
        p.push_str("You're picking up this card's work in its worktree. Catch up from the card below and the worktree (git log, git status), then carry on with the user.\n\n");
    }
    p.push_str(&format!("Card: {}\n", t.title));
    let plan = t.plan.as_ref();
    if let Some(title) = plan.and_then(|p| p.title.as_ref()).filter(|x| x.as_str() != t.title) {
        p.push_str(&format!("Plan title: {title}\n"));
    }
    if let Some(plan) = plan {
        let text: String = plan.text.chars().take(3000).collect();
        p.push_str(&format!("\nThe approved plan{}:\n\n{text}\n", if text.len() < plan.text.len() { " (start)" } else { "" }));
        if !plan.checks.is_empty() {
            p.push_str("\nChecks (a check passes only when it exits 0):\n");
            for c in &plan.checks {
                p.push_str(&format!("- {c}\n"));
            }
        }
    }
    let mut last = Vec::new();
    if let Some(passed) = t.checks.as_ref().and_then(|c| c.get("passed")).and_then(|v| v.as_bool()) {
        last.push(format!("the last checks {}", if passed { "passed" } else { "failed" }));
    }
    if let Some(q) = t.question.as_ref().and_then(|q| q.get("text")).and_then(|v| v.as_str()) {
        last.push(format!("Crowmark stopped for the user: {}", q.chars().take(600).collect::<String>()));
    }
    if let Some(n) = t.note.as_deref().filter(|n| !n.is_empty()) {
        last.push(format!("last note: {}", n.chars().take(300).collect::<String>()));
    }
    if !last.is_empty() {
        p.push_str(&format!("\nWhat happened last: {}.\n", last.join("; ")));
    }
    p.push_str("\nCommit on this worktree's branch. Don't push: Crowmark does.\n");
    p
}

/// The last `n` non-blank lines of a screen, trimmed.
pub fn last_lines(text: &str, n: usize) -> Vec<String> {
    let v: Vec<String> = text.lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect();
    v[v.len().saturating_sub(n)..].to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn which_conversation() {
        let s = |x: &str| Some(x.to_string());
        // Interactive and on disk: resumed as it is.
        let c = Conversation::decide(s("a"), Some(true), false);
        assert_eq!((c.args(), c.session_id(), c.notice()), (vec!["--resume".to_string(), "a".into()], s("a"), None));
        // Headless (or in use): forked once, under a new id.
        let c = Conversation::decide(s("a"), Some(true), true);
        let id = c.new_id.clone().unwrap();
        assert_eq!(c.args(), ["--resume", "a", "--fork-session", "--session-id", id.as_str()]);
        assert_eq!(c.session_id().as_deref(), Some(id.as_str()));
        // Couldn't tell: resumed anyway.
        assert_eq!(Conversation::decide(s("a"), None, false).resume, s("a"));
        // Gone: a fresh session that says so; none at all: fresh, no notice.
        let c = Conversation::decide(s("a"), Some(false), true);
        assert!(c.resume.is_none() && !c.fork && c.missing == s("a") && c.args()[0] == "--session-id" && c.notice().unwrap().contains("(a) wasn't found"));
        let c = Conversation::decide(None, None, true);
        assert!(c.resume.is_none() && c.missing.is_none() && c.new_id.is_some() && c.notice().is_none());
    }

    #[test]
    fn screen_tail() {
        assert_eq!(last_lines("a\n\n  b  \nNo conversation found to continue\n\n", 2), ["b", "No conversation found to continue"]);
        assert!(last_lines("\n \n", 3).is_empty());
    }

    #[test]
    fn brief_for_a_fresh_session() {
        let plan = crate::model::Plan { text: "## Steps\n1. Change it".into(), hash: "h".into(), title: Some("Fix it".into()), risk: None, touches: vec![], checks: vec!["pytest -q".into()] };
        let q = crate::journal::Entry { seq: 1, at: "t1".into(), task_id: Some("a".into()), kind: "task.queued".into(), actor: "x".into(), data: json!({"title": "The card"}) };
        let mut t = crate::state::State::replay(&[q]).tasks["a"].clone();
        t.plan = Some(plan);
        t.question = Some(json!({"text": "Checks failed"}));
        let p = recovery_prompt(&t, true);
        assert!(p.starts_with("Crowmark couldn't find"), "{p}");
        for want in ["Card: The card", "Plan title: Fix it", "1. Change it", "- pytest -q", "Crowmark stopped for the user: Checks failed"] {
            assert!(p.contains(want), "{want} in {p}");
        }
        assert!(!recovery_prompt(&t, false).contains("couldn't find"));
    }
}
