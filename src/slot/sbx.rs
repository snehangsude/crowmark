//! Docker Sandboxes (`sbx`) CLI wrapper.
//! `CROWMARK_SBX` overrides the binary (tests use a fake).

use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Stdio};


pub fn bin() -> String {
    std::env::var("CROWMARK_SBX").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "sbx".into())
}

fn cmd() -> Command {
    let mut c = Command::new(bin());
    c.stdin(Stdio::null());
    c
}

fn output(args: &[&str]) -> Option<std::process::Output> {
    cmd().args(args).output().ok()
}

pub fn on_path(prog: &str) -> bool {
    // Windows finds `sbx` as sbx.exe (or .cmd/.bat).
    let exts: &[&str] = if cfg!(windows) { &["", ".exe", ".cmd", ".bat"] } else { &[""] };
    let is_file = |p: &Path| exts.iter().any(|e| { let mut s = p.as_os_str().to_owned(); s.push(e); Path::new(&s).is_file() });
    if prog.contains('/') || prog.contains('\\') {
        return is_file(Path::new(prog));
    }
    std::env::var_os("PATH").map(|p| std::env::split_paths(&p).any(|d| is_file(&d.join(prog)))).unwrap_or(false)
}

pub fn install_hint() -> &'static str {
    if cfg!(target_os = "macos") {
        "Install sbx (macOS 14+ on Apple silicon): https://docs.docker.com/sandboxes-cli/install/\n  then: sbx login\n\n(Docker Desktop is not required.)"
    } else if cfg!(windows) {
        "Install sbx (Windows 11, x64, with the Windows Hypervisor Platform feature on): https://docs.docker.com/sandboxes-cli/install/\n  then: sbx login\n\n(Docker Desktop is not required.)"
    } else {
        "Install on Ubuntu/Debian:\n  curl -fsSL https://get.docker.com | sudo REPO_ONLY=1 sh\n  sudo apt-get install docker-sbx\n  sbx login\n\n(Docker Desktop is NOT required on Linux — sbx uses KVM directly.)"
    }
}

/// What sbx needs from this machine to run microVMs, for `crowmark doctor`.
pub fn virtualization_label() -> &'static str {
    if cfg!(target_os = "linux") { "KVM (/dev/kvm) for sandboxes" }
    else if cfg!(target_os = "macos") { "Apple silicon (Hypervisor.framework) for sandboxes" }
    else { "virtualization for sandboxes (checked by sbx)" }
}

pub fn ensure_available() -> Result<(), String> {
    if !on_path(&bin()) {
        return Err(format!("`sbx` is not on PATH.\n\n{}", install_hint()));
    }
    match output(&["version"]) {
        Some(o) if o.status.success() => Ok(()),
        Some(o) => Err(needs_restart(&o).unwrap_or_else(|| "`sbx` is installed but didn't respond. Try `sbx login` first, or check `sbx daemon status`.".into())),
        None => Err("`sbx` is installed but didn't respond. Try `sbx login` first, or check `sbx daemon status`.".into()),
    }
}

/// `Client Version:  v0.57.0` / `Server Version:  v0.47.0` in sbx's output.
fn versions(text: &str) -> (Option<String>, Option<String>) {
    // On their own lines (as `sbx version` prints them) or run together.
    let find = |label: &str| {
        let rest = text[text.find(label)? + label.len()..].trim_start().strip_prefix(':')?;
        rest.split_whitespace().next().map(str::to_string)
    };
    (find("Client Version"), find("Server Version"))
}

/// The one message for "sbx was updated and its daemon needs a restart".
/// Crowmark never restarts the daemon itself: that stops every running
/// sandbox, including ones used outside Crowmark.
pub fn restart_message(client: Option<&str>, daemon: Option<&str>) -> String {
    let which = match (client, daemon) {
        (Some(c), Some(d)) => format!(" (client {c}, daemon {d})"),
        (Some(c), None) => format!(" (client {c})"),
        (None, Some(d)) => format!(" (daemon {d})"),
        (None, None) => String::new(),
    };
    format!("sbx was updated and its daemon needs a restart{which}. Run `sbx daemon restart` in a terminal — note it stops every running sandbox, including ones you use outside Crowmark — then try again.")
}

/// sbx refusing to run because its daemon is older than the client and it
/// can't ask (no terminal) to restart it: that message, else None.
pub fn daemon_restart_needed(text: &str) -> Option<String> {
    let l = text.to_lowercase();
    let asks = l.contains("cannot prompt for restart") || (l.contains("needs to restart") && l.contains("sbx daemon restart"));
    if !asks {
        return None;
    }
    let (c, d) = versions(text);
    Some(restart_message(c.as_deref(), d.as_deref()))
}

/// `sbx version` output whose client and daemon versions differ: (client, daemon).
pub fn version_mismatch(text: &str) -> Option<(String, String)> {
    match versions(text) {
        (Some(c), Some(d)) if c != d => Some((c, d)),
        _ => None,
    }
}

/// For `crowmark doctor`: the restart advice if sbx's client and daemon
/// versions differ (or sbx says so), else None.
pub fn daemon_check() -> Option<String> {
    let o = output(&["version"])?;
    let text = format!("{}\n{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    daemon_restart_needed(&text).or_else(|| version_mismatch(&text).map(|(c, d)| restart_message(Some(&c), Some(&d))))
}

/// A failed sbx call that failed because the daemon needs a restart: the message.
fn needs_restart(o: &std::process::Output) -> Option<String> {
    if o.status.success() {
        return None;
    }
    daemon_restart_needed(&format!("{}\n{}", String::from_utf8_lossy(&o.stderr), String::from_utf8_lossy(&o.stdout)))
}

/// Can this machine run sbx's microVMs? Linux: KVM. macOS: Apple silicon.
/// Windows: sbx checks the Hypervisor Platform itself.
/// Set `CROWMARK_SKIP_KVM_CHECK=1` where /dev/kvm isn't visible but sbx
/// still works: inside the Docker image (KVM is the host's), or with a fake sbx.
pub fn ensure_kvm() -> Result<(), String> {
    if std::env::var("CROWMARK_SKIP_KVM_CHECK").as_deref() == Ok("1") {
        return Ok(());
    }
    // In the Docker image the sandboxes run on the host, through its sbx:
    // KVM is the host's business, not the container's.
    if crate::config::in_container() {
        return Ok(());
    }
    if cfg!(target_os = "macos") {
        return if cfg!(target_arch = "aarch64") { Ok(()) } else { Err("sbx needs a Mac with Apple silicon (M1 or later) on macOS 14+.".into()) };
    }
    if !cfg!(target_os = "linux") {
        return Ok(());
    }
    let kvm = Path::new("/dev/kvm");
    if !kvm.exists() {
        return Err("KVM is not available on this system (no /dev/kvm).\n  · sbx needs KVM to run microVMs.\n  · Verify with: lsmod | grep kvm\n  · If you're inside a VM, enable nested virtualization on the host.".into());
    }
    match std::fs::File::open(kvm) {
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => Err("KVM exists but you don't have permission to use it.\n  · Add yourself to the kvm group: sudo usermod -aG kvm $USER\n  · Then log out and back in (or run `newgrp kvm`).".into()),
        _ => Ok(()),
    }
}

pub type Sandbox = BTreeMap<String, String>;

const ALIASES: &[(&str, &[&str])] = &[
    ("sandbox", &["sandbox", "name", "Name", "SANDBOX"]),
    ("agent", &["agent", "Agent", "AGENT"]),
    ("status", &["status", "state", "Status", "State", "STATUS"]),
    ("ports", &["ports", "Ports", "PORTS"]),
    ("workspace", &["workspace", "Workspace", "WORKSPACE", "path", "Path"]),
];

/// `sbx ls --format json` → records, or None if the shape isn't recognised
/// (None means "fall back to the text table", not "no sandboxes").
pub fn parse_json(raw: &str) -> Option<Vec<Sandbox>> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let mut data: Value = serde_json::from_str(raw).ok()?;
    if data.is_object() {
        data = ["sandboxes", "items", "data", "results"].iter().find_map(|k| data.get(*k).filter(|v| v.is_array()).cloned())?;
    }
    let mut out = Vec::new();
    for item in data.as_array()? {
        let obj = item.as_object()?;
        let first = |keys: &[&str]| keys.iter().find_map(|k| obj.get(*k).filter(|v| !v.is_null() && v.as_str() != Some("")).map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string()))).unwrap_or_default();
        let mut rec = Sandbox::new();
        for (k, keys) in ALIASES {
            rec.insert(k.to_string(), first(keys));
        }
        if rec["sandbox"].is_empty() {
            return None;
        }
        out.push(rec);
    }
    Some(out)
}

/// The column-aligned `sbx ls` table.
pub fn parse_table(text: &str) -> Vec<Sandbox> {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.len() <= 1 {
        return vec![];
    }
    let names = ["SANDBOX", "AGENT", "STATUS", "PORTS", "WORKSPACE"];
    let mut starts: Vec<(&str, usize)> = Vec::new();
    for n in names {
        match lines[0].find(n) {
            Some(i) => starts.push((n, i)),
            None => {
                return lines[1..].iter().map(|l| {
                    let p: Vec<&str> = l.split_whitespace().collect();
                    let g = |i: usize| p.get(i).map(|s| s.to_string()).unwrap_or_default();
                    let mut r = Sandbox::new();
                    r.insert("sandbox".into(), g(0));
                    r.insert("agent".into(), g(1));
                    r.insert("status".into(), g(2));
                    r.insert("ports".into(), String::new());
                    r.insert("workspace".into(), if p.len() > 3 { p[p.len() - 1].to_string() } else { String::new() });
                    r
                }).collect();
            }
        }
    }
    starts.sort_by_key(|x| x.1);
    lines[1..].iter().map(|line| {
        let mut r = Sandbox::new();
        for (i, (n, s)) in starts.iter().enumerate() {
            let end = starts.get(i + 1).map(|x| x.1);
            let chars: Vec<char> = line.chars().collect();
            let slice: String = match end { Some(e) => chars.iter().skip(*s).take(e.saturating_sub(*s)).collect(), None => chars.iter().skip(*s).collect() };
            r.insert(n.to_lowercase(), slice.trim().to_string());
        }
        r
    }).collect()
}

pub fn list() -> Vec<Sandbox> {
    list_checked().unwrap_or_default()
}

/// The sandboxes, or Err when sbx can't list them because its daemon needs a
/// restart (any other failure: none listed, as before).
pub fn list_checked() -> Result<Vec<Sandbox>, String> {
    if let Some(o) = output(&["ls", "--format", "json"]) {
        if o.status.success() {
            if let Some(v) = parse_json(&String::from_utf8_lossy(&o.stdout)) {
                return Ok(v);
            }
        } else if let Some(m) = needs_restart(&o) {
            return Err(m);
        }
    }
    match output(&["ls"]) {
        Some(o) if o.status.success() => Ok(parse_table(&String::from_utf8_lossy(&o.stdout))),
        Some(o) => needs_restart(&o).map_or(Ok(vec![]), Err),
        None => Ok(vec![]),
    }
}

pub fn exists(name: &str) -> bool {
    list().iter().any(|s| s.get("sandbox").map(String::as_str) == Some(name))
}

pub fn status_running(status: &str) -> bool {
    let s = status.to_lowercase();
    s.contains("running") || s.contains("up")
}

/// True only when sbx lists its sandboxes and `name` isn't running there
/// (stopped, or gone). False when it is running, or when sbx couldn't list
/// them (a busy daemon): then nobody knows, and a caller stopping a process
/// in it should try.
pub fn known_not_running(name: &str) -> bool {
    let listed = output(&["ls", "--format", "json"]).filter(|o| o.status.success())
        .and_then(|o| parse_json(&String::from_utf8_lossy(&o.stdout)))
        .or_else(|| output(&["ls"]).filter(|o| o.status.success()).map(|o| parse_table(&String::from_utf8_lossy(&o.stdout))).filter(|v| !v.is_empty()));
    match listed {
        Some(v) => !v.iter().any(|s| s.get("sandbox").map(String::as_str) == Some(name) && status_running(s.get("status").map(String::as_str).unwrap_or(""))),
        None => false,
    }
}

pub fn running(name: &str) -> bool {
    list().iter().find(|s| s.get("sandbox").map(String::as_str) == Some(name)).map(|s| status_running(s.get("status").map(String::as_str).unwrap_or(""))).unwrap_or(false)
}

pub fn is_network_collision(stderr: &str) -> bool {
    let s = stderr.to_lowercase();
    s.contains("network") && s.contains("already exists")
}

/// Leftover Docker networks named after the sandbox; None = couldn't check.
pub fn find_networks(name: &str) -> Option<Vec<String>> {
    if !on_path("docker") {
        return None;
    }
    let o = Command::new("docker").args(["network", "ls", "--format", "{{.Name}}", "--filter", &format!("name={name}")]).stdin(Stdio::null()).output().ok()?;
    if !o.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&o.stdout).lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect())
}

pub fn network_collision_message(name: &str, networks: Option<&[String]>) -> String {
    let (cause, direct) = match networks.filter(|n| !n.is_empty()) {
        Some(n) => (
            format!("  Found orphaned Docker network(s): {}\n  A previous sandbox with this name left them behind — `sbx ls` won't show it because the sandbox itself is gone.\n", n.join(", ")),
            "    · remove the network(s) directly:\n".to_string() + &n.iter().map(|x| format!("      docker network rm {x}")).collect::<Vec<_>>().join("\n"),
        ),
        None => (
            "  A previous sandbox with this name was removed but its network survived, or an earlier create failed partway. `sbx ls` won't show it because the sandbox itself is gone.\n".to_string(),
            format!("    · docker network ls | grep {name}      # find the orphaned network, then:\n      docker network rm <network-id>       #   remove it directly (last resort)"),
        ),
    };
    format!("a leftover Docker network is blocking it.\n{cause}  Clear the orphan, then add the project again:\n    · sbx rm {name}                        # drop the stale sandbox/network via sbx\n{direct}")
}

/// `sbx create --name N --memory M [--cpus C] claude WORKSPACE`. Progress goes
/// to the terminal; stderr is kept to explain a failure.
pub fn create(name: &str, workspace: &Path, agent: &str, memory: &str, cpus: Option<u32>) -> Result<(), String> {
    let mut c = Command::new(bin());
    c.args(["create", "--name", name, "--memory", memory]);
    if let Some(n) = cpus {
        c.args(["--cpus", &n.to_string()]);
    }
    c.arg(agent).arg(workspace).stdin(Stdio::null()).stderr(Stdio::piped());
    let o = c.output().map_err(|e| format!("sbx: {e}"))?;
    if o.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
    if let Some(m) = needs_restart(&o) {
        return Err(format!("Failed to create sandbox {name:?}: {m}"));
    }
    if is_network_collision(&err) {
        return Err(format!("Failed to create sandbox {name:?}: {}", network_collision_message(name, None)));
    }
    Err(format!("Failed to create sandbox {name:?}{}", if err.is_empty() { String::new() } else { format!(":\n{err}") }))
}

/// Best effort (a sandbox that's gone is fine), except when sbx can't act
/// because its daemon needs a restart: that's said.
pub fn stop(name: &str) -> Result<(), String> {
    match output(&["stop", name]) {
        Some(o) => needs_restart(&o).map_or(Ok(()), Err),
        None => Ok(()),
    }
}

/// Ok, or Err(stderr): a failed rm can orphan the sandbox's network, so never swallow it.
pub fn remove(name: &str) -> Result<(), String> {
    match output(&["rm", name]) {
        Some(o) if o.status.success() => Ok(()),
        Some(o) => Err(needs_restart(&o).unwrap_or_else(|| {
            let e = String::from_utf8_lossy(&o.stderr).trim().to_string();
            if e.is_empty() { String::from_utf8_lossy(&o.stdout).trim().to_string() } else { e }
        })),
        None => Err(format!("{} not found", bin())),
    }
}

/// `sbx run NAME [-- ARGS]`, attached to this terminal.
pub fn run_interactive(name: &str, passthrough: &[String]) -> i32 {
    let mut c = Command::new(bin());
    c.args(["run", name]);
    if !passthrough.is_empty() {
        c.arg("--").args(passthrough);
    }
    c.status().map(|s| s.code().unwrap_or(1)).unwrap_or(127)
}

pub fn shell_quote(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "@%+=:,./-_".contains(c)) {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\"'\"'"))
    }
}

/// The inner command for starting claude in a workspace subfolder (a worktree).
/// `pidfile`: where the shell writes its pid (= claude's, after `exec`) so
/// Crowmark can stop it inside the sandbox later. `banner`: a line printed
/// in the terminal before claude starts.
pub fn subdir_command(subdir: &str, passthrough: &[String], pidfile: Option<&str>, banner: Option<&str>) -> String {
    let mut inner = format!("cd {} && ", shell_quote(subdir));
    if let Some(pf) = pidfile {
        inner.push_str(&format!("{} && ", super::headless::pidfile_command(pf)));
    }
    if let Some(b) = banner {
        inner.push_str(&format!("printf '%s\\n' {} && ", shell_quote(b)));
    }
    inner.push_str("exec claude");
    for a in passthrough {
        inner.push(' ');
        inner.push_str(&shell_quote(a));
    }
    inner
}

/// argv for an interactive claude in `subdir` (manual sessions use this too).
pub fn subdir_argv(name: &str, subdir: &str, passthrough: &[String], pidfile: Option<&str>, banner: Option<&str>) -> Vec<String> {
    vec![bin(), "exec".into(), "-it".into(), name.into(), "bash".into(), "-lc".into(), subdir_command(subdir, passthrough, pidfile, banner)]
}

/// How long a housekeeping `sbx exec` (a sample, a pgrep, a kill, a trust or
/// session check) may take before Crowmark stops waiting for it. A sandbox
/// that hangs must not hang what waits on it (Stop sandbox, the scheduler).
pub const EXEC_LIMIT: std::time::Duration = std::time::Duration::from_secs(120);
/// For the quick ones (a usage sample, counting processes).
pub const QUICK_LIMIT: std::time::Duration = std::time::Duration::from_secs(20);

/// `sbx exec NAME bash -c CMD`, captured (small outputs only: see `exec_capped`).
pub fn exec(name: &str, command: &str) -> Result<std::process::Output, String> {
    exec_capped(name, command, 1024 * 1024, false).map(|(o, _)| o)
}

/// `sbx exec NAME bash -c CMD`, keeping at most `cap` bytes of stdout and of
/// stderr each: the first `cap` (`tail` false) or the last (`tail` true).
/// The bool says whether anything was dropped. A sandbox can print without
/// end; Crowmark's memory doesn't follow it. Gives up after `EXEC_LIMIT`.
pub fn exec_capped(name: &str, command: &str, cap: usize, tail: bool) -> Result<(std::process::Output, bool), String> {
    exec_inner(name, command, cap, tail, None, EXEC_LIMIT)
}

/// `exec_capped` that gives up after `limit` instead (the local `sbx` is
/// killed; an error says so).
pub fn exec_capped_for(name: &str, command: &str, cap: usize, tail: bool, limit: std::time::Duration) -> Result<(std::process::Output, bool), String> {
    exec_inner(name, command, cap, tail, None, limit)
}

/// `sbx exec -i NAME bash -c CMD` with `input` on its stdin (then closed),
/// output captured like `exec_capped` (first `cap` bytes).
pub fn exec_input(name: &str, command: &str, input: &[u8], cap: usize) -> Result<(std::process::Output, bool), String> {
    exec_inner(name, command, cap, false, Some(input), EXEC_LIMIT)
}

fn exec_inner(name: &str, command: &str, cap: usize, tail: bool, input: Option<&[u8]>, limit: std::time::Duration) -> Result<(std::process::Output, bool), String> {
    let mut c = cmd();
    c.arg("exec");
    if input.is_some() {
        c.arg("-i");
    }
    c.args([name, "bash", "-c", command]);
    let (o, cut, fed) = run_bounded(c, &format!("sbx exec in {name}"), cap, tail, input, limit)?;
    if !fed && o.status.success() {
        return Err(format!("sbx exec in {name}: its input wasn't all read"));
    }
    // "The daemon needs a restart" in this output may be the command's own
    // words (what runs in the sandbox prints what it likes): believed only
    // if sbx itself, asked apart from any sandbox, says so too.
    if needs_restart(&o).is_some() {
        if let Some(m) = daemon_check() {
            return Err(m);
        }
    }
    Ok((o, cut))
}

/// Run `c` to its end or to `limit`, whichever is first, keeping at most
/// `cap` bytes of each of its outputs. Returns (output, cut, all input read).
/// At the limit the process is killed and an error returned at once, even
/// if something it started still holds its pipes.
fn run_bounded(mut c: Command, what: &str, cap: usize, tail: bool, input: Option<&[u8]>, limit: std::time::Duration) -> Result<(std::process::Output, bool, bool), String> {
    use std::io::{Read, Write};
    use std::time::Instant;
    fn drain(mut r: impl Read, cap: usize, tail: bool) -> (Vec<u8>, bool) {
        let (mut keep, mut buf, mut cut) = (Vec::new(), [0u8; 65536], false);
        loop {
            match r.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    keep.extend_from_slice(&buf[..n]);
                    if keep.len() > cap {
                        cut = true;
                        if tail { keep.drain(..keep.len() - cap); } else { keep.truncate(cap); }
                    }
                }
            }
        }
        (keep, cut)
    }
    if input.is_some() {
        c.stdin(Stdio::piped());
    }
    let mut child = c.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| format!("sbx: {e}"))?;
    // Fed from its own thread: a full stdin pipe mustn't stall reading the output.
    let (fed_tx, fed_rx) = std::sync::mpsc::channel::<bool>();
    let feeding = input.is_some();
    if let Some(i) = input {
        let (mut w, data) = (child.stdin.take().unwrap(), i.to_vec());
        std::thread::spawn(move || { let _ = fed_tx.send(w.write_all(&data).is_ok()); });
    }
    let (tx, rx) = std::sync::mpsc::channel::<(bool, (Vec<u8>, bool))>();
    let (out, err, tx2) = (child.stdout.take().unwrap(), child.stderr.take().unwrap(), tx.clone());
    std::thread::spawn(move || { let _ = tx.send((true, drain(out, cap, tail))); });
    std::thread::spawn(move || { let _ = tx2.send((false, drain(err, cap, tail))); });
    let deadline = Instant::now() + limit;
    let gave_up = |child: &mut std::process::Child| -> String {
        let _ = child.kill();
        let _ = child.wait();
        format!("{what}: no answer within {} s: stopped waiting", limit.as_secs().max(1))
    };
    let (mut stdout, mut stderr) = (None, None);
    while stdout.is_none() || stderr.is_none() {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok((true, r)) => stdout = Some(r),
            Ok((false, r)) => stderr = Some(r),
            Err(_) => return Err(gave_up(&mut child)),
        }
    }
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(std::time::Duration::from_millis(10)),
            Ok(None) => return Err(gave_up(&mut child)),
            Err(e) => return Err(format!("sbx: {e}")),
        }
    };
    let fed = !feeding || fed_rx.recv_timeout(std::time::Duration::from_secs(1)).unwrap_or(false);
    let ((stdout, cut1), (stderr, cut2)) = (stdout.unwrap(), stderr.unwrap());
    Ok((std::process::Output { status, stdout, stderr }, cut1 || cut2, fed))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// M5: a command that never answers is given up on at the limit, even
    /// when something it started keeps its pipes open.
    #[cfg(unix)]
    #[test]
    fn a_hung_exec_is_given_up_on() {
        use std::time::{Duration, Instant};
        let sh = |script: &str| { let mut c = Command::new("sh"); c.arg("-c").arg(script).stdin(Stdio::null()); c };
        let t = Instant::now();
        let e = run_bounded(sh("echo started; sleep 30"), "sbx exec in box", 1024, false, None, Duration::from_millis(300)).unwrap_err();
        assert!(e.contains("sbx exec in box: no answer within") && t.elapsed() < Duration::from_secs(5), "{e} after {:?}", t.elapsed());
        // A child of it holding the pipes (the local process is killed; the pipe stays open).
        let t = Instant::now();
        assert!(run_bounded(sh("(sleep 30 &) ; sleep 30"), "x", 1024, false, None, Duration::from_millis(300)).is_err());
        assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
        // One that never reads its input.
        let t = Instant::now();
        assert!(run_bounded(sh("sleep 30"), "x", 1024, false, Some(&vec![b'x'; 1 << 20]), Duration::from_millis(300)).is_err());
        assert!(t.elapsed() < Duration::from_secs(5));
        // In time: output, status, caps and input as before.
        let (o, cut, fed) = run_bounded(sh("cat; echo err >&2; exit 3"), "x", 4, false, Some(b"hello world"), Duration::from_secs(20)).unwrap();
        assert_eq!((o.stdout.as_slice(), o.stderr.as_slice(), o.status.code(), cut, fed), (&b"hell"[..], &b"err\n"[..], Some(3), true, true));
        let (o, cut, _) = run_bounded(sh("printf abcdef"), "x", 4, true, None, Duration::from_secs(20)).unwrap();
        assert_eq!((o.stdout.as_slice(), cut), (&b"cdef"[..], true));
    }

    /// sbx's own output from a real report (create, after `sbx` was updated).
    const UPDATED: &str = "Failed to create sandbox \"crow-personal-builds-1-1\":\nClient Version:  v0.57.0 … Server Version:  v0.47.0 …\nwarning: Docker Sandboxes has been updated and needs to restart; all running sandboxes will be stopped\nerror: ensure daemon: cannot prompt for restart: stdin is not a terminal; run the command in an interactive terminal to confirm the restart\n  try: sbx daemon restart\n";

    #[test]
    fn daemon_needs_restart() {
        let m = daemon_restart_needed(UPDATED).unwrap();
        assert_eq!(m, "sbx was updated and its daemon needs a restart (client v0.57.0, daemon v0.47.0). Run `sbx daemon restart` in a terminal — note it stops every running sandbox, including ones you use outside Crowmark — then try again.");
        assert_eq!(versions(UPDATED), (Some("v0.57.0".into()), Some("v0.47.0".into())));
        // `sbx version` prints them on their own lines.
        let v = "Client Version:  v0.57.0\n  Built: today\nServer Version:  v0.47.0\n  Built: before\n";
        assert_eq!(version_mismatch(v), Some(("v0.57.0".into(), "v0.47.0".into())));
        assert_eq!(version_mismatch("Client Version: v0.57.0\nServer Version: v0.57.0\n"), None);
        assert_eq!(version_mismatch("sbx 0.57.0"), None);
        // Without the versions: still the one message.
        assert!(daemon_restart_needed("error: ensure daemon: cannot prompt for restart: stdin is not a terminal").unwrap().starts_with("sbx was updated and its daemon needs a restart. Run `sbx daemon restart`"));
        for other in ["sandbox x already exists", "network crow-x already exists", "error: please restart your terminal", ""] {
            assert_eq!(daemon_restart_needed(other), None, "{other}");
        }
    }

    #[test]
    fn json_listing_shapes() {
        let v = parse_json(r#"[{"name": "a-1-1", "State": "running", "Agent": "claude", "path": "/w"}]"#).unwrap();
        assert_eq!((v[0]["sandbox"].as_str(), v[0]["status"].as_str(), v[0]["workspace"].as_str()), ("a-1-1", "running", "/w"));
        assert_eq!(parse_json(r#"{"sandboxes": []}"#).unwrap().len(), 0);
        assert!(parse_json(r#"{"weird": 1}"#).is_none());
        assert!(parse_json(r#"[{"status": "running"}]"#).is_none(), "no name → don't trust it");
        assert!(parse_json("not json").is_none());
        assert!(parse_json("").is_none());
        assert!(parse_json("[1]").is_none());
    }

    #[test]
    fn table_listing() {
        let t = "SANDBOX    AGENT   STATUS   PORTS  WORKSPACE\nmy-1-1     claude  running         /w/slot-1\nmy-2-1     claude  stopped         /w/slot-2\n";
        let v = parse_table(t);
        assert_eq!(v.len(), 2);
        assert_eq!((v[0]["sandbox"].as_str(), v[0]["status"].as_str(), v[0]["workspace"].as_str()), ("my-1-1", "running", "/w/slot-1"));
        assert!(parse_table("SANDBOX\n").is_empty());
        let loose = parse_table("NAME STATE\nx-1-1 claude up /w\n");
        assert_eq!((loose[0]["sandbox"].as_str(), loose[0]["status"].as_str(), loose[0]["workspace"].as_str()), ("x-1-1", "up", "/w"));
        assert!(status_running("Up 3 minutes") && status_running("running") && !status_running("stopped"));
    }

    #[test]
    fn collisions_and_quoting() {
        assert!(is_network_collision("failed to create network: Error response from daemon: network x already exists"));
        assert!(!is_network_collision("out of memory"));
        let m = network_collision_message("p-1-1", Some(&["p-1-1-net".to_string()]));
        assert!(m.contains("docker network rm p-1-1-net") && m.contains("sbx rm p-1-1"));
        assert!(network_collision_message("p-1-1", None).contains("docker network ls | grep p-1-1"));
        assert_eq!(subdir_command("trees/feat x", &["--resume".into(), "it's".into()], None, None), "cd 'trees/feat x' && exec claude --resume 'it'\"'\"'s'");
        assert_eq!(subdir_command("trees/a", &[], Some("/tmp/crowmark-run-s 1.pid"), None), format!("cd trees/a && {} && exec claude", crate::slot::headless::pidfile_command("/tmp/crowmark-run-s 1.pid")));
        assert_eq!(subdir_command("trees/a", &[], None, Some("Crowmark: it's new")), "cd trees/a && printf '%s\\n' 'Crowmark: it'\"'\"'s new' && exec claude");
    }
}
