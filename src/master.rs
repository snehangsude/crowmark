//! The master agent: looks over everything running, flags what's stuck or
//! burning budget, and answers your questions about it. Read-only by
//! construction: it's a Claude run with no tools, given a snapshot of the
//! state. Its reply may ask for two actions only, and Crowmark checks each:
//!   pause  — stop starting new work (you resume it)
//!   stop   — cancel one card that's planning or building headless
//! It can't approve, answer questions, type into sessions, push, or touch terraform.

use serde_json::{json, Value};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::app::{ApiError, App};
use crate::runner;
use crate::state::Status;

pub const ACTOR: &str = "master";
pub const MAX_QUESTION: usize = 2000;

/// One action the master asked for, after checking.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Checked {
    pub action: Value,
    pub allowed: bool,
    pub why: String,
}

/// The JSON object in the reply (bare, or in a ```json fence).
pub fn parse_reply(text: &str) -> Option<Value> {
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    (end > start).then(|| serde_json::from_str::<Value>(&text[start..=end]).ok()).flatten().filter(Value::is_object)
}

impl App {
    /// What the master sees: running and waiting work, with budgets and how
    /// long since each run last wrote anything.
    pub fn master_snapshot(&self) -> Value {
        let st = self.state.lock().unwrap();
        let stuck_after = self.cfg.master.stuck_minutes * 60;
        let tasks: Vec<Value> = st.tasks.values().filter(|t| !t.status.is_terminal()).map(|t| {
            let quiet = t.current_run.as_ref().and_then(|r| {
                let ws = self.workspace(t.workspace.as_deref()?)?;
                let m = std::fs::metadata(runner::run_dir(&ws, r).join("transcript.jsonl")).ok()?.modified().ok()?;
                Some(m.elapsed().ok()?.as_secs())
            });
            let left = t.approval.as_ref().map(|b| {
                let l = crate::auto::budget_left(b, &t.spent, &t.extra_budget);
                json!({"turns": l.turns, "minutes": l.seconds.map(|s| s / 60), "dollars": l.dollars.map(|d| (d * 100.0).round() / 100.0)})
            });
            json!({
                "id": t.id, "title": t.title, "status": t.status, "phase": t.phase,
                "mode": t.approval.as_ref().map(|b| b.mode.clone()), "sandbox": t.sandbox,
                "interactive": t.pane.is_some(), "spent": t.spent, "budget_left": left,
                "seconds_since_output": quiet, "looks_stuck": quiet.map(|q| q >= stuck_after),
                "question": t.question.as_ref().and_then(|q| q.get("text")).cloned(), "note": t.note,
            })
        }).collect();
        json!({"paused": st.paused, "tasks": tasks})
    }

    fn master_prompt(&self, snapshot: &Value, question: Option<&str>) -> String {
        let mut p = String::from(concat!(
            "You are the master agent of Crowmark, which plans and builds coding tasks with Claude Code in sandboxes.\n",
            "You watch the work and advise the user. You have no tools and can't change code.\n\n",
            "You may ask for these actions only:\n",
            "- {\"do\": \"pause\", \"why\": \"...\"} — stop starting new work (the user resumes it)\n",
            "- {\"do\": \"stop\", \"task\": \"<id>\", \"why\": \"...\"} — cancel a card that is planning, or building without an interactive session\n",
            "Only stop a card that is clearly stuck (no output for a long time), looping, or wasting its budget. Never stop one because it is slow.\n",
            "You can't approve plans, answer the agents' questions, type into sessions, push, or run terraform: tell the user instead.\n\n",
        ));
        p.push_str("# Current state\n```json\n");
        p.push_str(&serde_json::to_string_pretty(snapshot).unwrap_or_default());
        p.push_str("\n```\n\n");
        match question {
            Some(q) => p.push_str(&format!("# The user asks\n{q}\n\n")),
            None => p.push_str("# Routine check\nLook for stuck, looping or over-budget work.\n\n"),
        }
        p.push_str("Reply with one JSON object only: {\"summary\": \"<short answer for the user>\", \"actions\": [<actions, or none>]}\n");
        p
    }

    /// Check one requested action against what the master may do.
    pub fn check_master_action(&self, a: &Value) -> Checked {
        let why = |s: &str| s.to_string();
        let what = a.get("do").and_then(Value::as_str).unwrap_or("");
        let res: Result<(), String> = match what {
            "pause" => Ok(()),
            "stop" => {
                let id = a.get("task").and_then(Value::as_str).unwrap_or("");
                match self.state.lock().unwrap().tasks.get(id) {
                    None => Err(why("no such task")),
                    Some(t) if t.status == Status::Planning => Ok(()),
                    Some(t) if t.status == Status::Building && t.pane.is_none() => Ok(()),
                    Some(t) if t.pane.is_some() => Err(why("it's an interactive session: only you can stop it")),
                    Some(t) => Err(format!("it's {}, not running", format!("{:?}", t.status).to_lowercase())),
                }
            }
            other => Err(format!("{other:?} isn't something the master agent may do")),
        };
        match res {
            Ok(()) => Checked { action: a.clone(), allowed: true, why: String::new() },
            Err(w) => Checked { action: a.clone(), allowed: false, why: w },
        }
    }

    /// One look: a routine check (question = None) or your question.
    pub async fn master_look(self: &Arc<Self>, question: Option<&str>) -> Result<Value, ApiError> {
        if let Some(q) = question {
            let q = q.trim();
            if q.is_empty() || q.chars().count() > MAX_QUESTION || q.chars().any(|c| c.is_control() && c != '\n') {
                return Err(ApiError::Bad(format!("question: 1–{MAX_QUESTION} characters")));
            }
            self.record(None, "master.asked", "you", json!({"text": q})).map_err(ApiError::Internal)?;
        }
        // Any agent with room runs it; it's short and has no tools.
        let (ws, sandbox) = self.workspaces().into_iter().find_map(|w| self.pick_sandbox(&w).ok().map(|s| (w, s)))
            .ok_or_else(|| ApiError::Conflict("no sandbox has room for the master agent (or no project is added yet)".into(), json!({})))?;
        let m = &self.cfg.master;
        let snapshot = self.master_snapshot();
        let run_id = runner::new_run_id("master");
        let args = vec!["--tools".into(), String::new(), "--model".into(), m.model.clone(), "--max-turns".into(), "2".into(),
                        "--max-budget-usd".into(), format!("{:.2}", m.dollars)];
        let prompt = self.master_prompt(&snapshot, question);
        let out = runner::run(runner::RunSpec {
            ws: &ws, sandbox: &sandbox, run_id: &run_id, tree: None, prompt: &prompt, timeout_s: 180, claude_args: args,
            cancel: Arc::new(AtomicBool::new(false)), prelude: vec![], watch: None,
        }, |_| {}).await.map_err(ApiError::Internal)?;
        let reply = out.result_text.clone().unwrap_or_default();
        let parsed = parse_reply(&reply).filter(|_| out.exit_code == 0 && !out.is_error);
        let Some(parsed) = parsed else {
            let err = if out.exit_code != 0 || out.is_error { format!("the master agent's run failed (exit {}): {}", out.exit_code, reply.chars().take(300).collect::<String>()) }
                      else { "the master agent's reply wasn't in the expected form".into() };
            self.record(None, "master.said", ACTOR, json!({"trigger": if question.is_some() { "you" } else { "watch" }, "run_id": run_id, "error": err, "reply": reply.chars().take(2000).collect::<String>()}))
                .map_err(ApiError::Internal)?;
            return Err(ApiError::Internal(err));
        };
        let summary = parsed.get("summary").and_then(Value::as_str).unwrap_or("").chars().take(4000).collect::<String>();
        let asked: Vec<Value> = parsed.get("actions").and_then(Value::as_array).cloned().unwrap_or_default().into_iter().take(10).collect();
        let mut done = Vec::new();
        for a in &asked {
            let c = self.check_master_action(a);
            if c.allowed {
                let why = a.get("why").and_then(Value::as_str).unwrap_or("").chars().take(300).collect::<String>();
                let r = match a["do"].as_str() {
                    Some("pause") => self.set_paused(true, ACTOR),
                    Some("stop") => self.cancel(a["task"].as_str().unwrap_or(""), ACTOR, &format!("stopped by the master agent: {why}"), true).await,
                    _ => Ok(()),
                };
                done.push(match r { Ok(()) => c, Err(e) => Checked { allowed: false, why: e, ..c } });
            } else {
                done.push(c);
            }
        }
        let data = json!({"trigger": if question.is_some() { "you" } else { "watch" }, "run_id": run_id, "summary": summary, "actions": done,
                          "dollars": out.cost_usd, "model": m.model});
        self.record(None, "master.said", ACTOR, data.clone()).map_err(ApiError::Internal)?;
        Ok(data)
    }

    /// Routine checks every `[master] watch_minutes` while a run of
    /// Crowmark's own is going. A session you drive isn't one: the master
    /// can't stop it, and it can sit open overnight (each look costs money).
    pub async fn master_loop(self: Arc<Self>) {
        let every = Duration::from_secs_f64(self.cfg.master.watch_minutes * 60.0);
        if every.is_zero() {
            return;
        }
        let mut last = Instant::now();
        loop {
            tokio::time::sleep(every.min(Duration::from_secs(20))).await;
            if last.elapsed() < every {
                continue;
            }
            let busy = self.state.lock().unwrap().tasks.values().any(|t| t.status.is_running() && t.pane.is_none());
            if !busy {
                continue;
            }
            last = Instant::now();
            let _ = self.master_look(None).await;
        }
    }

    /// Your questions and the master's replies, oldest first.
    pub fn master_history(&self, limit: usize) -> Vec<Value> {
        let all = self.journal.all();
        let v: Vec<Value> = all.into_iter().filter(|e| e.task_id.is_none() && matches!(e.kind.as_str(), "master.asked" | "master.said"))
            .map(|e| json!({"seq": e.seq, "at": e.at, "kind": e.kind, "data": e.data})).collect();
        v[v.len().saturating_sub(limit)..].to_vec()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replies() {
        assert_eq!(parse_reply("```json\n{\"summary\": \"ok\", \"actions\": []}\n```").unwrap()["summary"], "ok");
        assert_eq!(parse_reply("Here: {\"summary\": \"x\"} done").unwrap()["summary"], "x");
        assert!(parse_reply("no json here").is_none());
        assert!(parse_reply("[1, 2]").is_none());
        assert!(parse_reply("{broken").is_none());
    }
}
