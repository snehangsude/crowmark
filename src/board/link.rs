//! The dispatcher's view of the board: the event feed in, card moves out.
//! In-process (it used to be HTTP to plyn); synchronous and quick.

use serde_json::{json, Map, Value};
use std::sync::Arc;

use super::Board;

/// Actor recorded on the dispatcher's own card moves, so it can ignore them.
pub const ACTOR: &str = "crowmark";

#[derive(Debug, Clone)]
pub struct BoardEvent {
    pub seq: u64,
    pub task_id: String,
    pub kind: String,
    pub from: Option<String>,
    pub to: Option<String>,
    pub actor: Option<String>,
}

#[derive(Debug, Clone)]
pub struct BoardTask {
    pub id: String,
    pub title: String,
    pub body: Option<String>,
    pub column: String,
    pub project_id: Option<String>,
    /// The model you picked for planning this card (else the default).
    pub plan_model: Option<String>,
}

#[derive(Clone)]
pub struct BoardLink(pub Arc<Board>);

fn s(v: &Value, k: &str) -> Option<String> {
    v.get(k).and_then(Value::as_str).map(str::to_string)
}

impl BoardLink {
    pub fn events(&self, since: u64, limit: u32) -> Result<(Vec<BoardEvent>, u64), String> {
        let ev = self.0.store.events_since(since, limit).map_err(|e| e.to_string())?;
        let cursor = ev.last().and_then(|e| e["seq"].as_u64()).unwrap_or(since);
        let out = ev.iter().map(|e| BoardEvent {
            seq: e["seq"].as_u64().unwrap_or(0), task_id: s(e, "task_id").unwrap_or_default(), kind: s(e, "kind").unwrap_or_default(),
            from: s(e, "from"), to: s(e, "to"), actor: s(e, "actor"),
        }).collect();
        Ok((out, cursor))
    }

    pub fn task(&self, id: &str) -> Result<Option<BoardTask>, String> {
        Ok(self.0.store.task(id).map_err(|e| e.to_string())?.map(|t| BoardTask {
            id: s(&t, "id").unwrap_or_default(), title: s(&t, "title").unwrap_or_default(), body: s(&t, "body"),
            column: s(&t, "column").unwrap_or_default(), project_id: s(&t, "project_id"), plan_model: s(&t, "plan_model"),
        }))
    }

    /// Move the card from `from` to `to`, in one step: false (and no move)
    /// if it's in another column now.
    pub fn move_task_from(&self, id: &str, from: &str, to: &str) -> Result<bool, String> {
        match self.0.store.move_task_if(id, from, to, ACTOR).map_err(|e| e.to_string())? {
            Some(moved) => {
                if moved {
                    self.0.touched();
                }
                Ok(moved)
            }
            None => Ok(false),
        }
    }

    pub fn move_task(&self, id: &str, column: &str) -> Result<(), String> {
        let mut m = Map::new();
        m.insert("column".into(), json!(column));
        match self.0.store.update_task(id, &m, ACTOR).map_err(|e| e.to_string())? {
            Some(_) => {
                self.0.touched();
                Ok(())
            }
            None => Err(format!("card {id} no longer exists")),
        }
    }
}
