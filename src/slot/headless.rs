//! Headless Claude Code runs in a sandbox.
//!
//! - The prompt goes in on stdin, never argv.
//! - The transcript is written on the host under `<root>/runs/<run_id>/`,
//!   outside the sandbox mount, one flushed line at a time.
//! - Timeouts and cancels kill the process *inside* the sandbox (killing the
//!   local `sbx exec` doesn't), via a pidfile and a second `sbx exec`; coreutils
//!   `timeout` inside is the backstop.
//! - Output lines are capped at `MAX_LINE_BYTES`: a longer line is dropped
//!   (a placeholder takes its place, `oversize_lines` counts them), so a
//!   sandbox can't make the host buffer one endless line.

use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::sbx::{self, shell_quote};

pub const TIMEOUT_EXIT: i32 = 124;
pub const KILL_GRACE_SECONDS: u64 = 10;
pub const HOST_DEADLINE_SLACK: u64 = 5;
/// Longest agent output line kept; longer ones are dropped.
pub const MAX_LINE_BYTES: usize = 4 << 20;
pub const CLAUDE_BASE_ARGS: &[&str] = &["-p", "--output-format", "stream-json", "--verbose"];

/// Read one line (newline and a trailing `\r` removed) into `buf`, keeping
/// at most `max` bytes of it; the rest of an overlong line is read and thrown
/// away. Returns the line's full length (`> max` means `buf` holds only its
/// start), or None at end of input.
pub fn read_line_capped(r: &mut impl BufRead, buf: &mut Vec<u8>, max: usize) -> std::io::Result<Option<usize>> {
    buf.clear();
    let (mut total, mut any) = (0usize, false);
    loop {
        let avail = match r.fill_buf() {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if avail.is_empty() {
            break;
        }
        any = true;
        let nl = avail.iter().position(|&b| b == b'\n');
        let chunk = &avail[..nl.unwrap_or(avail.len())];
        let room = max.saturating_sub(buf.len());
        buf.extend_from_slice(&chunk[..chunk.len().min(room)]);
        total += chunk.len();
        let used = chunk.len() + nl.is_some() as usize;
        r.consume(used);
        if nl.is_some() {
            break;
        }
    }
    if !any {
        return Ok(None);
    }
    if total <= max && buf.last() == Some(&b'\r') {
        buf.pop();
        total -= 1;
    }
    Ok(Some(total))
}

/// The transcript entry standing in for a dropped overlong line.
pub fn oversize_placeholder(bytes: usize, max: usize) -> Value {
    json!({"type": "crowmark.raw", "text": format!("[crowmark: a {bytes}-byte line was dropped (over the {} MB limit)]", max >> 20)})
}

pub fn new_run_id(prefix: &str) -> String {
    let stamp = crate::journal::now_rfc3339().replace(['-', ':'], "");
    let mut b = [0u8; 3];
    getrandom::getrandom(&mut b).expect("random");
    format!("{prefix}-{stamp}-{}", hex::encode(b))
}

pub fn valid_run_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 80 && !id.starts_with('.') && id.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
}

pub fn pidfile_path(run_id: &str) -> String {
    format!("/tmp/crowmark-run-{run_id}.pid")
}

/// Shell (one command, safe between `;` or `&&`): write this shell's pid to
/// the run's pidfile (claude's pid, once the shell `exec`s it), name the
/// file in `CROWMARK_PIDFILE`, and leave a watcher that removes the file
/// within a second of that process ending, so pidfiles don't pile up in
/// the sandbox's /tmp. The watcher holds none of the run's pipes or its
/// terminal, and outlives a hangup or Ctrl+C just long enough to tidy up.
pub fn pidfile_command(pidfile: &str) -> String {
    let q = shell_quote(pidfile);
    format!("echo $$ > {q} && export CROWMARK_PIDFILE={q} && {{ (trap '' HUP INT; while kill -0 $$ 2>/dev/null; do sleep 1; done; rm -f {q}) </dev/null >/dev/null 2>&1 & }}")
}

pub fn claude_args_for(resume: Option<&str>, extra: &[String]) -> Vec<String> {
    let mut a: Vec<String> = CLAUDE_BASE_ARGS.iter().map(|s| s.to_string()).collect();
    if let Some(r) = resume {
        a.extend(["--resume".into(), r.into()]);
    }
    a.extend(extra.iter().cloned());
    a
}

/// `prelude`: shell lines run first, in the workspace root (env exports).
pub fn build_inner_command(run_id: &str, subdir: Option<&str>, timeout: Option<u64>, claude_args: &[String], prelude: &[String]) -> String {
    let argv = std::iter::once("claude".to_string()).chain(claude_args.iter().cloned()).map(|a| shell_quote(&a)).collect::<Vec<_>>().join(" ");
    let mut parts = vec!["set -euo pipefail".to_string()];
    parts.extend(prelude.iter().cloned());
    if let Some(d) = subdir {
        parts.push(format!("cd {}", shell_quote(d)));
    }
    parts.push(pidfile_command(&pidfile_path(run_id)));
    match timeout {
        Some(t) if t > 0 => parts.push(format!(
            "if command -v timeout >/dev/null 2>&1; then exec timeout --signal=TERM --kill-after={KILL_GRACE_SECONDS} {t} {argv}; else exec {argv}; fi"
        )),
        _ => parts.push(format!("exec {argv}")),
    }
    parts.join("; ")
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct RunResult {
    pub run_id: String,
    pub sandbox: String,
    pub subdir: Option<String>,
    pub started_at: String,
    pub finished_at: String,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub cancelled: bool,
    pub session_id: Option<String>,
    pub lines: u64,
    /// Output lines dropped for being over `MAX_LINE_BYTES`.
    pub oversize_lines: u64,
    pub prompt_sha256: String,
    pub claude_args: Vec<String>,
    pub result: Option<Value>,
}

pub fn normalise(line: &str) -> Value {
    match serde_json::from_str::<Value>(line) {
        Ok(v) if v.is_object() => v,
        _ => json!({"type": "crowmark.raw", "text": line}),
    }
}

fn write_meta(dir: &Path, r: &RunResult) {
    let tmp = dir.join("meta.json.tmp");
    if std::fs::write(&tmp, serde_json::to_string_pretty(r).unwrap() + "\n").is_ok() {
        let _ = std::fs::rename(tmp, dir.join("meta.json"));
    }
}

pub struct RunSpec<'a> {
    pub sandbox: &'a str,
    pub prompt: &'a str,
    pub run_dir: &'a Path,
    pub run_id: &'a str,
    pub subdir: Option<&'a str>,
    pub timeout: Option<u64>,
    pub resume: Option<&'a str>,
    pub extra_args: &'a [String],
    /// Shell lines run before claude, in the workspace root (see `export_env`).
    pub prelude: &'a [String],
}

/// A prelude line exporting NAME=value (value quoted).
pub fn export_env(name: &str, value: &str) -> String {
    format!("export {name}={}", shell_quote(value))
}

/// A prelude line exporting NAME from a file in the workspace (secrets stay out of argv).
pub fn export_env_from_file(name: &str, rel_path: &str) -> String {
    format!("export {name}=\"$(cat {})\"", shell_quote(rel_path))
}

/// Run to completion. `cancel` (if set) stops it early, like a timeout.
/// `on_event` sees each transcript object as it arrives.
pub fn run(spec: RunSpec, cancel: Option<Arc<AtomicBool>>, mut on_event: impl FnMut(&Value) + Send) -> Result<RunResult, String> {
    if !valid_run_id(spec.run_id) {
        return Err(format!("invalid run id {:?}", spec.run_id));
    }
    crate::private::dir(spec.run_dir.parent().unwrap_or(Path::new("/")))?;
    std::fs::create_dir(spec.run_dir).map_err(|e| format!("{}: {e}", spec.run_dir.display()))?;
    crate::private::dir(spec.run_dir)?;
    let claude_args = claude_args_for(spec.resume, spec.extra_args);
    let inner = build_inner_command(spec.run_id, spec.subdir, spec.timeout, &claude_args, spec.prelude);
    let mut res = RunResult {
        run_id: spec.run_id.into(), sandbox: spec.sandbox.into(), subdir: spec.subdir.map(str::to_string),
        started_at: crate::journal::now_rfc3339(), prompt_sha256: hex::encode(Sha256::digest(spec.prompt.as_bytes())),
        claude_args, ..Default::default()
    };
    std::fs::write(spec.run_dir.join("prompt.md"), spec.prompt).map_err(|e| e.to_string())?;
    write_meta(spec.run_dir, &res);

    let mut child = Command::new(sbx::bin())
        .args(["exec", "-i", spec.sandbox, "bash", "-lc", &inner])
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .spawn().map_err(|e| format!("{}: {e}", sbx::bin()))?;
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let prompt = spec.prompt.to_string();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(prompt.as_bytes()); // a dead process shows in its exit code
    });
    let err_path = spec.run_dir.join("stderr.log");
    let err_thread = std::thread::spawn(move || {
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(err_path) {
            let _ = std::io::copy(&mut BufReader::new(stderr), &mut f);
        }
    });
    let mut transcript = std::fs::OpenOptions::new().create(true).append(true).open(spec.run_dir.join("transcript.jsonl")).map_err(|e| e.to_string())?;
    // Bounded, so a fast writer can't queue up memory either. Err(n): an
    // n-byte line that was over the limit.
    let (tx, rx) = std::sync::mpsc::sync_channel::<Result<String, usize>>(16);
    let out_thread = std::thread::spawn(move || {
        let (mut r, mut buf) = (BufReader::new(stdout), Vec::new());
        while let Ok(Some(n)) = read_line_capped(&mut r, &mut buf, MAX_LINE_BYTES) {
            let msg = if n > MAX_LINE_BYTES { Err(n) } else { Ok(String::from_utf8_lossy(&buf).into_owned()) };
            if tx.send(msg).is_err() {
                break;
            }
        }
    });

    let deadline = spec.timeout.filter(|t| *t > 0).map(|t| Instant::now() + Duration::from_secs(t + KILL_GRACE_SECONDS + HOST_DEADLINE_SLACK));
    let mut killed = false;
    let mut cancelled = false;
    let mut handle = |line: Result<String, usize>, res: &mut RunResult| {
        let (obj, mut text) = match line {
            Ok(l) if l.trim().is_empty() => return,
            Ok(l) => {
                let obj = normalise(&l);
                let text = serde_json::to_string(&obj).unwrap();
                (obj, text)
            }
            Err(n) => (oversize_placeholder(n, MAX_LINE_BYTES), String::new()),
        };
        // Escaping can grow a line (control characters 6x): cap what's stored too.
        let obj = if text.is_empty() || text.len() > 2 * MAX_LINE_BYTES {
            res.oversize_lines += 1;
            let p = if text.is_empty() { obj } else { oversize_placeholder(text.len(), MAX_LINE_BYTES) };
            text = serde_json::to_string(&p).unwrap();
            p
        } else {
            obj
        };
        let _ = writeln!(transcript, "{text}");
        let _ = transcript.flush();
        res.lines += 1;
        if res.session_id.is_none() {
            res.session_id = obj.get("session_id").and_then(Value::as_str).map(str::to_string);
        }
        if obj.get("type").and_then(Value::as_str) == Some("result") {
            res.result = Some(obj.clone());
        }
        on_event(&obj);
    };
    let status = loop {
        while let Ok(line) = rx.try_recv() {
            handle(line, &mut res);
        }
        if let Some(st) = child.try_wait().map_err(|e| e.to_string())? {
            break st;
        }
        let want_cancel = cancel.as_ref().map(|c| c.load(Ordering::SeqCst)).unwrap_or(false);
        if !killed && (deadline.map(|d| Instant::now() > d).unwrap_or(false) || want_cancel) {
            killed = true;
            cancelled = want_cancel;
            // On its own thread: a hung sbx mustn't hold the run (and its card) up.
            let (sb, rid) = (spec.sandbox.to_string(), spec.run_id.to_string());
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || { let _ = done_tx.send(kill_in_sandbox(&sb, &rid)); });
            let _ = done_rx.recv_timeout(Duration::from_secs(2 * KILL_GRACE_SECONDS + HOST_DEADLINE_SLACK));
            let until = Instant::now() + Duration::from_secs(KILL_GRACE_SECONDS);
            while Instant::now() < until && child.try_wait().ok().flatten().is_none() {
                std::thread::sleep(Duration::from_millis(100));
            }
            if child.try_wait().ok().flatten().is_none() {
                let _ = child.kill();
            }
            break child.wait().map_err(|e| e.to_string())?;
        }
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(line) => handle(line, &mut res),
            Err(_) => {}
        }
    };
    if killed {
        // Something inside may still hold the pipes (the in-sandbox kill can
        // fail): take what arrives within the grace period, then stop waiting.
        let until = Instant::now() + Duration::from_secs(2);
        while let Some(left) = until.checked_duration_since(Instant::now()) {
            match rx.recv_timeout(left) {
                Ok(line) => handle(line, &mut res),
                Err(_) => break,
            }
        }
        drop((out_thread, err_thread, writer));
    } else {
        // The output ends when everything holding the pipes has gone. Something
        // the run left behind can keep them open: stop waiting once it's been
        // quiet for a while, or at once when the run is cancelled.
        let mut quiet = Instant::now();
        loop {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(line) => {
                    handle(line, &mut res);
                    quiet = Instant::now();
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    let cancelled = cancel.as_ref().map(|c| c.load(Ordering::SeqCst)).unwrap_or(false);
                    if cancelled || quiet.elapsed() > Duration::from_secs(KILL_GRACE_SECONDS) {
                        break;
                    }
                }
            }
        }
        let until = Instant::now() + Duration::from_secs(2);
        while !(out_thread.is_finished() && err_thread.is_finished() && writer.is_finished()) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        if out_thread.is_finished() && err_thread.is_finished() && writer.is_finished() {
            let _ = (out_thread.join(), err_thread.join(), writer.join());
        }
    }
    let code = status.code().unwrap_or(-1);
    res.exit_code = Some(if killed { TIMEOUT_EXIT } else { code });
    res.cancelled = cancelled;
    res.timed_out = (killed && !cancelled) || code == TIMEOUT_EXIT;
    res.finished_at = crate::journal::now_rfc3339();
    write_meta(spec.run_dir, &res);
    Ok(res)
}

/// TERM the run's process inside the sandbox, KILL after a grace period.
/// True if there was a live process to stop.
pub fn kill_in_sandbox(sandbox: &str, run_id: &str) -> bool {
    // A stopped sandbox has no processes left, and running a command in it
    // would start it again (e.g. right after you clicked Stop sandbox). If
    // sbx couldn't say (it failed to list), the run may still be going: stop it.
    if sbx::known_not_running(sandbox) {
        return false;
    }
    let pf = shell_quote(&pidfile_path(run_id));
    let script = format!(
        "pid=$(cat {pf} 2>/dev/null || true); [ -n \"$pid\" ] || exit 0; trap 'rm -f {pf}' EXIT; kill -TERM \"$pid\" 2>/dev/null || exit 0; echo stopped; for i in $(seq 1 {KILL_GRACE_SECONDS}); do kill -0 \"$pid\" 2>/dev/null || exit 0; sleep 1; done; kill -KILL \"$pid\" 2>/dev/null || true"
    );
    sbx::exec(sandbox, &script).map(|o| String::from_utf8_lossy(&o.stdout).contains("stopped")).unwrap_or(false)
}

/// One human line for a stream-json event, or None to skip it.
pub fn summarise_event(obj: &Value) -> Option<String> {
    match obj.get("type").and_then(Value::as_str)? {
        "assistant" => {
            let mut out = Vec::new();
            for b in obj.pointer("/message/content").and_then(Value::as_array).into_iter().flatten() {
                match b.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        let t = b.get("text").and_then(Value::as_str).unwrap_or("").trim();
                        if !t.is_empty() {
                            out.push(format!("● {t}"));
                        }
                    }
                    Some("tool_use") => out.push(format!("  ↳ {}", b.get("name").and_then(Value::as_str).unwrap_or("tool"))),
                    _ => {}
                }
            }
            (!out.is_empty()).then(|| out.join("\n"))
        }
        "result" => {
            let mut bits = vec![obj.get("subtype").and_then(Value::as_str).unwrap_or("done").to_string()];
            if let Some(n) = obj.get("num_turns").and_then(Value::as_i64) {
                bits.push(format!("{n} turns"));
            }
            if let Some(c) = obj.get("total_cost_usd").and_then(Value::as_f64) {
                bits.push(format!("${c:.2}"));
            }
            Some(format!("■ {}", bits.join(" · ")))
        }
        "crowmark.raw" => obj.get("text").and_then(Value::as_str).map(str::to_string),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_and_commands() {
        let id = new_run_id("run");
        assert!(id.starts_with("run-") && valid_run_id(&id), "{id}");
        for bad in ["", ".x", "a/b", "a b", &"x".repeat(81)] {
            assert!(!valid_run_id(bad), "{bad}");
        }
        let args = claude_args_for(Some("sess"), &["--model".into(), "claude-opus-5-5".into()]);
        assert_eq!(args, ["-p", "--output-format", "stream-json", "--verbose", "--resume", "sess", "--model", "claude-opus-5-5"]);
        let cmd = build_inner_command("r1", Some("trees/a b"), Some(60), &["-p".into()], &[]);
        let pf = pidfile_command("/tmp/crowmark-run-r1.pid");
        assert_eq!(pf, "echo $$ > /tmp/crowmark-run-r1.pid && export CROWMARK_PIDFILE=/tmp/crowmark-run-r1.pid && { (trap '' HUP INT; while kill -0 $$ 2>/dev/null; do sleep 1; done; rm -f /tmp/crowmark-run-r1.pid) </dev/null >/dev/null 2>&1 & }");
        assert_eq!(cmd, format!("set -euo pipefail; cd 'trees/a b'; {pf}; if command -v timeout >/dev/null 2>&1; then exec timeout --signal=TERM --kill-after=10 60 claude -p; else exec claude -p; fi"));
        assert_eq!(build_inner_command("r1", None, None, &[], &[]), format!("set -euo pipefail; {pf}; exec claude"));
        let pre = [export_env("A", "x y"), export_env_from_file("T", ".crowmark/r1.token")];
        assert_eq!(build_inner_command("r1", None, None, &[], &pre), format!("set -euo pipefail; export A='x y'; export T=\"$(cat .crowmark/r1.token)\"; {pf}; exec claude"));
    }

    /// The pidfile is there while the run's process lives and gone soon after.
    #[cfg(unix)]
    #[test]
    fn pidfiles_are_removed_when_the_run_ends() {
        let d = tempfile::tempdir().unwrap();
        let pf = d.path().join("crowmark-run-x y.pid");
        let script = format!("set -euo pipefail; {}; exec sh -c 'cat \"$CROWMARK_PIDFILE\"; echo $$; sleep 1'", pidfile_command(pf.to_str().unwrap()));
        let t = std::time::Instant::now();
        let o = std::process::Command::new("bash").arg("-c").arg(&script).output().unwrap();
        assert!(t.elapsed() < std::time::Duration::from_millis(1900), "the watcher doesn't hold the run's output open: {:?}", t.elapsed());
        let out = String::from_utf8_lossy(&o.stdout);
        let pids: Vec<&str> = out.lines().collect();
        assert!(o.status.success() && pids.len() == 2 && pids[0] == pids[1], "the file held the pid of what was exec'd: {out:?} {}", String::from_utf8_lossy(&o.stderr));
        let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while pf.exists() && std::time::Instant::now() < end { std::thread::sleep(std::time::Duration::from_millis(50)); }
        assert!(!pf.exists(), "removed within a moment of the run ending");
    }

    #[test]
    fn summaries() {
        let a = json!({"type": "assistant", "message": {"content": [{"type": "text", "text": " hi "}, {"type": "tool_use", "name": "Read"}, {"type": "text", "text": "  "}]}});
        assert_eq!(summarise_event(&a).unwrap(), "● hi\n  ↳ Read");
        assert_eq!(summarise_event(&json!({"type": "result", "subtype": "success", "num_turns": 3, "total_cost_usd": 0.123})).unwrap(), "■ success · 3 turns · $0.12");
        assert_eq!(summarise_event(&json!({"type": "crowmark.raw", "text": "x"})).unwrap(), "x");
        assert!(summarise_event(&json!({"type": "system"})).is_none());
        assert!(summarise_event(&json!({"type": "assistant", "message": {"content": []}})).is_none());
        assert_eq!(normalise("oops"), json!({"type": "crowmark.raw", "text": "oops"}));
        assert_eq!(normalise("[1]"), json!({"type": "crowmark.raw", "text": "[1]"}));
    }

    #[test]
    fn capped_lines() {
        // Small BufReader capacity so lines span several fills.
        let input = format!("ok\r\n{}\nnext\n\nlast", "x".repeat(100));
        let mut r = BufReader::with_capacity(7, input.as_bytes());
        let mut buf = Vec::new();
        let mut got = Vec::new();
        while let Some(n) = read_line_capped(&mut r, &mut buf, 10).unwrap() {
            got.push((n, String::from_utf8(buf.clone()).unwrap()));
        }
        assert_eq!(got, [(2, "ok".into()), (100, "x".repeat(10)), (4, "next".into()), (0, String::new()), (4, "last".into())]);
        assert_eq!(read_line_capped(&mut r, &mut buf, 10).unwrap(), None);
        assert_eq!(summarise_event(&oversize_placeholder(5 << 20, MAX_LINE_BYTES)).unwrap(), "[crowmark: a 5242880-byte line was dropped (over the 4 MB limit)]");
        // An endless line costs at most `max` bytes of memory.
        let mut endless = BufReader::new(std::io::Read::take(std::io::repeat(b'y'), 64 << 20));
        assert_eq!(read_line_capped(&mut endless, &mut buf, 1024).unwrap(), Some(64 << 20));
        assert_eq!(buf.len(), 1024);
    }
}
