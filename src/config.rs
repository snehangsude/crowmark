//! `crowmark.toml`: optional settings (listen address, defaults, master
//! agent) and optionally workspaces. Projects added from the UI or CLI live in
//! the data dir's `workspaces.json` instead (see `workspaces.rs`).

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::model::Models;

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    /// Address the daemon listens on. Must be loopback, except in the Docker
    /// image (`CROWMARK_IN_CONTAINER=1`), where the port is published on
    /// the host's loopback instead.
    #[serde(default = "default_listen")]
    pub listen: String,
    /// Where the board database, journal, tokens and secret key live.
    /// Default: `$CROWMARK_DATA`, else `~/.local/share/crowmark`.
    #[serde(default = "default_data_dir")]
    pub data_dir: PathBuf,
    /// Fallback tick for the dispatcher (board writes wake it immediately).
    #[serde(default = "default_poll_ms")]
    pub poll_ms: u64,
    #[serde(default)]
    pub defaults: Defaults,
    #[serde(default)]
    pub master: Master,
    #[serde(rename = "workspace", default)]
    pub workspaces: Vec<Workspace>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Defaults {
    #[serde(default)]
    pub models: Models,
    #[serde(default = "default_budget")]
    pub budget: crate::model::Budget,
    /// Mode offered on the approval card: manual, assisted or auto.
    #[serde(default = "default_mode")]
    pub mode: String,
    /// Caps for the read-only planning run.
    #[serde(default = "default_plan_dollars")]
    pub plan_dollars: f64,
    #[serde(default = "default_plan_minutes")]
    pub plan_minutes: u64,
    /// Where `crowmark add` / "Add project" puts new project folders.
    #[serde(default = "default_projects_dir")]
    pub projects_dir: PathBuf,
    /// Open your terminal, attached, whenever a manual session starts (a
    /// manual build, a take-over, a reopen). The UI's switch overrides this
    /// once used.
    #[serde(default)]
    pub open_sessions_in_terminal: bool,
}

fn default_projects_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("CROWMARK_PROJECTS").filter(|d| !d.is_empty()) {
        return PathBuf::from(d);
    }
    home_dir().join("crowmark")
}

/// Your home folder: $HOME, or %USERPROFILE% on Windows.
pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME").filter(|h| !h.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|h| !h.is_empty()))
        .map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."))
}

/// The master agent: read-only, watches runs, can stop a run or pause dispatch.
#[derive(Debug, Clone, Deserialize)]
pub struct Master {
    #[serde(default = "default_master_model")]
    pub model: String,
    /// How often it looks over running work (0 = only when you ask it).
    #[serde(default = "default_watch")]
    pub watch_minutes: f64,
    /// A run with no new output for this long is flagged to it as stuck.
    #[serde(default = "default_stuck")]
    pub stuck_minutes: u64,
    /// Cap per look (dollars).
    #[serde(default = "default_master_dollars")]
    pub dollars: f64,
}

fn default_master_model() -> String { "claude-sonnet-5-5".into() }
fn default_watch() -> f64 { 10.0 }
fn default_stuck() -> u64 { 15 }
fn default_master_dollars() -> f64 { 0.25 }

impl Default for Master {
    fn default() -> Self {
        Master { model: default_master_model(), watch_minutes: default_watch(), stuck_minutes: default_stuck(), dollars: default_master_dollars() }
    }
}

impl Default for Defaults {
    fn default() -> Self {
        Defaults {
            models: Models::default(),
            budget: default_budget(),
            mode: default_mode(),
            plan_dollars: default_plan_dollars(),
            plan_minutes: default_plan_minutes(),
            projects_dir: default_projects_dir(),
            open_sessions_in_terminal: false,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Workspace {
    /// e.g. "personal-builds"
    pub id: String,
    /// The Crowmark project folder (with crow.toml), or the crow.toml itself.
    /// (`slot_root` is read as the same.)
    #[serde(alias = "slot_root")]
    pub root: PathBuf,
    /// Which crow of the project cards run in (default 1). Every agent
    /// sandbox of the crow is used. (`slot` is read as the same.)
    #[serde(alias = "slot", default = "one")]
    pub crow: u32,
    /// Highest mode allowed here: "manual", "assisted" or "auto".
    #[serde(default = "default_cap")]
    pub mode_cap: String,
    #[serde(default)]
    pub memory: Memory,
    /// board project id → project name in crow.toml.
    #[serde(default)]
    pub projects: HashMap<String, String>,
    /// Branch new worktrees start from.
    #[serde(default = "default_base")]
    pub base_ref: String,
    /// Count Claude sessions you opened by hand in this crow's sandboxes
    /// against its memory (read inside each running sandbox every 10 s, see `usage`).
    #[serde(default = "yes")]
    pub count_external_sessions: bool,
    /// How many agent sandboxes the crow may have (1–8, default 1). When
    /// every one is full and a card waits, Crowmark makes the next one
    /// (`crow-<prefix>-<crow>-<n+1>`), up to this many.
    #[serde(default = "one")]
    pub max_sandboxes: u32,
    /// The slot tool's folder this project was imported from (read-only;
    /// importing it again is refused).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imported_from: Option<PathBuf>,
}

fn yes() -> bool { true }
fn one() -> u32 { 1 }

/// Admission model, per sandbox: a session is admitted only if the estimated
/// total stays within `limit_gb`, and never past `max_sessions`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Memory {
    #[serde(default = "d_total")]
    pub total_gb: f64,
    #[serde(default = "d_base")]
    pub base_gb: f64,
    #[serde(default = "d_session")]
    pub per_session_gb: f64,
    #[serde(default = "d_limit")]
    pub limit_gb: f64,
    #[serde(default = "d_max")]
    pub max_sessions: usize,
}

impl Default for Memory {
    fn default() -> Self {
        Memory { total_gb: d_total(), base_gb: d_base(), per_session_gb: d_session(), limit_gb: d_limit(), max_sessions: d_max() }
    }
}

/// Set by the Docker image only. Inside a container 0.0.0.0 reaches only the
/// container's own network; publish the port on 127.0.0.1 (compose.yaml does).
pub fn in_container() -> bool {
    std::env::var("CROWMARK_IN_CONTAINER").as_deref() == Ok("1")
}

fn validate_listen(listen: &str, container: bool) -> Result<(), String> {
    let addr: std::net::SocketAddr = listen.parse().map_err(|e| format!("listen {listen:?}: {e}"))?;
    if !addr.ip().is_loopback() && !container {
        return Err(format!("listen must be a loopback address (got {listen}); Crowmark runs code and has no remote login yet"));
    }
    Ok(())
}

fn default_listen() -> String { std::env::var("CROWMARK_LISTEN").unwrap_or_else(|_| "127.0.0.1:7878".into()) }
pub fn default_data_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("CROWMARK_DATA").filter(|d| !d.is_empty()) {
        return PathBuf::from(d);
    }
    // Where each OS keeps app data.
    if cfg!(windows) {
        if let Some(a) = std::env::var_os("APPDATA").filter(|a| !a.is_empty()) {
            return PathBuf::from(a).join("crowmark");
        }
    }
    if cfg!(target_os = "macos") {
        return home_dir().join("Library/Application Support/crowmark");
    }
    home_dir().join(".local/share/crowmark")
}
fn default_poll_ms() -> u64 { 2000 }
fn default_cap() -> String { "assisted".into() }
/// Empty: the project's `branch` in crow.toml, else the clone's branch.
fn default_base() -> String { String::new() }
fn default_mode() -> String { "assisted".into() }
fn default_plan_dollars() -> f64 { 1.0 }
fn default_plan_minutes() -> u64 { 15 }
fn default_budget() -> crate::model::Budget { crate::model::Budget::default() }
fn d_total() -> f64 { 4.0 }
fn d_base() -> f64 { 0.8 }
fn d_session() -> f64 { 0.6 }
fn d_limit() -> f64 { 3.4 }
fn d_max() -> usize { 5 }

impl Config {
    /// This server's own address, for clients on this machine: one that
    /// listens on every interface (the Docker image) is reached on loopback.
    pub fn local_url(&self) -> String {
        match self.listen.parse::<std::net::SocketAddr>() {
            Ok(a) if a.ip().is_unspecified() && a.is_ipv4() => format!("http://127.0.0.1:{}", a.port()),
            Ok(a) if a.ip().is_unspecified() => format!("http://[::1]:{}", a.port()),
            _ => format!("http://{}", self.listen),
        }
    }

    /// Load `path`; if it doesn't exist and `optional`, use the defaults (a
    /// board with no workspaces).
    pub fn load_or_default(path: &Path, optional: bool) -> Result<Config, String> {
        if optional && !path.exists() {
            let cfg: Config = toml::from_str("").map_err(|e| e.to_string())?;
            cfg.validate()?;
            return Ok(cfg);
        }
        Self::load(path)
    }

    pub fn load(path: &Path) -> Result<Config, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("reading {}: {e}", path.display()))?;
        let cfg: Config = toml::from_str(&text).map_err(|e| format!("parsing {}: {e}", path.display()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<(), String> {
        validate_listen(&self.listen, in_container())?;
        if mode_rank(&self.defaults.mode) == 255 {
            return Err("[defaults] mode must be manual, assisted or auto".into());
        }
        if !(0.0..=24.0 * 60.0).contains(&self.master.watch_minutes) {
            return Err("[master] watch_minutes: 0 (off) to 1440".into());
        }
        if self.poll_ms < 100 {
            return Err("poll_ms: at least 100".into());
        }
        if !(self.defaults.plan_dollars > 0.0 && self.defaults.plan_dollars <= 200.0) {
            return Err("[defaults] plan_dollars: more than 0, at most 200".into());
        }
        if self.defaults.plan_minutes == 0 || self.defaults.plan_minutes > 24 * 60 {
            return Err("[defaults] plan_minutes: 1 to 1440".into());
        }
        let m = &self.defaults.models;
        for (k, v) in [("plan", &m.plan), ("build", &m.build), ("sub", &m.sub), ("auto", &m.auto), ("review", &m.review)] {
            if !crate::model::is_model_id(v) {
                return Err(format!("[defaults.models] {k} {v:?} isn't a Claude model id"));
            }
        }
        if !crate::model::is_model_id(&self.master.model) {
            return Err(format!("[master] model {:?} isn't a Claude model id", self.master.model));
        }
        validate_workspaces(&self.workspaces)
    }
}

/// Ids unique and valid, mode caps known, memory leaves room, and no board
/// project mapped twice.
pub fn validate_workspaces(workspaces: &[Workspace]) -> Result<(), String> {
    {
        let mut seen = std::collections::HashSet::new();
        let mut board_projects = std::collections::HashSet::new();
        for w in workspaces {
            if !seen.insert(&w.id) {
                return Err(format!("workspace {:?} is defined twice", w.id));
            }
            if w.id.is_empty() || !w.id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
                return Err(format!("workspace id {:?}: use letters, digits, - and _ (it names the workspace in URLs and logs)", w.id));
            }
            if w.crow == 0 {
                return Err(format!("workspace {:?}: crow numbers start at 1", w.id));
            }
            if !(1..=MAX_SANDBOXES).contains(&w.max_sandboxes) {
                return Err(format!("workspace {:?}: max_sandboxes must be 1–{MAX_SANDBOXES}", w.id));
            }
            if !matches!(w.mode_cap.as_str(), "manual" | "assisted" | "auto") {
                return Err(format!("workspace {:?}: mode_cap must be manual, assisted or auto", w.id));
            }
            let m = &w.memory;
            if m.limit_gb > m.total_gb || m.base_gb + m.per_session_gb > m.limit_gb || m.max_sessions == 0 {
                return Err(format!("workspace {:?}: memory limits leave no room for one session", w.id));
            }
            for p in w.projects.keys() {
                if !board_projects.insert(p.clone()) {
                    return Err(format!("board project {p:?} is mapped to two workspaces"));
                }
            }
        }
    }
    Ok(())
}

/// The most agent sandboxes a crow may grow to.
pub const MAX_SANDBOXES: u32 = 8;

pub fn mode_rank(mode: &str) -> u8 {
    match mode { "manual" => 0, "assisted" => 1, "auto" => 2, _ => 255 }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OK: &str = r#"
data_dir = "/tmp/sy"

[[workspace]]
id = "personal-builds"
root = "/home/me/crowmark/personal"
mode_cap = "auto"
projects = { plyn-proj = "plyn" }

[[workspace]]
id = "work"
root = "/home/me/crowmark/work"
crow = 4
projects = { io = "api" }
"#;

    #[test]
    fn parses_and_routes() {
        let c: Config = toml::from_str(OK).unwrap();
        c.validate().unwrap();
        assert_eq!(c.listen, "127.0.0.1:7878");
        assert_eq!(c.workspaces[1].mode_cap, "assisted");
        assert_eq!(c.defaults.budget, crate::model::Budget::default(), "no budget unless you set one");
        assert!(!c.defaults.open_sessions_in_terminal, "sessions stay in the browser unless you say");
        let on: Config = toml::from_str("[defaults]\nopen_sessions_in_terminal = true\n").unwrap();
        assert!(on.defaults.open_sessions_in_terminal);
        let urls: Vec<String> = ["127.0.0.1:7878", "0.0.0.0:7878", "[::]:9", "[::1]:9"].iter()
            .map(|l| Config { listen: l.to_string(), ..c.clone() }.local_url()).collect();
        assert_eq!(urls, ["http://127.0.0.1:7878", "http://127.0.0.1:7878", "http://[::1]:9", "http://[::1]:9"]);
        let empty = Config::load_or_default(Path::new("/nonexistent/crowmark.toml"), true).unwrap();
        assert!(empty.workspaces.is_empty());
        assert!(Config::load_or_default(Path::new("/nonexistent/crowmark.toml"), false).is_err());
        assert_eq!(c.workspaces[1].projects["io"], "api");
        assert_eq!((c.master.model.as_str(), c.master.watch_minutes), ("claude-sonnet-5-5", 10.0));
        assert_eq!((c.workspaces[0].crow, c.workspaces[1].crow), (1, 4), "crow 1 unless you say");
        assert_eq!(c.workspaces[0].max_sandboxes, 1, "one sandbox per crow unless you say");
        let grow: Config = toml::from_str("[[workspace]]\nid = 'a'\nroot = '/p/a'\nmax_sandboxes = 3\n").unwrap();
        grow.validate().unwrap();
        assert_eq!(grow.workspaces[0].max_sandboxes, 3);
        assert_eq!(c.workspaces[0].root, PathBuf::from("/home/me/crowmark/personal"));
        // The older field names still read.
        let old: Config = toml::from_str("[[workspace]]\nid = 'a'\nslot_root = '/p/a'\nslot = 2\n").unwrap();
        assert_eq!((old.workspaces[0].root.to_str(), old.workspaces[0].crow), (Some("/p/a"), 2));
    }

    #[test]
    fn refuses_unsafe_or_ambiguous_config() {
        let bad = |from: &str, to: &str| {
            let c: Config = toml::from_str(&OK.replace(from, to)).unwrap();
            c.validate().unwrap_err()
        };
        assert!(validate_listen("0.0.0.0:7878", false).unwrap_err().contains("loopback"));
        assert!(validate_listen("0.0.0.0:7878", true).is_ok(), "the Docker image may bind all interfaces");
        assert!(validate_listen("127.0.0.1:7878", false).is_ok());
        assert!(bad("mode_cap = \"auto\"", "mode_cap = \"yolo\"").contains("mode_cap"));
        assert!(bad("io = \"api\"", "plyn-proj = \"x\"").contains("two workspaces"));
        assert!(bad("crow = 4", "crow = 4\nmemory = { limit_gb = 0.5 }").contains("memory"));
        assert!(bad("crow = 4", "crow = 0").contains("start at 1"));
        assert!(bad("crow = 4", "crow = 4\nmax_sandboxes = 0").contains("max_sandboxes"));
        assert!(bad("crow = 4", "crow = 4\nmax_sandboxes = 9").contains("max_sandboxes"));
        assert!(bad("data_dir", "[master]\nmodel = \"gpt-5\"\n[x]\ndata_dir").contains("master"));
    }
}
