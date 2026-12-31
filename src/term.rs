//! Interactive sessions in a terminal Crowmark runs itself (a pseudo-terminal:
//! ConPTY on Windows, openpty on macOS and Linux), so manual builds need no
//! tmux and work the same everywhere. One session per manual build; the UI
//! reads its screen and types into it. Sessions end when Crowmark stops
//! (reopen the card to resume its conversation).
//!
//! Killing the local process doesn't stop what it started inside a sandbox
//! (`sbx exec`): a session can carry a cleanup that `stop` runs afterwards.
//!
//! Terminals can also be attached (`crowmark attach`): each [`Viewer`] gets
//! the current screen, then the program's output as it comes, and types into
//! the same session. The terminal's size follows the viewer that connected
//! or typed last, and goes back to the default when the last one leaves.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use portable_pty::{native_pty_system, ChildKiller, CommandBuilder, PtySize};
use tokio::sync::broadcast;

/// The size a session starts at, and goes back to with nobody attached.
pub const ROWS: u16 = 50;
pub const COLS: u16 = 220;
const HISTORY: usize = 20_000;
/// Output chunks a viewer may fall behind by before it's sent the whole screen again.
/// (Small in tests, so falling behind is easy to cause.)
const BACKLOG: usize = if cfg!(test) { 16 } else { 512 };
/// Chunks of input that may wait for a program that isn't reading.
const INPUT_QUEUE: usize = 64;

/// What attached viewers receive.
#[derive(Debug, Clone)]
pub enum Out {
    /// Output, exactly as the program wrote it.
    Bytes(Arc<[u8]>),
    /// The program exited (its status, if it had one).
    Ended(Option<i32>),
}

/// What a session is doing.
#[derive(Debug, PartialEq)]
pub enum Pane {
    Alive,
    Dead { status: Option<i32> },
    Gone,
}

struct Session {
    /// The screen; output goes to viewers while this is held, so a viewer
    /// that copies the screen and subscribes under it misses nothing.
    screen: Mutex<vt100::Parser>,
    out: broadcast::Sender<Out>,
    sizes: Mutex<Sizes>,
    /// What's typed, on its way to the one thread that writes it to the
    /// terminal (a write blocks while the program isn't reading; nothing
    /// else waits behind it, least of all `stop`).
    input: std::sync::mpsc::SyncSender<Vec<u8>>,
    /// Set by `stop`: whoever is waiting to type gives up.
    stopped: std::sync::atomic::AtomicBool,
    killer: Mutex<Box<dyn ChildKiller + Send + Sync>>,
    /// None while running; Some(exit code) once it ended.
    ended: Mutex<Option<Option<i32>>>,
    /// When it started, and how long it ran once it ended.
    started: std::time::Instant,
    ran: Mutex<Option<Duration>>,
    /// Run once by `stop`, after the local process is gone (blocking is fine).
    on_stop: Mutex<Option<Cleanup>>,
    // Keeps the terminal open (dropping the master closes it); resizes it.
    master: Mutex<Box<dyn portable_pty::MasterPty + Send>>,
}

/// Attached viewers' terminal sizes (rows, cols), and whose the session has.
#[derive(Default)]
struct Sizes {
    next: u64,
    viewers: HashMap<u64, (u16, u16)>,
    /// The viewer that connected or typed last.
    active: Option<u64>,
}

/// What `stop` does after ending a session's local process.
pub type Cleanup = Box<dyn FnOnce() + Send>;

#[derive(Clone, Default)]
pub struct Terminals {
    sessions: Arc<Mutex<HashMap<String, Arc<Session>>>>,
    closing: Arc<std::sync::atomic::AtomicBool>,
}

impl Terminals {
    fn get(&self, id: &str) -> Option<Arc<Session>> {
        self.sessions.lock().unwrap().get(id).cloned()
    }

    /// Start `argv` (no shell in between) in `cwd`; returns the session id.
    pub async fn open(&self, cwd: &Path, argv: &[String]) -> Result<String, String> {
        self.open_with_cleanup(cwd, argv, None).await
    }

    /// Like `open`; `stop` also runs `cleanup` (e.g. kill what the session
    /// started inside a sandbox). Never run if the session fails to start.
    pub async fn open_with_cleanup(&self, cwd: &Path, argv: &[String], cleanup: Option<Cleanup>) -> Result<String, String> {
        let (cwd, argv, me) = (cwd.to_path_buf(), argv.to_vec(), self.clone());
        tokio::task::spawn_blocking(move || me.open_blocking(&cwd, &argv, cleanup)).await.map_err(|e| e.to_string())?
    }

    fn open_blocking(&self, cwd: &Path, argv: &[String], cleanup: Option<Cleanup>) -> Result<String, String> {
        let prog = argv.first().ok_or("nothing to run")?;
        let pair = native_pty_system()
            .openpty(PtySize { rows: ROWS, cols: COLS, pixel_width: 0, pixel_height: 0 })
            .map_err(|e| format!("could not open a terminal: {e}"))?;
        let mut cmd = CommandBuilder::new(prog);
        cmd.args(&argv[1..]);
        cmd.cwd(cwd);
        cmd.env("TERM", "xterm-256color");
        let mut child = pair.slave.spawn_command(cmd).map_err(|e| format!("could not start {prog}: {e}"))?;
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().map_err(|e| e.to_string())?;
        let mut writer = pair.master.take_writer().map_err(|e| e.to_string())?;
        // Input → the terminal, on its own thread. It ends when the session
        // is dropped (the queue closes) or the terminal stops taking input.
        let (input, typed) = std::sync::mpsc::sync_channel::<Vec<u8>>(INPUT_QUEUE);
        std::thread::spawn(move || {
            while let Ok(bytes) = typed.recv() {
                if writer.write_all(&bytes).and_then(|_| writer.flush()).is_err() {
                    break;
                }
            }
        });
        let rows = std::num::NonZeroU16::new(ROWS).unwrap();
        let cols = std::num::NonZeroU16::new(COLS).unwrap();
        let s = Arc::new(Session {
            screen: Mutex::new(vt100::Parser::new(rows, cols, HISTORY)),
            out: broadcast::channel(BACKLOG).0,
            sizes: Mutex::new(Sizes::default()),
            input,
            stopped: std::sync::atomic::AtomicBool::new(false),
            killer: Mutex::new(child.clone_killer()),
            ended: Mutex::new(None),
            started: std::time::Instant::now(),
            ran: Mutex::new(None),
            on_stop: Mutex::new(cleanup),
            master: Mutex::new(pair.master),
        });
        let mut b = [0u8; 8];
        getrandom::getrandom(&mut b).map_err(|e| e.to_string())?;
        let id = format!("t-{}", hex::encode(b));
        // Output → the screen.
        let s2 = s.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let mut p = s2.screen.lock().unwrap();
                        p.process(&buf[..n]);
                        let _ = s2.out.send(Out::Bytes(buf[..n].into()));
                    }
                }
            }
        });
        // Exit → status.
        let s3 = s.clone();
        std::thread::spawn(move || {
            let code = child.wait().ok().map(|st| st.exit_code() as i32);
            *s3.ran.lock().unwrap() = Some(s3.started.elapsed());
            // Let the last output land before anyone reads the final screen.
            std::thread::sleep(Duration::from_millis(100));
            let _p = s3.screen.lock().unwrap();
            *s3.ended.lock().unwrap() = Some(code);
            let _ = s3.out.send(Out::Ended(code));
        });
        self.sessions.lock().unwrap().insert(id.clone(), s);
        Ok(id)
    }

    pub async fn pane(&self, id: &str) -> Pane {
        match self.get(id) {
            None => Pane::Gone,
            Some(s) => match *s.ended.lock().unwrap() {
                None => Pane::Alive,
                Some(status) => Pane::Dead { status },
            },
        }
    }

    /// How long the session ran (so far, if it's still running).
    pub fn ran_for(&self, id: &str) -> Option<Duration> {
        let s = self.get(id)?;
        let ran = *s.ran.lock().unwrap();
        Some(ran.unwrap_or_else(|| s.started.elapsed()))
    }

    /// The last `lines` lines (history included), as plain text.
    pub async fn capture(&self, id: &str, lines: u32) -> Result<String, String> {
        let s = self.get(id).ok_or("no such session")?;
        let mut p = s.screen.lock().unwrap();
        let (rows, cols) = p.screen().size();
        let (rows, cols) = (rows.get() as usize, cols.get());
        let want = (lines as usize).saturating_sub(rows);
        let history = p.screen().scrollback_len().min(want);
        let mut out: Vec<String> = Vec::with_capacity(history + rows);
        // Scrolled back by k, the top row on view is the k-th line above the screen.
        for k in (1..=history).rev() {
            p.screen_mut().set_scrollback(k);
            out.extend(p.screen().rows(0, cols).next());
        }
        p.screen_mut().set_scrollback(0);
        out.extend(p.screen().rows(0, cols));
        while out.last().map(|l| l.trim().is_empty()).unwrap_or(false) {
            out.pop();
        }
        Ok(out.iter().map(|l| l.trim_end()).collect::<Vec<_>>().join("\n"))
    }

    /// Queue input, waiting for room (a viewer's typing, from a blocking
    /// thread: a program that reads slowly slows the typist, as a terminal does).
    /// Gives up when the session is stopped or has ended.
    fn write(s: &Session, bytes: &[u8]) -> Result<(), String> {
        use std::sync::mpsc::TrySendError;
        let gone = || "could not type into the session: it stopped taking input".to_string();
        let mut bytes = bytes.to_vec();
        loop {
            match s.input.try_send(bytes) {
                Ok(()) => return Ok(()),
                Err(TrySendError::Disconnected(_)) => return Err(gone()),
                Err(TrySendError::Full(b)) => bytes = b,
            }
            if s.stopped.load(std::sync::atomic::Ordering::SeqCst) || s.ended.lock().unwrap().is_some() {
                return Err(gone());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Queue input without ever waiting. Err when the program isn't reading
    /// (the queue is full) or the session is gone.
    fn write_now(s: &Session, bytes: &[u8]) -> Result<(), String> {
        s.input.try_send(bytes.to_vec()).map_err(|e| match e {
            std::sync::mpsc::TrySendError::Full(_) => "could not type into the session: it isn't reading its input".to_string(),
            std::sync::mpsc::TrySendError::Disconnected(_) => "could not type into the session: it stopped taking input".to_string(),
        })
    }

    /// Type text and press Enter. Multi-line text goes in as one bracketed
    /// paste (when the program asked for those), so it lands as one message.
    pub async fn send(&self, id: &str, text: &str) -> Result<(), String> {
        let s = self.get(id).ok_or("no such session")?;
        let paste = text.contains('\n') && s.screen.lock().unwrap().screen().bracketed_paste();
        if paste {
            Self::write_now(&s, format!("\x1b[200~{text}\x1b[201~").as_bytes())?;
        } else {
            Self::write_now(&s, text.replace('\n', "\r").as_bytes())?;
        }
        // Enter on its own, a moment later, so it isn't read as part of a paste.
        tokio::time::sleep(Duration::from_millis(80)).await;
        Self::write_now(&s, b"\r")
    }

    /// Ask the program to quit (Ctrl+C twice, which exits Claude Code), kill
    /// it if it doesn't, run its cleanup, and forget the session. Never
    /// waits on input: if the program isn't reading what's typed (the
    /// Ctrl+C can't be queued), it's killed straight away.
    pub async fn stop(&self, id: &str) {
        let Some(s) = self.get(id) else { return };
        if s.ended.lock().unwrap().is_none() {
            let asked = Self::write_now(&s, b"\x03").is_ok();
            s.stopped.store(true, std::sync::atomic::Ordering::SeqCst);
            if asked {
                tokio::time::sleep(Duration::from_millis(300)).await;
                let _ = Self::write_now(&s, b"\x03");
                for _ in 0..20 {
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    if s.ended.lock().unwrap().is_some() {
                        break;
                    }
                }
            }
            if s.ended.lock().unwrap().is_none() {
                let _ = s.killer.lock().unwrap().kill();
            }
        }
        // Even if it had already ended: the local process can die (or be
        // killed) while what it started in the sandbox lives on.
        let cleanup = s.on_stop.lock().unwrap().take();
        if let Some(f) = cleanup {
            let _ = tokio::task::spawn_blocking(f).await;
        }
        self.sessions.lock().unwrap().remove(id);
    }

    /// Attach a viewer whose terminal is `rows`×`cols`: the session takes
    /// that size, and the viewer gets the screen to draw first (see
    /// [`Viewer::redraw`]) and the output from then on.
    pub fn attach(&self, id: &str, rows: u16, cols: u16) -> Result<(String, Viewer), String> {
        let s = self.get(id).ok_or("no such session")?;
        let vid = {
            let mut z = s.sizes.lock().unwrap();
            z.next += 1;
            let vid = z.next;
            z.viewers.insert(vid, clamp_size(rows, cols));
            z.active = Some(vid);
            vid
        };
        let mut v = Viewer { session: s.clone(), id: vid, rx: None };
        v.apply(clamp_size(rows, cols));
        let p = s.screen.lock().unwrap();
        if s.ended.lock().unwrap().is_some() {
            drop(p);
            return Err("the session has exited".into());
        }
        v.rx = Some(s.out.subscribe());
        let screen = redraw(&p);
        drop(p);
        Ok((screen, v))
    }

    /// How many viewers are attached to a session.
    pub fn viewers(&self, id: &str) -> usize {
        self.get(id).map(|s| s.sizes.lock().unwrap().viewers.len()).unwrap_or(0)
    }

    /// The session's terminal size (rows, cols).
    pub fn size(&self, id: &str) -> Option<(u16, u16)> {
        let s = self.get(id)?;
        let p = s.screen.lock().unwrap();
        let (r, c) = p.screen().size();
        Some((r.get(), c.get()))
    }

    /// True once Crowmark is shutting down (sessions ending then aren't news).
    pub fn closing(&self) -> bool {
        self.closing.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Stop every session (Crowmark is shutting down).
    pub async fn stop_all(&self) {
        self.closing.store(true, std::sync::atomic::Ordering::SeqCst);
        let ids: Vec<String> = self.sessions.lock().unwrap().keys().cloned().collect();
        // All at once, so shutting down takes as long as the slowest one.
        let mut set = tokio::task::JoinSet::new();
        for id in ids {
            let me = self.clone();
            set.spawn(async move { me.stop(&id).await });
        }
        while set.join_next().await.is_some() {}
    }
}

fn clamp_size(rows: u16, cols: u16) -> (u16, u16) {
    (rows.clamp(2, 1000), cols.clamp(10, 1000))
}

/// What a terminal that's just attached writes to show the screen as it is:
/// clear, the contents with their colours, the cursor, and the input modes
/// the program asked for (bracketed paste, mouse, keypad).
fn redraw(p: &vt100::Parser) -> String {
    let sc = p.screen();
    let mut s = String::new();
    s.push_str(if sc.alternate_screen() { "\x1b[?1049h" } else { "\x1b[?1049l" });
    s.push_str("\x1b[0m\x1b[H\x1b[2J");
    s.push_str(&sc.state_formatted());
    s
}

/// One attached terminal. Dropping it detaches.
pub struct Viewer {
    session: Arc<Session>,
    id: u64,
    rx: Option<broadcast::Receiver<Out>>,
}

/// What [`Viewer::next`] returns.
#[derive(Debug)]
pub enum Next {
    Bytes(Arc<[u8]>),
    /// It fell behind: draw this (the whole screen) instead of what it missed.
    Redraw(String),
    Ended(Option<i32>),
    /// The session was stopped (cancelled, finished, Crowmark shutting down).
    Closed,
}

impl Viewer {
    /// The next thing to show.
    pub async fn next(&mut self) -> Next {
        let rx = self.rx.as_mut().expect("attached");
        match rx.recv().await {
            Ok(Out::Bytes(b)) => Next::Bytes(b),
            Ok(Out::Ended(code)) => Next::Ended(code),
            Err(broadcast::error::RecvError::Closed) => Next::Closed,
            Err(broadcast::error::RecvError::Lagged(_)) => {
                // Start again from the screen as it is now, with nothing missed in between.
                let p = self.session.screen.lock().unwrap();
                *rx = self.session.out.subscribe();
                match *self.session.ended.lock().unwrap() {
                    Some(code) => Next::Ended(code),
                    None => Next::Redraw(redraw(&p)),
                }
            }
        }
    }

    /// Type into the session. The session takes this viewer's size if it
    /// didn't have it (it's the one in use now).
    pub fn input(&self, bytes: &[u8]) -> Result<(), String> {
        self.input_handle().input(bytes)
    }

    /// Something to type with from another thread (writes can block).
    pub fn input_handle(&self) -> Input {
        Input { session: self.session.clone(), id: self.id }
    }

    /// This viewer's terminal changed size.
    pub fn resize(&self, rows: u16, cols: u16) {
        let size = clamp_size(rows, cols);
        let active = {
            let mut z = self.session.sizes.lock().unwrap();
            z.viewers.insert(self.id, size);
            z.active == Some(self.id)
        };
        if active {
            self.apply(size);
        }
    }

    fn apply(&self, (rows, cols): (u16, u16)) {
        resize(&self.session, rows, cols);
    }
}

/// Types into a session as one viewer (see [`Viewer::input`]).
pub struct Input {
    session: Arc<Session>,
    id: u64,
}

impl Input {
    pub fn input(&self, bytes: &[u8]) -> Result<(), String> {
        let mine = {
            let mut z = self.session.sizes.lock().unwrap();
            match z.viewers.get(&self.id).copied() {
                Some(size) if z.active != Some(self.id) => {
                    z.active = Some(self.id);
                    Some(size)
                }
                _ => None,
            }
        };
        if let Some((r, c)) = mine {
            resize(&self.session, r, c);
        }
        Terminals::write(&self.session, bytes)
    }
}

fn resize(s: &Session, rows: u16, cols: u16) {
    let mut p = s.screen.lock().unwrap();
    let (r, c) = p.screen().size();
    if (r.get(), c.get()) == (rows, cols) {
        return;
    }
    let _ = s.master.lock().unwrap().resize(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 });
    if let (Some(r), Some(c)) = (std::num::NonZeroU16::new(rows), std::num::NonZeroU16::new(cols)) {
        p.set_size(r, c);
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        // The size goes to the viewer that was in use before, else back to the default.
        let size = {
            let mut z = self.session.sizes.lock().unwrap();
            z.viewers.remove(&self.id);
            if z.active == Some(self.id) || z.viewers.is_empty() {
                z.active = z.viewers.keys().max().copied();
                Some(z.active.and_then(|a| z.viewers.get(&a).copied()).unwrap_or((ROWS, COLS)))
            } else {
                None
            }
        };
        if let Some((r, c)) = size {
            resize(&self.session, r, c);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    async fn wait_for(t: &Terminals, id: &str, what: &str) -> String {
        for _ in 0..100 {
            let s = t.capture(id, 200).await.unwrap();
            if s.contains(what) {
                return s;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("{what:?} never showed: {}", t.capture(id, 200).await.unwrap());
    }

    #[tokio::test]
    async fn open_type_read_exit_stop() {
        let t = Terminals::default();
        let d = tempfile::tempdir().unwrap();
        // A tiny interactive program: echoes lines, exits 3 on "bye".
        let prog = "while IFS= read -r l; do [ \"$l\" = bye ] && exit 3; echo \"got:$l\"; done";
        let id = t.open(d.path(), &["bash".into(), "-c".into(), prog.into()]).await.unwrap();
        assert_eq!(t.pane(&id).await, Pane::Alive);
        t.send(&id, "hello world").await.unwrap();
        wait_for(&t, &id, "got:hello world").await;
        // Lots of output: history is kept beyond the 50 visible rows.
        for i in 0..80 {
            t.send(&id, &format!("line{i}")).await.unwrap();
        }
        let s = wait_for(&t, &id, "got:line79").await;
        assert!(s.contains("got:line0"), "history kept");
        assert!(!t.capture(&id, 20).await.unwrap().contains("got:line0"), "but only as much as asked");
        t.send(&id, "bye").await.unwrap();
        for _ in 0..100 {
            if t.pane(&id).await != Pane::Alive { break; }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(t.pane(&id).await, Pane::Dead { status: Some(3) });
        assert!(t.capture(&id, 200).await.unwrap().contains("got:line79"), "screen readable after exit");
        t.stop(&id).await;
        assert_eq!(t.pane(&id).await, Pane::Gone);
        assert_eq!(t.pane("t-nope").await, Pane::Gone);
    }

    #[tokio::test]
    async fn stop_kills_what_ignores_ctrl_c() {
        let t = Terminals::default();
        let d = tempfile::tempdir().unwrap();
        let id = t.open(d.path(), &["bash".into(), "-c".into(), "trap '' INT; echo ready; sleep 600".into()]).await.unwrap();
        wait_for(&t, &id, "ready").await;
        let started = std::time::Instant::now();
        t.stop(&id).await;
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(t.pane(&id).await, Pane::Gone);
    }

    /// M8: a program that never reads its input, and a viewer whose typing
    /// is stuck behind it: stop doesn't wait behind that typing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stop_never_waits_on_stuck_input() {
        let t = Terminals::default();
        let d = tempfile::tempdir().unwrap();
        let id = t.open(d.path(), &["bash".into(), "-c".into(), "trap '' INT; echo ready; sleep 600".into()]).await.unwrap();
        wait_for(&t, &id, "ready").await;
        let (_, v) = t.attach(&id, 24, 80).unwrap();
        // Typing until it blocks (the terminal's buffer, then the queue, fill up).
        let input = v.input_handle();
        // (Whole lines: a terminal drops, rather than holds, an over-long unfinished line.)
        let line = [&[b'x'; 127][..], b"\n"].concat().repeat(32);
        let typist = std::thread::spawn(move || { for _ in 0..(INPUT_QUEUE * 4) { if input.input(&line).is_err() { return false; } } true });
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!typist.is_finished(), "the typist is stuck behind a program that isn't reading");
        assert!(t.send(&id, "hello").await.unwrap_err().contains("isn't reading"), "the text box says so instead of waiting");
        let started = std::time::Instant::now();
        tokio::time::timeout(Duration::from_secs(20), t.stop(&id)).await.expect("stop returned");
        assert!(started.elapsed() < Duration::from_secs(3), "killed straight away: {:?}", started.elapsed());
        assert_eq!(t.pane(&id).await, Pane::Gone);
        drop(v);
        // The stuck typist is let go (its session is gone), not left hanging.
        let end = std::time::Instant::now() + Duration::from_secs(10);
        while !typist.is_finished() && std::time::Instant::now() < end { tokio::time::sleep(Duration::from_millis(50)).await; }
        assert!(typist.is_finished() && !typist.join().unwrap());
    }

    #[tokio::test]
    async fn stop_runs_the_cleanup_once() {
        let t = Terminals::default();
        let d = tempfile::tempdir().unwrap();
        let runs = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let r2 = runs.clone();
        let cleanup: Cleanup = Box::new(move || { r2.fetch_add(1, std::sync::atomic::Ordering::SeqCst); });
        let id = t.open_with_cleanup(d.path(), &["bash".into(), "-c".into(), "echo ready; exit 0".into()], Some(cleanup)).await.unwrap();
        wait_for(&t, &id, "ready").await;
        for _ in 0..100 {
            if t.pane(&id).await != Pane::Alive { break; }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 0, "not on its own exit");
        t.stop(&id).await;
        t.stop(&id).await;
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1, "on stop, even after it exited; once");
        let r3 = runs.clone();
        let id = t.open_with_cleanup(d.path(), &["bash".into(), "-c".into(), "echo up; sleep 600".into()], Some(Box::new(move || { r3.fetch_add(1, std::sync::atomic::Ordering::SeqCst); }))).await.unwrap();
        wait_for(&t, &id, "up").await;
        t.stop_all().await;
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 2, "stop_all too");
    }

    /// Output until `what` shows (or the session ends).
    async fn read_until(v: &mut Viewer, what: &str) -> String {
        let mut got = String::new();
        let r = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match v.next().await {
                    Next::Bytes(b) => got.push_str(&String::from_utf8_lossy(&b)),
                    Next::Redraw(s) => got.push_str(&s),
                    other => { got.push_str(&format!("<{other:?}>")); return; }
                }
                if got.contains(what) { return; }
            }
        }).await;
        assert!(r.is_ok() && got.contains(what), "{what:?} never came: {got:?}");
        got
    }

    #[tokio::test]
    async fn attached_viewers_share_one_session() {
        let t = Terminals::default();
        let d = tempfile::tempdir().unwrap();
        let prog = "echo ready; while IFS= read -r l; do case \"$l\" in size) stty size;; flood) seq 1 200000;; bye) exit 3;; *) echo \"got:$l\";; esac; done";
        let id = t.open(d.path(), &["bash".into(), "-c".into(), prog.into()]).await.unwrap();
        wait_for(&t, &id, "ready").await;
        assert_eq!((t.size(&id), t.viewers(&id)), (Some((ROWS, COLS)), 0));

        let (screen, mut a) = t.attach(&id, 24, 80).unwrap();
        assert!(screen.contains("ready") && screen.contains("\x1b[2J"), "the screen as it is: {screen:?}");
        assert_eq!((t.size(&id), t.viewers(&id)), (Some((24, 80)), 1), "the session takes the terminal's size");
        a.input(b"hello\r").unwrap();
        read_until(&mut a, "got:hello").await;

        let (screen, mut b) = t.attach(&id, 30, 100).unwrap();
        assert!(screen.contains("got:hello"), "a second viewer sees the same screen");
        assert_eq!(t.size(&id), Some((30, 100)), "the newest viewer's size");
        b.input(b"from b\r").unwrap();
        read_until(&mut a, "got:from b").await;
        read_until(&mut b, "got:from b").await;
        assert!(t.capture(&id, 100).await.unwrap().contains("got:from b"), "and the browser's text view");
        a.input(b"size\r").unwrap();
        read_until(&mut b, "24 80").await;
        assert_eq!(t.size(&id), Some((24, 80)), "typing makes a viewer's size the session's");
        b.resize(40, 120);
        assert_eq!(t.size(&id), Some((24, 80)), "another viewer's resize waits until it's in use");
        a.resize(25, 90);
        assert_eq!(t.size(&id), Some((25, 90)), "the viewer in use resizes it");
        b.input(b"size\r").unwrap();
        read_until(&mut a, "40 120").await;
        drop(b);
        assert_eq!((t.size(&id), t.viewers(&id)), (Some((25, 90)), 1), "back to the viewer still there");
        drop(a);
        assert_eq!((t.size(&id), t.viewers(&id)), (Some((ROWS, COLS)), 0), "nobody attached: the default size");

        // A viewer that falls behind gets the whole screen again, not a gap.
        let (_, mut c) = t.attach(&id, 24, 80).unwrap();
        c.input(b"flood\r").unwrap();
        wait_for(&t, &id, "200000").await;
        let mut redrawn = false;
        for _ in 0..(BACKLOG * 2) {
            match tokio::time::timeout(Duration::from_secs(10), c.next()).await.expect("output or a redraw") {
                Next::Redraw(s) => { redrawn = true; assert!(s.contains("200000"), "{s:?}"); break; }
                Next::Bytes(_) => {}
                other => panic!("{other:?}"),
            }
        }
        assert!(redrawn, "fell behind → redraw");
        c.input(b"bye\r").unwrap();
        let end = read_until(&mut c, "<Ended").await;
        assert!(end.contains("<Ended(Some(3))>"), "{end:?}");
        drop(c);
        assert!(t.attach(&id, 24, 80).err().unwrap().contains("exited"));
        t.stop(&id).await;
        assert!(t.attach(&id, 24, 80).is_err());
    }

    #[tokio::test]
    async fn stopping_a_session_closes_its_viewers() {
        let t = Terminals::default();
        let d = tempfile::tempdir().unwrap();
        let id = t.open(d.path(), &["bash".into(), "-c".into(), "trap '' INT; echo ready; sleep 600".into()]).await.unwrap();
        wait_for(&t, &id, "ready").await;
        let (_, mut v) = t.attach(&id, 24, 80).unwrap();
        let stop = { let t = t.clone(); let id = id.clone(); tokio::spawn(async move { t.stop(&id).await }) };
        let got = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                match v.next().await {
                    Next::Bytes(_) | Next::Redraw(_) => {}
                    other => return other,
                }
            }
        }).await.unwrap();
        assert!(matches!(got, Next::Ended(_) | Next::Closed), "{got:?}");
        stop.await.unwrap();
    }

    #[tokio::test]
    async fn bad_program() {
        let t = Terminals::default();
        let d = tempfile::tempdir().unwrap();
        let r = t.open(d.path(), &["/definitely/not/here".into()]).await;
        // Either it fails to start, or it starts and dies at once.
        if let Ok(id) = r {
            for _ in 0..100 {
                if t.pane(&id).await != Pane::Alive { break; }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert!(matches!(t.pane(&id).await, Pane::Dead { .. }));
        }
    }
}
