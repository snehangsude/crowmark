//! Who is calling. One token (yours) and the browser session it opens:
//! bearer `CROWMARK_ADMIN_TOKEN` (or the 0600 `admin.token` file in the data
//! dir, made on first start), or an HttpOnly, SameSite=Strict session cookie.
//! The master agent runs inside Crowmark, so it needs no token.

use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const SESSION_COOKIE: &str = "cm_session";
pub const SESSION_TTL: u64 = 30 * 24 * 3600;

#[derive(Debug, Clone)]
pub struct Principal {
    /// Recorded on events: "you" (browser), "admin" (API), or a named API client.
    pub actor: String,
}

pub struct Tokens {
    dir: PathBuf,
    admin: String,
}

/// The shortest token the server accepts from the environment.
pub const MIN_ENV_TOKEN: usize = 16;

/// The token for a scope if the environment sets it (`CROWMARK_<SCOPE>_TOKEN`).
/// Set means used: the CLI never falls back to the token file then (a wrong
/// one fails, saying so), and the server refuses to start on a short one.
pub fn env_token(scope: &str) -> Option<String> {
    std::env::var(format!("CROWMARK_{}_TOKEN", scope.to_uppercase())).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

pub fn token_path(dir: &Path, scope: &str) -> PathBuf {
    dir.join(format!("{scope}.token"))
}

/// Read (or create, 0600) the token for a scope, unless the env sets it.
pub fn load_token(dir: &Path, scope: &str) -> Result<String, String> {
    if let Some(t) = env_token(scope) {
        return Ok(t);
    }
    let path = token_path(dir, scope);
    if let Ok(s) = std::fs::read_to_string(&path) {
        let s = s.trim().to_string();
        if s.len() >= 32 {
            if crate::private::is_loose(&path) {
                crate::private::restrict(&path);
                eprintln!("note: {} was readable by others; made it private (consider rotating the token)", path.display());
            }
            return Ok(s);
        }
    }
    crate::private::dir(dir)?;
    let mut b = [0u8; 32];
    getrandom::getrandom(&mut b).map_err(|e| e.to_string())?;
    let tok = hex::encode(b);
    crate::private::write(&path, format!("{tok}\n").as_bytes())?;
    Ok(tok)
}

/// Replace a file-backed token. Refuses env-backed ones (change them where they're set).
pub fn rotate_token(dir: &Path, scope: &str) -> Result<String, String> {
    if env_token(scope).is_some() {
        return Err(format!("CROWMARK_{}_TOKEN is set in the environment; change it there.", scope.to_uppercase()));
    }
    let _ = std::fs::remove_file(token_path(dir, scope));
    load_token(dir, scope)
}

pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        k[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let inner = Sha256::new().chain_update(ipad).chain_update(msg).finalize();
    Sha256::new().chain_update(opad).chain_update(inner).finalize().into()
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

impl Tokens {
    pub fn load(dir: &Path) -> Result<Tokens, String> {
        if env_token("admin").is_some_and(|t| t.len() < MIN_ENV_TOKEN) {
            return Err(format!("CROWMARK_ADMIN_TOKEN is set but shorter than {MIN_ENV_TOKEN} characters: use a longer one (or unset it to use admin.token)"));
        }
        Ok(Tokens { dir: dir.to_path_buf(), admin: load_token(dir, "admin")? })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn is_admin(&self, presented: &str) -> bool {
        ct_eq(presented.as_bytes(), self.admin.as_bytes())
    }

    fn session_key(&self) -> [u8; 32] {
        Sha256::new().chain_update(b"crowmark-session-v1:").chain_update(self.admin.as_bytes()).finalize().into()
    }

    pub fn make_cookie(&self, now: Option<u64>) -> String {
        let expires = now.unwrap_or_else(now_secs) + SESSION_TTL;
        let mut n = [0u8; 9];
        getrandom::getrandom(&mut n).expect("random");
        let payload = format!("admin.{expires}.{}", hex::encode(n));
        let sig = hex::encode(hmac_sha256(&self.session_key(), payload.as_bytes()));
        format!("{payload}.{sig}")
    }

    pub fn verify_cookie(&self, value: &str, now: Option<u64>) -> bool {
        let parts: Vec<&str> = value.split('.').collect();
        let [scope, expires, nonce, sig] = parts[..] else { return false };
        let good = hex::encode(hmac_sha256(&self.session_key(), format!("{scope}.{expires}.{nonce}").as_bytes()));
        if !ct_eq(sig.as_bytes(), good.as_bytes()) || scope != "admin" {
            return false;
        }
        expires.parse::<u64>().map(|e| e > now.unwrap_or_else(now_secs)).unwrap_or(false)
    }
}

pub enum AuthOutcome {
    Public,
    Ok(Principal),
    Unauthenticated,
    Forbidden(&'static str),
    Bad(&'static str),
}

/// Header access, so this is testable without a web framework.
pub struct Req<'a> {
    pub method: &'a str,
    pub path: &'a str,
    pub authorization: Option<&'a str>,
    pub actor_header: Option<&'a str>,
    pub cookie: Option<&'a str>,
    pub origin: Option<&'a str>,
    pub host: Option<&'a str>,
    pub sec_fetch_site: Option<&'a str>,
    /// A WebSocket handshake. It's a GET, but it opens a channel that acts
    /// (`crowmark attach` types into a session), so a browser session needs
    /// the Origin check of a state-changing request.
    pub websocket: bool,
}

fn is_safe(method: &str) -> bool {
    matches!(method, "GET" | "HEAD" | "OPTIONS")
}

pub fn is_public(path: &str) -> bool {
    !path.starts_with("/api/") || path == "/api/health" || path == "/api/session"
}

fn valid_actor(s: &str) -> bool {
    !s.is_empty() && s.len() <= 32 && s.chars().next().unwrap().is_ascii_alphanumeric()
        && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// The Host a request names must be this machine (a DNS-rebinding page names
/// its own domain). `CROWMARK_ALLOWED_HOSTS` (comma-separated host names)
/// adds more, e.g. behind your own reverse proxy, or a name you reach the
/// Docker image by. Checked in the Docker image too: a published port is
/// still reachable from a page in your browser.
/// A request naming no Host (or an empty one) names neither, so it's refused too.
pub fn host_allowed(host: Option<&str>) -> bool {
    let Some(h) = host else { return false };
    // Anything but a plain host[:port] is refused, not guessed at.
    let Some(name) = host_name(h) else { return false };
    let name = name.to_ascii_lowercase();
    if name == "localhost" || name.parse::<std::net::IpAddr>().map(|ip| ip.is_loopback()).unwrap_or(false) {
        return true;
    }
    extra_host(&name)
}

/// A name `CROWMARK_ALLOWED_HOSTS` adds (lowercase).
fn extra_host(name: &str) -> bool {
    std::env::var("CROWMARK_ALLOWED_HOSTS").unwrap_or_default().split(',').map(|s| s.trim().to_ascii_lowercase()).any(|a| !a.is_empty() && a == name)
}

/// The browser's Origin is this server's own: same scheme, host and port.
/// Crowmark serves plain http, so `https://<host>` is another origin, unless
/// the host is one `CROWMARK_ALLOWED_HOSTS` adds (a reverse proxy that
/// serves Crowmark over https).
fn same_origin(origin: &str, host: &str) -> bool {
    if origin == format!("http://{host}") {
        return true;
    }
    origin == format!("https://{host}") && host_name(host).is_some_and(|n| extra_host(&n.to_ascii_lowercase()))
}

/// The host part of a Host header value `host[:port]` (IPv6 in brackets), or
/// None if it isn't one: empty, '@', '/', blanks, non-ASCII, a bad port.
fn host_name(h: &str) -> Option<&str> {
    let port_ok = |p: &str| !p.is_empty() && p.len() <= 5 && p.bytes().all(|b| b.is_ascii_digit()) && p.parse::<u16>().is_ok();
    if let Some(rest) = h.strip_prefix('[') {
        let (ip, after) = rest.split_once(']')?;
        if !(after.is_empty() || after.strip_prefix(':').is_some_and(port_ok)) {
            return None;
        }
        return ip.parse::<std::net::Ipv6Addr>().is_ok().then_some(ip);
    }
    let (name, port) = match h.split_once(':') {
        Some((n, p)) => (n, Some(p)),
        None => (h, None),
    };
    if port.is_some_and(|p| !port_ok(p)) {
        return None;
    }
    let ok = !name.is_empty() && name.len() <= 253 && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.' || b == b'_');
    ok.then_some(name)
}

pub fn authenticate(tokens: &Tokens, r: &Req) -> AuthOutcome {
    if !host_allowed(r.host) {
        return AuthOutcome::Forbidden("Host not allowed (set CROWMARK_ALLOWED_HOSTS to add one)");
    }
    if is_public(r.path) {
        return AuthOutcome::Public;
    }
    if let Some(h) = r.authorization {
        if h.len() > 7 && h[..7].eq_ignore_ascii_case("bearer ") {
            if !tokens.is_admin(h[7..].trim()) {
                return AuthOutcome::Unauthenticated;
            }
            let mut actor = "admin".to_string();
            if let Some(named) = r.actor_header.map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty()) {
                if !valid_actor(&named) {
                    return AuthOutcome::Bad("X-Crowmark-Actor must be 1-32 chars of a-z, 0-9, _ or -");
                }
                actor = named;
            }
            return AuthOutcome::Ok(Principal { actor });
        }
    }
    if let Some(c) = r.cookie {
        if tokens.verify_cookie(c, None) {
            if r.sec_fetch_site == Some("cross-site") {
                return AuthOutcome::Forbidden("Cross-site request refused");
            }
            if !is_safe(r.method) || r.websocket {
                let host = r.host.unwrap_or("");
                let ok = r.origin.is_some_and(|o| same_origin(o, host));
                if !ok {
                    return AuthOutcome::Forbidden("Origin missing or not this host");
                }
            }
            return AuthOutcome::Ok(Principal { actor: "you".into() });
        }
    }
    AuthOutcome::Unauthenticated
}

#[cfg(test)]
mod tests {

    #[test]
    fn hosts() {
        assert!(!host_allowed(None), "no Host names neither localhost nor a loopback address");
        for ok in [Some("127.0.0.1:7878"), Some("localhost:7878"), Some("[::1]:7878"), Some("LOCALHOST")] { assert!(host_allowed(ok), "{ok:?}"); }
        for bad in [Some("evil.example:7878"), Some("127.0.0.1.evil.example"), Some("10.0.0.2:7878")] { assert!(!host_allowed(bad), "{bad:?}"); }
        // Not a plain host[:port]: refused, whatever part of it looks local.
        for bad in ["", "evil.example:1@127.0.0.1", "127.0.0.1:80@evil", "127.0.0.1 evil", "localhost:abc", "localhost:", "localhost:99999",
                    "127.0.0.1/evil", "evil\u{e9}.example", "localhost\t", "[::1", "[::1]x", "[::1]:", "[evil]", "::1", "127.0.0.1:80:80", " localhost"] {
            assert!(!host_allowed(Some(bad)), "{bad:?}");
        }
        assert!(host_allowed(Some("[::1]")) && host_allowed(Some("127.0.0.1")));
    }

    use super::*;

    fn req<'a>(method: &'a str, path: &'a str) -> Req<'a> {
        Req { method, path, authorization: None, actor_header: None, cookie: None, origin: None, host: Some("127.0.0.1:7878"), sec_fetch_site: None, websocket: false }
    }

    #[test]
    fn hmac_matches_rfc4231() {
        // RFC 4231 test case 2.
        let mac = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(hex::encode(mac), "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843");
    }

    #[test]
    fn bearer_token() {
        let dir = tempfile::tempdir().unwrap();
        let t = Tokens::load(dir.path()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(token_path(dir.path(), "admin")).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert_eq!(Tokens::load(dir.path()).unwrap().admin, t.admin, "stable across restarts");
        let admin = format!("Bearer {}", t.admin);
        let call = |m: &'static str, p: &'static str, auth: &str| -> &'static str {
            let mut r = req(m, p);
            r.authorization = Some(auth);
            match authenticate(&t, &r) { AuthOutcome::Ok(_) => "ok", AuthOutcome::Forbidden(_) => "403", AuthOutcome::Unauthenticated => "401", AuthOutcome::Bad(_) => "400", AuthOutcome::Public => "public" }
        };
        assert_eq!(call("GET", "/", "x"), "public");
        assert_eq!(call("GET", "/api/health", "x"), "public");
        assert_eq!(call("GET", "/api/tasks", "Bearer nope"), "401");
        assert_eq!(call("GET", "/api/tasks", &format!("Bearer {}x", t.admin)), "401");
        assert_eq!(call("DELETE", "/api/tasks/x", &admin), "ok");
        assert_eq!(call("POST", "/api/cm/tasks/a/approve", &admin), "ok");
        let mut r = req("POST", "/api/tasks");
        r.authorization = Some(&admin);
        r.actor_header = Some("Bad Actor!");
        assert!(matches!(authenticate(&t, &r), AuthOutcome::Bad(_)));
        r.actor_header = Some("ci-bot");
        assert!(matches!(authenticate(&t, &r), AuthOutcome::Ok(p) if p.actor == "ci-bot"));
    }

    #[test]
    fn browser_cookie() {
        let dir = tempfile::tempdir().unwrap();
        let t = Tokens::load(dir.path()).unwrap();
        let c = t.make_cookie(None);
        assert!(t.verify_cookie(&c, None));
        assert!(!t.verify_cookie(&t.make_cookie(Some(0)), None), "expired");
        assert!(!t.verify_cookie(&c.replace("admin.", "agent."), None), "tampered");
        assert!(!t.verify_cookie("garbage", None));

        let mut r = req("GET", "/api/tasks");
        r.cookie = Some(&c);
        assert!(matches!(authenticate(&t, &r), AuthOutcome::Ok(p) if p.actor == "you"));
        r.sec_fetch_site = Some("cross-site");
        assert!(matches!(authenticate(&t, &r), AuthOutcome::Forbidden(_)));
        let mut w = req("POST", "/api/tasks");
        w.cookie = Some(&c);
        assert!(matches!(authenticate(&t, &w), AuthOutcome::Forbidden(_)), "unsafe method needs Origin");
        w.origin = Some("http://evil.example");
        assert!(matches!(authenticate(&t, &w), AuthOutcome::Forbidden(_)));
        w.origin = Some("https://127.0.0.1:7878");
        assert!(matches!(authenticate(&t, &w), AuthOutcome::Forbidden(_)), "https is another origin: Crowmark serves http");
        w.origin = Some("http://127.0.0.1:7879");
        assert!(matches!(authenticate(&t, &w), AuthOutcome::Forbidden(_)), "another port");
        w.origin = Some("http://127.0.0.1:7878");
        assert!(matches!(authenticate(&t, &w), AuthOutcome::Ok(_)));

        // A WebSocket (attach) is a GET that acts: Origin checked like a POST.
        let mut ws = req("GET", "/api/cm/tasks/a/attach");
        ws.cookie = Some(&c);
        ws.websocket = true;
        assert!(matches!(authenticate(&t, &ws), AuthOutcome::Forbidden(_)), "no Origin");
        ws.origin = Some("http://evil.example");
        assert!(matches!(authenticate(&t, &ws), AuthOutcome::Forbidden(_)), "cross-site WebSocket hijacking");
        ws.origin = Some("http://127.0.0.1:7878");
        assert!(matches!(authenticate(&t, &ws), AuthOutcome::Ok(_)));
        ws.sec_fetch_site = Some("cross-site");
        assert!(matches!(authenticate(&t, &ws), AuthOutcome::Forbidden(_)));
        let mut ws = req("GET", "/api/cm/tasks/a/attach");
        ws.websocket = true;
        assert!(matches!(authenticate(&t, &ws), AuthOutcome::Unauthenticated), "no token, no cookie");
        let bearer = format!("Bearer {}", t.admin);
        ws.authorization = Some(&bearer);
        assert!(matches!(authenticate(&t, &ws), AuthOutcome::Ok(_)), "the CLI: bearer token, no Origin");
        ws.host = Some("evil.example:7878");
        assert!(matches!(authenticate(&t, &ws), AuthOutcome::Forbidden(_)), "Host allowlist");

        let rotated = rotate_token(dir.path(), "admin").unwrap();
        let t2 = Tokens::load(dir.path()).unwrap();
        assert_eq!(t2.admin, rotated);
        assert!(!t2.verify_cookie(&c, None), "rotating the admin token signs everyone out");
    }
}
