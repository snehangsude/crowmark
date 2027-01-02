//! The dispatcher: the board's todo column in, planning runs out, and the approval gate.
//!
//! Flow for one card:
//!   user moves card to todo on the board
//!   → `task.queued` (or `task.blocked` if its project has no workspace)
//!   → admission says there's room → `plan.started`, worktree, read-only planning run
//!   → `plan.ready` → user approves the exact binding → `task.approved`, card → in_progress
//!   → manual mode: `build.started` — a terminal session Crowmark runs, resuming
//!     the planning session; you drive it (or type into it from the API/UI)
//!   → `build.ended` when the session exits → if it changed anything, its checks and
//!     review run as below; reopen it at any point to carry on
//!   → assisted / auto: headless steps in `auto.rs` (questions → Needs You, checks, review → Ready)

use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, Notify};

use crate::admission::{admit, Admit};
use crate::config::{Config, Workspace};
use crate::workspaces::Agent;
use crate::journal::{write_atomic, Entry, Journal};
use crate::model::{check_warning, effective_mode, parse_plan, Binding, Budget, Models};
use crate::board::link::{BoardEvent, BoardLink, ACTOR};
use crate::board::Board;
use crate::runner;
use crate::state::{State, Status, Task};
use crate::term::Terminals;
use crate::usage::{self, Sample};

/// Why an approval was refused or withdrawn: you dragged the card out of To do.
const MOVED_ON_BOARD: &str = "the card was moved on the board";

/// Why an approval was refused: the card's text changed since it was planned.
const EDITED: &str = "the card was edited since this plan was written: it's being planned again";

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
    /// sandbox → (when, rfc3339, its last sample; None if sampling failed). See `usage`.
    samples: Mutex<HashMap<String, (Instant, String, Option<Sample>)>>,
    /// Sandboxes being sampled right now (one sample at a time each).
    sampling: Mutex<HashSet<String>>,
    /// Sandboxes being stopped for idleness right now: no card is sent there.
    stopping: Mutex<HashSet<String>>,
    /// Extra sandboxes idle since (instant, rfc3339).
    idle: Mutex<HashMap<String, (Instant, String)>>,
    /// workspace → the agent sandbox being made for it (at most one per crow).
    growing: Mutex<HashMap<String, String>>,
    /// workspace → (when, why) making one last failed: not tried again for a while.
    grow_failed: Mutex<HashMap<String, (Instant, String)>>,
    /// Serialises changes to the workspace list (add project, mode cap).
    pub(crate) ws_edit: tokio::sync::Mutex<()>,
    /// Cards whose session is being opened right now (see `claim_opening`).
    pub(crate) opening: Mutex<HashSet<String>>,
    /// Cards a headless step job is working on, until all of it is over (its
    /// processes in the sandbox included). One job per card at a time, and no
    /// session is reopened while one is here.
    pub(crate) steps: Mutex<HashSet<String>>,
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
            tree_locks: Mutex::new(HashMap::new()), opening: Mutex::new(HashSet::new()), steps: Mutex::new(HashSet::new()),
            cursor: AtomicU64::new(cursor), cursor_path, cancels: Mutex::new(HashMap::new()), external: Mutex::new(HashMap::new()),
            samples: Mutex::new(HashMap::new()), sampling: Mutex::new(HashSet::new()), stopping: Mutex::new(HashSet::new()),
            idle: Mutex::new(HashMap::new()), growing: Mutex::new(HashMap::new()), grow_failed: Mutex::new(HashMap::new()),
            last_poll_error: Mutex::new(None),
            sbx_error: Mutex::new(None),
            term: Terminals::default(),
        });
        let weak = Arc::downgrade(&app);
        let _ = app.board.0.guard.set(Box::new(move |id: &str, to: &str, actor: &str| match weak.upgrade() {
            Some(app) => app.board_move_allowed(id, to, actor),
            None => Ok(()),
        }));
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

    /// Compare-and-record: `check` looks at the state and the entries are
    /// journaled (and applied) only if it says yes, all under the lock that
    /// `record` takes, so two requests racing on one card can't both pass
    /// the check (one answer, one approval, nothing after a cancel).
    pub fn record_if(&self, task: Option<&str>, entries: Vec<(&str, &str, Value)>, check: impl FnOnce(&State) -> Result<(), ApiError>) -> Result<Vec<Entry>, ApiError> {
        let mut st = self.state.lock().unwrap();
        check(&st)?;
        let mut out = Vec::new();
        for (kind, actor, data) in entries {
            let e = self.journal.append(task, kind, actor, data).map_err(ApiError::Internal)?;
            st.apply(&e);
            out.push(e);
        }
        drop(st);
        for e in &out {
            let _ = self.live.send(json!({"kind": "journal", "entry": e}));
        }
        Ok(out)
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
        // Not one that's being stopped for idleness this moment.
        let stopping = self.stopping.lock().unwrap().clone();
        agents.retain(|a| !stopping.contains(&a.sandbox));
        if agents.is_empty() {
            return Err("an idle sandbox is stopping: it's used again in a moment".into());
        }
        let st = self.state.lock().unwrap();
        agents.sort_by_key(|a| (!crate::slot::sbx::status_running(&a.status), st.running_on(&a.sandbox) + self.external_cached(&a.sandbox), a.n));
        let mut why = None;
        for a in &agents {
            match admit(&ws.memory, st.running_on(&a.sandbox), self.external_cached(&a.sandbox)) {
                Admit::Yes { .. } => return Ok(a.sandbox.clone()),
                Admit::No { reason } => { why.get_or_insert(if agents.len() > 1 { format!("all {} sandboxes are full ({reason})", agents.len()) } else { reason }); }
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
        struct Step { id: String, run: Option<String>, sb: Option<String>, prompt: Option<String>, phase: Option<String>, check: Option<(String, usize)> }
        let headless: Vec<Step> = {
            let st = self.state.lock().unwrap();
            st.tasks.values().filter(|t| t.status == Status::Building && t.pane.is_none())
                .map(|t| Step {
                    id: t.id.clone(), run: t.current_run.clone(), sb: self.sandbox_of(t), prompt: t.next_prompt.clone(), phase: t.phase.clone(),
                    check: t.check_run.clone().map(|c| (c, t.plan.as_ref().map(|p| p.checks.len()).unwrap_or(0))),
                }).collect()
        };
        for Step { id, run, sb, prompt, phase, check } in headless {
            if let (Some(run), Some(sb)) = (run, &sb) {
                let killed = crate::slot::headless::kill_in_sandbox(sb, &run);
                if killed {
                    self.record(Some(&id), "run.killed", "crowmark", json!({"run_id": run, "orphaned": true}))?;
                }
            }
            // A check may still be running in the worktree: stop it before it runs again.
            if let (Some(sb), Some((check, n))) = (&sb, check) {
                for i in 0..n {
                    crate::slot::headless::kill_in_sandbox(sb, &format!("{check}-{i}"));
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
        } else if ev.kind == "moved" && ev.to.as_deref() == Some("done") && !ours && self.done_move_handled(&ev.task_id) {
            let status = self.state.lock().unwrap().active_for(&ev.task_id).map(|t| t.status);
            let refused = match status {
                // You dragged a build to done on the board: same as Mark done here.
                Some(Status::Ended | Status::Ready | Status::NeedsYou) => {
                    match self.finish_with(&ev.task_id, "done", Some("moved to done on the board"), &actor, false).await {
                        Ok(()) => None,
                        // Refused (terraform waiting for you).
                        Err(e) => Some((e.message().to_string(), "in_progress")),
                    }
                }
                // Still being planned or built (a drag the board API didn't
                // catch): the work goes on, the card goes back.
                Some(s) => Some((still_working(s), if s == Status::Planning { "todo" } else { "in_progress" })),
                None => None,
            };
            if let Some((why, back)) = refused {
                self.record(Some(&ev.task_id), "board.move_refused", "crowmark", json!({"to": "done", "reason": why}))?;
                let (me, id2) = (self.clone(), ev.task_id.clone());
                let _ = tokio::task::spawn_blocking(move || me.board.move_task(&id2, back)).await;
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

    /// A move to Done that `handle_event` settles itself (marks it done, or
    /// refuses it); other cards moved there (queued, awaiting approval) are
    /// moved out of To do like any other drag.
    fn done_move_handled(&self, id: &str) -> bool {
        let status = self.state.lock().unwrap().active_for(id).map(|t| t.status);
        matches!(status, Some(Status::Ended | Status::Ready | Status::NeedsYou | Status::Planning | Status::Approved | Status::Building))
    }

    /// The board API asks before it moves a card (see `Board::guard`): a card
    /// still being planned or built can't go to Done (the work goes on; the
    /// card stays where it is). Refusals are journaled.
    pub fn board_move_allowed(&self, id: &str, to: &str, actor: &str) -> Result<(), String> {
        if to != "done" {
            return Ok(());
        }
        let status = self.state.lock().unwrap().active_for(id).map(|t| t.status);
        match status {
            Some(s @ (Status::Planning | Status::Approved | Status::Building)) => {
                let why = still_working(s);
                let _ = self.record(Some(id), "board.move_refused", &format!("board:{actor}"), json!({"to": "done", "reason": why}));
                Err(why)
            }
            _ => Ok(()),
        }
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
            // If every one is full, the crow may get another (`max_sandboxes`).
            let Ok(sandbox) = self.pick_sandbox(&ws) else {
                self.maybe_grow(&ws);
                continue;
            };
            let run_id = runner::new_run_id("plan");
            let model = t.plan_model.clone().unwrap_or_else(|| self.cfg.defaults.models.plan.clone());
            if self.record(Some(&t.id), "plan.started", "crowmark", json!({"run_id": run_id, "model": model, "sandbox": sandbox})).is_err() {
                continue;
            }
            started.push(run_id.clone());
            let me = self.clone();
            tokio::spawn(async move {
                let id = t.id.clone();
                // In the sandbox that was just picked for it (and journaled):
                // `t` was read before that, and names none, or an older one.
                let t = Task { sandbox: Some(sandbox.clone()), ..t };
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
        } else if t.status != Status::Queued && !(t.status == Status::Ended && t.check_next) {
            return None;
        }
        if self.state.lock().unwrap().is_held(t.workspace.as_deref()) {
            return Some(HELD.into());
        }
        if self.state.lock().unwrap().paused {
            return Some("paused: no new cards start".into());
        }
        let ws = self.workspace(t.workspace.as_deref()?)?;
        if t.status != Status::Queued {
            return self.room_on(&ws, &self.sandbox_of(t)?).err();
        }
        let why = self.pick_sandbox(&ws).err()?;
        if self.growing.lock().unwrap().contains_key(&ws.id) {
            return Some(GROWING.into());
        }
        if let Some((at, e)) = self.grow_failed.lock().unwrap().get(&ws.id) {
            if at.elapsed() < usage::GROW_BACKOFF {
                return Some(format!("{why}; couldn't make another sandbox: {e}"));
            }
        }
        Some(why)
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
        let (title, body) = (t.title.clone(), t.body.clone());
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
            runner::RunSpec { ws: &ws, sandbox: &sandbox, run_id, tree: Some(&tree), prompt: &prompt, timeout_s: d.plan_minutes * 60, claude_args: args, cancel, prelude: vec![], watch: None },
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
        let plan = parse_plan(&text).map_err(|e| format!("the planner's reply isn't a valid plan: {e}"))?.for_card(&title, &body);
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
        // Checked and journaled in one step: nothing (an approval, an answer)
        // lands between the check and the cancel, and a second cancel is a no-op.
        let mut before: Option<Task> = None;
        let recorded = self.record_if(Some(id), vec![("task.cancelled", actor, json!({"reason": reason}))], |st| {
            before = st.active_for(id).cloned();
            before.as_ref().map(|_| ()).ok_or_else(|| ApiError::Conflict(String::new(), json!({})))
        });
        match recorded {
            Ok(_) => {}
            Err(ApiError::Conflict(..)) => return Ok(()),
            Err(e) => return Err(e.message().to_string()),
        }
        let run = before.as_ref().and_then(|t| t.current_run.clone());
        let pane = before.as_ref().and_then(|t| t.pane.clone());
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
        if let Some(t) = &before {
            self.stop_check(t);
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
                    "planned_by": t.plan_model, "secrets": t.secrets,
                    "check_warnings": plan.checks.iter().map(|c| check_warning(c)).collect::<Vec<_>>()}))
    }

    pub async fn approve(self: &Arc<Self>, id: &str, asked: ApproveRequest, actor: &str) -> Result<Value, ApiError> {
        let t = self.state.lock().unwrap().tasks.get(id).cloned().ok_or_else(|| ApiError::NotFound(format!("no task {id}")))?;
        if t.status != Status::AwaitingApproval {
            return Err(ApiError::Conflict(format!("task is {:?}, not awaiting approval", t.status), json!({})));
        }
        let plan = t.plan.clone().ok_or_else(|| ApiError::Internal("awaiting approval without a plan".into()))?;
        let ws = self.workspace(t.workspace.as_deref().unwrap_or("")).ok_or_else(|| ApiError::Internal("workspace gone".into()))?;
        if asked.task_id.as_deref().is_some_and(|b| b != id) {
            return Err(ApiError::Bad(format!("the binding is for card {:?}, not {id}", asked.task_id.unwrap_or_default())));
        }
        validate_budget(&asked.budget)?;
        validate_models(&asked.models)?;

        let tree = t.tree.clone().ok_or_else(|| ApiError::Internal("no worktree".into()))?;
        let project = t.slot_project.clone().ok_or_else(|| ApiError::Internal("the card has no project".into()))?;
        let head = runner::branch_head(&ws, &project, &tree).await.map_err(crate::projects::clone_refused)?;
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
        // Edited on the board since it was planned, and the dispatcher hasn't
        // seen the edit yet: the plan is for the old text (it plans again).
        if let Some(c) = &card {
            if !t.same_text(&c.title, c.body.as_deref().unwrap_or("")) {
                self.wake.notify_one();
                return Err(ApiError::Conflict(EDITED.into(), json!({})));
            }
        }
        // Checked and journaled in one step: of approvals racing each other
        // (or a reject, a cancel, an edit, a replan) exactly one is recorded.
        let (plan_hash, planned_on) = (plan.hash.clone(), t.base_sha.clone());
        let recorded = self.record_if(Some(id), vec![("task.approved", actor, json!({"binding": binding, "digest": digest, "brief": brief}))], |st| {
            let now = st.tasks.get(id);
            let waiting = now.is_some_and(|n| n.status == Status::AwaitingApproval
                && n.plan.as_ref().map(|p| &p.hash) == Some(&plan_hash) && n.base_sha == planned_on);
            if waiting {
                return Ok(());
            }
            let why = match now {
                Some(n) if n.note.as_deref() == Some("card moved out of todo on the board") => MOVED_ON_BOARD.to_string(),
                Some(n) if n.approval_digest.is_some() && !n.status.is_terminal() && n.status != Status::AwaitingApproval =>
                    format!("task is {}: it was approved already", format!("{:?}", n.status).to_lowercase()),
                _ => "the plan changed while you approved it (rejected, cancelled, edited or replanned): look again".into(),
            };
            Err(ApiError::Conflict(why, json!({})))
        });
        test_hold("approve-applied").await;
        recorded?;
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

    pub fn reject(&self, id: &str, feedback: &str, actor: &str) -> Result<(), ApiError> {
        let status = self.state.lock().unwrap().tasks.get(id).map(|t| t.status).ok_or_else(|| ApiError::NotFound(format!("no task {id}")))?;
        if status != Status::AwaitingApproval {
            return Err(ApiError::Conflict(format!("task is {status:?}, not awaiting approval"), json!({})));
        }
        let feedback = feedback.trim();
        if feedback.is_empty() {
            return Err(ApiError::Bad("say what to change so the planner can do better".into()));
        }
        // Checked and journaled in one step (it races approvals and cancels).
        self.record_if(Some(id), vec![("task.rejected", actor, json!({"feedback": feedback}))], |st| {
            match st.tasks.get(id).map(|t| t.status) {
                Some(Status::AwaitingApproval) => Ok(()),
                _ => Err(ApiError::Conflict("the plan was approved, cancelled or replanned meanwhile".into(), json!({}))),
            }
        })?;
        self.wake.notify_one();
        Ok(())
    }

    pub fn retry(&self, id: &str, actor: &str) -> Result<(), ApiError> {
        let status = self.state.lock().unwrap().tasks.get(id).map(|t| t.status).ok_or_else(|| ApiError::NotFound(format!("no task {id}")))?;
        if status == Status::NeedsYou {
            return self.retry_blocked(id, actor); // after a network block or a login
        }
        if !matches!(status, Status::Blocked | Status::Failed) {
            return Err(ApiError::Conflict(format!("task is {status:?}; only blocked or failed tasks can be retried"), json!({})));
        }
        let t = self.state.lock().unwrap().tasks[id].clone();
        if t.workspace.is_none() {
            // Blocked for want of a sandbox: the project may have been added since.
            let (ws, p) = self.route(&t.project_id)
                .ok_or_else(|| ApiError::Conflict("its project still has no sandbox: add it under Add project first".into(), json!({})))?;
            self.record_if(Some(id), vec![("task.queued", actor, json!({
                "title": t.title, "body": t.body, "project_id": t.project_id,
                "workspace": ws.id, "slot_project": p, "plan_model": t.plan_model,
            }))], |st| same_status(st, id, status))?;
            self.wake.notify_one();
            return Ok(());
        }
        // The card as it reads on the board now: it may have been fixed
        // while it sat failed (an edit to an ended card isn't journaled).
        let text = match self.board.task(id) {
            Ok(Some(card)) => json!({"title": card.title, "body": card.body.unwrap_or_default()}),
            _ => json!({}),
        };
        self.record_if(Some(id), vec![("task.retried", actor, text)], |st| same_status(st, id, status))?;
        // A failed card was moved off To do (Mark failed, or by you); put it
        // back, so its new plan can be approved (approve wants it in To do).
        if let Err(e) = self.board.move_task(id, "todo") {
            let _ = self.record(Some(id), "board.update_failed", "crowmark", json!({"error": e}));
        }
        self.wake.notify_one();
        Ok(())
    }

    /// Sample each running agent sandbox of the workspace (at most every
    /// `usage::sample_every()`): CPU, memory and its claude processes, in
    /// one `sbx exec`. From that, the Claude sessions in it that Crowmark
    /// didn't start (the sessions you open by hand). Never a stopped
    /// sandbox, nor one of a held workspace: `sbx exec` would start it.
    pub fn sample_agents(self: &Arc<Self>, ws: &Workspace) {
        let held = self.state.lock().unwrap().is_held(Some(&ws.id));
        for a in self.agents_of(ws) {
            if held || !crate::slot::sbx::status_running(&a.status) {
                // A stopped sandbox runs nothing: forget what it ran.
                self.forget_sample(&a.sandbox);
                continue;
            }
            let fresh = self.samples.lock().unwrap().get(&a.sandbox).map(|(at, _, _)| at.elapsed() < usage::sample_every()).unwrap_or(false);
            if fresh || self.stopping.lock().unwrap().contains(&a.sandbox) || !self.sampling.lock().unwrap().insert(a.sandbox.clone()) {
                continue;
            }
            let (me, ws) = (self.clone(), ws.clone());
            tokio::spawn(async move {
                // The mark goes when this ends, however it ends.
                let _mark = Unmark { app: me.clone(), set: |a| &a.sampling, name: a.sandbox.clone() };
                // Stopped meanwhile (Stop sandbox holds the workspace first)?
                if !me.state.lock().unwrap().is_held(Some(&ws.id)) {
                    let sb = a.sandbox.clone();
                    let sample = tokio::task::spawn_blocking(move || {
                        // Bounded: a sandbox that hangs yields no sample, not a stuck "sampling" mark.
                        let (o, _) = crate::slot::sbx::exec_capped_for(&sb, usage::SAMPLE_SCRIPT, usage::SAMPLE_CAP, false, crate::slot::sbx::QUICK_LIMIT).ok()?;
                        o.status.success().then(|| usage::parse_sample(&String::from_utf8_lossy(&o.stdout)))
                    }).await.ok().flatten();
                    let ours = me.state.lock().unwrap().running_on(&a.sandbox);
                    let ext = sample.as_ref().map(|s| visible_external(s, ours)).unwrap_or(0);
                    let counted = if ws.count_external_sessions { ext } else { 0 };
                    me.external.lock().unwrap().insert(a.sandbox.clone(), (Instant::now(), counted));
                    me.samples.lock().unwrap().insert(a.sandbox.clone(), (Instant::now(), crate::journal::now_rfc3339(), sample));
                }
            });
        }
    }

    /// Forget what a sandbox last ran and used (it was stopped).
    pub(crate) fn forget_sample(&self, sandbox: &str) {
        self.external.lock().unwrap().remove(sandbox);
        self.samples.lock().unwrap().remove(sandbox);
    }

    /// Is a sample of any of these sandboxes being taken right now?
    pub(crate) fn sampling_any(&self, sandboxes: &[String]) -> bool {
        let s = self.sampling.lock().unwrap();
        sandboxes.iter().any(|x| s.contains(x))
    }

    /// A queued card found no room: make the crow another agent sandbox if
    /// every one it has is full and it may have more (see `usage::grow`).
    fn maybe_grow(self: &Arc<Self>, ws: &Workspace) {
        let listed = self.agents.lock().unwrap().get(&ws.id).map(|(_, a)| a.clone());
        let agents = listed.clone().unwrap_or_default();
        let stopping = self.stopping.lock().unwrap().clone();
        let check = {
            let st = self.state.lock().unwrap();
            usage::GrowCheck {
                max_sandboxes: ws.max_sandboxes,
                existing: agents.iter().map(|a| a.n).collect(),
                all_full: !agents.is_empty() && agents.iter().all(|a| !stopping.contains(&a.sandbox)
                    && matches!(admit(&ws.memory, st.running_on(&a.sandbox), self.external_cached(&a.sandbox)), Admit::No { .. })),
                held: st.is_held(Some(&ws.id)),
                paused: st.paused,
                listing_unsure: listed.is_none() || self.sbx_error.lock().unwrap().is_some(),
                in_flight: self.growing.lock().unwrap().contains_key(&ws.id),
                backing_off: self.grow_failed.lock().unwrap().get(&ws.id).is_some_and(|(at, _)| at.elapsed() < usage::GROW_BACKOFF),
            }
        };
        let Some(n) = usage::grow(&check) else { return };
        let Ok(cfg) = crate::slot::config::SlotConfig::load(&ws.root) else { return };
        let name = crate::slot::paths::sandbox_name(&cfg.prefix, ws.crow, n);
        {
            let mut g = self.growing.lock().unwrap();
            if g.contains_key(&ws.id) {
                return;
            }
            g.insert(ws.id.clone(), name.clone());
        }
        let _ = self.live.send(json!({"kind": "workspaces"}));
        let (me, ws) = (self.clone(), ws.clone());
        tokio::spawn(async move {
            test_hold("grow").await;
            let (root, crow) = (ws.root.clone(), ws.crow);
            let made = tokio::task::spawn_blocking(move || crate::slot::ops::create_agent(&root, &cfg, crow, n, &mut |_| {}))
                .await.unwrap_or_else(|e| Err(e.to_string()));
            match made {
                Ok(sb) => {
                    me.grow_failed.lock().unwrap().remove(&ws.id);
                    let _ = me.record(None, "sandbox.created", "crowmark", json!({
                        "workspace": ws.id, "sandbox": sb, "n": n, "auto": true, "reason": "every agent sandbox was full and a card was waiting",
                    }));
                    // You stopped the workspace's sandboxes while it was made: this one too.
                    if me.state.lock().unwrap().is_held(Some(&ws.id)) {
                        let sb2 = sb.clone();
                        let _ = tokio::task::spawn_blocking(move || crate::slot::sbx::stop(&sb2)).await;
                    }
                }
                Err(e) => {
                    me.grow_failed.lock().unwrap().insert(ws.id.clone(), (Instant::now(), e.clone()));
                    let _ = me.record(None, "sandbox.create_failed", "crowmark", json!({"workspace": ws.id, "sandbox": name, "n": n, "error": e}));
                }
            }
            me.refresh_agents(true).await;
            me.growing.lock().unwrap().remove(&ws.id);
            let _ = me.live.send(json!({"kind": "workspaces"}));
            me.wake.notify_one();
        });
    }

    /// Stop extra agent sandboxes (2+, see `usage::idle_stoppable`) that ran
    /// no Claude session (ours or yours) for `usage::idle_stop_after()`.
    /// They're only stopped, never removed: the next card sent there starts
    /// it again. Agent 1 is never stopped; nor anything in a held workspace
    /// (already stopped), nor a sandbox that isn't running.
    pub fn stop_idle(self: &Arc<Self>) {
        let threshold = usage::idle_stop_after();
        for ws in self.workspaces() {
            let held = self.state.lock().unwrap().is_held(Some(&ws.id));
            for a in self.agents_of(&ws) {
                let (ours, auto) = {
                    let st = self.state.lock().unwrap();
                    (st.running_on(&a.sandbox), st.auto_sandboxes.contains(&a.sandbox))
                };
                let sampled = self.samples.lock().unwrap().get(&a.sandbox).and_then(|(_, _, s)| s.as_ref().map(|s| s.claude_total()));
                let candidate = !held && crate::slot::sbx::status_running(&a.status) && usage::idle_stoppable(a.n, auto, ws.max_sandboxes);
                if !candidate || !usage::is_idle(ours, sampled) {
                    self.idle.lock().unwrap().remove(&a.sandbox);
                    continue;
                }
                let since = self.idle.lock().unwrap().entry(a.sandbox.clone()).or_insert_with(|| (Instant::now(), crate::journal::now_rfc3339())).clone();
                if since.0.elapsed() < threshold || self.sampling.lock().unwrap().contains(&a.sandbox) || !self.stopping.lock().unwrap().insert(a.sandbox.clone()) {
                    continue;
                }
                let (me, ws_id) = (self.clone(), ws.id.clone());
                tokio::spawn(async move {
                    let sb = a.sandbox.clone();
                    let _mark = Unmark { app: me.clone(), set: |a| &a.stopping, name: sb.clone() };
                    // Looked at again first: a session may have started since the last sample.
                    let still_idle = me.state.lock().unwrap().running_on(&sb) == 0 && {
                        let sb2 = sb.clone();
                        tokio::task::spawn_blocking(move || {
                            let (o, _) = crate::slot::sbx::exec_capped_for(&sb2, "pgrep -xc claude || true", 4096, false, crate::slot::sbx::QUICK_LIMIT).ok()?;
                            String::from_utf8_lossy(&o.stdout).trim().parse::<usize>().ok()
                        }).await.ok().flatten() == Some(0)
                    } && me.state.lock().unwrap().running_on(&sb) == 0;
                    if still_idle {
                        let sb2 = sb.clone();
                        match tokio::task::spawn_blocking(move || crate::slot::sbx::stop(&sb2)).await.unwrap_or_else(|e| Err(e.to_string())) {
                            Ok(()) => {
                                let _ = me.record(None, "sandbox.idle_stopped", "crowmark", json!({
                                    "workspace": ws_id, "sandbox": sb, "idle_since": since.1, "idle_seconds": since.0.elapsed().as_secs(),
                                }));
                                me.forget_sample(&sb);
                                me.refresh_agents(true).await;
                            }
                            Err(e) => eprintln!("crowmark: stopping idle sandbox {sb}: {e}"),
                        }
                    }
                    me.idle.lock().unwrap().remove(&sb);
                    drop(_mark);
                    me.wake.notify_one();
                });
            }
        }
    }

    /// One agent sandbox for the UI: status, load, sessions and usage (the
    /// API contract in docs/api.md).
    pub fn agent_view(&self, ws: &Workspace, a: &Agent, st: &State) -> Value {
        let running = st.running_on(&a.sandbox);
        // One that isn't running uses and runs nothing, whatever the last
        // sample said (it may have been stopped since, also outside Crowmark).
        let up = crate::slot::sbx::status_running(&a.status);
        let external = if up { self.external_cached(&a.sandbox) } else { 0 };
        let sample = self.samples.lock().unwrap().get(&a.sandbox).filter(|_| up).cloned();
        let cap = usage::capacity(&ws.memory);
        let mut ours: Vec<&Task> = st.tasks.values().filter(|t| t.status.is_running() && t.sandbox.as_deref() == Some(a.sandbox.as_str())).collect();
        ours.sort_by(|x, y| x.running_since.cmp(&y.running_since));
        let mut sessions: Vec<Value> = ours.iter().map(|t| {
            let (kind, stage) = session_kind(t);
            json!({"kind": kind, "task": t.id, "title": t.title, "stage": stage, "mode": t.approval.as_ref().map(|b| b.mode.clone()),
                   "since": t.running_since, "folder": t.tree})
        }).collect();
        if let Some((_, _, Some(s))) = &sample {
            for p in s.not_ours().into_iter().take(visible_external(s, running)) {
                let folder = p.cwd.as_deref().map(|c| usage::folder_name(c, ws.crow));
                // In a card's worktree (`crowmark start --card`): that card.
                let card = folder.as_deref().and_then(|f| st.tasks.values().filter(|t| t.workspace.as_deref() == Some(ws.id.as_str()))
                    .filter(|t| t.tree.as_deref().map(crate::slot::paths::sanitize_ref).as_deref() == Some(f))
                    .max_by_key(|t| (!t.status.is_terminal(), t.queued_seq)));
                sessions.push(json!({"kind": "external", "task": card.map(|t| &t.id), "title": card.map(|t| &t.title), "stage": null, "mode": null,
                                     "since": null, "folder": folder}));
            }
        }
        let (cpu, used, total, at) = match &sample {
            Some((_, at, Some(s))) => (json!(s.cpu_pct), json!(s.mem_used_gb), json!(s.mem_total_gb), json!(at)),
            _ => (Value::Null, Value::Null, Value::Null, Value::Null),
        };
        json!({
            "n": a.n, "sandbox": a.sandbox, "status": a.status, "running": running, "external": external,
            "est_gb": ws.memory.base_gb + ws.memory.per_session_gb * (running + external) as f64,
            "cpu_pct": cpu, "mem_used_gb": used, "mem_total_gb": total, "sampled_at": at,
            "max_sessions": cap, "free": cap.saturating_sub(running + external), "sessions": sessions,
            "auto": st.auto_sandboxes.contains(&a.sandbox),
            "idle_since": self.idle.lock().unwrap().get(&a.sandbox).map(|(_, at)| at.clone()),
        })
    }

    /// The agent sandbox being made for this workspace, if one is.
    pub fn growing(&self, ws_id: &str) -> Option<String> {
        self.growing.lock().unwrap().get(ws_id).cloned()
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
                self.sample_agents(&ws);
            }
            self.stop_idle();
            self.schedule();
            self.check_sessions().await;
            self.scan_sessions().await;
            self.schedule_builds().await;
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(self.cfg.poll_ms)) => {}
                _ = self.wake.notified() => {}
                _ = self.board.0.on_task_change.notified() => {}
            }
        }
    }
}

/// Takes a sandbox's name out of one of the app's "being worked on" sets
/// (`sampling`, `stopping`) when dropped: on every way out of the task that
/// put it there, a panic included.
pub(crate) struct Unmark {
    app: Arc<App>,
    set: fn(&App) -> &Mutex<HashSet<String>>,
    name: String,
}

impl Drop for Unmark {
    fn drop(&mut self) {
        if let Ok(mut s) = (self.set)(&self.app).lock() {
            s.remove(&self.name);
        }
    }
}

/// Holds a card's place in `App::opening` (one session being opened per card).
pub(crate) struct Opening {
    app: Arc<App>,
    id: String,
}

impl Drop for Opening {
    fn drop(&mut self) {
        if let Ok(mut s) = self.app.opening.lock() {
            s.remove(&self.id);
        }
    }
}

impl App {
    /// Claim the one place for a headless step job of this card; None if one
    /// is still going (or winding down after a cancel).
    pub(crate) fn claim_step(self: &Arc<Self>, id: &str) -> Option<Unmark> {
        self.steps.lock().unwrap().insert(id.to_string()).then(|| Unmark { app: self.clone(), set: |a| &a.steps, name: id.to_string() })
    }

    /// Stop the plan check this card is running, if one is (see `runner::run_check`).
    pub(crate) fn stop_check(&self, t: &Task) {
        if let Some(flag) = t.check_run.as_ref().and_then(|c| self.cancels.lock().unwrap().get(c).cloned()) {
            flag.store(true, Ordering::SeqCst);
        }
    }

    /// Claim the one place for opening a session for this card; None if
    /// another open is already under way.
    pub(crate) fn claim_opening(self: &Arc<Self>, id: &str) -> Option<Opening> {
        self.opening.lock().unwrap().insert(id.to_string()).then(|| Opening { app: self.clone(), id: id.to_string() })
    }
}

#[derive(Debug, serde::Deserialize)]
pub struct ApproveRequest {
    /// Optional; when sent it must be the card in the path.
    #[serde(default)]
    pub task_id: Option<String>,
    pub plan_hash: String,
    pub base_sha: String,
    pub criteria_hash: String,
    /// Exactly `manual`, `assisted` or `auto` (anything else is a malformed body: 422).
    #[serde(deserialize_with = "one_mode")]
    pub mode: String,
    pub budget: Budget,
    pub models: Models,
}

fn one_mode<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let m = <String as serde::Deserialize>::deserialize(d)?;
    if matches!(m.as_str(), "manual" | "assisted" | "auto") {
        Ok(m)
    } else {
        let shown: String = m.chars().take(40).collect();
        Err(serde::de::Error::custom(format!("mode must be \"manual\", \"assisted\" or \"auto\" (lower case), not {shown:?}")))
    }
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
        "  - <shell commands that exit 0 only when the change works, e.g. the test command; omit if there are none>\n",
        "---\n",
        "## Steps\n",
        "<numbered, concrete steps>\n",
        "## Questions\n",
        "<product decisions you need from the user, or \"none\">\n",
    ));
    p.push_str(CHECKS_RULE);
    p
}

/// How a check is judged, for every prompt that writes or must satisfy checks.
pub const CHECKS_RULE: &str = concat!(
    "\n# Checks\n",
    "Each check is a shell command, judged only by its exit code: it must exit 0 when the change is correct and non-zero otherwise. ",
    "Nobody reads what it prints.\n",
    "- No match expected: `! grep -q 'v0.3.1' README.md` (not `grep -n 'v0.3.1' README.md`, which fails when it finds nothing).\n",
    "- Exact count: `test \"$(grep -c 'X' f)\" -eq 1`.\n",
    "- No comments with the expected output (`# should print nothing`), and no commands that only print (`cat`, `ls`, `grep -n`, `echo`).\n",
);

/// For `record_if`: the card is still in the status the request was checked against.
fn same_status(st: &State, id: &str, status: Status) -> Result<(), ApiError> {
    match st.tasks.get(id) {
        Some(t) if t.status == status => Ok(()),
        _ => Err(ApiError::Conflict("the card moved on meanwhile: look again".into(), json!({}))),
    }
}

/// Why a card that is still being planned or built can't be moved to Done.
fn still_working(s: Status) -> String {
    let what = match s {
        Status::Planning => "being planned",
        Status::Approved => "about to be built",
        _ => "being built",
    };
    format!("the card is still {what}: cancel it, or wait until it's ready, before moving it to Done")
}

/// Why a card waits in a workspace whose sandboxes you stopped.
pub const HELD: &str = "sandbox stopped: start it to continue";

/// Why a card waits while its crow gets another sandbox.
pub const GROWING: &str = "making another sandbox…";

/// What kind of Claude session a running card holds, and its stage.
pub fn session_kind(t: &Task) -> (&'static str, Option<String>) {
    match t.status {
        Status::Planning => ("plan", Some("planning".into())),
        _ if t.pane.is_some() => ("manual", Some(if t.take_over { "taken over" } else { "session" }.into())),
        _ => match t.phase.as_deref() {
            Some("review") => ("review", t.phase.clone()),
            Some("auto_answer") => ("auto_answer", t.phase.clone()),
            _ => ("build", t.phase.clone().or_else(|| Some("build".into()))),
        },
    }
}

/// Sessions in a sandbox we didn't start: claude processes outside our
/// pidfiles, and never more than all of them minus the ones we hold (a
/// stale pidfile can't make one of ours look like yours).
pub fn visible_external(s: &Sample, ours: usize) -> usize {
    s.not_ours().len().min(s.claude_total().saturating_sub(ours))
}

/// Sessions we didn't start: everything running claude minus ours.
pub fn external_count(total: usize, ours: usize) -> usize {
    total.saturating_sub(ours)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::Entry;

    fn replay(kinds: &[(&str, Value)]) -> Task {
        let es: Vec<Entry> = kinds.iter().enumerate().map(|(i, (k, d))| Entry {
            seq: i as u64 + 1, at: format!("t{i}"), task_id: Some("a".into()), kind: k.to_string(), actor: "x".into(), data: d.clone(),
        }).collect();
        State::replay(&es).tasks["a"].clone()
    }

    #[test]
    fn plan_prompt_says_checks_go_by_exit_code() {
        let t = replay(&[("task.queued", json!({"title": "Drop v0.3.1 from the README", "workspace": "w"}))]);
        let p = plan_prompt(&t);
        assert!(p.contains("must exit 0 when the change is correct and non-zero otherwise"), "{p}");
        assert!(p.contains("`! grep -q 'v0.3.1' README.md`"));
        assert!(p.contains(r#"`test "$(grep -c 'X' f)" -eq 1`"#));
        assert!(p.contains("No comments with the expected output") && p.contains("no commands that only print"));
    }

    #[test]
    fn kinds_of_session() {
        let q = ("task.queued", json!({"title": "A", "workspace": "w"}));
        let t = replay(&[q.clone(), ("plan.started", json!({"run_id": "p1"}))]);
        assert_eq!(session_kind(&t), ("plan", Some("planning".into())));
        let approved = ("task.approved", json!({"digest": "d"}));
        let t = replay(&[q.clone(), approved.clone(), ("build.started", json!({"pane": "%1", "session_run": "s1"}))]);
        assert_eq!(session_kind(&t), ("manual", Some("session".into())));
        for (phase, kind) in [("build", "build"), ("checks", "build"), ("review", "review"), ("auto_answer", "auto_answer")] {
            let t = replay(&[q.clone(), approved.clone(), ("step.started", json!({"phase": phase, "run_id": "r"}))]);
            assert_eq!(session_kind(&t), (kind, Some(phase.into())), "{phase}");
        }
    }

    #[test]
    fn sessions_of_yours() {
        let s = usage::parse_sample("@ours\n10\n@procs\n10\t1\t/x\n11\t1\t/y\n12\t1\t/z\n");
        assert_eq!(visible_external(&s, 1), 2);
        // A pidfile went missing: never more than all of them minus ours.
        let s = usage::parse_sample("@procs\n10\t1\t/x\n11\t1\t/y\n");
        assert_eq!(visible_external(&s, 1), 1);
        assert_eq!(visible_external(&s, 5), 0);
    }
}
