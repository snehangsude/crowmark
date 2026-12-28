//! The dispatcher: the board's todo column in, planning runs out, and the approval gate.
//!
//! Flow for one card:
//!   user moves card to todo on the board
//!   → `task.queued` (or `task.blocked` if its project has no workspace)
//!   → admission says there's room → `plan.started`, worktree, read-only planning run
//!   → `plan.ready` → user approves the exact binding → `task.approved`, card → in_progress
//!   → manual mode: `build.started` — a terminal session Crowmark runs, resuming
//!     the planning session; you drive it (or type into it from the API/UI)
//!   → `build.ended` when the session exits → you mark it done/failed, or reopen it
//!   → assisted / auto: headless steps in `auto.rs` (questions → Needs You, checks, review → Ready)

use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, Notify};

use crate::admission::{admit, Admit};
use crate::config::{Config, Workspace};
use crate::workspaces::Agent;
use crate::journal::{write_atomic, Entry, Journal};
use crate::model::{effective_mode, parse_plan, Binding, Budget, Models};
use crate::board::link::{BoardEvent, BoardLink, ACTOR};
use crate::board::Board;
use crate::runner;
use crate::state::{State, Status, Task};
use crate::term::Terminals;

/// Why an approval was refused or withdrawn: you dragged the card out of To do.
const MOVED_ON_BOARD: &str = "the card was moved on the board";

/// Tests only: wait while `$CROWMARK_TEST_HOLD/<point>` exists (at most 30 s),
/// so a test can put a board move in a race window.
async fn test_hold(point: &str) {
    let Some(dir) = std::env::var_os("CROWMARK_TEST_HOLD") else { return };
    let f = PathBuf::from(dir).join(point);
    if f.exists() {
        let _ = std::fs::write(f.with_extension("reached"), "");
    }
    for _ in 0..600 {
        if !f.exists() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

pub struct App {
    /// Settings. Its `workspaces` is only the startup list: use `workspaces()`.
    pub cfg: Config,
    /// Workspaces, including ones added while running.
    workspaces: RwLock<Vec<Workspace>>,
    /// workspace → (when listed, its crow's agent sandboxes).
    agents: Mutex<HashMap<String, (Instant, Vec<Agent>)>>,
    /// Journal entries as they're written, for the UI's live stream.
    pub live: broadcast::Sender<Value>,
    pub journal: Journal,
    pub state: Mutex<State>,
    pub board: BoardLink,
    pub wake: Notify,
    cursor: AtomicU64,
    cursor_path: PathBuf,
    /// run_id → its cancel flag, for runs this process is watching.
    pub(crate) cancels: Mutex<HashMap<String, Arc<AtomicBool>>>,
    /// sandbox → (when counted, Claude sessions in it we didn't start).
    external: Mutex<HashMap<String, (Instant, usize)>>,
    /// Serialises changes to the workspace list (add project, mode cap).
    pub(crate) ws_edit: tokio::sync::Mutex<()>,
    /// workspace/tree → held while a card's worktree is made or removed, so
    /// a killed planning run and the next attempt never race for it.
    tree_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    pub last_poll_error: Mutex<Option<String>>,
    /// Why sbx can't list sandboxes (its daemon needs a restart), if so.
    pub sbx_error: Mutex<Option<String>>,
    pub term: Terminals,
}

#[derive(Debug)]
pub enum ApiError {
    NotFound(String),
    Conflict(String, Value),
    Bad(String),
    Internal(String),
}

impl ApiError {
    /// What went wrong, in words.
    pub fn message(&self) -> &str {
        match self {
            ApiError::NotFound(m) | ApiError::Conflict(m, _) | ApiError::Bad(m) | ApiError::Internal(m) => m,
        }
    }
}

impl App {
    pub fn new(cfg: Config, board: Arc<Board>, workspaces: Vec<Workspace>) -> Result<Arc<App>, String> {
        crate::private::dir(&cfg.data_dir)?;
        let journal = Journal::open(&cfg.data_dir.join("journal.jsonl"))?;
        let state = State::replay(&journal.all());
        let cursor_path = cfg.data_dir.join("board-cursor");
        let cursor = std::fs::read_to_string(&cursor_path).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0);
        let app = Arc::new(App {
            cfg, workspaces: RwLock::new(workspaces), agents: Mutex::new(HashMap::new()), live: broadcast::channel(1024).0,
            journal, state: Mutex::new(state), board: BoardLink(board), wake: Notify::new(), ws_edit: tokio::sync::Mutex::new(()),
            tree_locks: Mutex::new(HashMap::new()),
            cursor: AtomicU64::new(cursor), cursor_path, cancels: Mutex::new(HashMap::new()), external: Mutex::new(HashMap::new()),
            last_poll_error: Mutex::new(None),
            sbx_error: Mutex::new(None),
            term: Terminals::default(),
        });
        app.recover()?;
        Ok(app)
    }

    /// Journal first, then state, under one lock so the order always matches.
    pub fn record(&self, task: Option<&str>, kind: &str, actor: &str, data: Value) -> Result<Entry, String> {
        let mut st = self.state.lock().unwrap();
        let e = self.journal.append(task, kind, actor, data)?;
        st.apply(&e);
        drop(st);
        let _ = self.live.send(json!({"kind": "journal", "entry": e}));
        Ok(e)
    }

    // ── workspaces and their agent sandboxes ─────────────────────────────

    pub fn workspaces(&self) -> Vec<Workspace> {
        self.workspaces.read().unwrap().clone()
    }

    pub fn workspace(&self, id: &str) -> Option<Workspace> {
        self.workspaces.read().unwrap().iter().find(|w| w.id == id).cloned()
    }

    /// board project id → (workspace, project name in crow.toml)
    pub fn route(&self, project: &str) -> Option<(Workspace, String)> {
        self.workspaces.read().unwrap().iter().find_map(|w| w.projects.get(project).map(|p| (w.clone(), p.clone())))
    }

    pub(crate) fn set_workspaces(&self, list: Vec<Workspace>) {
        *self.workspaces.write().unwrap() = list;
        let _ = self.live.send(json!({"kind": "workspaces"}));
    }

    /// The crow's agent sandboxes, as last listed (refreshed every 15 s). If
    /// none were found, agent 1 (so runs fail with a clear sbx error).
    pub fn agents_of(&self, ws: &Workspace) -> Vec<Agent> {
        let cached = self.agents.lock().unwrap().get(&ws.id).map(|(_, a)| a.clone()).unwrap_or_default();
        if !cached.is_empty() {
            return cached;
        }
        runner::agent1(ws).map(|sb| vec![Agent { n: 1, sandbox: sb, status: "unknown".into() }]).unwrap_or_default()
    }

    pub async fn refresh_agents(&self, force: bool) {
        let stale = force || self.workspaces().iter().any(|w| self.agents.lock().unwrap().get(&w.id).map(|(at, _)| at.elapsed() > Duration::from_secs(15)).unwrap_or(true));
        if !stale {
            return;
        }
        let listed = match tokio::task::spawn_blocking(crate::slot::sbx::list_checked).await.unwrap_or(Ok(vec![])) {
            Ok(v) => {
                *self.sbx_error.lock().unwrap() = None;
                v
            }
            Err(e) => {
                // Said once; what was listed before stays (the sandboxes aren't gone).
                let mut last = self.sbx_error.lock().unwrap();
                if last.as_deref() != Some(&e) {
                    eprintln!("crowmark: {e}");
                }
                *last = Some(e);
                return;
            }
        };
        let mut map = self.agents.lock().unwrap();
        for w in self.workspaces() {
            map.insert(w.id.clone(), (Instant::now(), crate::workspaces::agents(&w, &listed)));
        }
    }

    /// The sandbox a task runs in: the one it was given, else agent 1 (older journals).
    pub fn sandbox_of(&self, t: &Task) -> Option<String> {
        t.sandbox.clone().or_else(|| runner::agent1(&self.workspace(t.workspace.as_deref()?)?).ok())
    }

    /// An agent sandbox with room for one more session: running ones first,
    /// then the least busy. Err = why none has room.
    pub fn pick_sandbox(&self, ws: &Workspace) -> Result<String, String> {
        let mut agents = self.agents_of(ws);
        if agents.is_empty() {
            return Err(format!("{}: no crow.toml, or no sandbox for crow {}", ws.root.display(), ws.crow));
        }
        let st = self.state.lock().unwrap();
        agents.sort_by_key(|a| (!crate::slot::sbx::status_running(&a.status), st.running_on(&a.sandbox) + self.external_cached(&a.sandbox), a.n));
        let mut why = None;
        for a in &agents {
            match admit(&ws.memory, st.running_on(&a.sandbox), self.external_cached(&a.sandbox)) {
                Admit::Yes { .. } => return Ok(a.sandbox.clone()),
                Admit::No { reason } => { why.get_or_insert(if agents.len() > 1 { format!("all {} agents are full ({reason})", agents.len()) } else { reason }); }
            }
        }
        Err(why.unwrap_or_default())
    }

    /// Room for one more session in this sandbox?
    pub fn room_on(&self, ws: &Workspace, sandbox: &str) -> Result<(), String> {
        let running = self.state.lock().unwrap().running_on(sandbox);
        match admit(&ws.memory, running, self.external_cached(sandbox)) {
            Admit::Yes { .. } => Ok(()),
            Admit::No { reason } => Err(format!("{sandbox}: {reason}")),
        }
    }

    /// Tells the UI (at most ~3×/s) that a run wrote output, so it fetches the new lines.
    pub(crate) fn run_ticker(&self, task: &str, run_id: &str) -> impl FnMut(&Value) {
        let (tx, msg) = (self.live.clone(), json!({"kind": "run", "task": task, "run_id": run_id}));
        let mut last: Option<Instant> = None;
        move |_| {
            if last.map(|l| l.elapsed() > Duration::from_millis(300)).unwrap_or(true) {
                last = Some(Instant::now());
                let _ = tx.send(msg.clone());
            }
        }
    }

    pub fn cursor(&self) -> u64 {
        self.cursor.load(Ordering::SeqCst)
    }

    /// A planning run that was in flight when the daemon stopped has no
    /// process watching it any more: put it back in the queue.
    fn recover(&self) -> Result<(), String> {
        // Headless build steps in flight: stop the orphaned run, then queue the step again.
        let headless: Vec<(String, Option<String>, Option<String>, Option<String>, Option<String>)> = {
            let st = self.state.lock().unwrap();
            st.tasks.values().filter(|t| t.status == Status::Building && t.pane.is_none())
                .map(|t| (t.id.clone(), t.current_run.clone(), self.sandbox_of(t), t.next_prompt.clone(), t.phase.clone())).collect()
        };
        for (id, run, sb, prompt, phase) in headless {
            if let (Some(run), Some(sb)) = (run, sb) {
                let killed = crate::slot::headless::kill_in_sandbox(&sb, &run);
                if killed {
                    self.record(Some(&id), "run.killed", "crowmark", json!({"run_id": run, "orphaned": true}))?;
                }
            }
            // The build was done: run the checks or the review again, not the build.
            if let Some(phase) = phase.filter(|p| p == "checks" || p == "review") {
                self.record(Some(&id), "step.resumed", "crowmark", json!({"phase": phase, "reason": "crowmark restarted during this step"}))?;
                continue;
            }
            let prompt = prompt.unwrap_or_else(|| "Crowmark restarted while you were working. Continue where you left off and finish the approved plan.".into());
            self.record(Some(&id), "build.continue", "crowmark", json!({"prompt": prompt, "reason": "crowmark restarted during a build step"}))?;
        }
        // Manual sessions the last process didn't get to stop (it crashed):
        // Claude may still be running inside the sandbox.
        let sessions: Vec<(String, String, Option<String>)> = {
            let st = self.state.lock().unwrap();
            st.tasks.values().filter(|t| t.status == Status::Building && t.pane.is_some())
                .filter_map(|t| Some((t.id.clone(), t.session_run.clone()?, self.sandbox_of(t)))).collect()
        };
        for (id, run, sb) in sessions {
            if let Some(sb) = sb {
                if crate::slot::headless::kill_in_sandbox(&sb, &run) {
                    self.record(Some(&id), "session.killed", "crowmark", json!({"session_run": run, "orphaned": true}))?;
                }
            }
        }
        let stuck: Vec<(String, Option<String>, Option<String>)> = {
            let st = self.state.lock().unwrap();
            st.tasks.values().filter(|t| t.status == Status::Planning).map(|t| (t.id.clone(), t.current_run.clone(), self.sandbox_of(t))).collect()
        };
        for (id, run, sb) in stuck {
            // The run may still be going inside the sandbox: stop it there.
            if let (Some(run), Some(sb)) = (run, sb) {
                let killed = crate::slot::headless::kill_in_sandbox(&sb, &run);
                if killed {
                    self.record(Some(&id), "run.killed", "crowmark", json!({"run_id": run, "orphaned": true}))?;
                }
            }
            self.record(Some(&id), "task.retried", "crowmark", json!({"reason": "crowmark restarted during planning"}))?;
        }
        Ok(())
    }

    // ── board → queue ────────────────────────────────────────────────────

    pub async fn poll_once(self: &Arc<Self>) -> Result<usize, String> {
        let me = self.clone();
        let since = self.cursor();
        let (events, cursor) = tokio::task::spawn_blocking(move || me.board.events(since, 200)).await.map_err(|e| e.to_string())??;
        let n = events.len();
        for ev in events {
            self.handle_event(ev).await?;
        }
        if cursor != since {
            write_atomic(&self.cursor_path, &cursor.to_string())?;
            self.cursor.store(cursor, Ordering::SeqCst);
        }
        Ok(n)
    }

    async fn handle_event(self: &Arc<Self>, ev: BoardEvent) -> Result<(), String> {
        let ours = ev.actor.as_deref() == Some(ACTOR);
        let actor = format!("board:{}", ev.actor.as_deref().unwrap_or("?"));
        let into_todo = ev.to.as_deref() == Some("todo") && matches!(ev.kind.as_str(), "created" | "moved");
        let out_of_todo = ev.kind == "moved" && ev.from.as_deref() == Some("todo") && ev.to.as_deref() != Some("todo");
        if ev.kind == "updated" && !ours {
            return self.card_edited(&ev.task_id, &actor).await;
        }

        if into_todo && !ours {
            if self.state.lock().unwrap().active_for(&ev.task_id).is_some() {
                return Ok(());
            }
            let me = self.clone();
            let id = ev.task_id.clone();
            let task = tokio::task::spawn_blocking(move || me.board.task(&id)).await.map_err(|e| e.to_string())??;
            let Some(task) = task else { return Ok(()) };
            if task.column != "todo" {
                return Ok(()); // moved again since; a later event covers it
            }
            let project = task.project_id.clone().unwrap_or_else(|| "default".into());
            let route = self.route(&project).map(|(w, p)| (w.id, p));
            self.record(Some(&task.id), "task.queued", &actor, json!({
                "title": task.title, "body": task.body.unwrap_or_default(), "project_id": project,
                "workspace": route.as_ref().map(|r| &r.0), "slot_project": route.as_ref().map(|r| &r.1),
                "plan_model": task.plan_model,
            }))?;
            if route.is_none() {
                self.record(Some(&task.id), "task.blocked", "crowmark", json!({
                    "reason": "this project has no sandbox yet: add it under Projects (or `crowmark add`), then retry",
                }))?;
            }
            self.wake.notify_one();
        } else if ev.kind == "moved" && ev.to.as_deref() == Some("done") && !ours {
            // You dragged a build to done on the board: same as Mark done here.
            let status = self.state.lock().unwrap().active_for(&ev.task_id).map(|t| t.status);
            if matches!(status, Some(Status::Ended | Status::Ready | Status::NeedsYou)) {
                if let Err(e) = self.finish_with(&ev.task_id, "done", Some("moved to done on the board"), &actor, false).await {
                    // Refused (terraform waiting for you): say why and put the card back.
                    let why = match e { ApiError::Conflict(m, _) | ApiError::Bad(m) | ApiError::Internal(m) | ApiError::NotFound(m) => m };
                    self.record(Some(&ev.task_id), "board.move_refused", "crowmark", json!({"to": "done", "reason": why}))?;
                    let (me, id2) = (self.clone(), ev.task_id.clone());
                    let _ = tokio::task::spawn_blocking(move || me.board.move_task(&id2, "in_progress")).await;
                }
            }
        } else if (out_of_todo && !ours) || ev.kind == "deleted" {
            // (A drag that raced an approval is approve()'s to settle: its
            // move out of To do happens only if the card is still there.)
            let status = self.state.lock().unwrap().active_for(&ev.task_id).map(|t| t.status);
            if let Some(s) = status {
                if ev.kind == "deleted" || matches!(s, Status::Queued | Status::Blocked | Status::Planning | Status::AwaitingApproval) {
                    let why = if ev.kind == "deleted" { "card deleted on the board" } else { "card moved out of todo on the board" };
                    self.cancel(&ev.task_id, &actor, why, false).await?;
                }
            }
        }
        Ok(())
    }

    /// The card's title or body changed on the board: journal it (`task.edited`;
    /// see `Task::edit` for what it changes). A plan being written for the
    /// old text is stopped.
    async fn card_edited(self: &Arc<Self>, id: &str, actor: &str) -> Result<(), String> {
        let Some(before) = self.state.lock().unwrap().active_for(id).cloned() else { return Ok(()) };
        let me = self.clone();
        let id2 = id.to_string();
        let card = tokio::task::spawn_blocking(move || me.board.task(&id2)).await.map_err(|e| e.to_string())??;
        let Some(card) = card else { return Ok(()) };
        let body = card.body.unwrap_or_default();
        if before.same_text(&card.title, &body) {
            return Ok(()); // something else changed (the plan model)
        }
        self.record(Some(id), "task.edited", actor, json!({"title": card.title, "body": body, "status_was": before.status}))?;
        let now = self.state.lock().unwrap().tasks.get(id).map(|t| t.status);
        if before.status == Status::Planning && now == Some(Status::Queued) {
            if let Some(run) = before.current_run {
                let flag = self.cancels.lock().unwrap().get(&run).cloned();
                if let Some(flag) = flag {
                    flag.store(true, Ordering::SeqCst);
                    self.record(Some(id), "run.killed", "crowmark", json!({"run_id": run, "reason": "card edited"}))?;
                }
            }
        }
        self.wake.notify_one();
        Ok(())
    }

    // ── queue → planning ────────────────────────────────────────────────

    /// Start whatever the queue and admission allow. Returns run ids started.
    pub fn schedule(self: &Arc<Self>) -> Vec<String> {
        let mut started = Vec::new();
        let candidates: Vec<Task> = {
            let st = self.state.lock().unwrap();
            if st.paused {
                return started;
            }
            let mut q: Vec<Task> = st.tasks.values().filter(|t| t.status == Status::Queued && t.workspace.is_some() && !st.is_held(t.workspace.as_deref())).cloned().collect();
            q.sort_by_key(|t| t.queued_seq);
            q
        };
        for t in candidates {
            let ws_id = t.workspace.clone().unwrap();
            let Some(ws) = self.workspace(&ws_id) else { continue };
            // Stays queued if no agent has room; re-checked when a session ends.
            let Ok(sandbox) = self.pick_sandbox(&ws) else { continue };
            let run_id = runner::new_run_id("plan");
            let model = t.plan_model.clone().unwrap_or_else(|| self.cfg.defaults.models.plan.clone());
            if self.record(Some(&t.id), "plan.started", "crowmark", json!({"run_id": run_id, "model": model, "sandbox": sandbox})).is_err() {
                continue;
            }
            started.push(run_id.clone());
            let me = self.clone();
            tokio::spawn(async move {
                let id = t.id.clone();
                if let Err(e) = me.plan_job(&t, &run_id).await {
                    let _ = me.record(Some(&id), "plan.failed", "crowmark", json!({"run_id": run_id, "error": e}));
                }
                me.wake.notify_one();
            });
        }
        started
    }

    /// Why each queued task is still waiting (for the UI).
    pub fn waiting_reason(&self, t: &Task) -> Option<String> {
        if t.status == Status::Approved {
            let mode = t.approval.as_ref().map(|b| b.mode.clone()).unwrap_or_default();
            if !crate::BUILD_MODES.contains(&mode.as_str()) {
                return Some(format!("{mode} builds aren't available yet"));
            }
        } else if t.status != Status::Queued {
            return None;
        }
        if self.state.lock().unwrap().is_held(t.workspace.as_deref()) {
            return Some(HELD.into());
        }
        if self.state.lock().unwrap().paused {
            return Some("dispatch is paused".into());
        }
        let ws = self.workspace(t.workspace.as_deref()?)?;
        if t.status == Status::Approved {
            return self.room_on(&ws, &self.sandbox_of(t)?).err();
        }
        self.pick_sandbox(&ws).err()
    }

    /// The worktree lock of one card's tree (see `tree_locks`).
    pub(crate) fn tree_lock(&self, ws: &str, tree: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.tree_locks.lock().unwrap().entry(format!("{ws}/{tree}")).or_default().clone()
    }

    async fn plan_job(self: &Arc<Self>, t: &Task, run_id: &str) -> Result<(), String> {
        let ws = self.workspace(t.workspace.as_deref().unwrap_or("")).ok_or("its workspace was removed")?;
        let project = t.slot_project.clone().ok_or("the card has no project")?;
        let tree = t.tree.clone().unwrap_or_else(|| runner::tree_name(&t.id));
        let sandbox = self.sandbox_of(t).ok_or("no sandbox for this task")?;
        // A run stops as soon as it isn't the card's current one (cancelled,
        // or cancelled and queued again: then a newer run owns the card).
        let (base_sha, diff_base) = {
            let lock = self.tree_lock(&ws.id, &tree);
            let _held = lock.lock().await;
            if !self.is_current(&t.id, run_id) {
                return Ok(());
            }
            match runner::ensure_tree(&ws, &project, &tree, &sandbox).await {
                Ok(shas) => shas,
                Err(e) => {
                    self.record(Some(&t.id), "task.blocked", "crowmark", json!({"reason": e, "run_id": run_id}))?;
                    return Ok(());
                }
            }
        };
        if !self.is_current(&t.id, run_id) {
            return Ok(());
        }
        self.record(Some(&t.id), "tree.ready", "crowmark", json!({"tree": tree, "base_sha": base_sha, "diff_base": diff_base, "run_id": run_id}))?;
        if !self.is_current(&t.id, run_id) {
            return Ok(());
        }

        let prompt = plan_prompt(t);
        let d = &self.cfg.defaults;
        let t = &self.state.lock().unwrap().tasks.get(&t.id).cloned().unwrap_or_else(|| t.clone());
        let model = t.plan_model.clone().unwrap_or_else(|| d.models.plan.clone());
        let args = vec![
            "--tools".into(), "Read,Grep,Glob".into(),
            "--model".into(), model.clone(),
            "--max-budget-usd".into(), format!("{:.2}", d.plan_dollars),
        ];
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancels.lock().unwrap().insert(run_id.to_string(), cancel.clone());
        if !self.is_current(&t.id, run_id) {
            self.cancels.lock().unwrap().remove(run_id);
            return Ok(());
        }
        self.record(Some(&t.id), "run.started", "crowmark", json!({"run_id": run_id, "sandbox": sandbox}))?;
        let outcome = runner::run(
            runner::RunSpec { ws: &ws, sandbox: &sandbox, run_id, tree: Some(&tree), prompt: &prompt, timeout_s: d.plan_minutes * 60, claude_args: args, cancel, prelude: vec![] },
            self.run_ticker(&t.id, run_id),
        ).await;
        self.cancels.lock().unwrap().remove(run_id);
        let outcome = outcome?;
        if !self.is_current(&t.id, run_id) {
            return Ok(());
        }
        if outcome.timed_out {
            return Err(format!("planning timed out after {} min", d.plan_minutes));
        }
        if outcome.exit_code != 0 || outcome.is_error {
            let detail = outcome.result_text.clone().filter(|s| !s.is_empty()).unwrap_or(outcome.stderr_tail.clone());
            return Err(format!("planning run exited {}: {}", outcome.exit_code, detail.chars().take(400).collect::<String>()));
        }
        let raw = outcome.result_text.ok_or("the planning run ended without a final message")?;
        // Credentials the planner quoted from the repo never reach the journal or the UI.
        let found = crate::secrets::scan_text(&raw);
        let text = if found.is_empty() { raw } else {
            self.record(Some(&t.id), "secrets.found", "crowmark", json!({"where": "plan", "findings": found}))?;
            crate::secrets::redact(&raw)
        };
        let plan = parse_plan(&text).map_err(|e| format!("the planner's reply isn't a valid plan: {e}"))?;
        self.record(Some(&t.id), "plan.ready", "crowmark", json!({
            "run_id": run_id, "plan": plan, "session_id": outcome.session_id,
            "base_sha": base_sha, "diff_base": diff_base, "cost_usd": outcome.cost_usd, "num_turns": outcome.num_turns, "model": model,
        }))?;
        Ok(())
    }

    /// Is `run_id` still the card's planning run?
    fn is_current(&self, id: &str, run_id: &str) -> bool {
        self.state.lock().unwrap().tasks.get(id).map(|t| t.status == Status::Planning && t.current_run.as_deref() == Some(run_id)).unwrap_or(false)
    }

    // ── user / master actions ───────────────────────────────────────────

    pub async fn cancel(self: &Arc<Self>, id: &str, actor: &str, reason: &str, move_card: bool) -> Result<(), String> {
        let run = {
            let st = self.state.lock().unwrap();
            match st.active_for(id) {
                Some(t) => t.current_run.clone(),
                None => return Ok(()),
            }
        };
        let before = self.state.lock().unwrap().tasks.get(id).cloned();
        let pane = before.as_ref().and_then(|t| t.pane.clone());
        self.record(Some(id), "task.cancelled", actor, json!({"reason": reason}))?;
        if let Some(pane) = pane {
            self.term.stop(&pane).await;
        }
        if let Some(run) = run {
            let flag = self.cancels.lock().unwrap().get(&run).cloned();
            if let Some(flag) = flag {
                flag.store(true, Ordering::SeqCst);
                self.record(Some(id), "run.killed", actor, json!({"run_id": run}))?;
            }
        }
        // Its worktree goes when nothing was built in it yet (only a plan) or
        // the card was deleted; the branch stays either way. A cancelled
        // build keeps its worktree, to look at or reopen.
        if let Some(t) = &before {
            let unbuilt = matches!(t.status, Status::Queued | Status::Blocked | Status::Planning | Status::AwaitingApproval);
            if unbuilt || reason == "card deleted on the board" {
                // A planning run making the worktree right now finishes first.
                let tree = t.tree.clone().or_else(|| matches!(t.status, Status::Planning).then(|| runner::tree_name(&t.id)));
                if let (Some(ws), Some(p), Some(tree)) = (t.workspace.as_deref().and_then(|w| self.workspace(w)), &t.slot_project, &tree) {
                    let lock = self.tree_lock(&ws.id, tree);
                    let _held = lock.lock().await;
                    let sb = self.sandbox_of(t).or_else(|| runner::agent1(&ws).ok());
                    match runner::remove_trees(&ws, p, tree, sb).await {
                        Ok(()) => { let _ = self.record(Some(id), "tree.removed", "crowmark", json!({"tree": tree})); }
                        Err(e) => { let _ = self.record(Some(id), "tree.remove_failed", "crowmark", json!({"tree": tree, "error": e})); }
                    }
                }
            }
        }
        if move_card {
            let me = self.clone();
            let id2 = id.to_string();
            let res = tokio::task::spawn_blocking(move || me.board.move_task(&id2, "backlog")).await.map_err(|e| e.to_string())?;
            if let Err(e) = res {
                self.record(Some(id), "board.update_failed", "crowmark", json!({"error": e}))?;
            }
        }
        self.wake.notify_one();
        Ok(())
    }

    /// What the approval card should show, for each mode.
    pub fn proposal(&self, t: &Task) -> Option<Value> {
        let plan = t.plan.as_ref()?;
        let ws = self.workspace(t.workspace.as_deref()?)?;
        let d = &self.cfg.defaults;
        let modes: Vec<Value> = ["manual", "assisted", "auto"].iter().map(|m| {
            let (eff, why) = effective_mode(m, &ws.mode_cap, plan);
            json!({"requested": m, "effective": eff, "why": why, "available": eff == *m && crate::BUILD_MODES.contains(&eff.as_str())})
        }).collect();
        let (mode, why) = effective_mode(&d.mode, &ws.mode_cap, plan);
        let binding = Binding {
            task_id: t.id.clone(), plan_hash: plan.hash.clone(), base_sha: t.base_sha.clone().unwrap_or_default(),
            mode, criteria_hash: plan.criteria_hash(), budget: d.budget.clone(), models: d.models.clone(),
        };
        Some(json!({"binding": binding, "why": why, "modes": modes, "mode_cap": ws.mode_cap, "terraform": plan.touches_terraform(),
                    "planned_by": t.plan_model, "secrets": t.secrets}))
    }

    pub async fn approve(self: &Arc<Self>, id: &str, asked: ApproveRequest) -> Result<Value, ApiError> {
        let t = self.state.lock().unwrap().tasks.get(id).cloned().ok_or_else(|| ApiError::NotFound(format!("no task {id}")))?;
        if t.status != Status::AwaitingApproval {
            return Err(ApiError::Conflict(format!("task is {:?}, not awaiting approval", t.status), json!({})));
        }
        let plan = t.plan.clone().ok_or_else(|| ApiError::Internal("awaiting approval without a plan".into()))?;
        let ws = self.workspace(t.workspace.as_deref().unwrap_or("")).ok_or_else(|| ApiError::Internal("workspace gone".into()))?;
        validate_budget(&asked.budget)?;
        validate_models(&asked.models)?;

        let tree = t.tree.clone().ok_or_else(|| ApiError::Internal("no worktree".into()))?;
        let project = t.slot_project.clone().ok_or_else(|| ApiError::Internal("the card has no project".into()))?;
        let head = runner::branch_head(&ws, &project, &tree).await.map_err(ApiError::Internal)?;
        let planned_on = t.base_sha.clone().unwrap_or_default();
        if head != planned_on {
            return Err(ApiError::Conflict(
                "the worktree moved since the plan was written; reject to replan".into(),
                json!({"planned_on": planned_on, "now": head}),
            ));
        }
        let mut mismatched = Vec::new();
        if asked.plan_hash != plan.hash { mismatched.push("plan_hash"); }
        if asked.criteria_hash != plan.criteria_hash() { mismatched.push("criteria_hash"); }
        if asked.base_sha != head { mismatched.push("base_sha"); }
        if !mismatched.is_empty() {
            return Err(ApiError::Conflict("the plan changed since you looked at it".into(), json!({"mismatched": mismatched})));
        }
        let (eff, why) = effective_mode(&asked.mode, &ws.mode_cap, &plan);
        if eff != asked.mode {
            return Err(ApiError::Conflict(
                format!("{} isn't allowed for this plan: it would run as {eff}", asked.mode),
                json!({"effective": eff, "why": why}),
            ));
        }
        if !crate::BUILD_MODES.contains(&eff.as_str()) {
            return Err(ApiError::Conflict(
                format!("{eff} builds aren't available yet; approve as manual"),
                json!({"available": crate::BUILD_MODES}),
            ));
        }
        let binding = Binding {
            task_id: t.id.clone(), plan_hash: plan.hash.clone(), base_sha: head, mode: eff,
            criteria_hash: plan.criteria_hash(), budget: asked.budget, models: asked.models,
        };
        let digest = binding.digest();
        let brief = (binding.mode != "manual").then(|| crate::auto::headless_brief(&t, &binding));
        test_hold("approve-check").await;
        // A drag out of To do beats an approval: the card must still be there.
        let (me, id2) = (self.clone(), id.to_string());
        let card = tokio::task::spawn_blocking(move || me.board.task(&id2)).await.map_err(|e| ApiError::Internal(e.to_string()))?.map_err(ApiError::Internal)?;
        if card.as_ref().map(|c| c.column.as_str()) != Some("todo") {
            return Err(ApiError::Conflict(MOVED_ON_BOARD.into(), json!({"column": card.map(|c| c.column)})));
        }
        self.record(Some(id), "task.approved", "you", json!({"binding": binding, "digest": digest, "brief": brief})).map_err(ApiError::Internal)?;
        // Someone else (a reject, a cancel, another approval) got there first: this approval didn't apply.
        test_hold("approve-applied").await;
        // (A headless build can already have started from it: still applied.)
        let applied = self.state.lock().unwrap().tasks.get(id).map(|t| {
            t.approval_digest.as_deref() == Some(digest.as_str()) && !t.status.is_terminal()
                && !matches!(t.status, Status::Queued | Status::Blocked | Status::Planning | Status::AwaitingApproval)
        }).unwrap_or(false);
        if !applied {
            let dragged = self.state.lock().unwrap().tasks.get(id).and_then(|t| t.note.clone()).as_deref() == Some("card moved out of todo on the board");
            let why = if dragged { MOVED_ON_BOARD } else { "the plan changed while you approved it (rejected, cancelled or replanned): look again" };
            return Err(ApiError::Conflict(why.into(), json!({})));
        }
        test_hold("approve-move").await;
        // Only out of To do: if you dragged it elsewhere since the check
        // above, the drag wins and the approval is withdrawn.
        let (me, id2) = (self.clone(), id.to_string());
        match tokio::task::spawn_blocking(move || me.board.move_task_from(&id2, "todo", "in_progress")).await.map_err(|e| ApiError::Internal(e.to_string()))? {
            Ok(true) => {}
            Ok(false) => {
                self.cancel(id, "crowmark", "card moved out of todo on the board", false).await.map_err(ApiError::Internal)?;
                return Err(ApiError::Conflict(MOVED_ON_BOARD.into(), json!({})));
            }
            Err(e) => { let _ = self.record(Some(id), "board.update_failed", "crowmark", json!({"error": e})); }
        }
        Ok(json!({"binding": binding, "digest": digest}))
    }

    pub fn reject(&self, id: &str, feedback: &str) -> Result<(), ApiError> {
        let status = self.state.lock().unwrap().tasks.get(id).map(|t| t.status).ok_or_else(|| ApiError::NotFound(format!("no task {id}")))?;
        if status != Status::AwaitingApproval {
            return Err(ApiError::Conflict(format!("task is {status:?}, not awaiting approval"), json!({})));
        }
        let feedback = feedback.trim();
        if feedback.is_empty() {
            return Err(ApiError::Bad("say what to change so the planner can do better".into()));
        }
        self.record(Some(id), "task.rejected", "you", json!({"feedback": feedback})).map_err(ApiError::Internal)?;
        // Applied if the feedback is on the card (it may already be planning again).
        let applied = self.state.lock().unwrap().tasks.get(id)
            .map(|t| t.feedback.last().map(String::as_str) == Some(feedback) && matches!(t.status, Status::Queued | Status::Planning))
            .unwrap_or(false);
        if !applied {
            return Err(ApiError::Conflict("the plan was approved or cancelled meanwhile".into(), json!({})));
        }
        self.wake.notify_one();
        Ok(())
    }

    pub fn retry(&self, id: &str) -> Result<(), ApiError> {
        let status = self.state.lock().unwrap().tasks.get(id).map(|t| t.status).ok_or_else(|| ApiError::NotFound(format!("no task {id}")))?;
        if !matches!(status, Status::Blocked | Status::Failed) {
            return Err(ApiError::Conflict(format!("task is {status:?}; only blocked or failed tasks can be retried"), json!({})));
        }
        let t = self.state.lock().unwrap().tasks[id].clone();
        if t.workspace.is_none() {
            // Blocked for want of a sandbox: the project may have been added since.
            let (ws, p) = self.route(&t.project_id)
                .ok_or_else(|| ApiError::Conflict("its project still has no sandbox: add it under Add project first".into(), json!({})))?;
            self.record(Some(id), "task.queued", "you", json!({
                "title": t.title, "body": t.body, "project_id": t.project_id,
                "workspace": ws.id, "slot_project": p, "plan_model": t.plan_model,
            })).map_err(ApiError::Internal)?;
            self.wake.notify_one();
            return Ok(());
        }
        self.record(Some(id), "task.retried", "you", json!({})).map_err(ApiError::Internal)?;
        // A failed card was moved off To do (Mark failed, or by you); put it
        // back, so its new plan can be approved (approve wants it in To do).
        if let Err(e) = self.board.move_task(id, "todo") {
            let _ = self.record(Some(id), "board.update_failed", "crowmark", json!({"error": e}));
        }
        self.wake.notify_one();
        Ok(())
    }

    /// Claude sessions in each agent sandbox that Crowmark didn't start
    /// (the sessions you open by hand), recounted at most every 15 s.
    pub async fn count_external(&self, ws: &Workspace) {
        if !ws.count_external_sessions {
            return;
        }
        for a in self.agents_of(ws) {
            let fresh = self.external.lock().unwrap().get(&a.sandbox).map(|(at, _)| at.elapsed() < Duration::from_secs(15)).unwrap_or(false);
            if fresh || !crate::slot::sbx::status_running(&a.status) {
                continue; // a stopped sandbox runs nothing; don't wake it to count
            }
            let sb = a.sandbox.clone();
            let total = tokio::task::spawn_blocking(move || {
                let o = crate::slot::sbx::exec(&sb, "pgrep -xc claude || true").ok()?;
                String::from_utf8_lossy(&o.stdout).trim().parse::<usize>().ok()
            }).await.ok().flatten().unwrap_or(0);
            let ours = self.state.lock().unwrap().running_on(&a.sandbox);
            self.external.lock().unwrap().insert(a.sandbox.clone(), (Instant::now(), external_count(total, ours)));
        }
    }

    pub fn external_cached(&self, sandbox: &str) -> usize {
        self.external.lock().unwrap().get(sandbox).map(|(_, n)| *n).unwrap_or(0)
    }

    pub fn set_paused(&self, paused: bool, actor: &str) -> Result<(), String> {
        if self.state.lock().unwrap().paused == paused {
            return Ok(());
        }
        self.record(None, if paused { "dispatch.paused" } else { "dispatch.resumed" }, actor, json!({}))?;
        self.wake.notify_one();
        Ok(())
    }

    /// The poll + schedule loop. Runs until the process exits.
    pub async fn run_loop(self: Arc<Self>) {
        loop {
            match self.poll_once().await {
                Ok(_) => *self.last_poll_error.lock().unwrap() = None,
                Err(e) => {
                    let mut last = self.last_poll_error.lock().unwrap();
                    if last.as_deref() != Some(&e) {
                        eprintln!("crowmark: {e}");
                    }
                    *last = Some(e);
                }
            }
            self.refresh_agents(false).await;
            for ws in self.workspaces() {
                self.count_external(&ws).await;
            }
            self.schedule();
            self.check_sessions().await;
            self.schedule_builds().await;
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(self.cfg.poll_ms)) => {}
                _ = self.wake.notified() => {}
                _ = self.board.0.on_task_change.notified() => {}
            }
        }
    }
}

#[derive(Debug, serde::Deserialize)]
pub struct ApproveRequest {
    pub plan_hash: String,
    pub base_sha: String,
    pub criteria_hash: String,
    pub mode: String,
    pub budget: Budget,
    pub models: Models,
}

fn validate_budget(b: &Budget) -> Result<(), ApiError> {
    let bad = b.turns.is_some_and(|t| t == 0 || t > 500) || b.minutes.is_some_and(|m| m == 0 || m > 24 * 60)
        || b.dollars.is_some_and(|d| !(d > 0.0 && d <= 200.0));
    if bad {
        return Err(ApiError::Bad("budget: leave a field empty for no limit, or turns 1–500, minutes 1–1440, dollars up to 200".into()));
    }
    Ok(())
}

fn validate_models(m: &Models) -> Result<(), ApiError> {
    for (step, v) in [("plan", &m.plan), ("build", &m.build), ("sub", &m.sub), ("auto", &m.auto), ("review", &m.review)] {
        if !v.starts_with("claude-") || v.len() > 64 || !v.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.') {
            return Err(ApiError::Bad(format!("models.{step}: {v:?} isn't a Claude model id")));
        }
    }
    Ok(())
}

pub fn plan_prompt(t: &Task) -> String {
    let mut p = String::new();
    p.push_str("You are planning a change, not making it. You can read the code (Read, Grep, Glob) but cannot edit files or run commands.\n\n");
    p.push_str(&format!("# Task\n{}\n", t.title));
    if !t.body.trim().is_empty() {
        p.push_str(&format!("\n{}\n", t.body.trim()));
    }
    if !t.feedback.is_empty() {
        p.push_str("\n# Feedback on earlier plans (most recent last)\n");
        for f in &t.feedback {
            p.push_str(&format!("- {f}\n"));
        }
    }
    p.push_str(concat!(
        "\n# Reply format\n",
        "Reply with only the plan, starting with this front-matter:\n\n",
        "---\n",
        "title: <short title>\n",
        "risk: low | medium | high\n",
        "touches:\n",
        "  - <each file you expect to change>\n",
        "checks:\n",
        "  - <shell commands that prove the change works, e.g. the test command; omit if there are none>\n",
        "---\n",
        "## Steps\n",
        "<numbered, concrete steps>\n",
        "## Questions\n",
        "<product decisions you need from the user, or \"none\">\n",
    ));
    p
}

/// Why a card waits in a workspace whose sandboxes you stopped.
pub const HELD: &str = "sandbox stopped: start it to continue";

/// Sessions we didn't start: everything running claude minus ours.
pub fn external_count(total: usize, ours: usize) -> usize {
    total.saturating_sub(ours)
}
