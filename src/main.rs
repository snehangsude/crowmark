//! crowmark: the board, the sandboxes and the dispatcher between them, in one process.
//! `serve` runs it; the other commands talk to the running server (same
//! actions as the UI), except `start` (attaches your terminal), `doctor` and
//! `service` (runs `serve` in the background at login).

use clap::{Parser, Subcommand};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crowmark::{app::App, auth, board, config::Config, server, service, slot, workspaces};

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
    /// Run Crowmark (board, dispatcher, web UI). Run it in an existing slot
    /// folder (or pass --sandbox) to use that sandbox.toml as it is.
    Serve {
        /// An existing slot folder or its sandbox.toml. Repeatable.
        #[arg(long)]
        sandbox: Vec<PathBuf>,
        /// Which slot of it (default: its lowest).
        #[arg(long)]
        slot: Option<u32>,
        /// Append output to this file instead (the Windows service uses it).
        #[arg(long)]
        log_file: Option<PathBuf>,
    },
    /// Run `crowmark serve` in the background from login, for you only (no admin rights).
    Service {
        #[command(subcommand)]
        op: ServiceOp,
    },
    /// Add a project: a git repo (creates its sandbox), or --sandbox for an existing slot folder.
    Add {
        /// Path to a git repository.
        repo: Option<PathBuf>,
        #[arg(long)]
        name: Option<String>,
        /// Add the repo to this existing workspace (same sandbox) instead.
        #[arg(long = "to")]
        workspace: Option<String>,
        /// Sandbox memory for a new project.
        #[arg(long)]
        memory: Option<String>,
        /// An existing slot folder or sandbox.toml.
        #[arg(long)]
        sandbox: Option<PathBuf>,
        #[arg(long)]
        slot: Option<u32>,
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
    /// Open Claude Code in a sandbox in this terminal: a card's worktree, or the workspace.
    Start {
        workspace: Option<String>,
        #[arg(long)]
        card: Option<String>,
        /// Which agent sandbox of the slot (default 1, or the card's).
        #[arg(long)]
        agent: Option<u32>,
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
    Install {
        /// An existing slot folder or its sandbox.toml, as for serve. Repeatable.
        #[arg(long)]
        sandbox: Vec<PathBuf>,
        /// Which slot of it, as for serve.
        #[arg(long)]
        slot: Option<u32>,
    },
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
    eprintln!("crowmark: {msg}");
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
        Cmd::Serve { sandbox, slot: slot_n, .. } => serve(cfg, sandbox, slot_n),
        Cmd::Service { op } => {
            let r = match op {
                ServiceOp::Install { sandbox, slot } => {
                    // The settings file in use, if any, goes with it (the service doesn't start in this folder).
                    let config = cli.config.exists().then(|| cli.config.clone());
                    service::install(&cfg, &service::Install { config, sandboxes: sandbox, slot })
                }
                ServiceOp::Uninstall => service::uninstall(&cfg),
                ServiceOp::Status => service::status(&cfg),
            };
            std::process::exit(r.unwrap_or_else(|e| die(&e)));
        }
        Cmd::Check => {
            println!("ok: {} workspace(s) in {}, listening on {}, data in {}", cfg.workspaces.len(), cli.config.display(), cfg.listen, cfg.data_dir.display());
        }
        Cmd::Token { op } => {
            let rotate = matches!(op, TokenOp::Rotate);
            let tok = if rotate { auth::rotate_token(&cfg.data_dir, "admin") } else { auth::load_token(&cfg.data_dir, "admin") };
            println!("{}", tok.unwrap_or_else(|e| die(&e)));
            if rotate {
                eprintln!("crowmark: rotated; restart the server to use it");
            }
        }
        Cmd::Add { repo, name, workspace, memory, sandbox, slot } => {
            let abs = |p: PathBuf| std::path::absolute(&p).unwrap_or(p);
            let body = json!({"repo": repo.map(abs), "name": name, "workspace": workspace, "memory": memory, "sandbox": sandbox.map(abs), "slot": slot});
            if body["repo"].is_null() && body["sandbox"].is_null() {
                die("give a repo path, or --sandbox <slot folder>");
            }
            eprintln!("crowmark: adding (creating a sandbox can take a minute)…");
            let r = Client::new(&cfg).call("POST", "/api/cm/projects", Some(body));
            for l in r["log"].as_array().into_iter().flatten() {
                println!("  {}", l.as_str().unwrap_or(""));
            }
            println!("added workspace {}", r["workspace"].as_str().unwrap_or("?"));
        }
        Cmd::Status => status(&Client::new(&cfg)),
        Cmd::Pull { workspace } => {
            let r = Client::new(&cfg).call("POST", &format!("/api/cm/workspaces/{}/pull", enc(&workspace)), None);
            let mut failed = false;
            for x in r["results"].as_array().into_iter().flatten() {
                failed |= x["ok"] != true;
                println!("{} {}: {}", if x["ok"] == true { "✓" } else { "✗" }, x["project"].as_str().unwrap_or(""), x["message"].as_str().unwrap_or(""));
            }
            if failed {
                std::process::exit(1);
            }
        }
        Cmd::Push { card, allow_secrets } => {
            let r = Client::new(&cfg).call("POST", &format!("/api/cm/tasks/{}/push", enc(&card)), Some(json!({"allow_secrets": allow_secrets})));
            let sha = r["sha"].as_str().unwrap_or("");
            println!("pushed {} ({}) to {}", r["branch"].as_str().unwrap_or(""), &sha[..10.min(sha.len())], r["to"].as_str().unwrap_or(""));
        }
        Cmd::Diff { card, stat } => {
            let r = Client::new(&cfg).call("GET", &format!("/api/cm/tasks/{}/diff", enc(&card)), None);
            for s in r["secrets"].as_array().into_iter().flatten() {
                eprintln!("! possible credential: {} in {}:{}", s["kind"].as_str().unwrap_or(""), s["file"].as_str().unwrap_or("?"), s["line"]);
            }
            if stat {
                for f in r["files"].as_array().into_iter().flatten() {
                    println!("{}", f.as_str().unwrap_or(""));
                }
            } else {
                print!("{}", r["diff"].as_str().unwrap_or(""));
            }
        }
        Cmd::Start { workspace, card, agent } => start(&Client::new(&cfg), workspace, card, agent),
        Cmd::Stop { workspace } => {
            let r = Client::new(&cfg).call("POST", &format!("/api/cm/workspaces/{}/stop", enc(&workspace)), None);
            println!("stopped {}", r["stopped"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ")).unwrap_or_default());
        }
        Cmd::StartSandbox { workspace } => {
            let r = Client::new(&cfg).call("POST", &format!("/api/cm/workspaces/{}/start", enc(&workspace)), None);
            println!("{}", if r["released"] == true { format!("{workspace}: started; its cards carry on") } else { format!("{workspace} wasn't stopped") });
        }
        Cmd::Doctor => std::process::exit(doctor(&cfg)),
    }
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

impl Client {
    fn new(cfg: &Config) -> Client {
        let base = std::env::var("CROWMARK_URL").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| format!("http://{}", cfg.listen));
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
            Err(ureq::Error::Status(code, r)) => {
                let v: Value = r.into_json().unwrap_or(Value::Null);
                let detail = v["detail"].as_str().map(str::to_string).unwrap_or_else(|| format!("HTTP {code}"));
                for f in v["info"]["secrets"].as_array().into_iter().flatten() {
                    eprintln!("! {} in {}:{}", f["kind"].as_str().unwrap_or(""), f["file"].as_str().unwrap_or("?"), f["line"]);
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
        println!("No projects yet: `crowmark add <repo>` (or Add project in the UI).");
    }
    for w in p["workspaces"].as_array().into_iter().flatten() {
        println!("{}  (slot {}, cap {}, {}){}", w["id"].as_str().unwrap_or(""), w["slot"], w["mode_cap"].as_str().unwrap_or(""), w["slot_root"].as_str().unwrap_or(""),
            if w["held"] == true { "  sandbox stopped: `crowmark start-sandbox` to continue" } else { "" });
        for a in w["agents"].as_array().into_iter().flatten() {
            println!("  sandbox {:<24} {:<10} {} of ours, {} others", a["sandbox"].as_str().unwrap_or(""), a["status"].as_str().unwrap_or(""), a["running"], a["external"]);
        }
        for r in w["projects"].as_array().into_iter().flatten() {
            println!("  project {:<24} on {} (cards start from {})", r["name"].as_str().unwrap_or(""), r["branch"].as_str().unwrap_or("?"), r["base"].as_str().unwrap_or("?"));
        }
    }
    if s["paused"] == true {
        println!("\nDispatch is paused.");
    }
    let tasks: Vec<&Value> = s["tasks"].as_array().into_iter().flatten().filter(|t| !matches!(t["status"].as_str(), Some("done" | "failed" | "cancelled"))).collect();
    if !tasks.is_empty() {
        println!("\nCards:");
        for t in tasks {
            println!("  {:<14} {:<18} {}{}", t["id"].as_str().unwrap_or(""), t["status"].as_str().unwrap_or(""), t["title"].as_str().unwrap_or(""),
                t["waiting"].as_str().map(|w| format!("  — {w}")).unwrap_or_default());
        }
    }
}

fn start(c: &Client, workspace: Option<String>, card: Option<String>, agent: Option<u32>) {
    let p = c.call("GET", "/api/cm/projects", None);
    let (ws_id, tree, card_sandbox) = match &card {
        Some(id) => {
            let t = c.call("GET", &format!("/api/cm/tasks/{}", enc(id)), None);
            let tree = t["tree"].as_str().map(str::to_string).unwrap_or_else(|| die("that card has no worktree yet (it's planned first)"));
            (t["workspace"].as_str().map(str::to_string).unwrap_or_else(|| die("that card has no workspace")), Some(tree), t["sandbox"].as_str().map(str::to_string))
        }
        None => (workspace.clone().unwrap_or_else(|| die("which workspace? (see `crowmark status`)")), None, None),
    };
    let w = p["workspaces"].as_array().into_iter().flatten().find(|w| w["id"] == ws_id.as_str()).unwrap_or_else(|| die(&format!("no workspace {ws_id}")));
    let root = PathBuf::from(w["slot_root"].as_str().unwrap_or(""));
    let slot_n = w["slot"].as_u64().unwrap_or(1) as u32;
    let sc = slot::config::SlotConfig::load(&root).unwrap_or_else(|e| die(&e));
    let sandbox = match agent {
        Some(n) => slot::paths::sandbox_name(&sc.prefix, slot_n, n),
        None => card_sandbox.unwrap_or_else(|| slot::paths::sandbox_name(&sc.prefix, slot_n, 1)),
    };
    let dir = slot::paths::slot_dir(&root, slot_n);
    std::env::set_current_dir(&dir).unwrap_or_else(|e| die(&format!("{}: {e}", dir.display())));
    eprintln!("crowmark: opening {sandbox}{}", tree.as_ref().map(|t| format!(" in trees/{t}")).unwrap_or_default());
    // Agents don't push; Crowmark does.
    let no_push = vec!["--disallowedTools".to_string(), "Bash(git push:*)".to_string()];
    let code = match tree {
        Some(t) => slot::sbx::run_in_subdir(&sandbox, &format!("trees/{}", slot::paths::sanitize_ref(&t)), &no_push),
        None => slot::sbx::run_interactive(&sandbox, &no_push),
    };
    std::process::exit(code);
}

fn doctor(cfg: &Config) -> i32 {
    let mut bad = 0;
    let mut check = |ok: bool, what: &str, fix: &str| {
        if ok {
            println!("✓ {what}");
        } else {
            bad += 1;
            println!("✗ {what}\n    {fix}");
        }
    };
    let sbx_bin = slot::sbx::bin();
    check(slot::sbx::ensure_available().is_ok(), &format!("sbx ({sbx_bin})"), slot::sbx::install_hint());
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
        let root = workspaces::slot_root_of(&w.slot_root);
        match slot::config::SlotConfig::load(&root) {
            Err(e) => check(false, &format!("{}: sandbox.toml", w.id), &e),
            Ok(sc) => {
                let agent1 = slot::paths::sandbox_name(&sc.prefix, w.slot, 1);
                check(names.contains(&agent1), &format!("{}: sandbox {agent1}", w.id), "it doesn't exist: re-add the project, or create it with the slot tool");
                for p in &sc.projects {
                    let clone = slot::ops::repo(&root, w.slot, &p.name);
                    check(slot::git::is_git_repo(&clone), &format!("{}: clone of {}", w.id, p.name), &format!("missing {}", clone.display()));
                    check(slot::git::is_git_repo(&p.path), &format!("{}: your repo {}", w.id, p.path.display()), "pull and push use it: check the path in sandbox.toml");
                }
            }
        }
    }
    if list.is_empty() {
        println!("· no projects yet: `crowmark add <repo>` once the server runs");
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
async fn serve(mut cfg: Config, sandboxes: Vec<PathBuf>, slot_n: Option<u32>) {
    let listen = cfg.listen.clone();
    std::fs::create_dir_all(&cfg.data_dir).unwrap_or_else(|e| die(&format!("{}: {e}", cfg.data_dir.display())));
    let tokens = Arc::new(auth::Tokens::load(&cfg.data_dir).unwrap_or_else(|e| die(&e)));
    let store = board::store::Store::open(&cfg.data_dir.join("board.db")).unwrap_or_else(|e| die(&e.to_string()));

    // Workspaces: crowmark.toml, then ones added before (workspaces.json), then
    // --sandbox (or the slot folder we're started in). New ones are remembered.
    for w in cfg.workspaces.iter_mut() {
        w.slot_root = workspaces::slot_root_of(&w.slot_root);
    }
    let mut list = cfg.workspaces.clone();
    for w in workspaces::load_registry(&cfg.data_dir).unwrap_or_else(|e| die(&e)) {
        if !list.iter().any(|x| x.id == w.id) {
            list.push(w);
        }
    }
    let mut sources = sandboxes;
    if sources.is_empty() && list.is_empty() {
        if let Some(root) = std::env::current_dir().ok().and_then(|d| slot::paths::find_project_root(&d).ok()) {
            sources.push(root);
        }
    }
    for s in &sources {
        // Already have a slot in this folder and none was named: keep using it
        // (a restart mustn't make a new slot each time).
        if slot_n.is_none() {
            if let Some(w) = workspaces::for_root(&list, s) {
                eprintln!("crowmark: {} is workspace {:?} (slot {})", workspaces::slot_root_of(s).display(), w.id, w.slot);
                continue;
            }
        }
        let ws = workspaces::from_sandbox(s, slot_n).unwrap_or_else(|e| die(&e));
        let same = list.iter().find(|w| w.slot_root.canonicalize().ok().as_deref() == Some(ws.slot_root.as_path()) && w.slot == ws.slot);
        if let Some(w) = same {
            eprintln!("crowmark: {} is already workspace {:?}", ws.slot_root.join("sandbox.toml").display(), w.id);
            continue;
        }
        if list.iter().any(|w| w.id == ws.id) {
            die(&format!("workspace {:?} is already defined", ws.id));
        }
        let sd = slot::paths::slot_dir(&ws.slot_root, ws.slot);
        if !sd.exists() {
            // A slot that doesn't exist yet: make it (clones, secrets, hooks, sandbox).
            eprintln!("crowmark: slot {} doesn't exist yet in {}: creating it", ws.slot, ws.slot_root.display());
            let sc = slot::config::SlotConfig::load(&ws.slot_root).unwrap_or_else(|e| die(&e));
            if let Err(e) = slot::ops::create_slot(&ws.slot_root, &sc, ws.slot, &mut |l| eprintln!("crowmark: {l}")) {
                let _ = std::fs::remove_dir_all(&sd);
                die(&format!("couldn't create slot {}: {e}", ws.slot));
            }
        }
        eprintln!("crowmark: using {} as workspace {:?} (slot {})", ws.slot_root.join("sandbox.toml").display(), ws.id, ws.slot);
        list.push(ws);
    }
    for line in workspaces::map_projects(&mut list, &store).unwrap_or_else(|e| die(&e)) {
        eprintln!("crowmark: {line}");
    }
    let from_toml: Vec<String> = cfg.workspaces.iter().map(|w| w.id.clone()).collect();
    let registry: Vec<_> = list.iter().filter(|w| !from_toml.contains(&w.id)).cloned().collect();
    workspaces::save_registry(&cfg.data_dir, &registry).unwrap_or_else(|e| die(&e));

    let board = Arc::new(board::Board::new(store));
    let app = App::new(cfg, board.clone(), list).unwrap_or_else(|e| die(&e));
    let listener = tokio::net::TcpListener::bind(&listen).await.unwrap_or_else(|e| die(&format!("bind {listen}: {e}")));
    eprintln!("crowmark: listening on http://{listen}  (sign in with `crowmark token show`)");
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
