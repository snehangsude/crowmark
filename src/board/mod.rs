//! The board: projects and cards in four columns. Projects are created by
//! "Add project" (they belong to a workspace); cards are yours to write.
//! Moving a card to To Do starts planning.

pub mod link;
pub mod store;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::sync::Arc;

use store::{Store, COLUMNS};

pub const MAX_TITLE: usize = 300;
pub const MAX_BODY: usize = 50_000;

pub struct Board {
    pub store: Store,
    /// Woken on every card write, so the dispatcher reacts without waiting for its poll.
    pub on_task_change: tokio::sync::Notify,
    /// Card changes for the UI's live stream.
    pub changes: tokio::sync::broadcast::Sender<Value>,
    /// Asked before you move a card (card id, column, actor): Err(why) refuses
    /// the move with 409. Set by the dispatcher (a card still building can't go to Done).
    pub guard: std::sync::OnceLock<Guard>,
}

pub type Guard = Box<dyn Fn(&str, &str, &str) -> Result<(), String> + Send + Sync>;

impl Board {
    pub fn new(store: Store) -> Board {
        Board { store, on_task_change: tokio::sync::Notify::new(), changes: tokio::sync::broadcast::channel(256).0, guard: std::sync::OnceLock::new() }
    }

    /// A card changed (by you or the dispatcher).
    pub fn touched(&self) {
        self.on_task_change.notify_waiters();
        let _ = self.changes.send(json!({"kind": "board"}));
    }
}

pub struct E(StatusCode, String);

impl IntoResponse for E {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"detail": self.1}))).into_response()
    }
}

fn nf(msg: impl Into<String>) -> E { E(StatusCode::NOT_FOUND, msg.into()) }
fn unproc(msg: impl Into<String>) -> E { E(StatusCode::UNPROCESSABLE_ENTITY, msg.into()) }
fn db(e: store::StoreError) -> E { E(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()) }

type B = State<Arc<Board>>;
type Res = Result<Json<Value>, E>;

pub fn routes() -> Router<Arc<Board>> {
    Router::new()
        .route("/api/tasks", get(list_tasks).post(create_task))
        .route("/api/tasks/{id}", get(get_task).put(update_task).delete(delete_task))
        .route("/api/projects", get(list_projects))
        .route("/api/events", get(events))
}

/// Allowed fields, with types and limits.
fn task_fields(b: &Board, body: &Value, update: bool) -> Result<Map<String, Value>, E> {
    let obj = body.as_object().ok_or_else(|| unproc("body must be a JSON object"))?;
    let mut out = Map::new();
    for (k, v) in obj {
        if !matches!(k.as_str(), "title" | "body" | "project_id" | "column" | "plan_model") {
            continue;
        }
        match v {
            Value::String(_) => {}
            Value::Null if matches!(k.as_str(), "body" | "plan_model") => {}
            _ => return Err(unproc(format!("{k} must be a string"))),
        }
        let s = v.as_str().unwrap_or("");
        match k.as_str() {
            "title" if s.trim().is_empty() || s.chars().count() > MAX_TITLE => return Err(unproc(format!("title: 1–{MAX_TITLE} characters"))),
            "body" if s.chars().count() > MAX_BODY => return Err(unproc(format!("body: at most {MAX_BODY} characters"))),
            "column" if !COLUMNS.contains(&s) => return Err(unproc(format!("column must be one of: {}", COLUMNS.join(", ")))),
            "plan_model" if v.is_string() && !crate::model::is_model_id(s) => return Err(unproc(format!("plan_model: {s:?} isn't a Claude model id"))),
            "project_id" if b.store.project(s).map_err(db)?.is_none() => return Err(unproc("project not found")),
            _ => {}
        }
        out.insert(k.clone(), v.clone());
    }
    if !update {
        if !out.contains_key("title") {
            return Err(unproc("title is required"));
        }
        if !out.contains_key("project_id") {
            return Err(unproc("project_id is required"));
        }
    }
    Ok(out)
}

#[derive(Deserialize)]
struct ProjectQ {
    project_id: Option<String>,
}

async fn list_tasks(State(b): B, Query(q): Query<ProjectQ>) -> Res {
    Ok(Json(json!(b.store.tasks(q.project_id.as_deref().filter(|s| !s.is_empty())).map_err(db)?)))
}

async fn get_task(State(b): B, Path(id): Path<String>) -> Res {
    b.store.task(&id).map_err(db)?.map(Json).ok_or_else(|| nf("card not found"))
}

async fn create_task(State(b): B, Json(body): Json<Value>) -> Res {
    let data = task_fields(&b, &body, false)?;
    let t = b.store.create_task(&data, "you").map_err(db)?;
    b.touched();
    Ok(Json(t))
}

async fn update_task(State(b): B, Path(id): Path<String>, Json(body): Json<Value>) -> Res {
    let data = task_fields(&b, &body, true)?;
    if let (Some(col), Some(guard)) = (data.get("column").and_then(Value::as_str), b.guard.get()) {
        let now = b.store.task(&id).map_err(db)?.ok_or_else(|| nf("card not found"))?;
        if now["column"].as_str() != Some(col) {
            guard(&id, col, "you").map_err(|why| E(StatusCode::CONFLICT, why))?;
        }
    }
    let t = b.store.update_task(&id, &data, "you").map_err(db)?.ok_or_else(|| nf("card not found"))?;
    b.touched();
    Ok(Json(t))
}

async fn delete_task(State(b): B, Path(id): Path<String>) -> Res {
    if !b.store.delete_task(&id, "you").map_err(db)? {
        return Err(nf("card not found"));
    }
    b.touched();
    Ok(Json(json!({"ok": true})))
}

async fn list_projects(State(b): B) -> Res {
    Ok(Json(json!(b.store.projects().map_err(db)?)))
}

#[derive(Deserialize)]
struct EventsQ {
    #[serde(default)]
    since: i64,
    #[serde(default = "d500")]
    limit: i64,
}

fn d500() -> i64 {
    500
}

async fn events(State(b): B, Query(q): Query<EventsQ>) -> Res {
    let since = q.since.max(0) as u64;
    let ev = b.store.events_since(since, q.limit.clamp(1, 1000) as u32).map_err(db)?;
    let cursor = ev.last().and_then(|e| e["seq"].as_u64()).unwrap_or(since);
    Ok(Json(json!({"events": ev, "cursor": cursor})))
}
