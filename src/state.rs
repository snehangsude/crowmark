//! Task state: a pure fold over journal entries.

use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

use crate::journal::Entry;
use crate::model::{Binding, Plan};

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Caught from the board's todo column; waiting for room for a session.
    Queued,
    /// Can't run: no workspace for this project, or setup failed.
    Blocked,
    Planning,
    AwaitingApproval,
    Approved,
    Building,
    /// The session you drove exited. With `check_next` its checks and review
    /// start by themselves; else mark it done or failed, or reopen it.
    Ended,
    /// Stopped for you (a question, failing checks, review notes,
    /// or the budget ran out). Doesn't hold a session.
    NeedsYou,
    /// Built, checked and reviewed; waiting for your sign-off.
    Ready,
    Done,
    Failed,
    Cancelled,
}

impl Status {
    pub fn is_terminal(self) -> bool {
        matches!(self, Status::Done | Status::Failed | Status::Cancelled)
    }
    /// Holds a Claude session (counts against admission).
    pub fn is_running(self) -> bool {
        matches!(self, Status::Planning | Status::Building)
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Spent {
    pub turns: u64,
    pub seconds: u64,
    pub dollars: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Task {
    pub id: String,
    pub title: String,
    pub body: String,
    pub project_id: String,
    pub workspace: Option<String>,
    pub slot_project: Option<String>,
    pub status: Status,
    /// Why it's blocked/failed/cancelled, or the user's replan feedback.
    pub note: Option<String>,
    pub tree: Option<String>,
    /// Its worktree was removed (Done, or cancelled before it was built); the branch stays.
    pub tree_removed: bool,
    /// The branch's commit when it was planned (what an approval binds to).
    pub base_sha: Option<String>,
    /// What the card's changes are measured from (diff view, build checks,
    /// push): where its branch forks from your base, so commits already on
    /// the branch before planning count as changes. None in older journals
    /// (then `base_sha`).
    pub diff_base: Option<String>,
    pub plan: Option<Plan>,
    pub plan_session: Option<String>,
    pub plan_attempts: u32,
    pub feedback: Vec<String>,
    pub runs: Vec<String>,
    pub current_run: Option<String>,
    /// Only set by `run.pid` entries in older journals; runs are now stopped
    /// inside the sandbox by run id.
    pub current_pid: Option<u32>,
    pub approval: Option<Binding>,
    pub approval_digest: Option<String>,
    /// Id of the live build session (see `term`), and its window name.
    pub pane: Option<String>,
    pub window: Option<String>,
    /// The live build session's id inside the sandbox (its pidfile, see `build`).
    pub session_run: Option<String>,
    pub build_sessions: u32,
    /// The last thing that built was a session you drove (no headless build
    /// run since): auto mode starts no fix run on it by itself.
    pub driven: bool,
    /// Ready, and the branch changes terraform files.
    pub terraform: bool,
    /// The session you drove ended normally: its checks and review are to
    /// run (once there's room, and new cards aren't paused or held).
    pub check_next: bool,
    /// The plan checks running now: what their pidfiles are named after.
    pub check_run: Option<String>,
    pub exit_status: Option<i64>,
    pub queued_seq: u64,
    pub updated_at: String,
    /// Headless builds: what the current step is (build, checks, review, auto_answer).
    pub phase: Option<String>,
    /// The card's conversation: what the next build run or session resumes
    /// (starts as the planning session).
    pub session_id: Option<String>,
    /// `session_id` was started by a headless run (`claude -p`): Claude Code
    /// keeps those out of `/resume` and `--continue`, so a session opening it
    /// forks it into an interactive one first (see `slot::sessions`).
    pub session_headless: bool,
    /// What the next headless build run is told (the build brief, your answer, check failures…).
    pub next_prompt: Option<String>,
    /// Why it stopped for you: {source, kind, text}.
    pub question: Option<Value>,
    pub spent: Spent,
    pub extra_budget: Spent,
    pub fix_attempts: u32,
    pub checks: Option<Value>,
    pub review: Option<Value>,
    pub take_over: bool,
    /// The agent sandbox this card runs in (picked when planning starts; every
    /// later run uses it, since a Claude session can only resume where it was made).
    pub sandbox: Option<String>,
    /// The model that wrote the current plan.
    pub plan_model: Option<String>,
    /// Last push of the card's branch to your repo: {branch, sha, at}.
    pub pushed: Option<Value>,
    /// Credentials spotted in the plan (masked) or the diff: [{kind, file, line}].
    pub secrets: Vec<Value>,
    /// The card's text was edited after approval: {title, body}. The build
    /// keeps the text it was approved with.
    pub late_edit: Option<Value>,
    /// Crowmark restarted during this step ("checks" or "review"): the next
    /// headless step picks up there instead of running the build again.
    pub resume: Option<String>,
    /// When the session it holds now started (planning, a build step, or a
    /// live session); None while it holds none.
    pub running_since: Option<String>,
    /// Tools you allowed for this card's headless runs (`tool.allowed`,
    /// added to `--allowedTools`; see `blocks`).
    pub allowed_tools: Vec<String>,
    /// Network blocks seen in the live manual session (`session.network_blocked`).
    pub session_blocks: Vec<Value>,
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct State {
    pub paused: bool,
    pub tasks: BTreeMap<String, Task>,
    /// Workspaces whose sandboxes you stopped: nothing new starts in them
    /// until you start them again.
    pub held: BTreeSet<String>,
    /// "Open manual sessions in my terminal", once set in the UI (else the
    /// config's `[defaults] open_sessions_in_terminal`).
    pub open_in_terminal: Option<bool>,
    /// Agent sandboxes Crowmark made on its own (`sandbox.created`, auto).
    pub auto_sandboxes: BTreeSet<String>,
}

fn s(v: &Value, k: &str) -> Option<String> {
    v.get(k).and_then(Value::as_str).map(str::to_string)
}

impl State {
    pub fn replay(entries: &[Entry]) -> State {
        let mut st = State::default();
        for e in entries {
            st.apply(e);
        }
        st
    }

    pub fn active_for(&self, id: &str) -> Option<&Task> {
        self.tasks.get(id).filter(|t| !t.status.is_terminal())
    }

    pub fn is_held(&self, workspace: Option<&str>) -> bool {
        workspace.is_some_and(|w| self.held.contains(w))
    }

    pub fn running_in(&self, workspace: &str) -> usize {
        self.tasks.values().filter(|t| t.status.is_running() && t.workspace.as_deref() == Some(workspace)).count()
    }

    /// Sessions Crowmark holds in one agent sandbox.
    pub fn running_on(&self, sandbox: &str) -> usize {
        self.tasks.values().filter(|t| t.status.is_running() && t.sandbox.as_deref() == Some(sandbox)).count()
    }

    pub fn apply(&mut self, e: &Entry) {
        // What session the task holds, before and after: a new one starts its clock.
        let held = |st: &State| e.task_id.as_ref().and_then(|id| st.tasks.get(id))
            .map(|t| (t.status.is_running(), t.status, t.phase.clone(), t.pane.clone(), t.current_run.clone()));
        let before = held(self);
        self.apply_inner(e);
        if let Some(t) = e.task_id.as_ref().and_then(|id| self.tasks.get_mut(id)) {
            if !t.status.is_running() {
                t.running_since = None;
            } else if t.running_since.is_none() || before != Some((true, t.status, t.phase.clone(), t.pane.clone(), t.current_run.clone())) {
                t.running_since = Some(e.at.clone());
            }
        }
    }

    fn apply_inner(&mut self, e: &Entry) {
        let d = &e.data;
        match e.kind.as_str() {
            "sandbox.created" => {
                if d.get("auto").and_then(Value::as_bool) == Some(true) {
                    if let Some(sb) = s(d, "sandbox") {
                        self.auto_sandboxes.insert(sb);
                    }
                }
            }
            "dispatch.paused" => self.paused = true,
            "dispatch.resumed" => self.paused = false,
            "settings.changed" => {
                if let Some(b) = d.get("open_sessions_in_terminal").and_then(Value::as_bool) {
                    self.open_in_terminal = Some(b);
                }
            }
            "workspace.held" => {
                if let Some(w) = s(d, "workspace") {
                    self.held.insert(w);
                }
            }
            "workspace.released" => {
                if let Some(w) = s(d, "workspace") {
                    self.held.remove(&w);
                }
            }
            "task.queued" => {
                let id = e.task_id.clone().unwrap_or_default();
                let prev = self.tasks.remove(&id);
                self.tasks.insert(id.clone(), Task {
                    id,
                    title: s(d, "title").unwrap_or_default(),
                    body: s(d, "body").unwrap_or_default(),
                    project_id: s(d, "project_id").unwrap_or_default(),
                    workspace: s(d, "workspace"),
                    slot_project: s(d, "slot_project"),
                    status: Status::Queued,
                    note: None,
                    // A re-queued task (moved back to todo after finishing) keeps its history.
                    tree: None,
                    tree_removed: false,
                    base_sha: None,
                    diff_base: None,
                    plan: None,
                    plan_session: None,
                    plan_attempts: 0,
                    feedback: Vec::new(),
                    runs: prev.as_ref().map(|p| p.runs.clone()).unwrap_or_default(),
                    current_run: None,
                    current_pid: None,
                    approval: None,
                    approval_digest: None,
                    pane: None,
                    window: None,
                    session_run: None,
                    build_sessions: 0,
                    driven: false,
                    terraform: false,
                    check_next: false,
                    check_run: None,
                    exit_status: None,
                    queued_seq: e.seq,
                    updated_at: e.at.clone(),
                    phase: None,
                    session_id: None,
                    session_headless: false,
                    next_prompt: None,
                    question: None,
                    spent: Spent::default(),
                    extra_budget: Spent::default(),
                    fix_attempts: 0,
                    checks: None,
                    review: None,
                    take_over: false,
                    sandbox: None,
                    plan_model: s(d, "plan_model"),
                    pushed: prev.as_ref().and_then(|p| p.pushed.clone()),
                    secrets: Vec::new(),
                    late_edit: None,
                    resume: None,
                    running_since: None,
                    allowed_tools: Vec::new(),
                    session_blocks: Vec::new(),
                });
                return;
            }
            _ => {}
        }
        let Some(id) = &e.task_id else { return };
        let Some(t) = self.tasks.get_mut(id) else { return };
        // A finished, failed or cancelled task only comes back through
        // task.queued (moved to todo again) or task.retried (failed). Late
        // results of work it was doing (a plan landing after a cancel) don't
        // revive it.
        const MOVES: &[&str] = &["task.blocked", "tree.ready", "plan.started", "plan.ready", "plan.failed", "task.rejected",
            "task.approved", "build.started", "step.started", "build.continue", "question.asked", "task.ready",
            "build.ended", "step.resumed", "task.finished", "task.cancelled"];
        if t.status.is_terminal() && MOVES.contains(&e.kind.as_str()) {
            return;
        }
        if t.status != Status::Failed && t.status.is_terminal() && e.kind == "task.retried" {
            return;
        }
        // Approve and reject only act on a plan that's waiting (they can race).
        if matches!(e.kind.as_str(), "task.approved" | "task.rejected") && t.status != Status::AwaitingApproval {
            return;
        }
        // Another build run only follows a build: one that is running, or
        // stopped for you (answered, allowed, retried, fixed). Not a card
        // that was queued, planned or ended meanwhile (a late or doubled
        // request must not put it back in the build queue).
        if e.kind == "build.continue" && !matches!(t.status, Status::Building | Status::NeedsYou | Status::Ready | Status::Approved) {
            return;
        }
        // Your session's checks start, or are called off, only from where the
        // card waited for them (or ran them).
        if e.kind == "checks.skipped" && !(t.status == Status::Ended && t.check_next) {
            return;
        }
        if e.kind == "step.stopped" && !(t.status == Status::Approved || (t.status == Status::Building && t.pane.is_none())) {
            return;
        }
        // An approval binds one plan: it doesn't apply to another.
        if e.kind == "task.approved" {
            let bound = d.get("binding").and_then(|b| b.get("plan_hash")).and_then(Value::as_str);
            if bound.is_none() || bound != t.plan.as_ref().map(|p| p.hash.as_str()) {
                return;
            }
        }
        // What a run reports only counts while that run is the task's current one
        // (a killed planner finishing late must not touch the next attempt).
        const FROM_RUN: &[&str] = &["plan.ready", "plan.failed", "task.blocked", "tree.ready"];
        if FROM_RUN.contains(&e.kind.as_str()) {
            if let Some(r) = d.get("run_id").and_then(Value::as_str) {
                if t.current_run.as_deref() != Some(r) {
                    return;
                }
            }
        }
        t.updated_at = e.at.clone();
        match e.kind.as_str() {
            "task.blocked" => {
                t.status = Status::Blocked;
                t.note = s(d, "reason");
            }
            "tree.ready" => {
                t.tree_removed = false;
                t.tree = s(d, "tree");
                t.base_sha = s(d, "base_sha");
                t.diff_base = s(d, "diff_base");
            }
            "plan.started" => {
                t.status = Status::Planning;
                t.note = None;
                t.plan_attempts += 1;
                t.sandbox = s(d, "sandbox").or(t.sandbox.take());
                t.plan_model = s(d, "model");
                if let Some(r) = s(d, "run_id") {
                    t.runs.push(r.clone());
                    t.current_run = Some(r);
                }
            }
            "run.pid" => {
                if t.current_run.as_deref() == s(d, "run_id").as_deref() {
                    t.current_pid = d.get("pid").and_then(Value::as_u64).map(|p| p as u32);
                }
            }
            "plan.ready" => {
                t.status = Status::AwaitingApproval;
                t.current_run = None;
                t.current_pid = None;
                t.plan = d.get("plan").and_then(|p| serde_json::from_value(p.clone()).ok());
                t.plan_session = s(d, "session_id");
                t.base_sha = s(d, "base_sha").or(t.base_sha.take());
                t.diff_base = s(d, "diff_base").or(t.diff_base.take());
            }
            "plan.failed" => {
                t.status = Status::Failed;
                t.current_run = None;
                t.current_pid = None;
                t.note = s(d, "error");
            }
            "task.rejected" => {
                t.status = Status::Queued;
                t.plan = None;
                t.approval = None;
                t.approval_digest = None;
                if let Some(f) = s(d, "feedback") {
                    t.feedback.push(f);
                }
            }
            "task.retried" => {
                // Planned again as the card reads now (0.1.7 on).
                if let Some(title) = s(d, "title") {
                    t.title = title;
                    t.body = s(d, "body").unwrap_or_default();
                }
                t.status = Status::Queued;
                t.note = None;
                t.current_run = None;
                t.current_pid = None;
            }
            "task.approved" => {
                t.status = Status::Approved;
                t.approval = d.get("binding").and_then(|b| serde_json::from_value(b.clone()).ok());
                t.approval_digest = s(d, "digest");
                t.session_id = t.plan_session.clone();
                t.session_headless = true;
                t.next_prompt = s(d, "brief");
                t.spent = Spent::default();
                t.extra_budget = Spent::default();
                t.fix_attempts = 0;
                t.checks = None;
                t.review = None;
                t.question = None;
                t.take_over = false;
            }
            "build.started" => {
                t.status = Status::Building;
                t.pane = s(d, "pane");
                t.window = s(d, "window");
                t.session_run = s(d, "session_run");
                if t.pane.is_some() {
                    t.driven = true;
                    t.build_sessions += 1;
                    t.session_blocks.clear();
                    t.phase = None;
                    t.take_over = d.get("take_over").and_then(Value::as_bool).unwrap_or(false);
                    t.question = None;
                }
                t.exit_status = None;
                // The conversation the session holds (a fork, or a new one),
                // and why it isn't the one it was meant to resume.
                if let Some(sid) = s(d, "session_id") {
                    t.session_id = Some(sid);
                    t.session_headless = false;
                }
                t.note = s(d, "notice");
            }
            "step.started" => {
                t.status = Status::Building;
                t.phase = s(d, "phase");
                t.check_run = s(d, "check_run");
                // No live session in the worktree while a step runs.
                t.pane = None;
                if t.phase.as_deref() == Some("build") {
                    t.driven = false;
                }
                t.note = None;
                if let Some(r) = s(d, "run_id") {
                    t.runs.push(r.clone());
                    t.current_run = Some(r);
                }
            }
            "run.finished" => {
                t.current_run = None;
                t.spent.turns += d.get("turns").and_then(Value::as_u64).unwrap_or(0);
                t.spent.seconds += d.get("seconds").and_then(Value::as_u64).unwrap_or(0);
                t.spent.dollars += d.get("dollars").and_then(Value::as_f64).unwrap_or(0.0);
                if s(d, "phase").as_deref() == Some("build") {
                    if let Some(sid) = s(d, "session_id") {
                        // Resuming keeps the id: the same id is the same conversation.
                        if t.session_id.as_deref() != Some(sid.as_str()) {
                            t.session_headless = true;
                        }
                        t.session_id = Some(sid);
                    }
                    t.next_prompt = None;
                }
            }
            "checks.finished" => t.checks = Some(d.clone()),
            "review.finished" => t.review = Some(d.clone()),
            "build.continue" => {
                // Back in the queue for another build run (an answer, a fix, review notes).
                t.status = Status::Approved;
                t.phase = None;
                t.question = None;
                t.next_prompt = s(d, "prompt");
                if d.get("fix").and_then(Value::as_bool).unwrap_or(false) {
                    t.fix_attempts += 1;
                }
            }
            "question.asked" => {
                t.status = Status::NeedsYou;
                t.pane = None;
                t.phase = None;
                t.current_run = None;
                let mut q = d.clone();
                // Before 0.1.8 a build that changed terraform files stopped
                // here, before its checks: those are next when you carry on.
                if s(d, "source").as_deref() == Some("terraform") && q.get("then").is_none() {
                    q["then"] = "checks".into();
                }
                t.question = Some(q);
            }
            "budget.extended" => {
                t.extra_budget.turns += d.get("turns").and_then(Value::as_u64).unwrap_or(0);
                t.extra_budget.seconds += d.get("minutes").and_then(Value::as_u64).unwrap_or(0) * 60;
                t.extra_budget.dollars += d.get("dollars").and_then(Value::as_f64).unwrap_or(0.0);
            }
            "takeover.requested" => t.take_over = true,
            "tool.allowed" => {
                if let Some(r) = s(d, "rule") {
                    if !t.allowed_tools.contains(&r) {
                        t.allowed_tools.push(r);
                    }
                }
            }
            "session.network_blocked" => t.session_blocks.push(d.clone()),
            // `crowmark start --card`: a fork or fresh session became the card's conversation.
            "session.terminal" => {
                if d.get("adopted").and_then(Value::as_bool) == Some(true) {
                    if let Some(sid) = s(d, "session_id") {
                        t.session_id = Some(sid);
                        t.session_headless = false;
                    }
                }
            }
            "secrets.found" => {
                if let Some(a) = d.get("findings").and_then(Value::as_array) {
                    t.secrets = a.clone();
                }
            }
            "branch.pushed" => t.pushed = Some(d.clone()),
            "task.ready" => {
                t.status = Status::Ready;
                t.terraform = d.get("terraform").and_then(Value::as_bool).unwrap_or(false);
                t.phase = None;
                t.question = None;
            }
            "build.ended" => {
                t.status = Status::Ended;
                // The dead pane is kept (remain-on-exit) so its last screen can still be read.
                t.exit_status = d.get("exit_status").and_then(Value::as_i64);
                t.note = s(d, "reason");
                // (A journal from before 0.1.8 has no `check_next`: those
                // sessions stay ended.)
                t.check_next = d.get("check_next").and_then(Value::as_bool).unwrap_or(false);
                // Taking over ended with the session: the steps after it run on.
                t.take_over = false;
            }
            "checks.skipped" => {} // stays ended; `check_next` is cleared below
            "step.stopped" => {
                // You reopened the session: the step is over, nothing follows it.
                t.status = Status::Ended;
                t.phase = None;
                t.current_run = None;
                t.question = None;
                t.next_prompt = None;
                t.take_over = false;
                t.note = s(d, "reason");
            }
            "task.finished" => {
                t.status = if s(d, "outcome").as_deref() == Some("done") { Status::Done } else { Status::Failed };
                t.note = s(d, "note");
                t.pane = None;
                t.phase = None;
                t.current_run = None;
            }
            "task.cancelled" => {
                t.status = Status::Cancelled;
                t.pane = None;
                t.note = s(d, "reason");
            }
            "run.killed" => {
                // Only the run it names: a newer run may have started since.
                if s(d, "run_id").is_none() || t.current_run == s(d, "run_id") {
                    t.current_run = None;
                    t.current_pid = None;
                }
            }
            "task.edited" => t.edit(d),
            "tree.removed" => t.tree_removed = t.tree.is_none() || t.tree == s(d, "tree"),
            "step.resumed" => {
                t.status = Status::Approved;
                t.phase = None;
                t.question = None;
                t.current_run = None;
                t.resume = s(d, "phase");
            }
            _ => {}
        }
        if matches!(e.kind.as_str(), "checks.skipped" | "step.started" | "step.resumed" | "step.stopped" | "question.asked" | "build.started" | "task.finished" | "task.cancelled") {
            t.check_next = false;
        }
        if t.status != Status::Building {
            t.check_run = None;
        }
        // Whatever comes next replaces a pending resume.
        if t.resume.is_some() && matches!(e.kind.as_str(), "step.started" | "step.stopped" | "build.started" | "build.continue" | "question.asked" | "task.approved" | "task.ready" | "task.finished" | "task.cancelled") {
            t.resume = None;
        }
    }
}

impl Task {
    /// You drove a session of this card: Reopen session is how you go back to it.
    pub fn had_session(&self) -> bool {
        self.build_sessions > 0
    }

    /// Approved, and what's next runs by itself: a step of an assisted or
    /// auto build, or (whatever the mode) checks or a review to pick up
    /// again, or a build run you asked for with an answer. Else it's a
    /// manual card whose session is to be opened.
    pub fn next_is_headless(&self) -> bool {
        self.resume.is_some() || self.next_prompt.is_some() || self.approval.as_ref().is_some_and(|b| b.mode != "manual")
    }

    /// The card's title or body changed on the board. Before approval the
    /// new text counts: a plan being written or waiting is dropped and the
    /// card plans again. After approval the build keeps the earlier text.
    fn edit(&mut self, d: &Value) {
        let (title, body) = (s(d, "title").unwrap_or_default(), s(d, "body").unwrap_or_default());
        match self.status {
            Status::Queued | Status::Blocked => {}
            Status::Planning | Status::AwaitingApproval => {
                self.status = Status::Queued;
                self.current_run = None;
                self.current_pid = None;
                self.plan = None;
                self.approval = None;
                self.approval_digest = None;
            }
            s if s.is_terminal() => return,
            _ => {
                self.late_edit = Some(serde_json::json!({"title": title, "body": body}));
                return;
            }
        }
        self.title = title;
        self.body = body;
    }

    /// The text the card would have after this edit is already what it has.
    pub fn same_text(&self, title: &str, body: &str) -> bool {
        match &self.late_edit {
            Some(e) => e["title"] == title && e["body"] == body,
            None => self.title == title && self.body == body,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn e(seq: u64, task: Option<&str>, kind: &str, data: Value) -> Entry {
        Entry { seq, at: format!("t{seq}"), task_id: task.map(Into::into), kind: kind.into(), actor: "x".into(), data }
    }

    /// M2: another build run only follows a build (a doubled or late
    /// request never puts a queued, planned or ended card in the build queue).
    #[test]
    fn continue_only_follows_a_build() {
        let q = e(1, Some("a"), "task.queued", json!({"title": "A", "workspace": "w"}));
        let go = |seq| e(seq, Some("a"), "build.continue", json!({"prompt": "again"}));
        let status = |es: Vec<Entry>| State::replay(&es).tasks["a"].status;
        assert_eq!(status(vec![q.clone(), go(2)]), Status::Queued);
        assert_eq!(status(vec![q.clone(), e(2, Some("a"), "plan.started", json!({"run_id": "p"})), go(3)]), Status::Planning);
        let ended = vec![q.clone(), e(2, Some("a"), "build.started", json!({"pane": "%1"})), e(3, Some("a"), "build.ended", json!({})), go(4)];
        assert_eq!(status(ended), Status::Ended);
        // Stopped for you, then two continues (a double click): one build run, the first prompt's.
        let asked = vec![q.clone(), e(2, Some("a"), "step.started", json!({"phase": "build", "run_id": "r"})), e(3, Some("a"), "question.asked", json!({"source": "tool"}))];
        let mut twice = asked.clone();
        twice.push(go(4));
        let t = State::replay(&twice).tasks["a"].clone();
        assert_eq!((t.status, t.question.clone(), t.next_prompt.as_deref()), (Status::Approved, None, Some("again")));
        // From a running step (a fix) it applies too.
        let mut fix = asked[..2].to_vec();
        fix.push(e(3, Some("a"), "build.continue", json!({"prompt": "fix", "fix": true})));
        let t = State::replay(&fix).tasks["a"].clone();
        assert_eq!((t.status, t.fix_attempts), (Status::Approved, 1));
    }

    #[test]
    fn a_retry_plans_the_card_as_it_reads_now() {
        let mut es = vec![
            e(1, Some("a"), "task.queued", json!({"title": "A", "body": "old", "workspace": "w"})),
            e(2, Some("a"), "task.finished", json!({"outcome": "failed"})),
            e(3, Some("a"), "task.edited", json!({"title": "ignored", "body": "ended"})),
            e(4, Some("a"), "task.retried", json!({"title": "A fixed", "body": "new"})),
        ];
        let t = State::replay(&es).tasks["a"].clone();
        assert_eq!((t.status, t.title.as_str(), t.body.as_str()), (Status::Queued, "A fixed", "new"));
        // Journals from before 0.1.7 carry no text: the card's stays.
        es[3] = e(4, Some("a"), "task.retried", json!({}));
        let t = State::replay(&es).tasks["a"].clone();
        assert_eq!((t.status, t.title.as_str(), t.body.as_str()), (Status::Queued, "A", "old"));
    }

    #[test]
    fn lifecycle() {
        let plan = crate::model::parse_plan("---\nchecks:\n  - make test\n---\nsteps").unwrap();
        let entries = vec![
            e(1, Some("a"), "task.queued", json!({"title": "A", "project_id": "p", "workspace": "w"})),
            e(2, Some("a"), "tree.ready", json!({"tree": "sy-a", "base_sha": "abc"})),
            e(3, Some("a"), "plan.started", json!({"run_id": "r1"})),
            e(4, None, "dispatch.paused", json!({})),
        ];
        let st = State::replay(&entries);
        assert!(st.paused);
        assert_eq!(st.tasks["a"].status, Status::Planning);
        assert_eq!(st.running_in("w"), 1);
        assert_eq!(st.running_in("other"), 0);

        // A plan landing after a cancel doesn't bring the task back.
        let mut late = entries.clone();
        late.push(e(5, Some("a"), "task.cancelled", json!({"reason": "left todo"})));
        late.push(e(6, Some("a"), "plan.ready", json!({"plan": plan.clone(), "session_id": "s1"})));
        late.push(e(7, Some("a"), "task.blocked", json!({"reason": "late"})));
        late.push(e(8, Some("a"), "task.retried", json!({})));
        assert_eq!(State::replay(&late).tasks["a"].status, Status::Cancelled);
        late.push(e(9, Some("a"), "task.queued", json!({"title": "A", "workspace": "w"})));
        assert_eq!(State::replay(&late).tasks["a"].status, Status::Queued, "moving it to todo again does");

        let mut more = entries.clone();
        more.push(e(5, Some("a"), "plan.ready", json!({"plan": plan, "session_id": "s1"})));
        more.push(e(6, Some("a"), "task.rejected", json!({"feedback": "smaller"})));
        let st = State::replay(&more);
        let t = &st.tasks["a"];
        assert_eq!(t.status, Status::Queued);
        assert!(t.plan.is_none());
        assert_eq!(t.feedback, vec!["smaller"]);
        assert_eq!(t.tree.as_deref(), Some("sy-a"), "tree survives a replan");
        assert_eq!(t.diff_base, None, "older journals: no diff base (base_sha is used)");
        let mut fork = entries.clone();
        fork.push(e(5, Some("a"), "tree.ready", json!({"tree": "sy-a", "base_sha": "head", "diff_base": "fork", "run_id": "r1"})));
        let t = &State::replay(&fork).tasks["a"];
        assert_eq!((t.base_sha.as_deref(), t.diff_base.as_deref()), (Some("head"), Some("fork")));
        assert_eq!(st.running_in("w"), 0);

        more.push(e(7, Some("a"), "task.cancelled", json!({"reason": "left todo"})));
        let st = State::replay(&more);
        assert!(st.active_for("a").is_none());
        // Events for unknown tasks are ignored, not a panic.
        let st = State::replay(&[e(1, Some("zz"), "plan.ready", json!({}))]);
        assert!(st.tasks.is_empty());
    }

    #[test]
    fn approval_must_match_the_plan() {
        let plan = crate::model::parse_plan("---\nchecks:\n  - make test\n---\nsteps").unwrap();
        let base = vec![
            e(1, Some("a"), "task.queued", json!({"title": "A", "workspace": "w"})),
            e(2, Some("a"), "plan.started", json!({"run_id": "r1"})),
            e(3, Some("a"), "plan.ready", json!({"plan": plan.clone(), "run_id": "r1"})),
        ];
        for (binding, want) in [(json!({"plan_hash": "other"}), Status::AwaitingApproval), (json!({}), Status::AwaitingApproval),
                                (json!({"plan_hash": plan.hash}), Status::Approved)] {
            let mut es = base.clone();
            es.push(e(4, Some("a"), "task.approved", json!({"binding": binding, "digest": "d"})));
            assert_eq!(State::replay(&es).tasks["a"].status, want, "{binding}");
        }
    }

    #[test]
    fn edits_before_and_after_approval() {
        let plan = crate::model::parse_plan("---\nchecks:\n  - make test\n---\nsteps").unwrap();
        let mut es = vec![
            e(1, Some("a"), "task.queued", json!({"title": "A", "body": "old", "workspace": "w"})),
            e(2, Some("a"), "task.edited", json!({"title": "A2", "body": "new"})),
        ];
        let t = State::replay(&es).tasks["a"].clone();
        assert_eq!((t.status, t.title.as_str(), t.body.as_str()), (Status::Queued, "A2", "new"));
        // Planning: back to the queue, and the run's late plan doesn't count.
        es.push(e(3, Some("a"), "plan.started", json!({"run_id": "r1"})));
        es.push(e(4, Some("a"), "task.edited", json!({"title": "A3", "body": "newer"})));
        es.push(e(5, Some("a"), "run.killed", json!({"run_id": "r1"})));
        es.push(e(6, Some("a"), "plan.ready", json!({"run_id": "r1", "plan": plan.clone()})));
        let t = State::replay(&es).tasks["a"].clone();
        assert_eq!((t.status, t.title.as_str(), t.plan.is_none()), (Status::Queued, "A3", true));
        // Waiting for approval: the plan goes, it plans again.
        es.push(e(7, Some("a"), "plan.started", json!({"run_id": "r2"})));
        es.push(e(8, Some("a"), "run.killed", json!({"run_id": "r1"})));
        es.push(e(9, Some("a"), "plan.ready", json!({"run_id": "r2", "plan": plan.clone()})));
        let t = State::replay(&es).tasks["a"].clone();
        assert_eq!((t.status, t.current_run.as_deref()), (Status::AwaitingApproval, None));
        es.push(e(10, Some("a"), "task.edited", json!({"title": "A4", "body": "newest"})));
        let t = State::replay(&es).tasks["a"].clone();
        assert_eq!((t.status, t.title.as_str(), t.plan.is_none()), (Status::Queued, "A4", true));
        assert!(t.same_text("A4", "newest") && !t.same_text("A4", "x"));
        // After approval: noted, the build's text stays.
        es.push(e(11, Some("a"), "plan.started", json!({"run_id": "r3"})));
        es.push(e(12, Some("a"), "plan.ready", json!({"run_id": "r3", "plan": plan.clone()})));
        es.push(e(13, Some("a"), "task.approved", json!({"digest": "d", "binding": {"plan_hash": plan.hash}})));
        es.push(e(14, Some("a"), "task.edited", json!({"title": "A5", "body": "late"})));
        let t = State::replay(&es).tasks["a"].clone();
        assert_eq!((t.status, t.title.as_str(), t.body.as_str()), (Status::Approved, "A4", "newest"));
        assert_eq!(t.late_edit, Some(json!({"title": "A5", "body": "late"})));
        assert!(t.same_text("A5", "late") && !t.same_text("A4", "newest"));
    }

    #[test]
    fn the_cards_conversation() {
        let mut es = vec![
            e(1, Some("a"), "task.queued", json!({"title": "A", "workspace": "w"})),
            e(2, Some("a"), "plan.ready", json!({"session_id": "plan"})),
            e(3, Some("a"), "task.approved", json!({"digest": "d", "brief": "build it"})),
            e(4, Some("a"), "step.started", json!({"phase": "build", "run_id": "b1"})),
            e(5, Some("a"), "run.finished", json!({"phase": "build", "run_id": "b1", "session_id": "plan"})),
        ];
        let t = State::replay(&es).tasks["a"].clone();
        assert_eq!((t.session_id.as_deref(), t.session_headless), (Some("plan"), true), "the planning run's: headless");
        // Taken over: the session forked it; that's the card's conversation now.
        es.push(e(6, Some("a"), "build.started", json!({"pane": "p", "session_id": "fork"})));
        let t = State::replay(&es).tasks["a"].clone();
        assert_eq!((t.session_id.as_deref(), t.session_headless, t.note.clone()), (Some("fork"), false, None));
        // A headless run resuming it keeps it (same id), still interactive.
        es.push(e(7, Some("a"), "step.started", json!({"phase": "build", "run_id": "b2"})));
        es.push(e(8, Some("a"), "run.finished", json!({"phase": "build", "run_id": "b2", "session_id": "fork"})));
        let t = State::replay(&es).tasks["a"].clone();
        assert_eq!((t.session_id.as_deref(), t.session_headless), (Some("fork"), false));
        // One that couldn't resume it started another: headless again.
        es.push(e(9, Some("a"), "run.finished", json!({"phase": "build", "run_id": "b3", "session_id": "other"})));
        assert!(State::replay(&es).tasks["a"].session_headless);
        // An older journal's session (no id) changes nothing; a notice shows on the card.
        es.push(e(10, Some("a"), "build.started", json!({"pane": "p2", "notice": "not found"})));
        let t = State::replay(&es).tasks["a"].clone();
        assert_eq!((t.session_id.as_deref(), t.session_headless, t.note.as_deref()), (Some("other"), true, Some("not found")));
    }

    #[test]
    fn restart_resumes_checks_without_a_build() {
        let mut es = vec![
            e(1, Some("a"), "task.queued", json!({"title": "A", "workspace": "w"})),
            e(2, Some("a"), "task.approved", json!({"digest": "d", "brief": "build it"})),
            e(3, Some("a"), "step.started", json!({"phase": "build", "run_id": "b1"})),
            e(4, Some("a"), "run.finished", json!({"phase": "build", "run_id": "b1", "session_id": "s"})),
            e(5, Some("a"), "step.started", json!({"phase": "checks"})),
            e(6, Some("a"), "step.resumed", json!({"phase": "checks"})),
        ];
        let t = State::replay(&es).tasks["a"].clone();
        assert_eq!((t.status, t.resume.as_deref(), t.fix_attempts, t.next_prompt.clone()), (Status::Approved, Some("checks"), 0, None));
        es.push(e(7, Some("a"), "step.started", json!({"phase": "checks", "resumed": true})));
        let t = State::replay(&es).tasks["a"].clone();
        assert_eq!((t.status, t.resume.clone(), t.runs.len()), (Status::Building, None, 1), "no new run");
    }

    #[test]
    fn allowed_tools_and_session_blocks() {
        let mut es = vec![
            e(1, Some("a"), "task.queued", json!({"title": "A", "workspace": "w"})),
            e(2, Some("a"), "task.approved", json!({"digest": "d"})),
            e(3, Some("a"), "tool.allowed", json!({"rule": "WebFetch(domain:docs.rs)"})),
            e(4, Some("a"), "tool.allowed", json!({"rule": "WebFetch(domain:docs.rs)"})),
            e(5, Some("a"), "build.started", json!({"pane": "t-1"})),
            e(6, Some("a"), "session.network_blocked", json!({"host": "pypi.org"})),
        ];
        let t = State::replay(&es).tasks["a"].clone();
        assert_eq!(t.allowed_tools, ["WebFetch(domain:docs.rs)"]);
        assert_eq!(t.session_blocks.len(), 1);
        es.push(e(7, Some("a"), "build.ended", json!({})));
        es.push(e(8, Some("a"), "build.started", json!({"pane": "t-2"})));
        let t = State::replay(&es).tasks["a"].clone();
        assert!(t.session_blocks.is_empty(), "a new session starts with none");
        es.push(e(9, Some("a"), "task.queued", json!({"title": "A", "workspace": "w"})));
        assert!(State::replay(&es).tasks["a"].allowed_tools.is_empty(), "planned again: allowed again from scratch");
    }

    #[test]
    fn stopped_workspaces_are_held_until_started() {
        let mut es = vec![
            e(1, None, "workspace.held", json!({"workspace": "w"})),
            e(2, None, "workspace.held", json!({"workspace": "v"})),
        ];
        let st = State::replay(&es);
        assert!(st.is_held(Some("w")) && st.is_held(Some("v")) && !st.is_held(Some("x")) && !st.is_held(None));
        es.push(e(3, None, "workspace.released", json!({"workspace": "w"})));
        let st = State::replay(&es);
        assert!(!st.is_held(Some("w")) && st.is_held(Some("v")));
    }

    #[test]
    fn build_session_lifecycle() {
        let mut es = vec![
            e(1, Some("a"), "task.queued", json!({"title": "A", "workspace": "w"})),
            e(2, Some("a"), "task.approved", json!({"digest": "d"})),
            e(3, Some("a"), "build.started", json!({"pane": "%3", "window": "sy-a", "session_run": "session-1"})),
        ];
        let st = State::replay(&es);
        assert_eq!(st.tasks["a"].status, Status::Building);
        assert_eq!(st.tasks["a"].session_run.as_deref(), Some("session-1"));
        assert_eq!(st.running_in("w"), 1, "a build session counts against admission");
        es.push(e(4, Some("a"), "build.ended", json!({"exit_status": 0})));
        let st = State::replay(&es);
        let t = &st.tasks["a"];
        assert_eq!((t.status, t.exit_status, t.pane.clone()), (Status::Ended, Some(0), Some("%3".into())));
        assert_eq!(st.running_in("w"), 0);
        es.push(e(5, Some("a"), "build.started", json!({"pane": "%9", "window": "sy-a"})));
        es.push(e(6, Some("a"), "task.finished", json!({"outcome": "done"})));
        let st = State::replay(&es);
        assert_eq!((st.tasks["a"].status, st.tasks["a"].build_sessions), (Status::Done, 2));
    }

    /// A session you drove: its checks wait, run, and leave the card where
    /// the journal says, on every replay.
    #[test]
    fn checks_after_a_session() {
        let base = vec![
            e(1, Some("a"), "task.queued", json!({"title": "A", "workspace": "w"})),
            e(2, Some("a"), "task.approved", json!({"digest": "d", "brief": null, "binding": {}})),
            e(3, Some("a"), "build.started", json!({"pane": "%1", "session_run": "s", "take_over": true})),
        ];
        let with = |more: &[(&str, Value)]| {
            let mut es = base.clone();
            es.extend(more.iter().enumerate().map(|(i, (k, d))| e(4 + i as u64, Some("a"), k, d.clone())));
            State::replay(&es).tasks["a"].clone()
        };
        let ended = ("build.ended", json!({"exit_status": 0, "check_next": true}));
        let t = with(&[ended.clone()]);
        assert!(t.status == Status::Ended && t.check_next && t.driven && !t.take_over && t.pane.is_some(), "its last screen stays");
        // An older journal, and a session that failed: nothing follows.
        assert!(!with(&[("build.ended", json!({"exit_status": 0}))]).check_next);
        assert!(!with(&[("build.ended", json!({"exit_status": 1, "check_next": false}))]).check_next);
        let t = with(&[ended.clone(), ("checks.skipped", json!({"reason": "nothing changed"}))]);
        assert!(t.status == Status::Ended && !t.check_next && t.pane.is_some());
        // Running: no pane (Crowmark's own run), and it survives a restart.
        let step = ("step.started", json!({"phase": "checks", "check_run": "c1"}));
        let t = with(&[ended.clone(), step.clone()]);
        assert!(t.status == Status::Building && t.pane.is_none() && !t.check_next && t.driven && t.check_run.as_deref() == Some("c1"));
        let t = with(&[ended.clone(), step.clone(), ("step.resumed", json!({"phase": "checks"}))]);
        assert!(t.status == Status::Approved && t.next_is_headless() && t.check_run.is_none(), "not a new session");
        // Reopened while they ran: what the step says afterwards changes nothing.
        let stop = ("step.stopped", json!({"phase": "checks", "reason": "x"}));
        let t = with(&[ended.clone(), step.clone(), stop.clone()]);
        assert!(t.status == Status::Ended && !t.check_next && t.phase.is_none() && !t.next_is_headless());
        let t = with(&[ended.clone(), step.clone(), stop.clone(), ("build.started", json!({"pane": "%2", "reopen": true})), stop.clone(), ("checks.skipped", json!({}))]);
        assert!(t.status == Status::Building && t.pane.as_deref() == Some("%2"), "a live session isn't a step to stop");
        // An answer asks for a build run: from then on it isn't yours alone.
        let t = with(&[ended.clone(), step.clone(), ("question.asked", json!({"source": "checks"})), ("build.continue", json!({"prompt": "fix"}))]);
        assert!(t.status == Status::Approved && t.next_is_headless() && t.driven);
        let t = with(&[ended, step, ("question.asked", json!({"source": "checks"})), ("build.continue", json!({"prompt": "fix"})), ("step.started", json!({"phase": "build", "run_id": "b"}))]);
        assert!(!t.driven && t.had_session());
    }

    /// Journals from before 0.1.8: a build that changed terraform files
    /// stopped before its checks. Carrying on runs those.
    #[test]
    fn old_terraform_stops_have_a_way_on() {
        let mut es = vec![
            e(1, Some("a"), "task.queued", json!({"title": "A", "workspace": "w"})),
            e(2, Some("a"), "task.approved", json!({"digest": "d", "brief": null, "binding": {}})),
            e(3, Some("a"), "step.started", json!({"phase": "build", "run_id": "b"})),
            e(4, Some("a"), "question.asked", json!({"source": "terraform", "kind": "product", "text": "t", "files": ["infra/main.tf"]})),
        ];
        let t = State::replay(&es).tasks["a"].clone();
        assert_eq!((t.status, t.question.as_ref().unwrap()["then"].as_str()), (Status::NeedsYou, Some("checks")));
        es.push(e(5, Some("a"), "step.resumed", json!({"phase": "checks", "reason": "you carried on"})));
        let t = State::replay(&es).tasks["a"].clone();
        assert!(t.status == Status::Approved && t.next_is_headless() && t.resume.as_deref() == Some("checks") && t.question.is_none());
        es.push(e(6, Some("a"), "task.ready", json!({"head": "h", "terraform": true})));
        assert!(State::replay(&es).tasks["a"].terraform);
    }

    #[test]
    fn session_clock_and_auto_sandboxes() {
        let mut es = vec![
            e(1, Some("a"), "task.queued", json!({"title": "A", "workspace": "w"})),
            e(2, Some("a"), "plan.started", json!({"run_id": "p1", "sandbox": "sb-2"})),
            e(3, Some("a"), "tree.ready", json!({"run_id": "p1", "tree": "t"})),
        ];
        let st = State::replay(&es);
        assert_eq!(st.tasks["a"].running_since.as_deref(), Some("t2"), "from when planning started, not the last entry");
        es.push(e(4, Some("a"), "plan.failed", json!({"run_id": "p1", "error": "x"})));
        assert_eq!(State::replay(&es).tasks["a"].running_since, None, "holds no session");
        es.push(e(5, None, "sandbox.created", json!({"workspace": "w", "sandbox": "sb-2", "auto": true})));
        es.push(e(6, None, "sandbox.created", json!({"workspace": "w", "sandbox": "sb-3"})));
        let st = State::replay(&es);
        assert!(st.auto_sandboxes.contains("sb-2") && !st.auto_sandboxes.contains("sb-3"));
    }
}
