//! The one HTTP server: board + dispatcher APIs, sign-in, and the web UI
//! (embedded in the binary, so the Docker image is just this file).

use axum::extract::{Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;

use crate::app::App;
use crate::auth::{self, AuthOutcome, Tokens, SESSION_COOKIE, SESSION_TTL};
use crate::board::Board;

macro_rules! web {
    ($($name:literal => $mime:literal),* $(,)?) => {
        fn asset(name: &str) -> Option<(&'static [u8], &'static str)> {
            match name {
                $($name => Some((include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/web/", $name)), $mime)),)*
                _ => None,
            }
        }
    };
}

web! {
    "app.js" => "text/javascript; charset=utf-8",
    "styles.css" => "text/css; charset=utf-8",
    "marked.min.js" => "text/javascript; charset=utf-8",
    "purify.min.js" => "text/javascript; charset=utf-8",
    "xterm.min.js" => "text/javascript; charset=utf-8",
    "xterm-addon-fit.min.js" => "text/javascript; charset=utf-8",
    "xterm-addon-web-links.min.js" => "text/javascript; charset=utf-8",
    "xterm.css" => "text/css; charset=utf-8",
    "index.html" => "text/html; charset=utf-8",
    "login.html" => "text/html; charset=utf-8",
    "site.webmanifest" => "application/manifest+json",
    "favicon.ico" => "image/x-icon",
    "favicon.svg" => "image/svg+xml",
    "favicon-16x16.png" => "image/png",
    "favicon-32x32.png" => "image/png",
    "apple-touch-icon.png" => "image/png",
    "android-chrome-192x192.png" => "image/png",
    "android-chrome-512x512.png" => "image/png",
    "fonts/iAWriterMonoS-Bold.woff2" => "font/woff2",
    "fonts/iAWriterMonoS-BoldItalic.woff2" => "font/woff2",
    "fonts/iAWriterMonoS-Italic.woff2" => "font/woff2",
    "fonts/iAWriterMonoS-Regular.woff2" => "font/woff2",
    "fonts/iAWriterQuattroS-Bold.woff2" => "font/woff2",
    "fonts/iAWriterQuattroS-BoldItalic.woff2" => "font/woff2",
    "fonts/iAWriterQuattroS-Italic.woff2" => "font/woff2",
    "fonts/iAWriterQuattroS-Regular.woff2" => "font/woff2",
}

#[derive(Clone)]
pub struct Ctx {
    pub tokens: Arc<Tokens>,
    pub board: Arc<Board>,
}

pub fn router(tokens: Arc<Tokens>, board: Arc<Board>, app: Arc<App>) -> Router {
    let ctx = Ctx { tokens: tokens.clone(), board: board.clone() };
    let open = Router::new()
        .route("/", get(index))
        .route("/static/{*path}", get(static_file))
        .route("/api/health", get(health))
        .route("/api/session", post(sign_in).delete(sign_out))
        .with_state(ctx.clone());
    Router::new()
        .merge(open)
        .merge(crate::board::routes().with_state(board))
        .merge(crate::api::router(app))
        .layer(middleware::from_fn_with_state(ctx, gate))
}

fn header_str<'a>(h: &'a HeaderMap, name: header::HeaderName) -> Option<&'a str> {
    h.get(name).and_then(|v| v.to_str().ok())
}

/// The Host header. One that isn't text, or more than one, comes back as a
/// value `auth::host_allowed` refuses (not as no header, which it allows).
fn host_header(h: &HeaderMap) -> Option<&str> {
    let mut all = h.get_all(header::HOST).iter();
    let first = all.next()?;
    if all.next().is_some() {
        return Some(" ");
    }
    Some(first.to_str().unwrap_or(" "))
}

pub fn cookie_value<'a>(h: &'a HeaderMap, name: &str) -> Option<&'a str> {
    h.get_all(header::COOKIE).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(';')).find_map(|kv| {
        let (k, v) = kv.trim().split_once('=')?;
        (k == name).then_some(v)
    })
}

fn deny(code: StatusCode, detail: &str) -> Response {
    let mut r = (code, Json(json!({"detail": detail}))).into_response();
    if code == StatusCode::UNAUTHORIZED {
        r.headers_mut().insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    }
    r
}

/// A WebSocket handshake (by either header, so neither can be left out to dodge the check).
fn is_websocket(h: &HeaderMap) -> bool {
    h.contains_key(header::SEC_WEBSOCKET_KEY)
        || h.get_all(header::UPGRADE).iter().any(|v| v.to_str().map(|s| s.to_ascii_lowercase().contains("websocket")).unwrap_or(true))
}

/// Every request passes here: who is it, and may they do this?
async fn gate(State(ctx): State<Ctx>, mut req: Request, next: Next) -> Response {
    let h = req.headers();
    let r = auth::Req {
        method: req.method().as_str(),
        path: req.uri().path(),
        authorization: header_str(h, header::AUTHORIZATION),
        actor_header: h.get("x-crowmark-actor").and_then(|v| v.to_str().ok()),
        cookie: cookie_value(h, SESSION_COOKIE),
        origin: header_str(h, header::ORIGIN),
        host: host_header(h),
        sec_fetch_site: h.get("sec-fetch-site").and_then(|v| v.to_str().ok()),
        websocket: is_websocket(h),
    };
    match auth::authenticate(&ctx.tokens, &r) {
        AuthOutcome::Public => next.run(req).await,
        AuthOutcome::Ok(p) => {
            req.extensions_mut().insert(p);
            next.run(req).await
        }
        AuthOutcome::Unauthenticated => deny(StatusCode::UNAUTHORIZED, "Sign in, or send Authorization: Bearer <token>."),
        AuthOutcome::Forbidden(m) => deny(StatusCode::FORBIDDEN, m),
        AuthOutcome::Bad(m) => deny(StatusCode::BAD_REQUEST, m),
    }
}

fn session_cookie(tokens: &Tokens) -> HeaderValue {
    HeaderValue::from_str(&format!("{SESSION_COOKIE}={}; Max-Age={SESSION_TTL}; Path=/; HttpOnly; SameSite=Strict", tokens.make_cookie(None))).unwrap()
}

async fn sign_in(State(ctx): State<Ctx>, Json(body): Json<Value>) -> Response {
    let token = body.get("token").and_then(Value::as_str).unwrap_or("");
    if token.is_empty() || !ctx.tokens.is_admin(token) {
        return deny(StatusCode::UNAUTHORIZED, "That isn't the admin token.");
    }
    let mut r = Json(json!({"ok": true})).into_response();
    r.headers_mut().insert(header::SET_COOKIE, session_cookie(&ctx.tokens));
    r
}

async fn sign_out() -> Response {
    let mut r = Json(json!({"ok": true})).into_response();
    r.headers_mut().insert(header::SET_COOKIE, HeaderValue::from_str(&format!("{SESSION_COOKIE}=; Max-Age=0; Path=/; HttpOnly; SameSite=Strict")).unwrap());
    r
}

fn page(name: &str, code: StatusCode) -> Response {
    let (bytes, mime) = asset(name).expect("embedded page");
    let mut r = (code, bytes).into_response();
    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    // "/" is the board or the sign-in page depending on the session: never cache it.
    r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

/// The board for a signed-in browser, else the sign-in page. `/?token=<admin>`
/// signs in and redirects to `/` so the token leaves the address bar.
async fn index(State(ctx): State<Ctx>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Response {
    if let Some(t) = q.get("token") {
        if ctx.tokens.is_admin(t) {
            let mut r = Redirect::to("/").into_response();
            *r.status_mut() = StatusCode::SEE_OTHER;
            r.headers_mut().insert(header::SET_COOKIE, session_cookie(&ctx.tokens));
            r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            return r;
        }
        return page("login.html", StatusCode::UNAUTHORIZED);
    }
    match cookie_value(&headers, SESSION_COOKIE) {
        Some(c) if ctx.tokens.verify_cookie(c, None) => page("index.html", StatusCode::OK),
        _ => page("login.html", StatusCode::OK),
    }
}

async fn static_file(axum::extract::Path(path): axum::extract::Path<String>) -> Response {
    match asset(&path) {
        Some((bytes, mime)) => {
            let mut r = bytes.into_response();
            r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
            r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
            r
        }
        None => (StatusCode::NOT_FOUND, "not found").into_response(),
    }
}

async fn health(State(ctx): State<Ctx>) -> Json<Value> {
    let _ = &ctx.board;
    Json(json!({"status": "healthy", "ok": true, "service": "crowmark", "version": env!("CARGO_PKG_VERSION")}))
}
