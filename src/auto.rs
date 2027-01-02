//! Assisted and auto builds: headless Claude Code runs in the task's worktree,
//! one step at a time, with you pulled in only when needed.
//!
//!   build run (resumes the planning session)
//!     → the agent stopped on `QUESTION [...]:`  → assisted: Needs You.
//!                                                 auto: bounded (technical) questions are answered
//!                                                 by the auto model and logged; product calls and
//!                                                 anything it won't answer go to Needs You.
//!     → it touched terraform                    → Needs You; take over in manual (never automatic)
//!     → the plan's checks run in the sandbox    → failing: auto retries (twice) with the output,
//!                                                 assisted asks you
//!     → a reviewer (its own model, its own read-only worktree) reads the diff
//!                                               → approve: Ready for your sign-off
//!                                               → changes: auto fixes (counts as a retry), assisted asks
//! A session you drove (manual mode, or taken over) goes the same way from the
//! terraform step on once it ends with changes, whatever the mode, except that
//! terraform in it is yours and a failure always comes to you: no build run
//! starts unless you ask for one.
//! Every run is bounded by what's left of the approved budget (turns, minutes,
//! dollars); when it's spent the task stops for you. Your answer, more budget,
//! "take over" (an interactive session, after the current run and its
//! sub-agents finish) or cancel are the ways on.

use serde_json::{json, Value};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use crate::app::{ApiError, App};
use crate::config::Workspace;
use crate::model::{mentions_terraform, parse_auto_answer, parse_questions, parse_verdict, Binding, Plan};
use crate::runner::{self, Outcome};
use crate::slot::headless;
use crate::state::{Spent, Status, Task};

pub const MAX_FIX_ATTEMPTS: u32 = 2;
pub const CHECK_TIMEOUT_S: u64 = 900;
pub const REVIEW_MINUTES: u64 = 15;
pub const REVIEW_DOLLARS: f64 = 1.0;
pub const AUTO_ANSWER_DOLLARS: f64 = 0.25;

/// Tools for build runs. Terraform is denied outright (plans that touch it never
/// get here), and agents can't push: only Crowmark pushes, after a credential scan.
pub const BUILD_TOOLS: &str = "Bash,Read,Edit,MultiEdit,Write,Grep,Glob,Task,TodoWrite";
pub const DENIED: &[&str] = &["Bash(terraform:*)", "Bash(tofu:*)", "Bash(terragrunt:*)", "Bash(git push:*)"];

/// What's left of the budget; `None` = that part has no limit.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Left {
    pub turns: Option<u64>,
    pub seconds: Option<u64>,
    pub dollars: Option<f64>,
}

/// With no time budget, a single run still ends after this long (a hung
/// process otherwise holds its place in the sandbox forever).
pub const NO_LIMIT_RUN_SECONDS: u64 = 12 * 3600;

impl Left {
    pub fn exhausted(&self) -> Option<&'static str> {
        if self.turns == Some(0) {
            Some("turns")
        } else if self.seconds.is_some_and(|s| s < 30) {
            Some("minutes")
        } else if self.dollars.is_some_and(|d| d < 0.01) {
            Some("dollars")
        } else {
            None
        }
    }

    pub fn run_seconds(&self) -> u64 {
        self.seconds.unwrap_or(NO_LIMIT_RUN_SECONDS)
    }
}

pub fn budget_left(b: &Binding, spent: &Spent, extra: &Spent) -> Left {
    let turns = b.budget.turns.map(|t| (t as u64 + extra.turns).saturating_sub(spent.turns));
    let seconds = b.budget.minutes.map(|m| (m as u64 * 60 + extra.seconds).saturating_sub(spent.seconds));
    let dollars = b.budget.dollars.map(|d| (d + extra.dollars - spent.dollars).max(0.0));
    Left { turns, seconds, dollars }
}

pub fn is_terraform_path(p: &str) -> bool {
    let l = p.to_ascii_lowercase();
    l.ends_with(".tf") || l.ends_with(".tfvars") || l.ends_with(".tf.json") || l.ends_with(".tfvars.json") || l.ends_with(".tofu")
        || l.ends_with(".tofu.json") || l.ends_with(".hcl") || l.split('/').any(|seg| seg == "terraform" || seg == ".terraform")
}

pub fn headless_brief(t: &Task, b: &Binding) -> String {
    let mut p = String::new();
    p.push_str("Your plan was approved. Build it now, in this worktree, without waiting for approval of each step.\n\n");
    p.push_str(&format!("Mode: {}.\n", b.mode));
    p.push_str(concat!(
        "If you need a decision you can't make from the plan and the code, stop and end your reply with one line per question:\n",
        "QUESTION [technical]: <a question about how to implement it, answerable from the code>\n",
        "QUESTION [product]: <a product, wording, scope, data or business decision>\n",
        "Never guess a product decision. Don't run terraform (or tofu/terragrunt) and don't edit terraform files.\n",
        "Don't push: Crowmark pushes the branch when the user signs it off. Never commit credentials or .env files.\n",
    ));
    if let Some(plan) = &t.plan {
        if !plan.checks.is_empty() {
            p.push_str("\nWhen you're done, these checks must pass, i.e. exit 0 (they'll be run for you afterwards):\n");
            for c in &plan.checks {
                p.push_str(&format!("- {c}\n"));
            }
        }
    }
    p.push_str("\nCommit your work on this worktree's branch when it's complete.\n");
    p
}

/// The first prompt of a build run that can't resume the card's
/// conversation (it isn't in this sandbox): the build brief, the plan the
/// lost conversation held, what happened last, and then what this run was
/// going to be told (`next`).
pub fn fresh_brief(t: &Task, b: &Binding, next: &str) -> String {
    let brief = headless_brief(t, b);
    let mut p = String::from("Crowmark couldn't find this card's earlier Claude Code conversation in this sandbox, so this is a fresh one. Catch up from the plan below and the worktree (git log, git status) before you change anything.\n\n");
    p.push_str(&brief);
    if let Some(plan) = &t.plan {
        p.push_str("\n# Approved plan\n");
        p.push_str(&plan.text);
        p.push('\n');
    }
    if let Some(passed) = t.checks.as_ref().and_then(|c| c.get("passed")).and_then(|v| v.as_bool()) {
        p.push_str(&format!("\nThe last time the checks ran, they {}.\n", if passed { "passed" } else { "failed" }));
    }
    if next.trim() != brief.trim() && !next.trim().is_empty() {
        p.push_str("\n# What to do now\n");
        p.push_str(next);
        p.push('\n');
    }
    p
}

/// What a builder is told about checks that failed (each one's command, exit and output).
fn failed_checks_prompt(failing: &[String]) -> String {
    format!("These checks failed (a check passes only when it exits 0). Fix the code (not the checks) and commit:\n\n{}", failing.join("\n\n"))
}

fn review_notes_prompt(notes: &str) -> String {
    format!("A reviewer asked for changes. Address them and commit:\n\n{notes}")
}

/// The stop of a card whose budget is used up. `then`: the step that was to
/// run (`checks` or `review`), which added budget carries on with.
fn budget_stop(t: &Task, what: &str, then: Option<&str>) -> Value {
    let spent = format!("The approved budget's {what} are used up ({} turns, {} min, ${:.2} spent).", t.spent.turns, t.spent.seconds / 60, t.spent.dollars);
    match then {
        Some(phase) => json!({"source": "budget", "kind": "budget", "then": phase, "text": format!("{spent} Add budget to run the {phase}, or finish.")}),
        None => json!({"source": "budget", "kind": "budget", "text": format!("{spent} Add budget to continue, take over, or finish.")}),
    }
}

/// Is the card in a headless step (and not in a live session)?
fn in_step(st: &crate::state::State, id: &str) -> bool {
    st.tasks.get(id).is_some_and(|t| t.status == Status::Building && t.pane.is_none())
}

/// The failing checks a card stopped on: from its question, else its last checks.
fn failing_checks(t: &Task) -> Vec<String> {
    let from_question: Vec<String> = t.question.as_ref().and_then(|q| q.get("failing")).and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default();
    if !from_question.is_empty() {
        return from_question;
    }
    t.checks.as_ref().and_then(|c| c.get("results")).and_then(Value::as_array).into_iter().flatten()
        .filter_map(|r| serde_json::from_value::<runner::CheckResult>(r.clone()).ok())
        .filter(|r| !r.passed).map(|r| r.describe()).collect()
}

/// How long "Continue myself" waits for a running step's run to finish
/// before stopping it: 2 minutes, or `CROWMARK_TAKEOVER_WAIT_SECS` (tests).
pub fn take_over_wait() -> std::time::Duration {
    let secs = std::env::var("CROWMARK_TAKEOVER_WAIT_SECS").ok().and_then(|s| s.trim().parse::<u64>().ok()).unwrap_or(120);
    std::time::Duration::from_secs(secs)
}

fn auto_answer_prompt(plan: Option<&Plan>, q: &str) -> String {
    let mut p = String::from("You answer implementation questions for a coding agent, using only the approved plan and the code in this repository (read it with Read, Grep, Glob).\n\n");
    if let Some(plan) = plan {
        p.push_str("# Approved plan\n");
        p.push_str(&plan.text);
        p.push_str("\n\n");
    }
    p.push_str(&format!("# Question\n{q}\n\n"));
    p.push_str("Reply with exactly one line: `ANSWER: <the answer>` if the plan or the code settles it, or `ESCALATE: <why>` if it needs the user (a product decision, missing information, or anything risky).\n");
    p
}

fn review_prompt(t: &Task, diff: &str, checks: Option<&Value>) -> String {
    let mut p = String::from("You are reviewing a change before the user signs it off. You can read the repository (this worktree is at the change's HEAD) but not edit it.\n\n");
    if let Some(plan) = &t.plan {
        p.push_str("# Approved plan\n");
        p.push_str(&plan.text);
        p.push_str("\n\n");
    }
    if let Some(c) = checks {
        p.push_str(&format!("# Checks\nAll passed: {}\n", c.get("passed").and_then(Value::as_bool).unwrap_or(false)));
        for cmd in c.get("not_run").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
            p.push_str(&format!("Not run (terraform is the user's to run): {cmd}\n"));
        }
        p.push('\n');
    }
    p.push_str("# Diff against the base the plan was approved on\n```diff\n");
    p.push_str(diff);
    p.push_str("\n```\n\n");
    p.push_str("Check: does it do what the plan says, nothing more; bugs, missing edge cases or tests; anything risky (secrets, data loss, terraform).\n");
    p.push_str("Start your reply with `VERDICT: approve` or `VERDICT: changes`, then list concrete notes (what and where).\n");
    p
}

impl App {
    /// Start the next step for approved assisted/auto tasks, and the checks
    /// of sessions you ended, as admission allows.
    pub async fn schedule_headless(self: &Arc<Self>) {
        let ready: Vec<Task> = {
            let st = self.state.lock().unwrap();
            if st.paused {
                return;
            }
            let mut v: Vec<Task> = st.tasks.values()
                .filter(|t| (t.status == Status::Approved && t.next_is_headless()) || (t.status == Status::Ended && t.check_next))
                .filter(|t| !st.is_held(t.workspace.as_deref()))
                .cloned().collect();
            v.sort_by_key(|t| t.queued_seq);
            v
        };
        for t in ready {
            if t.take_over {
                if let Err(e) = self.take_over_now(&t).await {
                    let _ = self.record(Some(&t.id), "question.asked", "crowmark", json!({"source": "error", "kind": "error", "text": format!("couldn't open the session to take over: {e}")}));
                }
                continue;
            }
            let Some(ws) = t.workspace.as_deref().and_then(|w| self.workspace(w)) else { continue };
            let Some(sandbox) = self.sandbox_of(&t) else { continue };
            if self.room_on(&ws, &sandbox).is_err() {
                continue;
            }
            // One job per card: an earlier one (cancelled, stopped) ends first.
            let Some(claim) = self.claim_step(&t.id) else { continue };
            if t.status == Status::Ended {
                let me = self.clone();
                tokio::spawn(async move {
                    me.after_session(&t, &ws, &sandbox).await;
                    drop(claim);
                    me.wake.notify_one();
                });
                continue;
            }
            let b = t.approval.clone().unwrap();
            let left = budget_left(&b, &t.spent, &t.extra_budget);
            // Whatever is journaled for it from here is checked against the
            // card as it is now, in one step: a cancel, an answer or a
            // take-over that landed since the list above was read wins.
            let digest = t.approval_digest.clone();
            let still_ready = |st: &crate::state::State| match st.tasks.get(&t.id) {
                Some(n) if n.status == Status::Approved && !n.take_over && n.approval_digest == digest && !st.paused && !st.is_held(n.workspace.as_deref()) => Ok(()),
                _ => Err(ApiError::Conflict(String::new(), json!({}))),
            };
            if let Some(what) = left.exhausted() {
                let _ = self.record_if(Some(&t.id), vec![("question.asked", "crowmark", budget_stop(&t, what, t.resume.as_deref()))], still_ready);
                continue;
            }
            let run_id = runner::new_run_id("build");
            // Is the card's conversation where this run would resume it?
            // Looked up before the step is journaled as started, so that a
            // started step has its run going at once (a cancel or a restart
            // right after finds the run, not a gap before it).
            let tree_dir = t.tree.as_deref().map(|tr| format!("trees/{}", crate::slot::paths::sanitize_ref(tr)));
            let found = match (t.resume.is_none(), t.session_id.clone().filter(|s| crate::slot::sessions::plain_id(s)), tree_dir) {
                (true, Some(sid), Some(dir)) => {
                    let sb = sandbox.clone();
                    Some(tokio::task::spawn_blocking(move || crate::slot::sessions::exists(&sb, &sid, &dir)).await.unwrap_or_else(|e| Err(e.to_string())))
                }
                _ => None,
            };
            let started = match &t.resume {
                Some(phase) => json!({"phase": phase, "resumed": true, "mode": b.mode}),
                None => json!({"phase": "build", "run_id": run_id, "mode": b.mode}),
            };
            if self.record_if(Some(&t.id), vec![("step.started", "crowmark", started)], still_ready).is_err() {
                continue;
            }
            let me = self.clone();
            tokio::spawn(async move {
                me.run_step(&t, &ws, &sandbox, &run_id, left, found).await;
                drop(claim);
                me.wake.notify_one();
            });
        }
    }

    /// One started step to its end, and what follows an error or a take-over.
    async fn run_step(self: &Arc<Self>, t: &Task, ws: &Workspace, sandbox: &str, run_id: &str, left: Left, found: Option<Result<bool, String>>) {
        if let Err(e) = self.step_job(t, ws, sandbox, run_id, left, found).await {
            let _ = self.ask(&t.id, "error", "error", &e, json!({}));
        }
        // You asked to take over while the step ran: open the session now that it stopped.
        if let Some(now) = self.fresh(&t.id) {
            if now.take_over && matches!(now.status, Status::NeedsYou | Status::Ready) {
                let _ = self.take_over_now(&now).await;
            }
        }
    }

    /// A session you drove ended (`check_next`): if the card has changes, its
    /// checks and review run as after a build run; if not, it stays ended.
    async fn after_session(self: &Arc<Self>, t: &Task, ws: &Workspace, sandbox: &str) {
        let (Some(b), Some(tree), Some(project)) = (t.approval.clone(), t.tree.clone(), t.slot_project.clone()) else { return };
        let base = t.diff_base.clone().unwrap_or_else(|| b.base_sha.clone());
        let changes = runner::changes(ws, &project, &tree, &base, Some(sandbox.to_string())).await;
        // Journaled only if the card still waits for it: a reopen, a cancel,
        // Mark done, a pause or Stop sandbox since then wins, and so does
        // another card that took the room.
        let still = |st: &crate::state::State| match st.tasks.get(&t.id) {
            Some(n) if n.status == Status::Ended && n.check_next && n.pane == t.pane && !st.paused && !st.is_held(n.workspace.as_deref())
                && matches!(crate::admission::admit(&ws.memory, st.running_on(sandbox), self.external_cached(sandbox)), crate::admission::Admit::Yes { .. })
                && !self.opening.lock().unwrap().contains(&t.id) => Ok(()),
            _ => Err(ApiError::Conflict(String::new(), json!({}))),
        };
        let left = budget_left(&b, &t.spent, &t.extra_budget);
        let error = |e: String| ("question.asked", json!({"source": "error", "kind": "error", "text": e}));
        let (kind, data) = match changes {
            Err(e) => error(e),
            // (`dirty` is None when the sandbox couldn't be asked.)
            Ok(c) if c.files.is_empty() && c.dirty.is_none() => error("Couldn't read the worktree in the sandbox to see what the session changed.".into()),
            Ok(c) if c.files.is_empty() => ("checks.skipped", json!({"reason": "nothing changed"})),
            Ok(_) => match left.exhausted() {
                Some(what) => ("question.asked", budget_stop(t, what, Some("checks"))),
                None => {
                    let any = t.plan.as_ref().is_some_and(|p| !p.checks.is_empty());
                    ("step.started", json!({"phase": if any { "checks" } else { "review" }, "after_session": true, "mode": b.mode}))
                }
            },
        };
        if self.record_if(Some(&t.id), vec![(kind, "crowmark", data)], still).is_err() || kind == "checks.skipped" {
            return;
        }
        // The session's terminal goes, and with it anything of it still in the worktree.
        if let Some(pane) = &t.pane {
            self.term.stop(pane).await;
        }
        if kind == "step.started" {
            // As a step picked up at its checks: no build run.
            let t = Task { resume: Some("checks".into()), ..t.clone() };
            self.run_step(&t, ws, sandbox, "", left, None).await;
        }
    }

    /// Is the card still in its headless step (not cancelled, stopped, or in a session)?
    fn active_phase(&self, id: &str) -> bool {
        in_step(&self.state.lock().unwrap(), id)
    }

    /// Journal what a step did, if the card is still in it: false if not (a
    /// cancel or a reopen landed first), and then the step is over.
    fn step_record(&self, id: &str, entries: Vec<(&str, Value)>) -> Result<bool, String> {
        let entries = entries.into_iter().map(|(k, d)| (k, "crowmark", d)).collect();
        match self.record_if(Some(id), entries, |st| if in_step(st, id) { Ok(()) } else { Err(ApiError::Conflict(String::new(), json!({}))) }) {
            Ok(_) => Ok(true),
            Err(ApiError::Conflict(..)) => Ok(false),
            Err(e) => Err(e.message().to_string()),
        }
    }

    /// One headless run in the task's worktree (build, auto-answer or review), with budget and cancel.
    #[allow(clippy::too_many_arguments)]
    async fn headless_run(self: &Arc<Self>, t: &Task, ws: &Workspace, sandbox: &str, run_id: &str, phase: &str, tree: &str, prompt: &str, args: Vec<String>, timeout_s: u64) -> Result<Outcome, String> {
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancels.lock().unwrap().insert(run_id.to_string(), cancel.clone());
        if !self.active_phase(&t.id) {
            cancel.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        let mut prelude = vec![];
        if let Some(b) = &t.approval {
            prelude.push(headless::export_env("CLAUDE_CODE_SUBAGENT_MODEL", &b.models.sub));
        }
        let started = std::time::Instant::now();
        // Build runs: the first block (network, login, refused tool) stops the run.
        let watch = Arc::new(std::sync::Mutex::new(crate::blocks::Watch::default()));
        let out = runner::run(runner::RunSpec {
            ws, sandbox, run_id, tree: Some(tree), prompt, timeout_s, claude_args: args, cancel, prelude,
            watch: (phase == "build").then(|| watch.clone()),
        }, self.run_ticker(&t.id, run_id)).await;
        self.cancels.lock().unwrap().remove(run_id);
        let mut out = out?;
        if let Some(b) = watch.lock().unwrap().found.take() {
            out.block = Some(b);
        }
        let secs = started.elapsed().as_secs();
        self.record(Some(&t.id), "run.finished", "crowmark", json!({
            "run_id": run_id, "phase": phase, "session_id": out.session_id, "exit_code": out.exit_code,
            "timed_out": out.timed_out, "cancelled": out.cancelled, "turns": out.num_turns.unwrap_or(0),
            "seconds": secs, "dollars": out.cost_usd.unwrap_or(0.0), "is_error": out.is_error,
            "block": out.block.as_ref().map(|b| b.question(&t.id).0),
        }))?;
        Ok(out)
    }

    fn ask(&self, id: &str, source: &str, kind: &str, text: &str, extra: Value) -> Result<(), String> {
        let mut d = json!({"source": source, "kind": kind, "text": text});
        if let (Value::Object(m), Value::Object(x)) = (&mut d, extra) {
            m.extend(x);
        }
        self.step_record(id, vec![("question.asked", d)]).map(|_| ())
    }

    fn fresh(&self, id: &str) -> Option<Task> {
        self.state.lock().unwrap().tasks.get(id).cloned()
    }

    /// The build run and the questions it stopped on. Ok(true): go on to the checks.
    #[allow(clippy::too_many_arguments)]
    /// `found`: whether the card's conversation is in this sandbox for this
    /// worktree (`sessions::exists`, looked up by the scheduler).
    #[allow(clippy::too_many_arguments)]
    async fn build_run(self: &Arc<Self>, t: &Task, ws: &Workspace, sandbox: &str, run_id: &str, left: Left, b: &Binding, tree: &str, found: Option<Result<bool, String>>) -> Result<bool, String> {
        let (b, tree) = (b.clone(), tree.to_string());
        let auto = b.mode == "auto";
        let mut prompt = t.next_prompt.clone().unwrap_or_else(|| "Continue where you left off and finish the approved plan.".into());
        let mut args = Vec::new();
        // `claude -p --resume <id>` of a conversation it can't find exits 1
        // (another sandbox's, a removed worktree's): look first, as an
        // interactive session does, and start fresh with a brief if it's gone.
        if let (Some(sid), Some(found)) = (t.session_id.as_ref().filter(|s| crate::slot::sessions::plain_id(s)), found) {
            match found {
                Ok(false) => {
                    let notice = format!("The card's earlier conversation ({sid}) wasn't found in {sandbox}: this build run starts a fresh one, briefed from the card.");
                    self.record(Some(&t.id), "session.fresh", "crowmark", json!({"session_missing": sid, "sandbox": sandbox, "run_id": run_id, "notice": notice}))?;
                    prompt = fresh_brief(t, &b, &prompt);
                }
                Ok(true) => args.extend(["--resume".to_string(), sid.clone()]),
                // Can't tell: resume anyway (the run says so if it isn't there).
                Err(e) => {
                    self.record(Some(&t.id), "session.check_failed", "crowmark", json!({"session": sid, "error": e}))?;
                    args.extend(["--resume".to_string(), sid.clone()]);
                }
            }
        }
        args.extend(["--model".into(), b.models.build.clone(), "--permission-mode".into(), "acceptEdits".into(),
                     "--allowedTools".into(), BUILD_TOOLS.into()]);
        // Tools you allowed for this card (never the hard denies, see `blocks::check_rule`).
        args.extend(t.allowed_tools.iter().filter(|r| crate::blocks::check_rule(r).is_ok()).cloned());
        if let Some(n) = left.turns {
            args.extend(["--max-turns".into(), n.to_string()]);
        }
        if let Some(d) = left.dollars {
            args.extend(["--max-budget-usd".into(), format!("{d:.2}")]);
        }
        args.push("--disallowedTools".into());
        args.extend(DENIED.iter().map(|s| s.to_string()));
        let out = self.headless_run(t, ws, sandbox, run_id, "build", &tree, &prompt, args, left.run_seconds()).await?;
        let Some(now) = self.fresh(&t.id) else { return Ok(false) };
        if now.status != Status::Building {
            return Ok(false); // cancelled or finished meanwhile
        }
        if now.take_over {
            return self.take_over_now(&now).await.map(|_| false);
        }
        // Blocked on something only you can do: say what, and how to go on.
        if let Some(block) = &out.block {
            let (source, text, extra) = block.question(&t.id);
            return self.ask(&t.id, source, source, &text, extra).map(|_| false);
        }
        if out.timed_out || out.exit_code != 0 || out.is_error {
            let left = budget_left(&b, &now.spent, &now.extra_budget);
            let (source, text) = if left.exhausted().is_some() || (out.timed_out && left.seconds.is_some()) {
                ("budget", format!("The build run stopped at the budget limit ({} turns, {} min, ${:.2} spent so far). Add budget to continue, take over, or finish.",
                    now.spent.turns, now.spent.seconds / 60, now.spent.dollars))
            } else if out.timed_out {
                ("error", format!("The build run was stopped after {} hours (the safety limit for one run with no time budget). Answer to carry on, take over, or finish.", NO_LIMIT_RUN_SECONDS / 3600))
            } else {
                let detail = out.result_text.clone().filter(|s| !s.trim().is_empty()).unwrap_or(out.stderr_tail.clone());
                ("error", format!("The build run exited {}: {}", out.exit_code, detail.chars().take(600).collect::<String>()))
            };
            return self.ask(&t.id, source, source, &text, json!({})).map(|_| false);
        }
        let reply = out.result_text.clone().unwrap_or_default();
        let qs = parse_questions(&reply);
        if !qs.is_empty() {
            if auto && qs.iter().all(|q| q.bounded) {
                let mut answers = Vec::new();
                for q in &qs {
                    let rid = runner::new_run_id("answer");
                    if !self.step_record(&t.id, vec![("step.started", json!({"phase": "auto_answer", "run_id": rid}))])? {
                        return Ok(false);
                    }
                    let args = vec!["--model".into(), b.models.auto.clone(), "--tools".into(), "Read,Grep,Glob".into(),
                                    "--max-turns".into(), "8".into(), "--max-budget-usd".into(), format!("{AUTO_ANSWER_DOLLARS:.2}")];
                    let a = self.headless_run(t, ws, sandbox, &rid, "auto_answer", &tree, &auto_answer_prompt(t.plan.as_ref(), &q.text), args, 300).await?;
                    if !self.active_phase(&t.id) {
                        return Ok(false);
                    }
                    match a.result_text.as_deref().and_then(parse_auto_answer).filter(|_| a.exit_code == 0) {
                        Some(ans) => {
                            self.record(Some(&t.id), "question.auto_answered", "crowmark", json!({"question": q.text, "answer": ans, "model": b.models.auto}))?;
                            answers.push(format!("Q: {}\nA: {ans}", q.text));
                        }
                        None => {
                            return self.ask(&t.id, "agent", "technical", &q.text, json!({"escalated_by": "auto-answerer", "reply": a.result_text, "questions": qs})).map(|_| false);
                        }
                    }
                }
                self.step_record(&t.id, vec![("build.continue", json!({
                    "prompt": format!("Answers to your questions (from the plan and the code):\n\n{}\n\nCarry on.", answers.join("\n\n")),
                }))])?;
                return Ok(false);
            }
            let kind = if qs.iter().any(|q| q.kind == "product") { "product" } else { "technical" };
            let text = qs.iter().map(|q| q.text.clone()).collect::<Vec<_>>().join("\n");
            return self.ask(&t.id, "agent", kind, &text, json!({"questions": qs})).map(|_| false);
        }
        Ok(true)
    }

    /// build → questions → terraform → checks → review, for one approved step.
    /// A step resumed after a restart, or after a session you drove
    /// (`t.resume`), skips the build run, and for "review" the checks too.
    async fn step_job(self: &Arc<Self>, t: &Task, ws: &Workspace, sandbox: &str, run_id: &str, left: Left, found: Option<Result<bool, String>>) -> Result<(), String> {
        let b = t.approval.clone().ok_or("approved without a binding")?;
        let tree = t.tree.clone().ok_or("no worktree")?;
        if t.resume.is_none() && !self.build_run(t, ws, sandbox, run_id, left, &b, &tree, found).await? {
            return Ok(());
        }
        // The last work was done in a session you drove (no build run since).
        let Some(now) = self.fresh(&t.id).filter(|_| self.active_phase(&t.id)) else { return Ok(()) };
        let driven = now.driven;
        // What you drove is yours to go on with: auto mode fixes only its own builds.
        let auto = b.mode == "auto" && !driven;
        // Terraform is always manual, whoever runs it.
        // From where the branch forks, not where it was at planning: commits
        // planted on it before then are checked too.
        let base = t.diff_base.clone().unwrap_or_else(|| b.base_sha.clone());
        let project = t.slot_project.clone().ok_or("the card has no project")?;
        let changes = runner::changes(ws, &project, &tree, &base, Some(sandbox.to_string())).await?;
        let files = changes.files.clone();
        let tf: Vec<&String> = files.iter().filter(|f| is_terraform_path(f)).collect();
        if !tf.is_empty() && !driven {
            let text = if now.had_session() {
                "The branch changes terraform files, and a background build ran since your session. Terraform is always yours: reopen the session and look them over, or finish it as failed."
            } else {
                "The build changed terraform files. Terraform is never run or approved automatically: take over in manual to continue, or finish it as failed."
            };
            return self.ask(&t.id, "terraform", "product", text, json!({"files": tf}));
        }
        // Credentials in what it wrote: stop before anything reads or ships the diff.
        let found = changes.secrets.clone();
        if !found.is_empty() {
            if !self.step_record(&t.id, vec![("secrets.found", json!({"where": "diff", "findings": found}))])? {
                return Ok(());
            }
            let list: Vec<String> = found.iter().map(|f| format!("{} in {}:{}", f.kind, f.file.as_deref().unwrap_or("?"), f.line.unwrap_or(0))).collect();
            let text = if driven {
                format!("The changes have what looks like credentials: {}. Reopen the session and take them out (use environment variables).", list.join("; "))
            } else {
                format!("The build added what looks like credentials: {}. Tell it to remove them (and use environment variables), or take over.", list.join("; "))
            };
            return self.ask(&t.id, "secrets", "technical", &text, json!({"findings": found}));
        }
        // The plan's checks, inside the sandbox.
        let resume_review = t.resume.as_deref() == Some("review");
        let checks: Vec<String> = if resume_review { vec![] } else { t.plan.as_ref().map(|p| p.checks.clone()).unwrap_or_default() };
        let mut check_summary = if resume_review { t.checks.clone() } else { None };
        // Terraform is never run for you, not even as a check: those are listed as not run.
        let (not_run, checks): (Vec<String>, Vec<String>) = checks.into_iter().partition(|c| mentions_terraform(c));
        if !checks.is_empty() || !not_run.is_empty() {
            let check_run = runner::new_run_id("check");
            if !self.step_record(&t.id, vec![("step.started", json!({"phase": "checks", "check_run": check_run}))])? {
                return Ok(());
            }
            let results = self.run_checks(&t.id, sandbox, &tree, &checks, &check_run).await;
            let passed = results.iter().all(|r| r.passed);
            let mut summary = json!({"passed": passed, "results": results});
            if !not_run.is_empty() {
                summary["not_run"] = json!(not_run);
            }
            if !self.step_record(&t.id, vec![("checks.finished", summary.clone())])? {
                return Ok(()); // cancelled, or you reopened the session
            }
            if !passed {
                let failing: Vec<String> = results.iter().filter(|r| !r.passed)
                    .map(runner::CheckResult::describe).collect();
                let now = self.fresh(&t.id).ok_or("task vanished")?;
                let left = budget_left(&b, &now.spent, &now.extra_budget);
                if auto && now.fix_attempts < MAX_FIX_ATTEMPTS && left.exhausted().is_none() {
                    self.step_record(&t.id, vec![("build.continue", json!({"fix": true, "prompt": failed_checks_prompt(&failing)}))])?;
                    return Ok(());
                }
                return self.ask(&t.id, "checks", "technical", &format!("{} of {} checks failed.", failing.len(), results.len()), json!({"failing": failing}));
            }
            check_summary = Some(summary);
        }
        // You asked to take over while the checks ran: open the session instead of reviewing.
        if let Some(now) = self.fresh(&t.id).filter(|n| n.take_over && n.status == Status::Building) {
            return self.take_over_now(&now).await;
        }
        // Review, in its own worktree, with its own model.
        let (rtree, head) = runner::review_tree(ws, &project, &tree, sandbox).await?;
        let diff = runner::cap_text(runner::changes(ws, &project, &tree, &base, Some(sandbox.to_string())).await?.diff, 60_000);
        let rid = runner::new_run_id("review");
        if !self.step_record(&t.id, vec![("step.started", json!({"phase": "review", "run_id": rid, "tree": rtree, "head": head}))])? {
            return Ok(());
        }
        let args = vec!["--model".into(), b.models.review.clone(), "--tools".into(), "Read,Grep,Glob".into(),
                        "--max-budget-usd".into(), format!("{REVIEW_DOLLARS:.2}")];
        let r = self.headless_run(t, ws, sandbox, &rid, "review", &rtree, &review_prompt(t, &diff, check_summary.as_ref()), args, REVIEW_MINUTES * 60).await?;
        if !self.active_phase(&t.id) {
            return Ok(());
        }
        let verdict = r.result_text.as_deref().ok_or_else(|| "the review run ended without a reply".to_string()).and_then(parse_verdict);
        let (approved, notes) = match verdict {
            Ok(v) => v,
            Err(e) => return self.ask(&t.id, "review", "technical", &format!("The review didn't finish properly: {e}"), json!({"reply": r.result_text})),
        };
        let mut done = vec![("review.finished", json!({"approved": approved, "notes": notes, "head": head, "model": b.models.review}))];
        if approved {
            done.push(("task.ready", json!({"head": head})));
        }
        if !self.step_record(&t.id, done)? || approved {
            return Ok(());
        }
        let now = self.fresh(&t.id).ok_or("task vanished")?;
        let left = budget_left(&b, &now.spent, &now.extra_budget);
        if auto && now.fix_attempts < MAX_FIX_ATTEMPTS && left.exhausted().is_none() {
            self.step_record(&t.id, vec![("build.continue", json!({"fix": true, "prompt": review_notes_prompt(&notes)}))])?;
            return Ok(());
        }
        self.ask(&t.id, "review", "technical", "The reviewer asked for changes.", json!({"notes": notes}))
    }

    /// The plan's checks, one after another; stops early (killing the one
    /// running) when the card leaves the step.
    async fn run_checks(&self, id: &str, sandbox: &str, tree: &str, checks: &[String], check_run: &str) -> Vec<runner::CheckResult> {
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancels.lock().unwrap().insert(check_run.to_string(), cancel.clone());
        let mut results = Vec::new();
        for (i, c) in checks.iter().enumerate() {
            if !self.active_phase(id) {
                break;
            }
            results.push(runner::run_check(sandbox, tree, c, CHECK_TIMEOUT_S, &format!("{check_run}-{i}"), &cancel).await);
        }
        self.cancels.lock().unwrap().remove(check_run);
        results
    }

    /// Your answer to a Needs You stop: carries on with the next build run
    /// (or, when the budget ran out before the checks, with those).
    /// Optionally adds budget.
    pub fn answer(&self, id: &str, text: &str, add: Option<AddBudget>, actor: &str) -> Result<(), ApiError> {
        let t = self.state.lock().unwrap().tasks.get(id).cloned().ok_or_else(|| ApiError::NotFound(format!("no task {id}")))?;
        if t.status != Status::NeedsYou {
            return Err(ApiError::Conflict(format!("task is {}, not waiting for you", format!("{:?}", t.status).to_lowercase()), json!({})));
        }
        let source = t.question.as_ref().and_then(|q| q.get("source")).and_then(Value::as_str).unwrap_or("").to_string();
        if source == "terraform" {
            return Err(ApiError::Conflict("terraform changes can't be continued automatically: take over (manual) or finish".into(), json!({})));
        }
        // Stopped for budget before its checks or review: those are what's next, not a build run.
        let then = t.question.as_ref().and_then(|q| q.get("then")).and_then(Value::as_str).map(str::to_string);
        let text = text.trim();
        if text.is_empty() && then.is_none() {
            return Err(ApiError::Bad("write an answer (or what to do next)".into()));
        }
        if text.chars().count() > crate::build::MAX_INPUT {
            return Err(ApiError::Bad(format!("answer is over {} characters", crate::build::MAX_INPUT)));
        }
        let b = t.approval.clone().ok_or_else(|| ApiError::Internal("no binding".into()))?;
        let mut extra = t.extra_budget.clone();
        if let Some(a) = &add {
            a.validate()?;
            extra.turns += a.turns;
            extra.seconds += a.minutes * 60;
            extra.dollars += a.dollars;
        }
        if let Some(what) = budget_left(&b, &t.spent, &extra).exhausted() {
            return Err(ApiError::Conflict(format!("the budget's {what} are used up: add budget with your answer"), json!({"spent": t.spent})));
        }
        let prompt = match source.as_str() {
            "agent" => format!("The user answered your questions:\n\n{text}\n\nCarry on."),
            // The checks ran outside the builder's conversation: it hasn't seen what failed.
            "checks" => format!("{}\n\nNote from the user:\n\n{text}\n\nCarry on.", failed_checks_prompt(&failing_checks(&t))),
            // Nor the reviewer's notes, when you drove a session of it.
            "review" if t.had_session() => match t.question.as_ref().and_then(|q| q.get("notes")).and_then(Value::as_str) {
                Some(notes) => format!("{}\n\nNote from the user:\n\n{text}\n\nCarry on.", review_notes_prompt(notes)),
                None => format!("Note from the user:\n\n{text}\n\nCarry on."),
            },
            _ => format!("Note from the user:\n\n{text}\n\nCarry on."),
        };
        let mut entries = Vec::new();
        if let Some(a) = add {
            entries.push(("budget.extended", actor, json!({"turns": a.turns, "minutes": a.minutes, "dollars": a.dollars})));
        }
        entries.push(("question.answered", actor, json!({"text": text, "question": t.question})));
        entries.push(match then {
            Some(phase) => ("step.resumed", actor, json!({"phase": phase, "reason": "budget added"})),
            None => ("build.continue", actor, json!({"prompt": prompt})),
        });
        // Checked and journaled in one step: of answers racing each other (or
        // a cancel, a take-over), one is taken; the others are told so.
        let asked = t.question.clone();
        self.record_if(Some(id), entries, |st| match st.tasks.get(id) {
            Some(n) if n.status == Status::NeedsYou && n.question == asked => Ok(()),
            Some(n) => Err(ApiError::Conflict(format!("task is {}: the question was answered or the card moved on meanwhile",
                format!("{:?}", n.status).to_lowercase()), json!({}))),
            None => Err(ApiError::NotFound(format!("no task {id}"))),
        })?;
        self.wake.notify_one();
        Ok(())
    }

    /// Switch a headless build to an interactive session you drive. If a run is
    /// going, it (and its sub-agents) finish first; then the session opens.
    pub async fn take_over(self: &Arc<Self>, id: &str) -> Result<Value, ApiError> {
        let t = self.state.lock().unwrap().tasks.get(id).cloned().ok_or_else(|| ApiError::NotFound(format!("no task {id}")))?;
        let headless = t.approval.as_ref().map(|b| b.mode != "manual").unwrap_or(false);
        if !headless {
            return Err(ApiError::Conflict("only assisted and auto builds can be taken over".into(), json!({})));
        }
        match t.status {
            Status::Building if t.pane.is_none() => {
                let wait = take_over_wait();
                self.record_if(Some(id), vec![("takeover.requested", "you", json!({
                    "when": "after the current run and its sub-agents finish", "wait_seconds": wait.as_secs(),
                }))], |st| match st.tasks.get(id) {
                    Some(n) if n.status == Status::Building && n.pane.is_none() && !n.take_over => Ok(()),
                    Some(n) if n.take_over => Err(ApiError::Conflict("taking over is already asked for: the session opens when the run stops".into(), json!({}))),
                    _ => Err(ApiError::Conflict("the build moved on meanwhile: look again".into(), json!({}))),
                })?;
                let me = self.clone();
                let id = id.to_string();
                tokio::spawn(async move { me.stop_for_take_over(&id, wait).await });
                Ok(json!({"ok": true, "pending": true, "wait_seconds": wait.as_secs()}))
            }
            Status::NeedsYou | Status::Ready | Status::Approved => {
                let was = t.status;
                self.record_if(Some(id), vec![("takeover.requested", "you", json!({}))], |st| match st.tasks.get(id) {
                    Some(n) if n.take_over => Err(ApiError::Conflict("taking over is already asked for: the session opens when there's room".into(), json!({}))),
                    Some(n) if n.status == was => Ok(()),
                    _ => Err(ApiError::Conflict("the card moved on meanwhile: look again".into(), json!({}))),
                })?;
                let t = self.fresh(id).ok_or_else(|| ApiError::NotFound(id.into()))?;
                self.take_over_now(&t).await.map_err(crate::build::session_error)?;
                Ok(json!({"ok": true, "pending": false}))
            }
            s => Err(ApiError::Conflict(format!("task is {}; can't take over now", format!("{s:?}").to_lowercase()), json!({}))),
        }
    }

    /// You asked to take over a running headless step: give its run (and
    /// sub-agents) `wait` to finish; one still going then is stopped (killed
    /// in the sandbox) and journaled, so the session opens without waiting
    /// out a hung run. The step job opens the session once the run ends.
    async fn stop_for_take_over(self: &Arc<Self>, id: &str, wait: std::time::Duration) {
        let deadline = std::time::Instant::now() + wait;
        let pending = |me: &Self| me.fresh(id).filter(|t| t.status == Status::Building && t.pane.is_none() && t.take_over);
        while std::time::Instant::now() < deadline {
            if pending(self).is_none() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
        let Some(t) = pending(self) else { return };
        let Some(run) = t.current_run.clone() else { return };
        let flag = self.cancels.lock().unwrap().get(&run).cloned();
        let killed = match flag {
            Some(flag) => {
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
                true
            }
            // Not watched by this process: stop it inside the sandbox directly.
            None => match self.sandbox_of(&t) {
                Some(sb) => {
                    let r = run.clone();
                    tokio::task::spawn_blocking(move || headless::kill_in_sandbox(&sb, &r)).await.unwrap_or(false)
                }
                None => false,
            },
        };
        if killed {
            let _ = self.record(Some(id), "run.killed", "crowmark", json!({
                "run_id": run, "reason": format!("taken over: the run didn't finish within {} s", wait.as_secs()),
            }));
        }
    }

    pub(crate) async fn take_over_now(self: &Arc<Self>, t: &Task) -> Result<(), String> {
        match self.open_session(t, crate::build::Start::TakeOver).await? {
            true => Ok(()),
            false => {
                // No room right now: stays Approved with take_over set; the scheduler retries.
                if t.status != Status::Approved {
                    self.record(Some(&t.id), "build.continue", "crowmark", json!({"prompt": t.next_prompt}))?;
                }
                Ok(())
            }
        }
    }
}

#[derive(Debug, Clone, serde::Deserialize, Default)]
pub struct AddBudget {
    #[serde(default)]
    pub turns: u64,
    #[serde(default)]
    pub minutes: u64,
    #[serde(default)]
    pub dollars: f64,
}

impl AddBudget {
    pub fn validate(&self) -> Result<(), ApiError> {
        if self.turns > 500 || self.minutes > 24 * 60 || !(0.0..=200.0).contains(&self.dollars) || (self.turns == 0 && self.minutes == 0 && self.dollars == 0.0) {
            return Err(ApiError::Bad("add_budget: turns ≤ 500, minutes ≤ 1440, dollars 0–200, and at least one above 0".into()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Budget, Models};

    fn binding() -> Binding {
        Binding { task_id: "t".into(), plan_hash: "p".into(), base_sha: "b".into(), mode: "auto".into(), criteria_hash: "c".into(),
                  budget: Budget { turns: Some(40), minutes: Some(25), dollars: Some(2.0) }, models: Models::default() }
    }

    #[test]
    fn budget_math() {
        let b = binding();
        let l = budget_left(&b, &Spent::default(), &Spent::default());
        assert_eq!(l, Left { turns: Some(40), seconds: Some(1500), dollars: Some(2.0) });
        assert!(l.exhausted().is_none());
        let spent = Spent { turns: 40, seconds: 100, dollars: 0.5 };
        assert_eq!(budget_left(&b, &spent, &Spent::default()).exhausted(), Some("turns"));
        let extra = Spent { turns: 10, seconds: 0, dollars: 0.0 };
        assert_eq!(budget_left(&b, &spent, &extra).turns, Some(10));
        let spent = Spent { turns: 1, seconds: 1490, dollars: 0.5 };
        assert_eq!(budget_left(&b, &spent, &Spent::default()).exhausted(), Some("minutes"));
        let spent = Spent { turns: 1, seconds: 10, dollars: 2.5 };
        let l = budget_left(&b, &spent, &Spent::default());
        assert_eq!((l.dollars, l.exhausted()), (Some(0.0), Some("dollars")));
        // No budget: never exhausted, no flags, a long safety timeout per run.
        let mut nb = binding();
        nb.budget = Budget::default();
        let l = budget_left(&nb, &Spent { turns: 9999, seconds: 99_999, dollars: 999.0 }, &Spent::default());
        assert_eq!((l.turns, l.seconds, l.dollars, l.exhausted()), (None, None, None, None));
        assert_eq!(l.run_seconds(), NO_LIMIT_RUN_SECONDS);
    }

    #[test]
    fn terraform_paths() {
        for p in ["infra/main.tf", "x.tfvars", "a/terraform/readme.md", "envs/prod/terragrunt.hcl", "m.tf.json"] {
            assert!(is_terraform_path(p), "{p}");
        }
        for p in ["src/app.py", "docs/terraforming.md", "tfx.py"] {
            assert!(!is_terraform_path(p), "{p}");
        }
    }

    #[test]
    fn add_budget_validation() {
        assert!(AddBudget { turns: 10, ..Default::default() }.validate().is_ok());
        assert!(AddBudget::default().validate().is_err());
        assert!(AddBudget { dollars: -1.0, ..Default::default() }.validate().is_err());
        assert!(AddBudget { turns: 501, ..Default::default() }.validate().is_err());
    }
}
