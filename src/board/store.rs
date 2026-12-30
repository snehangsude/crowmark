//! The board's store in SQLite: projects, cards, and the card event feed.
//!
//! Every card write also appends to `task_events` in the same transaction;
//! the dispatcher reads that feed with a cursor.

use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde_json::{json, Map, Value};
use std::path::Path;
use std::sync::Mutex;

pub const COLUMNS: &[&str] = &["backlog", "todo", "in_progress", "done"];

pub struct Store {
    conn: Mutex<Connection>,
    /// Databases from before the trim have projects.updated_at NOT NULL.
    legacy_projects: bool,
}

#[derive(Debug)]
pub enum StoreError {
    Db(String),
}

impl From<rusqlite::Error> for StoreError {
    fn from(e: rusqlite::Error) -> Self {
        StoreError::Db(e.to_string())
    }
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreError::Db(e) => write!(f, "database error: {e}"),
        }
    }
}

pub type R<T> = Result<T, StoreError>;

/// UTC timestamp with milliseconds, e.g. 2026-12-21T20:41:54.123Z (sorts as text).
pub fn now_ts() -> String {
    let d = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let base = crate::journal::fmt_unix(d.as_secs() as i64);
    format!("{}.{:03}Z", base.trim_end_matches('Z'), d.subsec_millis())
}

/// 8 hex chars.
pub fn new_id() -> String {
    let mut b = [0u8; 4];
    getrandom::getrandom(&mut b).expect("random");
    hex::encode(b)
}

const TASK_COLS: &str = "id, title, body, col, created_at, updated_at, project_id, plan_model";

fn task_row(r: &rusqlite::Row) -> rusqlite::Result<Value> {
    Ok(json!({
        "id": r.get::<_, String>(0)?,
        "title": r.get::<_, String>(1)?,
        "body": r.get::<_, Option<String>>(2)?,
        "column": r.get::<_, String>(3)?,
        "created_at": r.get::<_, String>(4)?,
        "updated_at": r.get::<_, String>(5)?,
        "project_id": r.get::<_, String>(6)?,
        "plan_model": r.get::<_, Option<String>>(7)?,
    }))
}

fn project_row(r: &rusqlite::Row) -> rusqlite::Result<Value> {
    Ok(json!({"id": r.get::<_, String>(0)?, "name": r.get::<_, String>(1)?, "created_at": r.get::<_, String>(2)?}))
}

#[allow(clippy::too_many_arguments)]
fn record_event(tx: &Transaction, task_id: &str, kind: &str, from: Option<&str>, to: Option<&str>, project: &str, actor: &str, at: &str) -> R<()> {
    tx.execute(
        "INSERT INTO task_events (task_id, kind, from_col, to_col, project_id, actor, at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![task_id, kind, from, to, project, actor, at],
    )?;
    Ok(())
}

impl Store {
    pub fn open(path: &Path) -> R<Store> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| StoreError::Db(format!("{}: {e}", dir.display())))?;
        }
        // Private to you (0600 on Unix). SQLite gives its -wal and -shm files
        // the database file's mode; ones left from before are tightened too.
        if !path.exists() {
            crate::private::write(path, b"").map_err(StoreError::Db)?;
        }
        let store = Self::init(Connection::open(path)?)?;
        for suffix in ["", "-wal", "-shm"] {
            let mut p = path.as_os_str().to_owned();
            p.push(suffix);
            let p = std::path::PathBuf::from(p);
            if crate::private::is_loose(&p) {
                crate::private::restrict(&p);
            }
        }
        Ok(store)
    }

    pub fn open_memory() -> R<Store> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> R<Store> {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA busy_timeout = 5000;
             CREATE TABLE IF NOT EXISTS tasks (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                body TEXT,
                col TEXT NOT NULL DEFAULT 'backlog',
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                project_id TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS tasks_project ON tasks(project_id);
             CREATE TABLE IF NOT EXISTS projects (
                id TEXT PRIMARY KEY, name TEXT NOT NULL, created_at TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS task_events (
                seq INTEGER PRIMARY KEY AUTOINCREMENT,
                task_id TEXT NOT NULL, kind TEXT NOT NULL, from_col TEXT, to_col TEXT,
                project_id TEXT, actor TEXT NOT NULL, at TEXT NOT NULL
             );",
        )?;
        let has_in = |c: &Connection, table: &str, col: &str| -> rusqlite::Result<bool> {
            let mut st = c.prepare(&format!("SELECT name FROM pragma_table_info('{table}')"))?;
            let names = st.query_map([], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
            Ok(names.iter().any(|n| n == col))
        };
        if !has_in(&conn, "tasks", "plan_model")? {
            conn.execute("ALTER TABLE tasks ADD COLUMN plan_model TEXT", [])?;
        }
        conn.execute("UPDATE tasks SET col = 'backlog' WHERE col NOT IN ('backlog', 'todo', 'in_progress', 'done')", [])?;
        let legacy_projects = has_in(&conn, "projects", "updated_at")?;
        Ok(Store { conn: Mutex::new(conn), legacy_projects })
    }

    // ── tasks ───────────────────────────────────────────────────────────

    pub fn tasks(&self, project_id: Option<&str>) -> R<Vec<Value>> {
        let c = self.conn.lock().unwrap();
        let (sql, p): (String, Vec<String>) = match project_id {
            Some(p) => (format!("SELECT {TASK_COLS} FROM tasks WHERE project_id = ?1 ORDER BY created_at ASC, rowid ASC"), vec![p.into()]),
            None => (format!("SELECT {TASK_COLS} FROM tasks ORDER BY created_at ASC, rowid ASC"), vec![]),
        };
        let mut st = c.prepare(&sql)?;
        let v = st.query_map(rusqlite::params_from_iter(p), task_row)?.collect::<Result<Vec<_>, _>>()?;
        Ok(v)
    }

    pub fn task(&self, id: &str) -> R<Option<Value>> {
        let c = self.conn.lock().unwrap();
        Ok(c.query_row(&format!("SELECT {TASK_COLS} FROM tasks WHERE id = ?1"), [id], task_row).optional()?)
    }

    /// `data` keys: title (required), body, project_id (required), column, plan_model.
    pub fn create_task(&self, data: &Map<String, Value>, actor: &str) -> R<Value> {
        let id = new_id();
        let col = data.get("column").and_then(Value::as_str).unwrap_or("backlog").to_string();
        let project = data.get("project_id").and_then(Value::as_str).unwrap_or("").to_string();
        let now = now_ts();
        {
            let mut c = self.conn.lock().unwrap();
            let tx = c.transaction()?;
            tx.execute(
                &format!("INSERT INTO tasks ({TASK_COLS}) VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6, ?7)"),
                params![id, data.get("title").and_then(Value::as_str).unwrap_or(""), data.get("body").and_then(Value::as_str),
                        col, now, project, data.get("plan_model").and_then(Value::as_str)],
            )?;
            record_event(&tx, &id, "created", None, Some(&col), &project, actor, &now)?;
            tx.commit()?;
        }
        Ok(self.task(&id)?.expect("just created"))
    }

    /// Set exactly the keys present in `data` (null clears). Returns None if missing.
    pub fn update_task(&self, id: &str, data: &Map<String, Value>, actor: &str) -> R<Option<Value>> {
        self.update_task_if(id, data, actor, None).map(|r| r.map(|(t, _)| t))
    }

    /// Move a card to `to` only if it's in `from` now (one step, so a move
    /// made meanwhile isn't overwritten). Ok(None): no such card;
    /// Ok(Some(false)): it was elsewhere and stays there.
    pub fn move_task_if(&self, id: &str, from: &str, to: &str, actor: &str) -> R<Option<bool>> {
        let mut m = Map::new();
        m.insert("column".into(), Value::String(to.into()));
        self.update_task_if(id, &m, actor, Some(from)).map(|r| r.map(|(_, done)| done))
    }

    /// `update_task`, read and written under one lock; with `only_from`,
    /// only if the card's column is that.
    fn update_task_if(&self, id: &str, data: &Map<String, Value>, actor: &str, only_from: Option<&str>) -> R<Option<(Value, bool)>> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        let Some(existing) = tx.query_row(&format!("SELECT {TASK_COLS} FROM tasks WHERE id = ?1"), [id], task_row).optional()? else { return Ok(None) };
        if only_from.is_some_and(|f| existing["column"].as_str() != Some(f)) {
            return Ok(Some((existing, false)));
        }
        let mut sets = Vec::new();
        let mut vals: Vec<rusqlite::types::Value> = Vec::new();
        for (field, colname) in [("title", "title"), ("body", "body"), ("column", "col"), ("project_id", "project_id"), ("plan_model", "plan_model")] {
            if let Some(v) = data.get(field) {
                sets.push(format!("{colname} = ?"));
                vals.push(match v {
                    Value::Null => rusqlite::types::Value::Null,
                    Value::String(s) => rusqlite::types::Value::Text(s.clone()),
                    other => rusqlite::types::Value::Text(other.to_string()),
                });
            }
        }
        if sets.is_empty() {
            return Ok(Some((existing, true)));
        }
        let now = now_ts();
        sets.push("updated_at = ?".into());
        vals.push(rusqlite::types::Value::Text(now.clone()));
        vals.push(rusqlite::types::Value::Text(id.to_string()));
        let old_col = existing["column"].as_str().unwrap_or("backlog").to_string();
        let new_col = data.get("column").and_then(Value::as_str).unwrap_or(&old_col).to_string();
        let kind = if new_col != old_col { "moved" } else { "updated" };
        let project = data.get("project_id").and_then(Value::as_str).or(existing["project_id"].as_str()).unwrap_or("").to_string();
        tx.execute(&format!("UPDATE tasks SET {} WHERE id = ?", sets.join(", ")), rusqlite::params_from_iter(vals))?;
        record_event(&tx, id, kind, Some(&old_col), Some(&new_col), &project, actor, &now)?;
        let t = tx.query_row(&format!("SELECT {TASK_COLS} FROM tasks WHERE id = ?1"), [id], task_row)?;
        tx.commit()?;
        Ok(Some((t, true)))
    }

    pub fn delete_task(&self, id: &str, actor: &str) -> R<bool> {
        let Some(t) = self.task(id)? else { return Ok(false) };
        let now = now_ts();
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        tx.execute("DELETE FROM tasks WHERE id = ?1", [id])?;
        record_event(&tx, id, "deleted", t["column"].as_str(), None, t["project_id"].as_str().unwrap_or(""), actor, &now)?;
        tx.commit()?;
        Ok(true)
    }

    // ── events ──────────────────────────────────────────────────────────

    pub fn events_since(&self, cursor: u64, limit: u32) -> R<Vec<Value>> {
        let c = self.conn.lock().unwrap();
        let mut st = c.prepare("SELECT seq, task_id, kind, from_col, to_col, project_id, actor, at FROM task_events WHERE seq > ?1 ORDER BY seq ASC LIMIT ?2")?;
        let v = st.query_map(params![cursor as i64, limit], |r| {
            Ok(json!({
                "seq": r.get::<_, i64>(0)?, "task_id": r.get::<_, String>(1)?, "kind": r.get::<_, String>(2)?,
                "from": r.get::<_, Option<String>>(3)?, "to": r.get::<_, Option<String>>(4)?,
                "project_id": r.get::<_, Option<String>>(5)?, "actor": r.get::<_, String>(6)?, "at": r.get::<_, String>(7)?,
            }))
        })?.collect::<Result<Vec<_>, _>>()?;
        Ok(v)
    }

    // ── projects ────────────────────────────────────────────────────────

    pub fn projects(&self) -> R<Vec<Value>> {
        let c = self.conn.lock().unwrap();
        let mut st = c.prepare("SELECT id, name, created_at FROM projects ORDER BY created_at ASC, rowid ASC")?;
        let v = st.query_map([], project_row)?.collect::<Result<Vec<_>, _>>()?;
        Ok(v)
    }

    pub fn project(&self, id: &str) -> R<Option<Value>> {
        let c = self.conn.lock().unwrap();
        Ok(c.query_row("SELECT id, name, created_at FROM projects WHERE id = ?1", [id], project_row).optional()?)
    }

    pub fn project_by_name(&self, name: &str) -> R<Option<Value>> {
        Ok(self.projects()?.into_iter().find(|p| p["name"].as_str() == Some(name)))
    }

    pub fn create_project(&self, name: &str) -> R<Value> {
        let id = new_id();
        let sql = if self.legacy_projects {
            "INSERT INTO projects (id, name, created_at, updated_at) VALUES (?1, ?2, ?3, ?3)"
        } else {
            "INSERT INTO projects (id, name, created_at) VALUES (?1, ?2, ?3)"
        };
        self.conn.lock().unwrap().execute(sql, params![id, name, now_ts()])?;
        Ok(self.project(&id)?.expect("just created"))
    }

    /// Deletes the project and its cards.
    pub fn delete_project(&self, id: &str) -> R<bool> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        tx.execute("DELETE FROM tasks WHERE project_id = ?1", [id])?;
        let n = tx.execute("DELETE FROM projects WHERE id = ?1", [id])?;
        tx.commit()?;
        Ok(n > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn cards_and_events() {
        let s = Store::open_memory().unwrap();
        let p = s.create_project("web").unwrap();
        let pid = p["id"].as_str().unwrap();
        let t = s.create_task(&m(json!({"title": "A", "project_id": pid})), "you").unwrap();
        let id = t["id"].as_str().unwrap();
        assert_eq!((t["column"].as_str(), t["plan_model"].clone()), (Some("backlog"), Value::Null));
        s.update_task(id, &m(json!({"column": "todo", "plan_model": "claude-fable-5-2"})), "you").unwrap();
        let ev = s.events_since(0, 10).unwrap();
        assert_eq!(ev.iter().map(|e| e["kind"].as_str().unwrap()).collect::<Vec<_>>(), ["created", "moved"]);
        assert_eq!((ev[1]["from"].as_str(), ev[1]["to"].as_str()), (Some("backlog"), Some("todo")));
        assert_eq!(s.task(id).unwrap().unwrap()["plan_model"], "claude-fable-5-2");
        assert_eq!(s.tasks(Some(pid)).unwrap().len(), 1);
        // A conditional move: only from the column it's in.
        assert_eq!(s.move_task_if(id, "backlog", "in_progress", "crowmark").unwrap(), Some(false));
        assert_eq!(s.task(id).unwrap().unwrap()["column"], "todo");
        assert_eq!(s.move_task_if(id, "todo", "in_progress", "crowmark").unwrap(), Some(true));
        assert_eq!(s.task(id).unwrap().unwrap()["column"], "in_progress");
        let ev = s.events_since(0, 10).unwrap();
        assert_eq!((ev.len(), ev[2]["from"].as_str(), ev[2]["actor"].as_str()), (3, Some("todo"), Some("crowmark")));
        assert!(s.delete_task(id, "you").unwrap());
        assert!(!s.delete_task(id, "you").unwrap());
        assert_eq!(s.move_task_if(id, "todo", "in_progress", "crowmark").unwrap(), None);
        assert!(s.delete_project(pid).unwrap());
        assert!(s.project_by_name("web").unwrap().is_none());
    }

    #[test]
    fn opens_an_older_database() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("board.db");
        let c = Connection::open(&path).unwrap();
        c.execute_batch("CREATE TABLE tasks (id TEXT PRIMARY KEY, title TEXT NOT NULL, body TEXT, col TEXT NOT NULL DEFAULT 'backlog', due TEXT,
            created_at TEXT NOT NULL, updated_at TEXT NOT NULL, parent_id TEXT, project_id TEXT NOT NULL DEFAULT 'default');
            CREATE TABLE projects (id TEXT PRIMARY KEY, name TEXT NOT NULL, color TEXT NOT NULL DEFAULT 'brass', created_at TEXT NOT NULL, updated_at TEXT NOT NULL);
            INSERT INTO tasks (id, title, col, created_at, updated_at) VALUES ('x', 'old', 'references', '1', '1');").unwrap();
        drop(c);
        let s = Store::open(&path).unwrap();
        let t = s.task("x").unwrap().unwrap();
        assert_eq!((t["plan_model"].clone(), t["column"].as_str()), (Value::Null, Some("backlog")));
        assert_eq!(s.create_project("p").unwrap()["name"], "p");
    }
}
