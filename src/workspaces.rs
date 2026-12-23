//! Where workspaces come from, and the sandboxes behind them.
//!
//! A workspace is one slot of a slot project (a folder with sandbox.toml).
//! They come from `crowmark.toml`, from "Add project" / `crowmark add`
//! (kept in the data dir's `workspaces.json`), or from running
//! `crowmark serve` in (or `--sandbox` at) an existing slot folder.
//! Existing slot layouts are used as they are.
//!
//! Every sandbox.toml project gets a board project (same name, or
//! `<workspace>/<name>` if that name is taken), so cards route to it.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::board::store::Store;
use crate::config::{Memory, Workspace};
use crate::slot::config::SlotConfig;
use crate::slot::paths::{sanitize_prefix, CONFIG_FILENAME};
use crate::slot::sbx;

pub fn registry_path(data_dir: &Path) -> PathBuf {
    data_dir.join("workspaces.json")
}

pub fn load_registry(data_dir: &Path) -> Result<Vec<Workspace>, String> {
    let p = registry_path(data_dir);
    match std::fs::read_to_string(&p) {
        Ok(t) => serde_json::from_str(&t).map_err(|e| format!("{}: {e}", p.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
        Err(e) => Err(format!("{}: {e}", p.display())),
    }
}

pub fn save_registry(data_dir: &Path, list: &[Workspace]) -> Result<(), String> {
    let text = serde_json::to_string_pretty(list).map_err(|e| e.to_string())?;
    crate::journal::write_atomic(&registry_path(data_dir), &text)
}

/// `…/sandbox.toml` or its folder → the folder.
pub fn slot_root_of(p: &Path) -> PathBuf {
    if p.file_name().map(|n| n == CONFIG_FILENAME).unwrap_or(false) || p.is_file() {
        p.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."))
    } else {
        p.to_path_buf()
    }
}

/// "4g", "4096m", "4GB" → GB.
pub fn parse_memory_gb(s: &str) -> Option<f64> {
    let s = s.trim().to_ascii_lowercase();
    let s = s.trim_end_matches('b');
    let (num, unit) = s.split_at(s.find(|c: char| c.is_ascii_alphabetic()).unwrap_or(s.len()));
    let n: f64 = num.trim().parse().ok()?;
    match unit {
        "g" | "" => Some(n),
        "m" => Some(n / 1024.0),
        "t" => Some(n * 1024.0),
        _ => None,
    }
}

/// Admission limits for one sandbox of `total` GB.
pub fn memory_for(total: f64) -> Memory {
    let base = (total * 0.2).clamp(0.5, 2.0);
    let per = 0.6;
    let limit = (total * 0.85).max(base + per);
    let max = (((limit - base) / per).floor() as usize).clamp(1, 8);
    Memory { total_gb: total.max(limit), base_gb: base, per_session_gb: per, limit_gb: limit, max_sessions: max }
}

/// The slot Crowmark takes in a folder when none is named: the next number
/// after the existing ones (slot-1 if there are none). Existing slots are
/// left to whoever uses them; Crowmark creates its own.
pub fn next_free_slot(root: &Path) -> u32 {
    let dir = crate::slot::paths::workspace_dir(root);
    let top = std::fs::read_dir(dir).ok().into_iter().flatten().filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().to_str()?.strip_prefix("slot-")?.parse::<u32>().ok()).max();
    top.map(|n| n + 1).unwrap_or(1)
}

/// A workspace already using this slot folder (any slot), if any.
pub fn for_root<'a>(list: &'a [Workspace], root: &Path) -> Option<&'a Workspace> {
    let root = slot_root_of(root).canonicalize().ok()?;
    list.iter().find(|w| slot_root_of(&w.slot_root).canonicalize().ok().as_deref() == Some(root.as_path()))
}

/// A workspace for a slot project folder (or its sandbox.toml).
pub fn from_sandbox(path: &Path, slot: Option<u32>) -> Result<Workspace, String> {
    let root = slot_root_of(path);
    let root = root.canonicalize().map_err(|e| format!("{}: {e}", root.display()))?;
    let sc = SlotConfig::load(&root)?;
    let slot = slot.unwrap_or_else(|| next_free_slot(&root));
    let base = sanitize_prefix(&sc.prefix);
    Ok(Workspace {
        id: if slot == 1 { base } else { format!("{base}-s{slot}") },
        slot,
        slot_root: root,
        mode_cap: "assisted".into(),
        memory: memory_for(parse_memory_gb(&sc.memory).unwrap_or(4.0)),
        projects: Default::default(),
        base_ref: String::new(),
        count_external_sessions: true,
    })
}

/// Give every sandbox.toml project of every workspace a board project
/// (reusing one with the same name if no other workspace has it). Returns
/// what it did.
pub fn map_projects(workspaces: &mut [Workspace], store: &Store) -> Result<Vec<String>, String> {
    let mut log = Vec::new();
    let mut taken: HashSet<String> = workspaces.iter().flat_map(|w| w.projects.keys().cloned()).collect();
    for ws in workspaces.iter_mut() {
        ws.slot_root = slot_root_of(&ws.slot_root);
        let sc = SlotConfig::load(&ws.slot_root).map_err(|e| format!("workspace {:?}: {e}", ws.id))?;
        for p in &sc.projects {
            if ws.projects.values().any(|n| n == &p.name) {
                continue;
            }
            let existing = store.projects().map_err(|e| e.to_string())?;
            let free = |name: &str| existing.iter().find(|b| b["name"].as_str() == Some(name) && !taken.contains(b["id"].as_str().unwrap_or("")))
                .and_then(|b| b["id"].as_str().map(str::to_string));
            let id = match free(&p.name) {
                Some(id) => id,
                None => {
                    let name = if existing.iter().any(|b| b["name"].as_str() == Some(p.name.as_str())) { format!("{}/{}", ws.id, p.name) } else { p.name.clone() };
                    let id = match free(&name) {
                        Some(id) => id,
                        None => {
                            log.push(format!("created board project {name:?}"));
                            store.create_project(&name).map_err(|e| e.to_string())?["id"].as_str().unwrap_or_default().to_string()
                        }
                    };
                    id
                }
            };
            log.push(format!("board project {id} → workspace {} (slot {}) · {}", ws.id, ws.slot, p.name));
            taken.insert(id.clone());
            ws.projects.insert(id, p.name.clone());
        }
    }
    crate::config::validate_workspaces(workspaces)?;
    Ok(log)
}

/// One of a slot's agent sandboxes (`<prefix>-<slot>-<n>`).
#[derive(Debug, Clone, serde::Serialize, PartialEq)]
pub struct Agent {
    pub n: u32,
    pub sandbox: String,
    pub status: String,
}

/// The slot's agent sandboxes that exist, lowest first.
pub fn agents(ws: &Workspace, listed: &[sbx::Sandbox]) -> Vec<Agent> {
    let Ok(sc) = SlotConfig::load(&ws.slot_root) else { return vec![] };
    let prefix = format!("{}-{}-", sanitize_prefix(&sc.prefix), ws.slot);
    let mut v: Vec<Agent> = listed.iter().filter_map(|s| {
        let name = s.get("sandbox")?;
        let n: u32 = name.strip_prefix(&prefix)?.parse().ok()?;
        Some(Agent { n, sandbox: name.clone(), status: s.get("status").cloned().unwrap_or_default() })
    }).collect();
    v.sort_by_key(|a| a.n);
    v.dedup_by_key(|a| a.n);
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_strings() {
        assert_eq!(parse_memory_gb("4g"), Some(4.0));
        assert_eq!(parse_memory_gb("4GB"), Some(4.0));
        assert_eq!(parse_memory_gb("2048m"), Some(2.0));
        assert_eq!(parse_memory_gb("lots"), None);
        let m = memory_for(4.0);
        assert!(m.base_gb + m.per_session_gb <= m.limit_gb && m.limit_gb <= m.total_gb, "{m:?}");
        assert_eq!(m.max_sessions, 4);
        assert!(memory_for(1.0).max_sessions >= 1);
    }

    fn slot_folder(prefix: &str, projects: &[&str]) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let mut t = format!("prefix = '{prefix}'\nmemory = '8g'\n");
        for p in projects {
            t.push_str(&format!("[[project]]\npath = '/r/{p}'\n"));
        }
        std::fs::write(d.path().join("sandbox.toml"), t).unwrap();
        d
    }

    #[test]
    fn existing_slot_folders_map_by_name() {
        let a = slot_folder("my app", &["web", "api"]);
        std::fs::create_dir_all(a.path().join("workspace/slot-3")).unwrap();
        let wa = from_sandbox(&a.path().join("sandbox.toml"), Some(3)).unwrap();
        assert_eq!((wa.id.as_str(), wa.slot, wa.memory.total_gb), ("my-app-s3", 3, 8.0));
        // No slot named: the next one after the existing ones.
        assert_eq!(from_sandbox(a.path(), None).unwrap().slot, 4);
        assert_eq!(next_free_slot(&a.path().join("missing")), 1);
        assert_eq!(for_root(&[wa.clone()], &a.path().join("sandbox.toml")).map(|w| w.slot), Some(3));
        let b = slot_folder("other", &["web"]);
        let wb = from_sandbox(b.path(), Some(1)).unwrap();
        let store = Store::open_memory().unwrap();
        let web = store.create_project("web").unwrap()["id"].as_str().unwrap().to_string();
        let mut list = vec![wa, wb];
        let log = map_projects(&mut list, &store).unwrap();
        assert_eq!(list[0].projects.get(&web).map(String::as_str), Some("web"), "reuses the existing board project");
        assert!(list[1].projects.values().any(|n| n == "web"));
        let names: Vec<String> = store.projects().unwrap().iter().map(|p| p["name"].as_str().unwrap().to_string()).collect();
        assert!(names.contains(&"other/web".to_string()), "same name in another workspace gets a prefix: {names:?}");
        assert!(log.iter().any(|l| l.contains("created board project \"api\"")));
        // Running it again changes nothing.
        let before = list.clone();
        assert!(map_projects(&mut list, &store).unwrap().is_empty());
        assert_eq!(list.iter().map(|w| w.projects.clone()).collect::<Vec<_>>(), before.iter().map(|w| w.projects.clone()).collect::<Vec<_>>());
        assert!(from_sandbox(&a.path().join("nope"), None).is_err());
    }

    #[test]
    fn agents_of_a_slot() {
        let a = slot_folder("demo", &["web"]);
        let ws = from_sandbox(a.path(), Some(1)).unwrap();
        let sb = |n: &str, s: &str| -> sbx::Sandbox { [("sandbox".to_string(), n.to_string()), ("status".to_string(), s.to_string())].into_iter().collect() };
        let got = agents(&ws, &[sb("demo-1-2", "running"), sb("demo-1-1", "stopped"), sb("demo-12-1", "running"), sb("demo-1-x", "running"), sb("other-1-3", "running")]);
        assert_eq!(got.iter().map(|a| (a.n, a.status.as_str())).collect::<Vec<_>>(), [(1, "stopped"), (2, "running")]);
    }

    #[test]
    fn registry_roundtrip() {
        let d = tempfile::tempdir().unwrap();
        assert!(load_registry(d.path()).unwrap().is_empty());
        let a = slot_folder("demo", &["web"]);
        let ws = from_sandbox(a.path(), None).unwrap();
        save_registry(d.path(), std::slice::from_ref(&ws)).unwrap();
        assert_eq!(load_registry(d.path()).unwrap()[0].id, "demo");
    }
}
