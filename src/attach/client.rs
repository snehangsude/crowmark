//! The terminal side of `crowmark attach`: raw mode (crossterm, so the same
//! on Windows, macOS and Linux), what you type goes to the session as is,
//! what it prints comes back as is, and Ctrl+] detaches.

use futures_util::{SinkExt, StreamExt};
use std::io::{IsTerminal, Read, Write};
use std::time::{Duration, Instant};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::{self, Message};

use super::{parse_event, resize_message, Event};

/// What to press to detach, as shown to you.
pub const DETACH_KEY: &str = "Ctrl+]";

/// Ctrl+] as terminals send it: the byte 0x1d, or (once a program turned on
/// the kitty keyboard protocol) `CSI 93;5u`, with or without an event type.
const DETACH: [&[u8]; 3] = [b"\x1d", b"\x1b[93;5u", b"\x1b[93;5:1u"];

/// What to send of `input`, and whether it held the detach key (what came
/// after it isn't sent).
pub fn split_detach(input: &[u8]) -> (&[u8], bool) {
    let at = DETACH.iter().filter_map(|k| input.windows(k.len()).position(|w| w == *k)).min();
    match at {
        Some(i) => (&input[..i], true),
        None => (input, false),
    }
}

/// Output as text for a console that only takes whole UTF-8 characters
/// (Windows): a character split between two chunks waits for the rest;
/// bytes that aren't UTF-8 become U+FFFD.
#[derive(Default)]
pub struct Utf8Carry {
    pending: Vec<u8>,
}

impl Utf8Carry {
    pub fn push(&mut self, bytes: &[u8]) -> String {
        self.pending.extend_from_slice(bytes);
        let mut out = String::new();
        loop {
            match std::str::from_utf8(&self.pending) {
                Ok(s) => {
                    out.push_str(s);
                    self.pending.clear();
                    return out;
                }
                Err(e) => {
                    let good = e.valid_up_to();
                    out.push_str(std::str::from_utf8(&self.pending[..good]).expect("valid"));
                    match e.error_len() {
                        // Cut off mid-character: keep the start for next time.
                        None => {
                            self.pending.drain(..good);
                            return out;
                        }
                        Some(n) => {
                            out.push('\u{fffd}');
                            self.pending.drain(..good + n);
                        }
                    }
                }
            }
        }
    }
}

/// `http://host:port` → the attach WebSocket URL for `card`.
pub fn ws_url(base: &str, card: &str, rows: u16, cols: u16) -> Result<String, String> {
    let rest = base.strip_prefix("http://").ok_or_else(|| {
        if base.starts_with("https://") {
            "`crowmark attach` connects to Crowmark on this machine over http:// (set CROWMARK_URL to http://127.0.0.1:<port>)".to_string()
        } else {
            format!("CROWMARK_URL must start with http:// (got {base:?})")
        }
    })?;
    let host = rest.split('/').next().unwrap_or("");
    if host.is_empty() {
        return Err(format!("no host in {base:?}"));
    }
    let card: String = card.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect();
    Ok(format!("ws://{host}/api/cm/tasks/{card}/attach?rows={rows}&cols={cols}"))
}

/// `host:port` to connect to (port 80 if there's none).
fn address(ws: &str) -> String {
    let host = ws.trim_start_matches("ws://").split('/').next().unwrap_or("");
    let has_port = match host.rfind(']') {
        Some(i) => host[i..].contains(':'),
        None => host.contains(':'),
    };
    if has_port { host.to_string() } else { format!("{host}:80") }
}

/// Text from the server shown on your terminal: no control characters
/// (a card title can't move the cursor or retitle the window).
pub fn printable(s: &str) -> String {
    s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect()
}

/// Undo what the session's program set in your terminal: colours, hidden
/// cursor, bracketed paste, mouse reporting, keypad and keyboard modes, the
/// alternate screen.
pub fn reset_sequence(alternate: bool) -> String {
    let mut s = String::from("\x1b[0m\x1b[?25h\x1b[?2004l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1005l\x1b[?1006l\x1b[?1015l\x1b[?1l\x1b>\x1b[<u");
    if alternate {
        s.push_str("\x1b[?1049l");
    }
    s
}

pub struct Options {
    /// The server, `http://…`.
    pub base: String,
    pub token: String,
    pub card: String,
    /// Wait for Enter before exiting when the session ends or the connection
    /// drops (a terminal window Crowmark opened would close at once).
    pub pause_at_end: bool,
}

enum Outcome {
    Detached,
    Ended(String),
    Closed(String),
    Lost(String),
}

/// Run it; returns the exit code.
pub fn run(o: &Options) -> i32 {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        eprintln!("crowmark: `attach` needs a terminal (run it in one, not with its input or output redirected)");
        return 2;
    }
    let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("crowmark: {e}");
            return 2;
        }
    };
    rt.block_on(session(o))
}

fn connect_error(base: &str, e: tungstenite::Error) -> String {
    match e {
        tungstenite::Error::Http(r) => {
            let code = r.status();
            let detail = r.body().as_ref().and_then(|b| serde_json::from_slice::<serde_json::Value>(b).ok())
                .and_then(|v| v["detail"].as_str().map(str::to_string)).unwrap_or_else(|| format!("HTTP {code}"));
            if code == 401 {
                format!("Crowmark refused the token ({detail}). Is this the admin token of the Crowmark at {base}?")
            } else {
                detail
            }
        }
        e => format!("can't attach at {base}: {e}"),
    }
}

async fn session(o: &Options) -> i32 {
    let (cols, rows) = crossterm::terminal::size().unwrap_or((80, 24));
    let url = match ws_url(&o.base, &o.card, rows, cols) {
        Ok(u) => u,
        Err(e) => return fail(&e),
    };
    let mut req = match url.as_str().into_client_request() {
        Ok(r) => r,
        Err(e) => return fail(&e.to_string()),
    };
    match format!("Bearer {}", o.token).parse() {
        Ok(v) => { req.headers_mut().insert("Authorization", v); }
        Err(_) => return fail("the admin token isn't valid in a header"),
    }
    req.headers_mut().insert("X-Crowmark-Actor", "cli".parse().expect("header"));
    let tcp = match tokio::net::TcpStream::connect(address(&url)).await {
        Ok(t) => t,
        Err(e) => return fail(&format!("can't reach Crowmark at {} ({e}). Is `crowmark serve` running?", o.base)),
    };
    let _ = tcp.set_nodelay(true);
    let (mut ws, _) = match tokio_tungstenite::client_async(req, tcp).await {
        Ok(x) => x,
        Err(e) => return fail(&connect_error(&o.base, e)),
    };
    let title = match ws.next().await {
        Some(Ok(Message::Text(t))) => match parse_event(t.as_str()) {
            Some(Event::Hello { title, .. }) => title,
            Some(Event::Closed { message } | Event::Ended { message, .. }) => return fail(&message),
            None => return fail("Crowmark sent something unexpected"),
        },
        _ => return fail("the connection closed before the session showed"),
    };
    eprintln!("crowmark: attached to card {}: {}", o.card, printable(&title));
    eprintln!("crowmark: {DETACH_KEY} detaches (the session keeps running); the browser view keeps working.");

    let raw = match Raw::on() {
        Ok(r) => r,
        Err(e) => return fail(&format!("can't put the terminal in raw mode: {e}")),
    };
    let mut out = Output::default();
    // Window title (pushed, so it comes back after).
    let _ = out.write(format!("\x1b[22;0t\x1b]0;crowmark · {} · {DETACH_KEY} detaches\x07", printable(&o.card)).as_bytes());

    // What you type, read on its own thread (reads block).
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin();
        let mut buf = [0u8; 4096];
        loop {
            match stdin.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.blocking_send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });

    // A copy of the screen here: to put the last line back after the hint,
    // and to know what to undo at the end.
    let nz = |n: u16| std::num::NonZeroU16::new(n.max(1)).expect("non-zero");
    let mut mirror = vt100::Parser::new(nz(rows), nz(cols), 0);
    let mut size = (cols, rows);
    let mut first = true;
    let mut hint_until: Option<Instant> = None;
    let mut tick = tokio::time::interval(Duration::from_millis(200));
    let outcome = loop {
        tokio::select! {
            m = ws.next() => match m {
                Some(Ok(Message::Binary(b))) => {
                    mirror.process(&b);
                    if out.write(&b).is_err() {
                        break Outcome::Lost("can't write to this terminal".into());
                    }
                    if first {
                        // The whole screen is drawn: say how to detach, on the last line for a moment.
                        first = false;
                        let _ = out.write(format!("\x1b7\x1b[{};1H\x1b[0;7m crowmark: {DETACH_KEY} detaches \x1b[0m\x1b8", size.1).as_bytes());
                        hint_until = Some(Instant::now() + Duration::from_secs(4));
                    }
                }
                Some(Ok(Message::Text(t))) => match parse_event(t.as_str()) {
                    Some(Event::Ended { message, .. }) => break Outcome::Ended(message),
                    Some(Event::Closed { message }) => break Outcome::Closed(message),
                    _ => {}
                },
                Some(Ok(Message::Close(_))) | None => break Outcome::Lost("Crowmark closed the connection".into()),
                Some(Err(e)) => break Outcome::Lost(e.to_string()),
                Some(Ok(_)) => {}
            },
            input = rx.recv() => match input {
                Some(bytes) => {
                    let (send, detach) = split_detach(&bytes);
                    if !send.is_empty() && ws.send(Message::Binary(send.to_vec().into())).await.is_err() {
                        break Outcome::Lost("the connection dropped".into());
                    }
                    if detach {
                        let _ = tokio::time::timeout(Duration::from_secs(1), ws.close(None)).await;
                        break Outcome::Detached;
                    }
                }
                None => {
                    let _ = tokio::time::timeout(Duration::from_secs(1), ws.close(None)).await;
                    break Outcome::Detached;
                }
            },
            _ = tick.tick() => {
                if let Ok(now) = crossterm::terminal::size() {
                    if now != size {
                        size = now;
                        mirror.set_size(nz(now.1), nz(now.0));
                        if ws.send(Message::Text(resize_message(now.1, now.0).into())).await.is_err() {
                            break Outcome::Lost("the connection dropped".into());
                        }
                    }
                }
                if hint_until.is_some_and(|t| Instant::now() > t) {
                    hint_until = None;
                    // Put back the line the hint covered, as the session has it.
                    let last = size.1.saturating_sub(1);
                    let line = mirror.screen().rows_formatted(0, size.0).nth(last as usize).unwrap_or_default();
                    let mut b = format!("\x1b7\x1b[{};1H\x1b[0m\x1b[2K", size.1).into_bytes();
                    b.extend_from_slice(line.as_bytes());
                    b.extend_from_slice(b"\x1b8");
                    let _ = out.write(&b);
                }
            }
        }
    };
    drop(ws);
    let alternate = mirror.screen().alternate_screen();
    let _ = out.write(format!("{}\x1b[23;0t", reset_sequence(alternate)).as_bytes());
    if !alternate {
        let _ = out.write(format!("\x1b[{};1H", size.1).as_bytes());
    }
    drop(raw);
    let _ = out.write(b"\r\n");
    let card = printable(&o.card);
    let (msg, code) = match &outcome {
        Outcome::Detached => (format!("detached from card {card}; its session keeps running (`crowmark attach {card}` to come back)"), 0),
        Outcome::Ended(m) => (format!("card {card}: {m}. Reopen it in Crowmark to continue."), 0),
        Outcome::Closed(m) => (format!("card {card}: {m} (the card was finished or cancelled, or Crowmark stopped)."), 0),
        Outcome::Lost(m) => (format!("lost the connection to Crowmark at {}: {m}", o.base), 1),
    };
    eprintln!("crowmark: {msg}");
    if o.pause_at_end && !matches!(outcome, Outcome::Detached) {
        eprintln!("Press Enter to close this window.");
        let _ = rx.recv().await;
    }
    code
}

/// Your terminal's output (on Windows, whole UTF-8 characters only).
#[derive(Default)]
struct Output {
    #[cfg(windows)]
    carry: Utf8Carry,
}

impl Output {
    fn write(&mut self, b: &[u8]) -> std::io::Result<()> {
        let mut out = std::io::stdout().lock();
        #[cfg(windows)]
        out.write_all(self.carry.push(b).as_bytes())?;
        #[cfg(not(windows))]
        out.write_all(b)?;
        out.flush()
    }
}

fn fail(msg: &str) -> i32 {
    eprintln!("crowmark: {msg}");
    2
}

/// Raw mode while it lives (and on Windows, escape sequences both ways).
struct Raw {
    #[cfg(windows)]
    saved: Option<win::Saved>,
}

impl Raw {
    fn on() -> std::io::Result<Raw> {
        #[cfg(windows)]
        let saved = win::save();
        crossterm::terminal::enable_raw_mode()?;
        #[cfg(windows)]
        win::vt_on();
        Ok(Raw {
            #[cfg(windows)]
            saved,
        })
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        let _ = crossterm::terminal::disable_raw_mode();
        #[cfg(windows)]
        if let Some(s) = self.saved.take() {
            win::restore(s);
        }
    }
}

/// Windows consoles: keys as VT sequences in (arrows, function keys), VT
/// sequences understood out.
#[cfg(windows)]
mod win {
    use std::ffi::c_void;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetStdHandle(which: u32) -> *mut c_void;
        fn GetConsoleMode(h: *mut c_void, mode: *mut u32) -> i32;
        fn SetConsoleMode(h: *mut c_void, mode: u32) -> i32;
    }
    const STD_INPUT_HANDLE: u32 = -10i32 as u32;
    const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
    const ENABLE_VIRTUAL_TERMINAL_INPUT: u32 = 0x0200;
    const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x0004;

    pub struct Saved(u32, u32);

    fn mode(which: u32) -> Option<u32> {
        let mut m = 0u32;
        // SAFETY: a standard handle and a pointer to a local.
        (unsafe { GetConsoleMode(GetStdHandle(which), &mut m) } != 0).then_some(m)
    }

    fn set(which: u32, m: u32) {
        // SAFETY: a standard handle; a failure leaves the mode as it was.
        unsafe { SetConsoleMode(GetStdHandle(which), m) };
    }

    pub fn save() -> Option<Saved> {
        Some(Saved(mode(STD_INPUT_HANDLE)?, mode(STD_OUTPUT_HANDLE)?))
    }

    pub fn vt_on() {
        if let Some(m) = mode(STD_INPUT_HANDLE) {
            set(STD_INPUT_HANDLE, m | ENABLE_VIRTUAL_TERMINAL_INPUT);
        }
        if let Some(m) = mode(STD_OUTPUT_HANDLE) {
            set(STD_OUTPUT_HANDLE, m | ENABLE_VIRTUAL_TERMINAL_PROCESSING);
        }
    }

    pub fn restore(s: Saved) {
        set(STD_INPUT_HANDLE, s.0);
        set(STD_OUTPUT_HANDLE, s.1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detach_key() {
        assert_eq!(split_detach(b"hello\r"), (&b"hello\r"[..], false));
        assert_eq!(split_detach(b"ab\x1dcd"), (&b"ab"[..], true), "what follows Ctrl+] isn't sent");
        assert_eq!(split_detach(b"\x1d"), (&b""[..], true));
        assert_eq!(split_detach(b"x\x1b[93;5uy"), (&b"x"[..], true), "kitty keyboard protocol");
        assert_eq!(split_detach(b"\x1b[93;5:1u"), (&b""[..], true));
        assert_eq!(split_detach(b"\x1b[A\x03\x1b"), (&b"\x1b[A\x03\x1b"[..], false), "arrows, Ctrl+C, Esc pass through");
        assert_eq!(split_detach(b"\x1b[93;3u"), (&b"\x1b[93;3u"[..], false), "Alt+] isn't it");
    }

    #[test]
    fn utf8_split_between_chunks() {
        let mut c = Utf8Carry::default();
        let s = "héllo ✓ 🦀".as_bytes();
        let mut got = String::new();
        for chunk in s.chunks(1) {
            got.push_str(&c.push(chunk));
        }
        assert_eq!(got, "héllo ✓ 🦀");
        assert_eq!(c.push(b"a\xffb"), "a\u{fffd}b", "not UTF-8: replaced, not stuck");
        assert_eq!(c.push(b"\xe2\x9c"), "");
        assert_eq!(c.push(b"\x93!"), "✓!");
    }

    #[test]
    fn urls() {
        assert_eq!(ws_url("http://127.0.0.1:7878", "ab12cd34", 24, 80).unwrap(), "ws://127.0.0.1:7878/api/cm/tasks/ab12cd34/attach?rows=24&cols=80");
        assert_eq!(ws_url("http://[::1]:9/x", "a b/../c", 1, 2).unwrap(), "ws://[::1]:9/api/cm/tasks/a%20b%2F..%2Fc/attach?rows=1&cols=2");
        assert!(ws_url("https://crowmark.example", "x", 1, 1).unwrap_err().contains("http://"));
        assert!(ws_url("ftp://x", "x", 1, 1).is_err());
        assert!(ws_url("http://", "x", 1, 1).is_err());
        assert_eq!(address("ws://127.0.0.1:7878/api/x"), "127.0.0.1:7878");
        assert_eq!(address("ws://[::1]:7878/api/x"), "[::1]:7878");
        assert_eq!(address("ws://[::1]/api/x"), "[::1]:80");
        assert_eq!(address("ws://localhost/api/x"), "localhost:80");
    }

    #[test]
    fn titles_cant_drive_your_terminal() {
        assert_eq!(printable("Fix \x1b]0;pwned\x07 it\r\n"), "Fix  ]0;pwned  it  ");
        assert!(reset_sequence(true).ends_with("\x1b[?1049l") && !reset_sequence(false).contains("1049"));
    }
}
