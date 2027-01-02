//! The dispatcher's HTTP API, under `/api/cm/`. Every call is yours (admin
//! token or browser session); the master agent runs inside Crowmark and
//! never calls it.

use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::sync::Arc;

use crate::app::{ApiError, App, ApproveRequest};
use crate::auth::Principal;
use crate::runner;

#[derive(Clone)]
struct Ctx {
    app: Arc<App>,
}

pub fn router(app: Arc<App>) -> Router {
    let ctx = Ctx { app };
    Router::new()
        .route("/api/cm/state", get(state))
        .route("/api/cm/tasks/{id}", get(task))
        .route("/api/cm/tasks/{id}/approve", post(approve))
        .route("/api/cm/tasks/{id}/reject", post(reject))
        .route("/api/cm/tasks/{id}/retry", post(retry))
        .route("/api/cm/tasks/{id}/cancel", post(cancel))
        .route("/api/cm/tasks/{id}/send", post(send))
        .route("/api/cm/tasks/{id}/screen", get(screen))
        .route("/api/cm/tasks/{id}/attach", get(attach))
        .route("/api/cm/tasks/{id}/terminal", post(open_terminal))
        .route("/api/cm/settings", get(settings).post(set_settings))
        .route("/api/cm/tasks/{id}/reopen", post(reopen))
        .route("/api/cm/tasks/{id}/session", post(terminal_session))
        .route("/api/cm/tasks/{id}/finish", post(finish))
        .route("/api/cm/dispatch/pause", post(pause))
        .route("/api/cm/dispatch/resume", post(resume))
        .route("/api/cm/feed", get(feed))
        .route("/api/cm/runs/{run_id}/transcript", get(transcript))
        .route("/api/cm/tasks/{id}/answer", post(answer))
        .route("/api/cm/tasks/{id}/takeover", post(take_over))
        .route("/api/cm/tasks/{id}/allow", post(allow))
        .route("/api/cm/tasks/{id}/diff", get(diff))
        .route("/api/cm/tasks/{id}/push", post(push))
        .route("/api/cm/projects", get(projects).post(add_project))
        .route("/api/cm/workspaces/{id}/pull", post(pull))
        .route("/api/cm/workspaces/{id}/stop", post(stop))
        .route("/api/cm/workspaces/{id}/start", post(start))
        .route("/api/cm/workspaces/{id}/mode_cap", post(mode_cap))
        .route("/api/cm/workspaces/{id}/max_sandboxes", post(max_sandboxes))
        .route("/api/cm/master", get(master_history).post(master_ask))
        .route("/api/cm/models", get(models))
        .route("/api/cm/stream", get(stream))
        .with_state(ctx)
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (code, detail, extra) = match self {
            ApiError::NotFound(m) => (StatusCode::NOT_FOUND, m, json!({})),
            ApiError::Conflict(m, x) => (StatusCode::CONFLICT, m, x),
            ApiError::Bad(m) => (StatusCode::UNPROCESSABLE_ENTITY, m, json!({})),
            ApiError::Internal(m) => (StatusCode::INTERNAL_SERVER_ERROR, m, json!({})),
        };
        (code, Json(json!({"detail": detail, "info": extra}))).into_response()
    }
}

async fn state(State(ctx): State<Ctx>) -> Json<Value> {
    let app = &ctx.app;
    let (paused, tasks) = {
        let st = app.state.lock().unwrap();
        (st.paused, st.tasks.values().cloned().collect::<Vec<_>>())
    };
    let tasks: Vec<Value> = tasks.iter().map(|t| json!({
        "id": t.id, "title": t.title, "status": t.status, "workspace": t.workspace, "project_id": t.project_id,
        "note": t.note, "waiting": app.waiting_reason(t), "current_run": t.current_run, "updated_at": t.updated_at,
        "plan_title": t.plan.as_ref().and_then(|p| p.title.clone()),
        "mode": t.approval.as_ref().map(|b| b.mode.clone()), "phase": t.phase, "question": t.question,
        "spent": t.spent, "take_over": t.take_over, "sandbox": t.sandbox, "plan_model": t.plan_model, "pushed": t.pushed,
        "secrets": t.secrets.len(), "build_sessions": t.build_sessions, "check_next": t.check_next,
    })).collect();
    let workspaces: Vec<Value> = {
        let st = app.state.lock().unwrap();
        app.workspaces().iter().map(|w| {
            let agents: Vec<Value> = app.agents_of(w).iter().map(|a| app.agent_view(w, a, &st)).collect();
            json!({"id": w.id, "crow": w.crow, "mode_cap": w.mode_cap, "running": st.running_in(&w.id), "max_sessions": w.memory.max_sessions, "held": st.is_held(Some(&w.id)),
                   "limit_gb": w.memory.limit_gb, "agents": agents, "projects": w.projects,
                   "max_sandboxes": w.max_sandboxes, "growing": app.growing(&w.id).is_some(),
                   "from_config": app.cfg.workspaces.iter().any(|c| c.id == w.id)})
        }).collect()
    };
    Json(json!({
        "paused": paused, "board_cursor": app.cursor(), "journal_seq": app.journal.last_seq(),
        "dispatch_error": *app.last_poll_error.lock().unwrap(), "sbx_error": *app.sbx_error.lock().unwrap(), "workspaces": workspaces, "tasks": tasks,
    }))
}

async fn task(State(ctx): State<Ctx>, Path(id): Path<String>) -> Result<Json<Value>, ApiError> {
    let t = ctx.app.state.lock().unwrap().tasks.get(&id).cloned().ok_or_else(|| ApiError::NotFound(format!("no task {id}")))?;
    let proposal = ctx.app.proposal(&t);
    let waiting = ctx.app.waiting_reason(&t);
    let mut v = serde_json::to_value(&t).map_err(|e| ApiError::Internal(e.to_string()))?;
    if let Some(b) = &t.approval {
        let l = crate::auto::budget_left(b, &t.spent, &t.extra_budget);
        v["budget_left"] = json!({"turns": l.turns, "minutes": l.seconds.map(|s| s / 60), "dollars": l.dollars.map(|d| (d * 100.0).round() / 100.0)});
    }
    v["proposal"] = proposal.unwrap_or(Value::Null);
    v["waiting"] = json!(waiting);
    Ok(Json(v))
}

async fn approve(State(ctx): State<Ctx>, Extension(who): Extension<Principal>, Path(id): Path<String>, Json(body): Json<ApproveRequest>) -> Result<Json<Value>, ApiError> {
    ctx.app.approve(&id, body, &who.actor).await.map(Json)
}

#[derive(Deserialize)]
struct RejectBody {
    feedback: String,
}

async fn reject(State(ctx): State<Ctx>, Extension(who): Extension<Principal>, Path(id): Path<String>, Json(b): Json<RejectBody>) -> Result<Json<Value>, ApiError> {
    ctx.app.reject(&id, &b.feedback, &who.actor)?;
    Ok(Json(json!({"ok": true})))
}

async fn retry(State(ctx): State<Ctx>, Extension(who): Extension<Principal>, Path(id): Path<String>) -> Result<Json<Value>, ApiError> {
    ctx.app.retry(&id, &who.actor)?;
    Ok(Json(json!({"ok": true})))
}

#[derive(Deserialize, Default)]
struct CancelBody {
    #[serde(default)]
    reason: Option<String>,
}

async fn cancel(State(ctx): State<Ctx>, Extension(who): Extension<Principal>, Path(id): Path<String>, body: Option<Json<CancelBody>>) -> Result<Json<Value>, ApiError> {
    let exists = ctx.app.state.lock().unwrap().active_for(&id).is_some();
    if !exists {
        return Err(ApiError::NotFound(format!("no active task {id}")));
    }
    let reason = body.and_then(|b| b.0.reason).unwrap_or_else(|| format!("cancelled by {}", who.actor));
    ctx.app.cancel(&id, &who.actor, &reason, true).await.map_err(ApiError::Internal)?;
    Ok(Json(json!({"ok": true})))
}

async fn pause(State(ctx): State<Ctx>, Extension(who): Extension<Principal>) -> Result<Json<Value>, ApiError> {
    ctx.app.set_paused(true, &who.actor).map_err(ApiError::Internal)?;
    Ok(Json(json!({"paused": true})))
}

async fn resume(State(ctx): State<Ctx>, Extension(who): Extension<Principal>) -> Result<Json<Value>, ApiError> {
    ctx.app.set_paused(false, &who.actor).map_err(ApiError::Internal)?;
    Ok(Json(json!({"paused": false})))
}

#[derive(Deserialize)]
struct SendBody {
    text: String,
}

async fn send(State(ctx): State<Ctx>, Path(id): Path<String>, Json(b): Json<SendBody>) -> Result<Json<Value>, ApiError> {
    ctx.app.send(&id, &b.text).await?;
    Ok(Json(json!({"ok": true})))
}

#[derive(Deserialize)]
struct ScreenQuery {
    #[serde(default = "default_screen")]
    lines: u32,
}
fn default_screen() -> u32 { 200 }

async fn screen(State(ctx): State<Ctx>, Path(id): Path<String>, Query(q): Query<ScreenQuery>) -> Result<Json<Value>, ApiError> {
    ctx.app.screen(&id, q.lines).await.map(Json)
}

#[derive(Deserialize)]
struct AttachQuery {
    #[serde(default)]
    rows: u16,
    #[serde(default)]
    cols: u16,
}

/// Your terminal on the card's live session (a WebSocket; see `attach`).
async fn attach(State(ctx): State<Ctx>, Extension(who): Extension<Principal>, Path(id): Path<String>, Query(q): Query<AttachQuery>,
                ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>) -> Response {
    crate::attach::handle(ctx.app, who.actor, id, q.rows, q.cols, ws.ok()).await
}

/// Open in terminal (see `opener`).
async fn open_terminal(State(ctx): State<Ctx>, Extension(who): Extension<Principal>, Path(id): Path<String>) -> Result<Json<Value>, ApiError> {
    ctx.app.open_terminal(&id, &who.actor).await.map(Json)
}

async fn settings(State(ctx): State<Ctx>) -> Json<Value> {
    Json(json!({"open_sessions_in_terminal": ctx.app.open_in_terminal(), "default": {"open_sessions_in_terminal": ctx.app.cfg.defaults.open_sessions_in_terminal}}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SettingsBody {
    open_sessions_in_terminal: bool,
}

async fn set_settings(State(ctx): State<Ctx>, Extension(who): Extension<Principal>, Json(b): Json<SettingsBody>) -> Result<Json<Value>, ApiError> {
    if b.open_sessions_in_terminal != ctx.app.open_in_terminal() {
        ctx.app.set_open_in_terminal(b.open_sessions_in_terminal, &who.actor).map_err(ApiError::Internal)?;
    }
    Ok(settings(State(ctx)).await)
}

async fn reopen(State(ctx): State<Ctx>, Path(id): Path<String>) -> Result<Json<Value>, ApiError> {
    ctx.app.reopen(&id).await.map(Json)
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct SessionBody {
    #[serde(default)]
    sandbox: Option<String>,
}

/// What `crowmark start --card` runs: the card's conversation, chosen as Reopen chooses it.
async fn terminal_session(State(ctx): State<Ctx>, Path(id): Path<String>, body: Option<Json<SessionBody>>) -> Result<Json<Value>, ApiError> {
    let b = body.map(|Json(b)| b).unwrap_or_default();
    ctx.app.terminal_session(&id, b.sandbox.as_deref()).await.map(Json)
}

#[derive(Deserialize)]
struct FinishBody {
    outcome: String,
    #[serde(default)]
    note: Option<String>,
}

async fn finish(State(ctx): State<Ctx>, Extension(who): Extension<Principal>, Path(id): Path<String>, Json(b): Json<FinishBody>) -> Result<Json<Value>, ApiError> {
    ctx.app.finish(&id, &b.outcome, b.note.as_deref(), &who.actor).await?;
    Ok(Json(json!({"ok": true})))
}

#[derive(Deserialize)]
struct FeedQuery {
    #[serde(default)]
    since: u64,
    /// Signed, as `/api/events` reads it: 0 and negatives clamp to 1.
    #[serde(default = "default_feed_limit")]
    limit: i64,
}
fn default_limit() -> usize { 500 }
fn default_feed_limit() -> i64 { 500 }

async fn feed(State(ctx): State<Ctx>, Query(q): Query<FeedQuery>) -> Json<Value> {
    let mut entries = ctx.app.journal.since(q.since, q.limit.clamp(1, 1000) as usize);
    // Plans are big; the feed links to them instead.
    for e in &mut entries {
        if let Some(p) = e.data.get_mut("plan") {
            if let Some(h) = p.get("hash").cloned() {
                *p = json!({"hash": h});
            }
        }
    }
    let cursor = entries.last().map(|e| e.seq).unwrap_or(q.since);
    Json(json!({"entries": entries, "cursor": cursor}))
}

#[derive(Deserialize)]
struct TranscriptQuery {
    #[serde(default)]
    from: usize,
    #[serde(default = "default_limit")]
    limit: usize,
}

async fn transcript(State(ctx): State<Ctx>, Path(run_id): Path<String>, Query(q): Query<TranscriptQuery>) -> Result<Json<Value>, ApiError> {
    if !runner::valid_run_id(&run_id) {
        return Err(ApiError::Bad("bad run id".into()));
    }
    let file: Option<PathBuf> = ctx.app.workspaces().iter().map(|w| runner::run_dir(w, &run_id).join("transcript.jsonl")).find(|p| p.is_file());
    let file = file.ok_or_else(|| ApiError::NotFound(format!("no transcript for {run_id}")))?;
    let limit = q.limit.clamp(1, 2000);
    let f = std::fs::File::open(&file).map_err(|e| ApiError::Internal(e.to_string()))?;
    let (lines, next) = read_transcript_page(BufReader::new(f), q.from, limit, TRANSCRIPT_LINE_MAX, TRANSCRIPT_PAGE_MAX).map_err(|e| ApiError::Internal(e.to_string()))?;
    let prompt = if q.from == 0 { std::fs::read_to_string(file.with_file_name("prompt.md")).ok() } else { None };
    Ok(Json(json!({"lines": lines, "next": next, "prompt": prompt})))
}

/// Longest transcript line served (Crowmark writes them at most this long;
/// older or hand-made files may not be).
const TRANSCRIPT_LINE_MAX: usize = 2 * crate::slot::headless::MAX_LINE_BYTES;
/// Most transcript bytes served in one response; the client pages on with `next`.
const TRANSCRIPT_PAGE_MAX: usize = 8 << 20;

/// Up to `limit` lines from line `from` on, and the index to continue from.
/// Stops early once `page_max` bytes are collected (always serving at least
/// one line); a line over `line_max` is replaced by a placeholder.
fn read_transcript_page(mut r: impl BufRead, from: usize, limit: usize, line_max: usize, page_max: usize) -> std::io::Result<(Vec<Value>, usize)> {
    let (mut lines, mut next, mut bytes, mut i) = (Vec::new(), from, 0usize, 0usize);
    let mut buf = Vec::new();
    // Lines before `from` are only skipped, so keep none of them.
    while i < from {
        if crate::slot::headless::read_line_capped(&mut r, &mut buf, 0)?.is_none() {
            return Ok((lines, next));
        }
        i += 1;
    }
    while lines.len() < limit {
        let Some(n) = crate::slot::headless::read_line_capped(&mut r, &mut buf, line_max)? else { break };
        if n > line_max {
            lines.push(crate::slot::headless::oversize_placeholder(n, line_max));
        } else {
            if !lines.is_empty() && bytes + n > page_max {
                break;
            }
            bytes += n;
            let line = String::from_utf8_lossy(&buf);
            lines.push(serde_json::from_str::<Value>(&line).unwrap_or_else(|_| json!({"type": "crowmark.raw", "text": line})));
        }
        next = from + lines.len();
    }
    Ok((lines, next))
}

#[derive(Deserialize)]
struct AnswerBody {
    text: String,
    #[serde(default)]
    add_budget: Option<crate::auto::AddBudget>,
}

async fn answer(State(ctx): State<Ctx>, Extension(who): Extension<Principal>, Path(id): Path<String>, Json(b): Json<AnswerBody>) -> Result<Json<Value>, ApiError> {
    ctx.app.answer(&id, &b.text, b.add_budget, &who.actor)?;
    Ok(Json(json!({"ok": true})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AllowBody {
    rule: String,
}

/// Allow a tool for one card's headless runs (see `blocks`).
async fn allow(State(ctx): State<Ctx>, Extension(who): Extension<Principal>, Path(id): Path<String>, Json(b): Json<AllowBody>) -> Result<Json<Value>, ApiError> {
    ctx.app.allow_tool(&id, &b.rule, &who.actor).map(Json)
}

async fn take_over(State(ctx): State<Ctx>, Path(id): Path<String>) -> Result<Json<Value>, ApiError> {
    ctx.app.take_over(&id).await.map(Json)
}

async fn diff(State(ctx): State<Ctx>, Path(id): Path<String>) -> Result<Json<Value>, ApiError> {
    ctx.app.diff(&id).await.map(Json)
}

#[derive(Deserialize, Default)]
struct PushBody {
    #[serde(default)]
    allow_secrets: bool,
}

async fn push(State(ctx): State<Ctx>, Extension(who): Extension<Principal>, Path(id): Path<String>, body: Option<Json<PushBody>>) -> Result<Json<Value>, ApiError> {
    ctx.app.push(&id, body.map(|b| b.0.allow_secrets).unwrap_or(false), &who.actor).await.map(Json)
}

async fn projects(State(ctx): State<Ctx>) -> Json<Value> {
    Json(ctx.app.projects_status().await)
}

async fn add_project(State(ctx): State<Ctx>, Extension(who): Extension<Principal>, Json(b): Json<crate::projects::AddProject>) -> Result<Json<Value>, ApiError> {
    ctx.app.add_project(b, &who.actor).await.map(Json)
}

async fn pull(State(ctx): State<Ctx>, Extension(who): Extension<Principal>, Path(id): Path<String>) -> Result<Json<Value>, ApiError> {
    ctx.app.pull(&id, &who.actor).await.map(Json)
}

async fn stop(State(ctx): State<Ctx>, Extension(who): Extension<Principal>, Path(id): Path<String>) -> Result<Json<Value>, ApiError> {
    ctx.app.stop_sandboxes(&id, &who.actor).await.map(Json)
}

async fn start(State(ctx): State<Ctx>, Extension(who): Extension<Principal>, Path(id): Path<String>) -> Result<Json<Value>, ApiError> {
    ctx.app.start_sandboxes(&id, &who.actor).map(Json)
}

#[derive(Deserialize)]
struct ModeCapBody {
    mode_cap: String,
}

async fn mode_cap(State(ctx): State<Ctx>, Extension(who): Extension<Principal>, Path(id): Path<String>, Json(b): Json<ModeCapBody>) -> Result<Json<Value>, ApiError> {
    ctx.app.set_mode_cap(&id, &b.mode_cap, &who.actor).await?;
    Ok(Json(json!({"ok": true})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MaxSandboxesBody {
    max_sandboxes: u32,
}

async fn max_sandboxes(State(ctx): State<Ctx>, Extension(who): Extension<Principal>, Path(id): Path<String>, Json(b): Json<MaxSandboxesBody>) -> Result<Json<Value>, ApiError> {
    ctx.app.set_max_sandboxes(&id, b.max_sandboxes, &who.actor).await?;
    Ok(Json(json!({"ok": true, "max_sandboxes": b.max_sandboxes})))
}

async fn master_history(State(ctx): State<Ctx>) -> Json<Value> {
    let m = &ctx.app.cfg.master;
    Json(json!({"history": ctx.app.master_history(100), "model": m.model, "watch_minutes": m.watch_minutes}))
}

#[derive(Deserialize)]
struct AskBody {
    question: String,
}

async fn master_ask(State(ctx): State<Ctx>, Json(b): Json<AskBody>) -> Result<Json<Value>, ApiError> {
    ctx.app.master_look(Some(&b.question)).await.map(Json)
}

async fn models(State(ctx): State<Ctx>) -> Json<Value> {
    Json(json!({"defaults": ctx.app.cfg.defaults.models, "budget": ctx.app.cfg.defaults.budget, "mode": ctx.app.cfg.defaults.mode}))
}

/// Live updates for the UI: journal entries, card changes, run output and
/// workspace changes, as server-sent events. The UI refetches what changed.
async fn stream(State(ctx): State<Ctx>) -> Sse<impl tokio_stream::Stream<Item = Result<Event, std::convert::Infallible>>> {
    use tokio_stream::wrappers::BroadcastStream;
    use tokio_stream::StreamExt;
    let s = BroadcastStream::new(ctx.app.live.subscribe())
        .merge(BroadcastStream::new(ctx.app.board.0.changes.subscribe()))
        .map(|m| Ok(match m {
            Ok(v) => Event::default().data(v.to_string()),
            // Fell behind: tell the UI to refetch everything.
            Err(_) => Event::default().data(r#"{"kind":"resync"}"#),
        }));
    Sse::new(s).keep_alive(KeepAlive::new().interval(std::time::Duration::from_secs(15)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transcript_pages_are_capped() {
        let big = format!("{{\"type\":\"x\",\"t\":\"{}\"}}", "a".repeat(50));
        let text = format!("{{\"n\":0}}\nnot json\n{big}\n{}\n{{\"n\":4}}", "z".repeat(500));
        let page = |from, limit, page_max| read_transcript_page(text.as_bytes(), from, limit, 100, page_max).unwrap();
        let (l, next) = page(0, 10, 1000);
        assert_eq!(next, 5);
        assert_eq!(l[0], json!({"n": 0}));
        assert_eq!(l[1], json!({"type": "crowmark.raw", "text": "not json"}));
        assert_eq!(l[2]["type"], "x");
        assert_eq!(l[3]["type"], "crowmark.raw");
        assert!(l[3]["text"].as_str().unwrap().contains("500-byte line was dropped"));
        assert_eq!(l[4], json!({"n": 4}));
        // Byte cap: stops before the line that would pass it, but always serves one.
        let (l, next) = page(0, 10, 20);
        assert_eq!((l.len(), next), (2, 2));
        let (l, next) = page(2, 10, 20); // the placeholder is small and doesn't count
        assert_eq!((l.len(), next), (2, 4));
        let (l, next) = page(3, 1, 20);
        assert_eq!((l.len(), next), (1, 4));
        assert_eq!(page(9, 10, 1000), (vec![], 9));
    }
}
