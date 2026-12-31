//! crowmark: the board, the sandboxes and the dispatcher between them, in one process.
//! `serve` runs it; the other commands talk to the running server (same
//! actions as the UI), except `start` (Claude Code in a sandbox, in your
//! terminal), `doctor` and `service` (runs `serve` in the background at
//! login). `attach` puts your terminal on a card's live session.

use clap::{Parser, Subcommand};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crowmark::{app::App, auth, board, config::Config, server, service, slot, workspaces};

// Everything the CLI prints goes through these: text from the server (card
// titles, session ids, sandbox errors, diffs: much of it agent-written)
// can't move the cursor, retitle the window or write the clipboard. Line
// breaks and tabs stay; other control characters become spaces.
macro_rules! pln {
    ($($a:tt)*) => { println!("{}", crowmark::attach::client::printable_lines(&format!($($a)*))) };
}
macro_rules! epln {
    ($($a:tt)*) => { eprintln!("{}", crowmark::attach::client::printable_lines(&format!($($a)*))) };
}

#[derive(Parser)]
#[command(name = "crowmark", version, about = "A board of cards per project → plan → approve → Claude Code builds in Docker sandboxes → push.")]
struct Cli {
    /// Settings file (optional).
    #[arg(long, short, global = true, env = "CROWMARK_CONFIG", default_value = "crowmark.toml")]
    config: PathBuf,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run Crowmark (board, dispatcher, web UI).
    Serve {
        /// Import a folder of the slot tool (or its sandbox.toml) on the way:
        /// read only, made into a project of Crowmark's own. Repeatable;
        /// skipped if it's already imported.
        #[arg(long)]
        import: Vec<PathBuf>,
        /// Append output to this file instead (the Windows service uses it).
        #[arg(long)]
        log_file: Option<PathBuf>,
    },
    /// Run `crowmark serve` in the background from login, for you only (no admin rights).
    Service {
        #[command(subcommand)]
        op: ServiceOp,
    },
    /// Add a project: a git repo (its own folder and sandbox), a repo into a
    /// workspace (--to), another crow (--to ws --new-crow), or --import a
    /// folder of the slot tool.
    Add {
        /// Path to a git repository.
        repo: Option<PathBuf>,
        #[arg(long)]
        name: Option<String>,
        /// Add the repo to this existing workspace (every crow of its project) instead.
        #[arg(long = "to")]
        workspace: Option<String>,
        /// With --to and no repo: add another crow (its own clones and sandbox) to that project.
        #[arg(long, requires = "workspace", conflicts_with_all = ["repo", "import"])]
        new_crow: bool,
        /// Sandbox memory for a new project.
        #[arg(long)]
        memory: Option<String>,
        /// A folder of the slot tool (or its sandbox.toml) to import. Only read.
        #[arg(long, conflicts_with_all = ["repo", "workspace", "name", "memory"])]
        import: Option<PathBuf>,
    },
    /// Projects, sandboxes and cards in flight.
    Status,
    /// Update a workspace's clones from your repos (fast-forward).
    Pull { workspace: String },
    /// Push a card's branch to your repo.
    Push {
        card: String,
        /// Push even if the credential scan flags something.
        #[arg(long)]
        allow_secrets: bool,
    },
    /// A card's changes.
    Diff {
        card: String,
        /// Only the file names.
        #[arg(long)]
        stat: bool,
    },
    /// Open Claude Code in a sandbox in this terminal: a card's worktree (on
    /// its conversation, chosen as Reopen chooses it), or the workspace.
    Start {
        workspace: Option<String>,
        #[arg(long)]
        card: Option<String>,
        /// Which crow of the workspace's project (default: the workspace's own).
        #[arg(long, conflicts_with = "card")]
        crow: Option<u32>,
        /// Which agent sandbox of the crow (default 1, or the card's).
        #[arg(long)]
        agent: Option<u32>,
    },
    /// Your terminal on a card's live session (manual, or taken over): the
    /// same session the browser shows, typing included. Ctrl+] detaches.
    Attach {
        card: String,
        /// The server (default: CROWMARK_URL, else the listen address).
        #[arg(long)]
        url: Option<String>,
        /// Read the admin token from this file (default: CROWMARK_ADMIN_TOKEN,
        /// else admin.token in the data dir).
        #[arg(long)]
        token_file: Option<PathBuf>,
        /// Wait for Enter before exiting when the session ends (for a window
        /// Crowmark opened, which would otherwise close at once).
        #[arg(long, hide = true)]
        pause_at_end: bool,
    },
    /// Let a card's background builds use a tool Claude Code refused, e.g.
    /// 'Bash(npm install:*)' or 'WebFetch(domain:docs.rs)'. Journaled; git
    /// push and terraform stay denied. A card waiting on that refusal carries on.
    Allow {
        card: String,
        rule: String,
    },
    /// Change a workspace's settings (one added with `crowmark add` or the UI;
    /// crowmark.toml ones are changed there).
    Set {
        workspace: String,
        /// How many agent sandboxes its crow may grow to when every one is full (1–8).
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=8))]
        max_sandboxes: Option<u32>,
    },
    /// Stop a workspace's sandboxes. Its cards wait until you start it again.
    Stop { workspace: String },
    /// Let a stopped workspace's cards run again (its sandboxes start on use).
    StartSandbox { workspace: String },
    /// Check this machine: sbx, virtualization, git, the data dir, projects.
    Doctor,
    /// Validate the settings file and exit.
    Check,
    /// Print or rotate the admin token.
    Token {
        #[command(subcommand)]
        op: TokenOp,
    },
}

#[derive(Subcommand)]
enum ServiceOp {
    /// Start it now and at every login (again: updates it). Linux: systemd
    /// user unit; macOS: LaunchAgent; Windows: Task Scheduler.
    Install,
    /// Stop it and remove it.
    Uninstall,
    /// Is it installed and running, and where.
    Status,
}

#[derive(Subcommand)]
enum TokenOp {
    Show,
    /// Replace it; signs every browser out (restart the server to use it).
    Rotate,
}

fn die(msg: &str) -> ! {
    epln!("crowmark: {msg}");
    std::process::exit(2)
}

fn main() {
    let cli = Cli::parse();
    // First, so that even a bad settings file is reported there.
    if let Cmd::Serve { log_file: Some(f), .. } = &cli.cmd {
        service::redirect_output(f).unwrap_or_else(|e| die(&e));
    }
    let explicit = std::env::var_os("CROWMARK_CONFIG").is_some() || std::env::args().any(|a| a == "--config" || a == "-c" || a.starts_with("--config="));
    let cfg = Config::load_or_default(&cli.config, !explicit).unwrap_or_else(|e| die(&e));
    match cli.cmd {
        Cmd::Serve { import, .. } => serve(cfg, import),
        Cmd::Service { op } => {
            let r = match op {
                ServiceOp::Install => {
                    // The settings file in use, if any, goes with it (the service doesn't start in this folder).
                    let config = cli.config.exists().then(|| cli.config.clone());
                    service::install(&cfg, &service::Install { config })
                }
                ServiceOp::Uninstall => service::uninstall(&cfg),
                ServiceOp::Status => service::status(&cfg),
            };
            std::process::exit(r.unwrap_or_else(|e| die(&e)));
        }
        Cmd::Check => {
            pln!("ok: {} workspace(s) in {}, listening on {}, data in {}", cfg.workspaces.len(), cli.config.display(), cfg.listen, cfg.data_dir.display());
        }
        Cmd::Token { op } => {
            let rotate = matches!(op, TokenOp::Rotate);
            let tok = if rotate { auth::rotate_token(&cfg.data_dir, "admin") } else { auth::load_token(&cfg.data_dir, "admin") };
            pln!("{}", tok.unwrap_or_else(|e| die(&e)));
            if rotate {
                epln!("crowmark: rotated; restart the server to use it");
            }
        }
        Cmd::Add { repo, name, workspace, new_crow, memory, import } => {
            let abs = |p: PathBuf| std::path::absolute(&p).unwrap_or(p);
            if repo.is_none() && import.is_none() && !new_crow {
                die("give a repo path, --to <workspace> --new-crow, or --import <slot folder>");
            }
            let c = Client::new(&cfg);
            if let Some(i) = &import {
                // Said plainly rather than as a 409 after the fact.
                let (src, _) = crowmark::import::read_source(&abs(i.clone())).unwrap_or_else(|e| die(&e));
                let p = c.call("GET", "/api/cm/projects", None);
                if let Some(w) = p["workspaces"].as_array().into_iter().flatten().find(|w| w["imported_from"].as_str() == src.to_str()) {
                    die(&format!("{} is already imported, as workspace {}", src.display(), w["id"].as_str().unwrap_or("?")));
                }
            }
            let body = json!({"repo": repo.map(abs), "name": name, "workspace": workspace, "new_crow": new_crow, "memory": memory, "import": import.map(abs)});
            epln!("crowmark: adding (creating a sandbox can take a minute)…");
            let r = c.call("POST", "/api/cm/projects", Some(body));
            for l in r["log"].as_array().into_iter().flatten() {
                pln!("  {}", l.as_str().unwrap_or(""));
            }
            pln!("added workspace {}", r["workspace"].as_str().unwrap_or("?"));
            for l in added_report(&r) {
                pln!("{l}");
            }
        }
        Cmd::Status => status(&Client::new(&cfg)),
        Cmd::Pull { workspace } => {
            let r = Client::new(&cfg).call("POST", &format!("/api/cm/workspaces/{}/pull", enc(&workspace)), None);
            let mut failed = false;
            for x in r["results"].as_array().into_iter().flatten() {
                failed |= x["ok"] != true;
                pln!("{} {}: {}", if x["ok"] == true { "✓" } else { "✗" }, x["project"].as_str().unwrap_or(""), x["message"].as_str().unwrap_or(""));
            }
            if failed {
                std::process::exit(1);
            }
        }
        Cmd::Push { card, allow_secrets } => {
            let r = Client::new(&cfg).call("POST", &format!("/api/cm/tasks/{}/push", enc(&card)), Some(json!({"allow_secrets": allow_secrets})));
            let sha = r["sha"].as_str().unwrap_or("");
            pln!("pushed {} ({}) to {}", r["branch"].as_str().unwrap_or(""), &sha[..10.min(sha.len())], r["to"].as_str().unwrap_or(""));
        }
        Cmd::Diff { card, stat } => {
            let r = Client::new(&cfg).call("GET", &format!("/api/cm/tasks/{}/diff", enc(&card)), None);
            for s in r["secrets"].as_array().into_iter().flatten() {
                epln!("! possible credential: {} in {}:{}", s["kind"].as_str().unwrap_or(""), s["file"].as_str().unwrap_or("?"), s["line"]);
            }
            if stat {
                for f in r["files"].as_array().into_iter().flatten() {
                    pln!("{}", f.as_str().unwrap_or(""));
                }
            } else {
                print!("{}", crowmark::attach::client::printable_lines(r["diff"].as_str().unwrap_or("")));
            }
        }
        Cmd::Start { workspace, card, crow, agent } => start(&Client::new(&cfg), workspace, card, crow, agent),
        Cmd::Attach { card, url, token_file, pause_at_end } => {
            let base = url.unwrap_or_else(|| base_url(&cfg));
            safe_url(&base).unwrap_or_else(|e| die(&e));
            let token = match token_file {
                Some(f) => std::fs::read_to_string(&f).map(|s| s.trim().to_string()).ok().filter(|s| s.len() >= 16)
                    .unwrap_or_else(|| die(&format!("no admin token in {}", f.display()))),
                None => auth::load_token(&cfg.data_dir, "admin").unwrap_or_else(|e| die(&e)),
            };
            let o = crowmark::attach::client::Options { base: base.trim_end_matches('/').to_string(), token, card, pause_at_end };
            std::process::exit(crowmark::attach::client::run(&o));
        }
        Cmd::Allow { card, rule } => {
            let r = Client::new(&cfg).call("POST", &format!("/api/cm/tasks/{}/allow", enc(&card)), Some(json!({"rule": rule})));
            let rule = r["rule"].as_str().unwrap_or(&rule);
            if r["continued"] == true {
                pln!("allowed {rule} for {card}: its build carries on");
            } else {
                pln!("allowed {rule} for {card}'s next build runs");
            }
        }
        Cmd::Set { workspace, max_sandboxes } => {
            let Some(n) = max_sandboxes else { die("nothing to set: give --max-sandboxes N") };
            Client::new(&cfg).call("POST", &format!("/api/cm/workspaces/{}/max_sandboxes", enc(&workspace)), Some(json!({"max_sandboxes": n})));
            pln!("{workspace}: up to {n} agent sandbox{}", if n == 1 { "" } else { "es" });
        }
        Cmd::Stop { workspace } => {
            let r = Client::new(&cfg).call("POST", &format!("/api/cm/workspaces/{}/stop", enc(&workspace)), None);
            pln!("stopped {}", r["stopped"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ")).unwrap_or_default());
        }
        Cmd::StartSandbox { workspace } => {
            let r = Client::new(&cfg).call("POST", &format!("/api/cm/workspaces/{}/start", enc(&workspace)), None);
            pln!("{}", if r["released"] == true { format!("{workspace}: started; its cards carry on") } else { format!("{workspace} wasn't stopped") });
        }
        Cmd::Doctor => std::process::exit(doctor(&cfg)),
    }
}

/// After adding a project: the warnings, and the projects an import left out
/// (why, and how to add each later).
fn added_report(r: &Value) -> Vec<String> {
    let mut out: Vec<String> = r["warnings"].as_array().into_iter().flatten().map(|w| format!("warning: {}", w.as_str().unwrap_or(""))).collect();
    let skipped = r["skipped"].as_array().cloned().unwrap_or_default();
    if !skipped.is_empty() {
        out.push(format!("skipped {} project(s) that can't be cloned (not in the new workspace):", skipped.len()));
        for p in &skipped {
            out.push(format!("  · {}: {}", p["name"].as_str().unwrap_or("?"), p["reason"].as_str().unwrap_or("")));
            out.push(format!("    to add it: {}", p["fix"].as_str().unwrap_or("")));
        }
    }
    out
}

/// Path segment encoding for ids typed on the command line.
fn enc(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

/// The admin token goes to this URL: only over https, or plain http to this machine.
fn safe_url(u: &str) -> Result<(), String> {
    if u.starts_with("https://") {
        return Ok(());
    }
    let rest = u.strip_prefix("http://").ok_or_else(|| format!("CROWMARK_URL must start with http:// or https:// (got {u:?})"))?;
    let host = rest.split('/').next().unwrap_or("");
    let host = host.rsplit_once(':').map(|(h, p)| if p.chars().all(|c| c.is_ascii_digit()) { h } else { host }).unwrap_or(host);
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let local = host == "localhost" || host.parse::<std::net::IpAddr>().map(|ip| ip.is_loopback()).unwrap_or(false);
    if local { Ok(()) } else { Err(format!("CROWMARK_URL {u:?} would send your admin token unencrypted: use https://, or http:// to localhost")) }
}

#[cfg(test)]
mod url_tests {
    #[test]
    fn only_local_http() {
        for ok in ["http://127.0.0.1:7878", "http://localhost:7878/", "http://[::1]:7878", "https://crowmark.example.com"] { assert!(super::safe_url(ok).is_ok(), "{ok}"); }
        for bad in ["http://10.0.0.5:7878", "http://example.com", "ftp://x", "http://127.0.0.1.evil.com"] { assert!(super::safe_url(bad).is_err(), "{bad}"); }
    }
}

struct Client {
    base: String,
    token: String,
}

/// Where the CLI finds the server: CROWMARK_URL, else the listen address
/// (one on every interface, as in the Docker image, is reached on loopback).
fn base_url(cfg: &Config) -> String {
    if let Some(u) = std::env::var("CROWMARK_URL").ok().filter(|s| !s.is_empty()) {
        return u;
    }
    cfg.local_url()
}

impl Client {
    fn new(cfg: &Config) -> Client {
        let base = base_url(cfg);
        if let Err(e) = safe_url(&base) {
            die(&e);
        }
        let token = auth::load_token(&cfg.data_dir, "admin").unwrap_or_else(|e| die(&e));
        Client { base: base.trim_end_matches('/').to_string(), token }
    }

    fn call(&self, method: &str, path: &str, body: Option<Value>) -> Value {
        let req = ureq::request(method, &format!("{}{path}", self.base))
            .set("Authorization", &format!("Bearer {}", self.token))
            .set("X-Crowmark-Actor", "cli")
            .timeout(std::time::Duration::from_secs(900));
        let res = match body { Some(b) => req.send_json(b), None => req.call() };
        match res {
            Ok(r) => r.into_json().unwrap_or(Value::Null),
            Err(ureq::Error::Status(401, _)) => die(&format!("Crowmark at {} refused the admin token {}: is it this server's? (`crowmark token show` on the server prints it)",
                self.base, if auth::env_token("admin").is_some() { "from CROWMARK_ADMIN_TOKEN" } else { "in admin.token" })),
            Err(ureq::Error::Status(code, r)) => {
                let v: Value = r.into_json().unwrap_or(Value::Null);
                let detail = v["detail"].as_str().map(str::to_string).unwrap_or_else(|| format!("HTTP {code}"));
                for f in v["info"]["secrets"].as_array().into_iter().flatten() {
                    epln!("! {} in {}:{}", f["kind"].as_str().unwrap_or(""), f["file"].as_str().unwrap_or("?"), f["line"]);
                }
                die(&detail)
            }
            Err(e) => die(&format!("can't reach Crowmark at {} ({e}). Is `crowmark serve` running?", self.base)),
        }
    }
}

fn status(c: &Client) {
    let p = c.call("GET", "/api/cm/projects", None);
    let s = c.call("GET", "/api/cm/state", None);
    if p["workspaces"].as_array().map(|a| a.is_empty()).unwrap_or(true) {
        pln!("No projects yet: `crowmark add <repo>` (or Add project in the UI).");
    }
    for w in p["workspaces"].as_array().into_iter().flatten() {
        pln!("{}  (crow {}, cap {}, {}){}", w["id"].as_str().unwrap_or(""), w["crow"], w["mode_cap"].as_str().unwrap_or(""), w["root"].as_str().unwrap_or(""),
            if w["held"] == true { "  sandbox stopped: `crowmark start-sandbox` to continue" } else { "" });
        if w["max_sandboxes"].as_u64().unwrap_or(1) > 1 || w["growing"] == true {
            pln!("  up to {} agent sandboxes{}", w["max_sandboxes"], if w["growing"] == true { " (making another…)" } else { "" });
        }
        for a in w["agents"].as_array().into_iter().flatten() {
            let usage = match (a["cpu_pct"].as_f64(), a["mem_used_gb"].as_f64(), a["mem_total_gb"].as_f64()) {
                (Some(c), Some(u), Some(t)) => format!(", cpu {c:.0}%, mem {u:.1}/{t:.1} GB"),
                _ => String::new(),
            };
            pln!("  sandbox {:<24} {:<10} {} of ours, {} others{usage}{}", a["sandbox"].as_str().unwrap_or(""), a["status"].as_str().unwrap_or(""), a["running"], a["external"],
                if a["auto"] == true { " (made by Crowmark)" } else { "" });
            for x in a["sessions"].as_array().into_iter().flatten() {
                let what = match (x["task"].as_str(), x["title"].as_str()) {
                    (Some(id), Some(t)) => format!("{id} {t}"),
                    _ => String::new(),
                };
                pln!("    {:<12} {:<10} {}{}", x["kind"].as_str().unwrap_or(""), x["stage"].as_str().unwrap_or(""), what,
                    x["folder"].as_str().map(|f| format!("  in {f}")).unwrap_or_default());
            }
        }
        for r in w["projects"].as_array().into_iter().flatten() {
            pln!("  project {:<24} on {} (cards start from {})", r["name"].as_str().unwrap_or(""), r["branch"].as_str().unwrap_or("?"), r["base"].as_str().unwrap_or("?"));
        }
    }
    if s["paused"] == true {
        pln!("\nDispatch is paused.");
    }
    let tasks: Vec<&Value> = s["tasks"].as_array().into_iter().flatten().filter(|t| !matches!(t["status"].as_str(), Some("done" | "failed" | "cancelled"))).collect();
    if !tasks.is_empty() {
        pln!("\nCards:");
        for t in tasks {
            pln!("  {:<14} {:<18} {}{}", t["id"].as_str().unwrap_or(""), t["status"].as_str().unwrap_or(""), t["title"].as_str().unwrap_or(""),
                t["waiting"].as_str().map(|w| format!("  — {w}")).unwrap_or_default());
        }
    }
}

fn start(c: &Client, workspace: Option<String>, card: Option<String>, crow: Option<u32>, agent: Option<u32>) {
    let p = c.call("GET", "/api/cm/projects", None);
    let (ws_id, tree, card_sandbox, card_project) = match &card {
        Some(id) => {
            let t = c.call("GET", &format!("/api/cm/tasks/{}", enc(id)), None);
            let tree = t["tree"].as_str().map(str::to_string).unwrap_or_else(|| die("that card has no worktree yet (it's planned first)"));
            (t["workspace"].as_str().map(str::to_string).unwrap_or_else(|| die("that card has no workspace")), Some(tree), t["sandbox"].as_str().map(str::to_string),
             t["slot_project"].as_str().map(str::to_string))
        }
        None => (workspace.clone().unwrap_or_else(|| die("which workspace? (see `crowmark status`)")), None, None, None),
    };
    let all: Vec<&Value> = p["workspaces"].as_array().into_iter().flatten().collect();
    let mut w = *all.iter().find(|w| w["id"] == ws_id.as_str()).unwrap_or_else(|| die(&format!("no workspace {ws_id}")));
    if let Some(n) = crow {
        // Another crow of the same project.
        let root = w["root"].clone();
        w = *all.iter().find(|x| x["root"] == root && x["crow"] == n).unwrap_or_else(|| die(&format!("{ws_id}'s project has no crow {n} (see `crowmark status`)")));
    }
    let root = PathBuf::from(w["root"].as_str().unwrap_or(""));
    let crow_n = w["crow"].as_u64().unwrap_or(1) as u32;
    let sc = slot::config::SlotConfig::load(&root).unwrap_or_else(|e| die(&e));
    let sandbox = match agent {
        Some(n) => slot::paths::sandbox_name(&sc.prefix, crow_n, n),
        None => card_sandbox.unwrap_or_else(|| slot::paths::sandbox_name(&sc.prefix, crow_n, 1)),
    };
    let dir = slot::paths::crow_dir(&root, crow_n);
    std::env::set_current_dir(&dir).unwrap_or_else(|e| die(&format!("{}: {e}", dir.display())));
    let Some(id) = card else {
        epln!("crowmark: opening {sandbox}");
        // Agents don't push; Crowmark does.
        std::process::exit(slot::sbx::run_interactive(&sandbox, &["--disallowedTools".to_string(), "Bash(git push:*)".to_string()]));
    };
    let t = tree.unwrap_or_default();
    // The card's conversation, chosen as Reopen chooses it (resumed by id,
    // a headless one forked, a fresh briefed session if it's gone).
    let s = c.call("POST", &format!("/api/cm/tasks/{}/session", enc(&id)), Some(json!({"sandbox": agent.map(|_| sandbox.clone())})));
    let claude: Vec<String> = s["claude"].as_array().into_iter().flatten().filter_map(|a| a.as_str().map(str::to_string)).collect();
    let subdir = s["subdir"].as_str().map(str::to_string).unwrap_or_else(|| format!("trees/{}", slot::paths::sanitize_ref(&t)));
    let sandbox = s["sandbox"].as_str().map(str::to_string).unwrap_or(sandbox);
    epln!("crowmark: opening {sandbox} in {subdir}{}", s["session_id"].as_str().map(|x| format!(", conversation {x}")).unwrap_or_default());
    // Crowmark made this worktree (and its clone): don't open on Claude Code's trust dialog.
    if let Err(e) = slot::trust::trust(&sandbox, &slot::trust::card_dirs(&t, card_project.as_deref())) {
        epln!("crowmark: couldn't mark the worktree trusted in Claude Code ({e}); it may ask you to trust it");
    }
    let banner = s["notice"].as_str().map(|n| format!("Crowmark: {n}"));
    let argv = slot::sbx::subdir_argv(&sandbox, &subdir, &claude, None, banner.as_deref());
    let code = std::process::Command::new(&argv[0]).args(&argv[1..]).status().map(|s| s.code().unwrap_or(1)).unwrap_or(127);
    std::process::exit(code);
}

fn doctor(cfg: &Config) -> i32 {
    let mut bad = 0;
    let mut check = |ok: bool, what: &str, fix: &str| {
        if ok {
            pln!("✓ {what}");
        } else {
            bad += 1;
            pln!("✗ {what}\n    {fix}");
        }
    };
    let sbx_bin = slot::sbx::bin();
    let available = slot::sbx::ensure_available();
    check(available.is_ok(), &format!("sbx ({sbx_bin})"), available.as_ref().err().map(String::as_str).unwrap_or(""));
    if available.is_ok() {
        // Updated sbx, daemon not restarted: every sandbox command fails until it is.
        let daemon = slot::sbx::daemon_check();
        check(daemon.is_none(), "sbx daemon is the same version as sbx", daemon.as_deref().unwrap_or(""));
    }
    let kvm = slot::sbx::ensure_kvm();
    check(kvm.is_ok(), slot::sbx::virtualization_label(), kvm.as_ref().err().map(String::as_str).unwrap_or(""));
    check(slot::git::available(), "git", "install git");
    let writable = std::fs::create_dir_all(&cfg.data_dir).is_ok() && can_write(&cfg.data_dir);
    check(writable, &format!("data dir {}", cfg.data_dir.display()), "make it writable, or set data_dir in crowmark.toml");
    let mut list = cfg.workspaces.clone();
    let from_toml: Vec<String> = list.iter().map(|w| w.id.clone()).collect();
    list.extend(workspaces::load_registry(&cfg.data_dir).unwrap_or_default().into_iter().filter(|w| !from_toml.contains(&w.id)));
    let names: Vec<String> = slot::sbx::list().into_iter().filter_map(|s| s.get("sandbox").cloned()).collect();
    for w in &list {
        let root = workspaces::project_root_of(&w.root);
        match workspaces::load_project(&root) {
            Err(e) => check(false, &format!("{}: crow.toml", w.id), &e),
            Ok(sc) => {
                let agent1 = slot::paths::sandbox_name(&sc.prefix, w.crow, 1);
                check(names.contains(&agent1), &format!("{}: sandbox {agent1}", w.id), "it doesn't exist: add the project again (or remove crow-N and add the crow again)");
                for p in &sc.projects {
                    let clone = slot::ops::repo(&root, w.crow, &p.name);
                    check(slot::git::is_git_repo(&clone), &format!("{}: clone of {}", w.id, p.name), &format!("missing {}", clone.display()));
                    check(slot::git::is_git_repo(&p.path), &format!("{}: your repo {}", w.id, p.path.display()), "pull and push use it: check the path in crow.toml");
                }
            }
        }
    }
    if list.is_empty() {
        pln!("· no projects yet: `crowmark add <repo>` once the server runs");
        if let Some(f) = std::env::current_dir().ok().and_then(|d| slot::paths::find_slot_folder(&d)) {
            pln!("· {} is a folder of the slot tool: `crowmark add --import {}` to make a project of it", f.display(), f.display());
        }
    }
    if bad == 0 { 0 } else { 1 }
}

fn can_write(dir: &Path) -> bool {
    let p = dir.join(".doctor-write-test");
    let ok = std::fs::write(&p, b"ok").is_ok();
    let _ = std::fs::remove_file(&p);
    ok
}

#[tokio::main]
async fn serve(mut cfg: Config, imports: Vec<PathBuf>) {
    let listen = cfg.listen.clone();
    std::fs::create_dir_all(&cfg.data_dir).unwrap_or_else(|e| die(&format!("{}: {e}", cfg.data_dir.display())));
    // Token, journal, board and registry are yours alone (SECURITY.md).
    crowmark::private::tighten_dir(&cfg.data_dir).unwrap_or_else(|e| die(&e));
    let tokens = Arc::new(auth::Tokens::load(&cfg.data_dir).unwrap_or_else(|e| die(&e)));
    let store = board::store::Store::open(&cfg.data_dir.join("board.db")).unwrap_or_else(|e| die(&e.to_string()));

    // Workspaces: crowmark.toml, then ones added before (workspaces.json).
    // --import adds one below, once the server is set up.
    for w in cfg.workspaces.iter_mut() {
        w.root = workspaces::project_root_of(&w.root);
    }
    let mut list = cfg.workspaces.clone();
    for w in workspaces::load_registry(&cfg.data_dir).unwrap_or_else(|e| die(&e)) {
        if !list.iter().any(|x| x.id == w.id) {
            list.push(w);
        }
    }
    if imports.is_empty() && list.is_empty() {
        if let Some(f) = std::env::current_dir().ok().and_then(|d| slot::paths::find_slot_folder(&d)) {
            epln!("crowmark: {} is a folder of the slot tool. Crowmark doesn't use it as it is: import it (read only) with `crowmark serve --import {}`, or Add project → Import from slot",
                f.display(), f.display());
        }
    }
    for line in workspaces::map_projects(&mut list, &store).unwrap_or_else(|e| die(&e)) {
        epln!("crowmark: {line}");
    }
    let from_toml: Vec<String> = cfg.workspaces.iter().map(|w| w.id.clone()).collect();
    let registry: Vec<_> = list.iter().filter(|w| !from_toml.contains(&w.id)).cloned().collect();
    workspaces::save_registry(&cfg.data_dir, &registry).unwrap_or_else(|e| die(&e));

    let board = Arc::new(board::Board::new(store));
    let app = App::new(cfg, board.clone(), list).unwrap_or_else(|e| die(&e));
    // Before listening: once it answers, the import is done.
    for i in &imports {
        let i = std::path::absolute(i).unwrap_or_else(|_| i.clone());
        if let Some(id) = app.imported_as(&i) {
            epln!("crowmark: {} is already imported, as workspace {id:?}", i.display());
            continue;
        }
        epln!("crowmark: importing {} (creating a sandbox can take a minute)…", i.display());
        let req = crowmark::projects::AddProject { import: Some(i.clone()), ..Default::default() };
        match app.add_project(req, "cli").await {
            Ok(r) => {
                for l in r["log"].as_array().into_iter().flatten() {
                    epln!("crowmark: {}", l.as_str().unwrap_or(""));
                }
                epln!("crowmark: imported {} as workspace {:?}", i.display(), r["workspace"].as_str().unwrap_or("?"));
                for l in added_report(&r) {
                    epln!("crowmark: {l}");
                }
            }
            Err(e) => die(&format!("import {}: {}", i.display(), e.message())),
        }
    }
    let listener = tokio::net::TcpListener::bind(&listen).await.unwrap_or_else(|e| die(&format!("bind {listen}: {e}")));
    epln!("crowmark: listening on http://{listen}  (sign in with `crowmark token show`)");
    app.refresh_agents(true).await;
    tokio::spawn(app.clone().run_loop());
    tokio::spawn(app.clone().master_loop());
    let terms = app.term.clone();
    let router = server::router(tokens, board, app);
    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .unwrap_or_else(|e| die(&e.to_string()));
    // Sessions end with Crowmark: close them properly (Claude Code saves its session).
    terms.stop_all().await;
    // Don't wait for headless runs still going in worker threads (that could
    // be hours): the next start stops them inside the sandbox and requeues.
    std::process::exit(0);
}

/// Ctrl+C anywhere; also SIGTERM on Unix (docker stop, systemd).
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("signal");
        tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = term.recv() => {} }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
}
