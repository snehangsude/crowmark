//! Where workspaces come from, and the sandboxes behind them.
//!
//! A workspace is one crow of a Crowmark project folder (a folder with
//! crow.toml, see `slot::paths`). They come from `crowmark.toml`, or from
//! "Add project" / `crowmark add` (kept in the data dir's `workspaces.json`).
//! Crow 1's workspace is named after the project, crow N's `<name>-c<N>`.
//!
//! Every crow.toml project gets a board project (same name, or
//! `<workspace>/<name>` if that name is taken), so cards route to it.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::board::store::Store;
use crate::config::{Memory, Workspace};
use crate::slot::config::SlotConfig;
use crate::slot::paths::{sandbox_prefix, sanitize_prefix, CONFIG_FILENAME, SLOT_CONFIG_FILENAME};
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

/// `…/crow.toml` or its folder → the folder.
pub fn project_root_of(p: &Path) -> PathBuf {
    if p.file_name().map(|n| n == CONFIG_FILENAME).unwrap_or(false) || p.is_file() {
        p.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."))
    } else {
        p.to_path_buf()
    }
}

/// A project folder's crow.toml, or why not (with a hint for a slot folder).
pub fn load_project(root: &Path) -> Result<SlotConfig, String> {
    if !root.join(CONFIG_FILENAME).exists() && root.join(SLOT_CONFIG_FILENAME).is_file() {
        return Err(format!("{} is a folder of the slot tool, not a Crowmark project: import it with `crowmark add --import {}` (Add project → Import from slot)",
            root.display(), root.display()));
    }
    SlotConfig::load(root)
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
    let mut base = (total * 0.2).clamp(0.5, 2.0);
    let per = 0.6;
    // Room for one session at least, but never a limit past the sandbox's
    // real size (a 1 GB one): there the base estimate gives way instead.
    let limit = (total * 0.85).max(base + per).min(total);
    if base + per > limit {
        base = (limit - per).max(0.0);
    }
    let max = (((limit - base) / per + 1e-9).floor() as usize).clamp(1, 8);
    Memory { total_gb: total, base_gb: base, per_session_gb: per, limit_gb: limit, max_sessions: max }
}

/// Crow 1's workspace is `<name>`, crow N's `<name>-c<N>`.
pub fn workspace_id(prefix: &str, crow: u32) -> String {
    let base = sanitize_prefix(prefix);
    if crow == 1 { base } else { format!("{base}-c{crow}") }
}

/// A workspace for crow `crow` of a project folder (or its crow.toml).
pub fn from_project(path: &Path, crow: u32) -> Result<Workspace, String> {
    let root = project_root_of(path);
    let root = root.canonicalize().map_err(|e| format!("{}: {e}", root.display()))?;
    let sc = load_project(&root)?;
    Ok(Workspace {
        id: workspace_id(&sc.prefix, crow),
        crow,
        root,
        mode_cap: "assisted".into(),
        memory: memory_for(parse_memory_gb(&sc.memory).unwrap_or(4.0)),
        projects: Default::default(),
        base_ref: String::new(),
        count_external_sessions: true,
        max_sandboxes: 1,
        imported_from: None,
    })
}

/// Same project folder? (Paths compared as they resolve.)
pub fn same_root(a: &Path, b: &Path) -> bool {
    let c = |p: &Path| project_root_of(p).canonicalize().unwrap_or_else(|_| project_root_of(p));
    c(a) == c(b)
}

/// The next crow number for a project folder: past every `crow-N/` there
/// and every crow a workspace uses.
pub fn next_crow(root: &Path, list: &[Workspace]) -> u32 {
    let on_disk = crate::slot::paths::crows(root).into_iter().max().unwrap_or(0);
    let used = list.iter().filter(|w| same_root(&w.root, root)).map(|w| w.crow).max().unwrap_or(0);
    on_disk.max(used) + 1
}

/// Give every crow.toml project of every workspace a board project
/// (reusing one with the same name if no other workspace has it). Returns
/// what it did.
pub fn map_projects(workspaces: &mut [Workspace], store: &Store) -> Result<Vec<String>, String> {
    let mut log = Vec::new();
    let mut taken: HashSet<String> = workspaces.iter().flat_map(|w| w.projects.keys().cloned()).collect();
    for ws in workspaces.iter_mut() {
        ws.root = project_root_of(&ws.root);
        let sc = load_project(&ws.root).map_err(|e| format!("workspace {:?}: {e}", ws.id))?;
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
            log.push(format!("board project {id} → workspace {} (crow {}) · {}", ws.id, ws.crow, p.name));
            taken.insert(id.clone());
            ws.projects.insert(id, p.name.clone());
        }
    }
    crate::config::validate_workspaces(workspaces)?;
    Ok(log)
}

/// One of a crow's agent sandboxes (`crow-<prefix>-<crow>-<n>`).
#[derive(Debug, Clone, serde::Serialize, PartialEq)]
pub struct Agent {
    pub n: u32,
    pub sandbox: String,
    pub status: String,
}

/// The crow's agent sandboxes that exist, lowest first.
pub fn agents(ws: &Workspace, listed: &[sbx::Sandbox]) -> Vec<Agent> {
    let Ok(sc) = SlotConfig::load(&ws.root) else { return vec![] };
    let prefix = sandbox_prefix(&sc.prefix, ws.crow);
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
        // The total is the size that was asked for, at both ends; one session always fits.
        for gb in [1.0, 2.0, 64.0] {
            let m = memory_for(gb);
            assert_eq!(m.total_gb, gb);
            assert!(m.limit_gb <= m.total_gb && m.base_gb + m.per_session_gb <= m.limit_gb + 1e-9, "{m:?}");
            assert!(matches!(crate::admission::admit(&m, 0, 0), crate::admission::Admit::Yes { .. }), "{m:?}");
        }
    }

    fn project_folder(prefix: &str, projects: &[&str]) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let mut t = format!("prefix = '{prefix}'\nmemory = '8g'\n");
        for p in projects {
            t.push_str(&format!("[[project]]\npath = '/r/{p}'\n"));
        }
        std::fs::write(d.path().join("crow.toml"), t).unwrap();
        d
    }

    #[test]
    fn project_folders_map_by_name() {
        let a = project_folder("my app", &["web", "api"]);
        let wa = from_project(&a.path().join("crow.toml"), 3).unwrap();
        assert_eq!((wa.id.as_str(), wa.crow, wa.memory.total_gb), ("my-app-c3", 3, 8.0));
        let b = project_folder("other", &["web"]);
        let wb = from_project(b.path(), 1).unwrap();
        assert_eq!(wb.id, "other", "crow 1 is named after the project");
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
        assert!(from_project(&a.path().join("nope"), 1).is_err());
    }

    #[test]
    fn a_slot_folder_is_not_a_project() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("sandbox.toml"), "prefix = 'x'\n[[project]]\npath = '/r/x'\n").unwrap();
        let e = from_project(d.path(), 1).unwrap_err();
        assert!(e.contains("crowmark add --import") && e.contains("Import from slot"), "{e}");
    }

    #[test]
    fn agents_of_a_crow() {
        let a = project_folder("demo", &["web"]);
        let ws = from_project(a.path(), 1).unwrap();
        let sb = |n: &str, s: &str| -> sbx::Sandbox { [("sandbox".to_string(), n.to_string()), ("status".to_string(), s.to_string())].into_iter().collect() };
        let got = agents(&ws, &[sb("crow-demo-1-2", "running"), sb("crow-demo-1-1", "stopped"), sb("crow-demo-12-1", "running"), sb("crow-demo-1-x", "running"),
                                sb("crow-other-1-3", "running"), sb("demo-1-1", "running")]);
        assert_eq!(got.iter().map(|a| (a.n, a.status.as_str())).collect::<Vec<_>>(), [(1, "stopped"), (2, "running")], "the slot tool's demo-1-1 isn't ours");
    }

    #[test]
    fn next_crow_numbers() {
        let a = project_folder("demo", &["web"]);
        let w1 = from_project(a.path(), 1).unwrap();
        assert_eq!(next_crow(a.path(), &[]), 1);
        std::fs::create_dir(a.path().join("crow-1")).unwrap();
        assert_eq!(next_crow(a.path(), std::slice::from_ref(&w1)), 2);
        let w3 = from_project(a.path(), 3).unwrap();
        assert_eq!(next_crow(&a.path().join("crow.toml"), &[w1, w3]), 4, "past every crow in use");
    }

    #[test]
    fn registry_roundtrip() {
        let d = tempfile::tempdir().unwrap();
        assert!(load_registry(d.path()).unwrap().is_empty());
        let a = project_folder("demo", &["web"]);
        let mut ws = from_project(a.path(), 1).unwrap();
        ws.imported_from = Some("/old/slot".into());
        save_registry(d.path(), std::slice::from_ref(&ws)).unwrap();
        let back = &load_registry(d.path()).unwrap()[0];
        assert_eq!((back.id.as_str(), back.crow, back.imported_from.as_deref()), ("demo", 1, Some(Path::new("/old/slot"))));
    }
}
