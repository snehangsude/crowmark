//! `crowmark attach <card>`: your own terminal on a card's live session, the
//! one Crowmark holds for a manual build (see `term`). A second window onto
//! the same session: the browser view keeps working, and typing in either
//! goes to the same Claude.
//!
//! Transport: a WebSocket at `GET /api/cm/tasks/{id}/attach?rows=R&cols=C`,
//! behind the same gate as every `/api` route (admin token, or the browser
//! session with its Origin checked; the Host allowlist). One connection
//! carries both directions with no polling, and the CLI already speaks HTTP
//! to the server, so nothing else needs opening.
//!
//! Frames:
//! - client → server: **binary** = what the terminal sent (keystrokes,
//!   escape sequences, pastes), written to the session as is; **text** =
//!   JSON control: `{"resize":{"rows":R,"cols":C}}`.
//! - server → client: first a **text** `{"type":"hello",…}`, then **binary**
//!   output (the first binary frame is the whole screen to draw, see
//!   `term::Terminals::attach`); a **text** `{"type":"ended",…}` or
//!   `{"type":"closed",…}` when the session ends, then a close frame.
//!
//! Input here is raw terminal input, so `build::MAX_INPUT` and its
//! control-character rule (which guard the UI's text box and the API's
//! `send`) don't apply: a terminal must send Ctrl+C, Esc and arrow keys. It
//! is still only you (the admin token, or your browser session from this
//! host), as with `crowmark start`, which already gives you a raw terminal in
//! a sandbox. Frames are capped at 1 MiB. Keystrokes are not journaled;
//! attaching and detaching are (`session.attached`, `session.detached`).

pub mod client;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::sync::Arc;

use crate::app::{ApiError, App};
use crate::term::Next;

/// Largest frame either way.
pub const MAX_FRAME: usize = 1 << 20;

/// A text frame from the client.
#[derive(Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Control {
    pub resize: Option<Size>,
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize, Serialize)]
pub struct Size {
    pub rows: u16,
    pub cols: u16,
}

/// A text frame from the server.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Event {
    /// Sent first: the card, and the session's size now.
    Hello { card: String, title: String, rows: u16, cols: u16, viewers: usize },
    /// The program in the session exited.
    Ended { status: Option<i32>, message: String },
    /// The session was stopped (the card finished or was cancelled, or Crowmark is stopping).
    Closed { message: String },
}

pub fn parse_control(text: &str) -> Result<Control, String> {
    let c: Control = serde_json::from_str(text).map_err(|e| format!("bad control message: {e}"))?;
    if let Some(s) = c.resize {
        if s.rows == 0 || s.cols == 0 || s.rows > 1000 || s.cols > 1000 {
            return Err(format!("bad size {}x{}", s.rows, s.cols));
        }
    }
    Ok(c)
}

pub fn resize_message(rows: u16, cols: u16) -> String {
    serde_json::to_string(&Control { resize: Some(Size { rows, cols }) }).expect("json")
}

pub fn parse_event(text: &str) -> Option<Event> {
    serde_json::from_str(text).ok()
}

fn event_text(e: &Event) -> Message {
    Message::Text(serde_json::to_string(e).expect("json").into())
}

/// The handler for `GET /api/cm/tasks/{id}/attach`: refuses (with the
/// usual JSON error) cards that have no live session, then upgrades.
pub async fn handle(app: Arc<App>, actor: String, id: String, rows: u16, cols: u16, ws: Option<WebSocketUpgrade>) -> Response {
    let (t, pane) = match app.attachable(&id).await {
        Ok(x) => x,
        Err(e) => return e.into_response(),
    };
    let Some(ws) = ws else {
        return ApiError::Bad("this is a WebSocket endpoint: use `crowmark attach <card>`".into()).into_response();
    };
    let (rows, cols) = (if rows == 0 { 24 } else { rows }, if cols == 0 { 80 } else { cols });
    ws.max_message_size(MAX_FRAME).max_frame_size(MAX_FRAME).on_upgrade(move |socket| async move {
        run(app, actor, t.id, t.title, pane, rows, cols, socket).await;
    })
}

#[allow(clippy::too_many_arguments)]
async fn run(app: Arc<App>, actor: String, id: String, title: String, pane: String, rows: u16, cols: u16, mut socket: WebSocket) {
    let (screen, mut viewer) = match app.term.attach(&pane, rows, cols) {
        Ok(x) => x,
        Err(e) => {
            let _ = socket.send(event_text(&Event::Closed { message: e })).await;
            let _ = socket.send(Message::Close(None)).await;
            return;
        }
    };
    let viewers = app.term.viewers(&pane);
    let (r, c) = app.term.size(&pane).unwrap_or((rows, cols));
    let _ = app.record(Some(&id), "session.attached", &actor, json!({"viewers": viewers, "rows": r, "cols": c}));
    let hello = Event::Hello { card: id.clone(), title, rows: r, cols: c, viewers };
    let mut why = "connection lost";
    if socket.send(event_text(&hello)).await.is_ok() && socket.send(Message::Binary(screen.into_bytes().into())).await.is_ok() {
        why = loop {
            tokio::select! {
                out = viewer.next() => {
                    let (msg, end) = match out {
                        Next::Bytes(b) => (Message::Binary(b.to_vec().into()), None),
                        Next::Redraw(s) => (Message::Binary(s.into_bytes().into()), None),
                        Next::Ended(status) => {
                            let message = match status {
                                Some(0) | None => "the session exited".to_string(),
                                Some(n) => format!("the session exited with status {n}"),
                            };
                            (event_text(&Event::Ended { status, message }), Some("session ended"))
                        }
                        Next::Closed => (event_text(&Event::Closed { message: "the session was closed".into() }), Some("session closed")),
                    };
                    if socket.send(msg).await.is_err() {
                        break "connection lost";
                    }
                    if let Some(w) = end {
                        let _ = socket.send(Message::Close(None)).await;
                        break w;
                    }
                }
                m = socket.recv() => match m {
                    None | Some(Err(_)) => break "connection lost",
                    Some(Ok(Message::Close(_))) => break "detached",
                    Some(Ok(Message::Binary(b))) => {
                        // A blocking write (the program may be slow to read): off the async workers.
                        let input = viewer.input_handle();
                        let r = tokio::task::spawn_blocking(move || input.input(&b)).await;
                        if !matches!(r, Ok(Ok(()))) {
                            break "the session stopped taking input";
                        }
                    }
                    Some(Ok(Message::Text(t))) => match parse_control(t.as_str()) {
                        Ok(Control { resize: Some(s) }) => viewer.resize(s.rows, s.cols),
                        Ok(_) => {}
                        Err(_) => break "bad control message",
                    },
                    Some(Ok(_)) => {} // ping/pong: answered for us
                },
            }
        };
    }
    drop(viewer);
    let _ = app.record(Some(&id), "session.detached", &actor, json!({"why": why, "viewers": app.term.viewers(&pane)}));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_frames() {
        assert_eq!(parse_control(&resize_message(40, 120)).unwrap(), Control { resize: Some(Size { rows: 40, cols: 120 }) });
        assert_eq!(resize_message(3, 9), r#"{"resize":{"rows":3,"cols":9}}"#);
        assert_eq!(parse_control("{}").unwrap(), Control { resize: None });
        for bad in ["", "x", r#"{"resize":{"rows":0,"cols":80}}"#, r#"{"resize":{"rows":24,"cols":5000}}"#, r#"{"resize":{"rows":-1,"cols":80}}"#,
                    r#"{"type":"input","data":"rm -rf /"}"#, r#"{"resize":{"rows":24}}"#] {
            assert!(parse_control(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn events() {
        let all = [
            Event::Hello { card: "ab12cd34".into(), title: "Fix \"it\"".into(), rows: 50, cols: 220, viewers: 2 },
            Event::Ended { status: Some(3), message: "the session exited with status 3".into() },
            Event::Ended { status: None, message: "the session exited".into() },
            Event::Closed { message: "the session was closed".into() },
        ];
        for e in all {
            let text = serde_json::to_string(&e).unwrap();
            assert_eq!(parse_event(&text), Some(e), "{text}");
        }
        assert_eq!(serde_json::to_value(Event::Closed { message: "m".into() }).unwrap(), json!({"type": "closed", "message": "m"}));
        assert_eq!(parse_event("{\"type\":\"nope\"}"), None);
        assert_eq!(parse_event("not json"), None);
    }
}
