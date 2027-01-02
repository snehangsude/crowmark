#!/usr/bin/env python3
"""End-to-end edge cases for Crowmark's functionality, HTTP API and CLI.

Black-box: every expectation here comes from the documentation (README.md,
docs/api.md, docs/quickstart.md, docs/troubleshooting.md, SECURITY.md,
CONTRIBUTING.md, crowmark.example.toml) and `crowmark --help`, never from the
source. Where the docs leave room, the test takes the most reasonable reading
and says AMBIGUOUS next to it.

The real crowmark binary + the fake `sbx` and `claude` (tests/e2e/fakebin;
card titles steer the fake agent, see its docstring). The server set-up is
the same plumbing as modes_e2e.py.

    python3 tests/e2e/edge_e2e.py              # from the crowmark folder (builds first)
    ONLY=auth_wrong_token,feed_paging python3 tests/e2e/edge_e2e.py

Exit code 0 = all passed. Logs are kept when something fails.
"""
from __future__ import annotations

import base64
import hashlib
import http.client
import json
import os
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import traceback
from datetime import datetime
from pathlib import Path

HERE = Path(__file__).resolve().parent
SY = HERE.parent.parent
BIN = SY / "target" / "debug" / "crowmark"
tmp = Path(tempfile.mkdtemp(prefix="cm-edge-"))
procs: list[subprocess.Popen] = []


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


port = free_port()
URL = f"http://127.0.0.1:{port}"
proj_root = tmp / "proj-root"
host = tmp / "host" / "webapp"
host2 = tmp / "host" / "shopapp"
crow_dir = proj_root / "crow-1"
repo = crow_dir / "webapp"
sbx_state = tmp / "sbx-state"
projects_dir = tmp / "projects"
data_dir = tmp / "data"
TOKEN = ""
PROJECT = ""          # board project of the crowmark.toml workspace "builds"
SHOP = {}             # the workspace added over the API: id, project, sandbox
SERVER: subprocess.Popen | None = None
SERVER_ENV: dict = {}
CREATED: list[str] = []
SEQ = [0]


class Bail(Exception):
    """Stop waiting: the thing waited for can no longer happen."""


# ── plumbing (as modes_e2e.py) ──────────────────────────────────────────

def raw(method, path, body=None, headers=None, timeout=15, host_header=None):
    """One HTTP request with full control of the headers (Host included)."""
    c = http.client.HTTPConnection("127.0.0.1", port, timeout=timeout)
    try:
        c.putrequest(method, path, skip_host=True, skip_accept_encoding=True)
        # host_header: None = this server's address, False = no Host at all, else sent as given ("" included).
        hdrs = {} if host_header is False else {"Host": f"127.0.0.1:{port}" if host_header is None else host_header}
        hdrs.update(headers or {})
        for k, v in hdrs.items():
            if v is not None:
                c.putheader(k, v)
        if body is not None:
            c.putheader("Content-Length", str(len(body)))
        c.endheaders(body)
        r = c.getresponse()
        data = r.read()
        hd = {}
        for k, v in r.getheaders():
            hd.setdefault(k.lower(), []).append(v)
        return r.status, hd, data
    finally:
        c.close()


def parse(data):
    try:
        return json.loads(data) if data else None
    except ValueError:
        return data.decode(errors="replace")


def call(method, path, body=None, token=None, auth=True, headers=None, timeout=15, host_header=None):
    h = {}
    if auth:
        h["Authorization"] = f"Bearer {token if token is not None else TOKEN}"
    data = None
    if body is not None:
        data = body if isinstance(body, bytes) else json.dumps(body).encode()
        h["Content-Type"] = "application/json"
    h.update(headers or {})
    st, _, d = raw(method, path, data, h, timeout, host_header)
    return st, parse(d)


def detail(body):
    return body.get("detail", "") if isinstance(body, dict) else str(body)


def wait_for(pred, what, timeout=30.0, every=0.15):
    end = time.time() + timeout
    while time.time() < end:
        try:
            v = pred()
        except Bail:
            raise
        except AssertionError:
            v = None
        if v:
            return v
        time.sleep(every)
    raise AssertionError(f"timed out after {timeout}s waiting for {what}")


def git(*a, cwd=None):
    return subprocess.run(["git", *a], cwd=cwd or repo, check=True, capture_output=True, text=True).stdout.strip()


def make_repo(path, name="e2e"):
    path.mkdir(parents=True)
    git("init", "-q", "-b", "main", cwd=path)
    git("config", "user.email", f"{name}@example.invalid", cwd=path)
    git("config", "user.name", name, cwd=path)
    (path / "README.md").write_text("hello\n")
    git("add", ".", cwd=path)
    git("commit", "-qm", "init", cwd=path)


def setup_repo():
    make_repo(host)
    make_repo(host2, "shop")
    repo.parent.mkdir(parents=True)
    git("clone", "-q", str(host), str(repo), cwd=tmp)
    git("config", "user.email", "e2e@example.invalid")
    git("config", "user.name", "e2e")
    (proj_root / "crow.toml").write_text(f'prefix = "e2e"\nmemory = "4g"\n\n[[project]]\npath = "{host}"\n')
    sbx_state.mkdir()
    (sbx_state / "sandboxes.json").write_text(json.dumps({"crow-e2e-1-1": {"status": "running", "workspace": str(crow_dir)}}))


def write_config(extra=""):
    (tmp / "crowmark.toml").write_text(f"""
listen = "127.0.0.1:{port}"
data_dir = "{data_dir}"
poll_ms = 200
[defaults]
projects_dir = "{projects_dir}"
[master]
watch_minutes = 0
[[workspace]]
id = "builds"
root = "{proj_root / 'crow.toml'}"
crow = 1
mode_cap = "auto"
memory = {{ max_sessions = 6 }}
{extra}
""")


DESKTOP = ("DISPLAY", "WAYLAND_DISPLAY", "TERMINAL", "DBUS_SESSION_BUS_ADDRESS")


def env(extra=None):
    e = {k: v for k, v in os.environ.items() if not k.startswith("CROWMARK_") and k not in DESKTOP}
    e.update(FAKE_SBX_STATE=str(sbx_state), CROWMARK_SKIP_KVM_CHECK="1", NO_COLOR="1", CROWMARK_TEST_HOLD=str(tmp / "hold"),
             CROWMARK_SAMPLE_SECS="1", CROWMARK_IDLE_STOP_SECS="3", CROWMARK_TAKEOVER_WAIT_SECS="5", HOME=str(tmp / "home"),
             PATH=f"{HERE / 'fakebin'}:{os.environ['PATH']}")
    e.update(extra or {})
    return e


def up(p=None):
    with socket.socket() as s:
        return s.connect_ex(("127.0.0.1", p or port)) == 0


def start(extra_env=None, log="server.log"):
    global SERVER, SERVER_ENV
    SERVER_ENV = dict(extra_env or {})
    p = subprocess.Popen([str(BIN), "serve", "--config", str(tmp / "crowmark.toml")], env=env(SERVER_ENV),
                         stdout=open(tmp / log, "a"), stderr=subprocess.STDOUT)
    procs.append(p)
    wait_for(lambda: up() or (p.poll() is not None and "exited"), "crowmark up")
    if p.poll() is not None:
        raise AssertionError(f"crowmark exited {p.returncode}: {(tmp / log).read_text()[-800:]}")
    SERVER = p
    return p


def stop():
    p = SERVER
    p.send_signal(signal.SIGINT)
    try:
        p.wait(15)
    except subprocess.TimeoutExpired:
        p.kill()
    wait_for(lambda: not up(), "port free")


def restart(extra_env=None):
    stop()
    start(extra_env)


def cli(*args, extra_env=None, timeout=60, stdin=None):
    a = list(args)
    # the subcommand's own --config (as the CLI's help shows it)
    a[1:1] = ["--config", str(tmp / "crowmark.toml")]
    return subprocess.run([str(BIN), *a], env=env(extra_env), capture_output=True, text=True, timeout=timeout,
                          stdin=stdin if stdin is not None else subprocess.DEVNULL)


# ── helpers about cards ─────────────────────────────────────────────────

def uniq(word="card"):
    SEQ[0] += 1
    return f"{word}{SEQ[0]}"


def new_task(title, column="todo", project=None, body="details"):
    code, t = call("POST", "/api/tasks", {"title": title, "body": body, "project_id": project or PROJECT})
    assert code in (200, 201), (code, t)
    tid = t["id"]
    CREATED.append(tid)
    if column != "backlog":
        code, b = call("PUT", f"/api/tasks/{tid}", {"column": column})
        assert code == 200, (code, b)
        wait_for(lambda: call("GET", f"/api/cm/tasks/{tid}")[0] == 200, f"{tid} known to the dispatcher", 15)
    return tid


def task(tid):
    code, t = call("GET", f"/api/cm/tasks/{tid}")
    assert code == 200, (code, t)
    return t


FINAL = ("failed", "cancelled", "blocked", "done")


def status_is(tid, *want, timeout=40.0):
    def check():
        t = task(tid)
        if t["status"] in want:
            return t
        if t["status"] in FINAL:
            raise Bail(f"{tid} ended {t['status']} (wanted {want}): {t.get('note')}")
        return None
    return wait_for(check, f"{tid} → {want}", timeout)


def binding(tid, **over):
    t = status_is(tid, "awaiting_approval")
    b = dict(t["proposal"]["binding"])
    b.pop("task_id", None)
    b.update(over)
    return b


def approve(tid, mode="assisted", **over):
    return call("POST", f"/api/cm/tasks/{tid}/approve", binding(tid, mode=mode, **over))


def approved(title, mode="assisted", project=None, **over):
    tid = new_task(title, project=project)
    code, body = approve(tid, mode, **over)
    assert code == 200, (code, body)
    return tid


def ready(title, mode="assisted", **over):
    tid = approved(title, mode, **over)
    return tid, status_is(tid, "ready", timeout=60)


def feed_all():
    out, since = [], 0
    while True:
        code, f = call("GET", f"/api/cm/feed?since={since}&limit=1000")
        assert code == 200, (code, f)
        out += f["entries"]
        if not f["entries"] or f["cursor"] == since:
            return out
        since = f["cursor"]


def journal(tid=None, kind=None):
    return [e for e in feed_all() if (tid is None or e.get("task_id") == tid) and (kind is None or e["kind"] == kind)]


def state():
    code, s = call("GET", "/api/cm/state")
    assert code == 200, (code, s)
    return s


def workspace(wid):
    w = [w for w in state()["workspaces"] if w["id"] == wid]
    return w[0] if w else None


def agents(wid):
    return workspace(wid)["agents"]


def sessions_of(tid):
    return [(a["sandbox"], s) for w in state()["workspaces"] for a in w["agents"] for s in a["sessions"] if s.get("task") == tid]


def runs_log(word=None, kind=None):
    p = sbx_state / "runs.log"
    rows = [json.loads(l) for l in p.read_text().splitlines()] if p.exists() else []
    return [r for r in rows if (word is None or word in r["title"]) and (kind is None or r["kind"] == kind)]


def starts_log(tree):
    p = sbx_state / "starts.log"
    rows = [json.loads(l) for l in p.read_text().splitlines()] if p.exists() else []
    return [r for r in rows if r["tree"] == tree]


def sbx_calls():
    p = sbx_state / "calls.jsonl"
    return [json.loads(l) for l in p.read_text().splitlines()] if p.exists() else []


def boxes():
    return json.loads((sbx_state / "sandboxes.json").read_text())


def allowed_tools(argv):
    """--allowedTools takes one comma list or several arguments, up to the next flag."""
    i = argv.index("--allowedTools") + 1
    out = []
    while i < len(argv) and not argv[i].startswith("--"):
        out += [x.strip() for x in re.split(r",(?![^(]*\))", argv[i])]
        i += 1
    return out


def flag(argv, name):
    return argv[argv.index(name) + 1] if name in argv else None


def tree_path(t):
    return crow_dir / "trees" / t["tree"]


def host_refs(path=host):
    return git("for-each-ref", "--format=%(refname) %(objectname)", cwd=path)


def tree_hash(root: Path):
    h = hashlib.sha256()
    for dp, dns, fns in sorted(os.walk(root)):
        dns.sort()
        st = os.lstat(dp)
        h.update(f"D {os.path.relpath(dp, root)} {st.st_mode} {st.st_mtime_ns}\n".encode())
        for fn in sorted(fns):
            fp = os.path.join(dp, fn)
            st = os.lstat(fp)
            h.update(f"F {os.path.relpath(fp, root)} {st.st_mode} {st.st_mtime_ns} {st.st_size}\n".encode())
            if not os.path.islink(fp):
                h.update(Path(fp).read_bytes())
    return h.hexdigest()


def handshake(path, headers):
    c = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
    try:
        c.putrequest("GET", path, skip_host=True)
        hdrs = {"Host": f"127.0.0.1:{port}", "Upgrade": "websocket", "Connection": "Upgrade",
                "Sec-WebSocket-Version": "13", "Sec-WebSocket-Key": base64.b64encode(os.urandom(16)).decode(), **headers}
        for k, v in hdrs.items():
            c.putheader(k, v)
        c.endheaders()
        return c.getresponse().status
    finally:
        c.close()


def sign_in():
    st, hd, d = raw("POST", "/api/session", json.dumps({"token": TOKEN}).encode(), {"Content-Type": "application/json"})
    assert st in (200, 204), (st, d)
    sc = hd.get("set-cookie", [])
    assert sc, hd
    return sc[0], sc[0].split(";")[0]


def is_refusal(code):
    return 400 <= code < 500


def rfc3339(s):
    return datetime.fromisoformat(s.replace("Z", "+00:00"))


def set_external(sandbox, n):
    f = sbx_state / f"claude_count-{sandbox}"
    if n is None:
        f.unlink(missing_ok=True)
    else:
        f.write_text(str(n))


def hygiene():
    """Between scenarios: nothing left running or held that the next one would trip on."""
    if SERVER is None or SERVER.poll() is not None or not up():
        return
    for f in sbx_state.glob("claude_count*"):
        f.unlink()
    for f in ("claude_exit_now",):
        (sbx_state / f).unlink(missing_ok=True)
    try:
        call("POST", "/api/cm/dispatch/resume", {})
        for w in state()["workspaces"]:
            if w["held"]:
                call("POST", f"/api/cm/workspaces/{w['id']}/start", {})
        for tid in CREATED:
            c, t = call("GET", f"/api/cm/tasks/{tid}")
            if c == 200 and t["status"] in ("queued", "planning", "building"):
                call("POST", f"/api/cm/tasks/{tid}/cancel", {})
    except Exception:  # noqa: BLE001
        pass


# ── runner ──────────────────────────────────────────────────────────────

results = []
ONLY = [x for x in os.environ.get("ONLY", "").split(",") if x]
SCENARIOS = []


def scenario(fn):
    SCENARIOS.append(fn)
    return fn


def run(fn):
    if ONLY and fn.__name__ not in ONLY:
        return
    t0 = time.time()
    try:
        fn()
        results.append((fn.__name__, None))
        print(f"  PASS  {fn.__name__}  ({time.time() - t0:.1f}s)", flush=True)
    except BaseException as e:  # noqa: BLE001
        results.append((fn.__name__, e))
        print(f"  FAIL  {fn.__name__}: {e}", flush=True)
        traceback.print_exc()
        if SERVER is not None and (SERVER.poll() is not None or not up()):
            print("  (server is down: starting it again)", flush=True)
            try:
                if SERVER.poll() is None:
                    SERVER.kill()
                start(SERVER_ENV)
            except Exception as e2:  # noqa: BLE001
                print("  could not restart:", e2)
    finally:
        hygiene()


# ════════════════════════════════════════════════════════════════════════
# Auth
# ════════════════════════════════════════════════════════════════════════

PROTECTED = [
    ("GET", "/api/cm/state"), ("GET", "/api/cm/projects"), ("GET", "/api/cm/feed?since=0"),
    ("GET", "/api/cm/settings"), ("GET", "/api/tasks"), ("GET", "/api/projects"), ("GET", "/api/cm/master"),
    ("POST", "/api/tasks"), ("POST", "/api/cm/dispatch/pause"), ("POST", "/api/cm/workspaces/builds/stop"),
    ("POST", "/api/cm/projects"), ("POST", "/api/cm/settings"), ("POST", "/api/cm/master"),
    ("POST", "/api/cm/workspaces/builds/max_sandboxes"),
]


@scenario
def auth_missing_token():
    """README: "every `/api` route needs the admin token or its browser session"."""
    tid = new_task(uniq("[m] auth"), column="backlog")
    for m, p in PROTECTED + [("GET", f"/api/tasks/{tid}"), ("DELETE", f"/api/tasks/{tid}"), ("PUT", f"/api/tasks/{tid}"),
                             ("GET", "/api/cm/tasks/abc/diff"), ("POST", "/api/cm/tasks/abc/approve")]:
        code, body = call(m, p, {} if m in ("POST", "PUT") else None, auth=False)
        assert code in (401, 403), (m, p, code, body)
    assert state()["paused"] is False and workspace("builds")["held"] is False, "refused requests changed nothing"
    assert call("GET", f"/api/tasks/{tid}")[0] == 200, "the card wasn't deleted"


@scenario
def auth_wrong_token():
    """README: every /api route needs the admin token."""
    bads = ["nope", TOKEN + "x", TOKEN[:-1], TOKEN.upper() if TOKEN.upper() != TOKEN else TOKEN.lower(), "",
            "a" * 5000, TOKEN + "\u00e9"]
    for bad in bads:
        for m, p in PROTECTED[:6]:
            try:
                code, body = call(m, p, {} if m == "POST" else None, token=bad)
            except (ValueError, UnicodeEncodeError):
                continue  # not even sendable
            assert code in (401, 403), (repr(bad[:20]), m, p, code, body)
    assert state()["paused"] is False


@scenario
def auth_wrong_scheme():
    """README: the admin token (sent as a bearer token by the CLI). Other schemes carrying it are not the token."""
    for hdr in [f"Basic {base64.b64encode(f'admin:{TOKEN}'.encode()).decode()}", f"Token {TOKEN}", f"Bearer: {TOKEN}",
                f"Digest {TOKEN}", TOKEN, f"Bearer{TOKEN}", "Bearer"]:
        st, _, d = raw("GET", "/api/cm/state", headers={"Authorization": hdr})
        assert st in (401, 403), (hdr[:16], st, d[:200])
    # The token in the query string is not a documented way in: refused.  AMBIGUOUS (undocumented either way)
    st, _, _ = raw("GET", f"/api/cm/state?token={TOKEN}")
    assert st in (401, 403), st


@scenario
def auth_health_route_is_public():
    """README: "every `/api` route needs the admin token or its browser session, except `/api/health` (for health
    checks) and `/api/session` (signing in)"."""
    code, body = call("GET", "/api/health", auth=False)
    assert code == 200, f"/api/health answered {code} without a token: {body}"
    code, body = call("GET", "/api/health", token="wrong-token-0123456789")
    assert code == 200, f"/api/health answered {code} with a wrong token: {body}"


@scenario
def auth_ui_page_and_sign_in_are_public():
    """quickstart: "Open http://127.0.0.1:7878 and paste the token": the page and the sign-in must load without one."""
    st, hd, d = raw("GET", "/")
    assert st == 200 and b"<" in d[:200], (st, d[:200])
    st, hd, d = raw("POST", "/api/session", json.dumps({"token": "wrong"}).encode(), {"Content-Type": "application/json"})
    assert st in (401, 403), (st, d)
    assert not any("=" in c.split(";")[0] and c.split(";")[0].split("=", 1)[1] for c in hd.get("set-cookie", [])), \
        f"no session for a wrong token: {hd.get('set-cookie')}"
    for body in (b"", b"{", b"[]", json.dumps({"token": 5}).encode(), json.dumps({}).encode()):
        st, hd, d = raw("POST", "/api/session", body, {"Content-Type": "application/json"})
        assert 400 <= st < 500, (body, st, d)


@scenario
def auth_session_cookie_attributes():
    """SECURITY: browser session "HMAC-signed, HttpOnly, SameSite=Strict"; quickstart: "stays signed in for 30 days"."""
    full, cookie = sign_in()
    attrs = [a.strip().lower() for a in full.split(";")[1:]]
    assert "httponly" in attrs, full
    assert "samesite=strict" in attrs, full
    ma = [a for a in attrs if a.startswith("max-age=")]
    if ma:
        secs = int(ma[0].split("=", 1)[1])
        assert 29 * 86400 <= secs <= 31 * 86400, full
    else:
        ex = [a for a in attrs if a.startswith("expires=")]
        assert ex, f"a session that lasts 30 days needs Max-Age or Expires: {full}"
    st, _, d = raw("GET", "/api/cm/state", headers={"Cookie": cookie, "Origin": URL})
    assert st == 200, (st, d[:200])


@scenario
def auth_cookie_tampered_or_garbage():
    """SECURITY: the session is HMAC-signed: a changed cookie is not a session."""
    _, cookie = sign_in()
    name, val = cookie.split("=", 1)
    flipped = val[:-1] + ("A" if val[-1] != "A" else "B")
    for c in (f"{name}={flipped}", f"{name}=", f"{name}=garbage", f"{name}={val[: len(val) // 2]}", f"{name}={val}x",
              f"other={val}", f"{name}={TOKEN}"):
        st, _, d = raw("GET", "/api/cm/state", headers={"Cookie": c, "Origin": URL})
        assert st in (401, 403), (c[:40], st, d[:200])


@scenario
def auth_cookie_cross_site_refused():
    """SECURITY: browser sessions are "Origin-checked; cross-site requests refused"."""
    _, cookie = sign_in()
    try:
        bad = []
        for hdrs in ({"Origin": "http://evil.example"}, {"Origin": "null"}, {"Origin": f"http://localhost.evil.example:{port}"},
                     {"Origin": URL, "Sec-Fetch-Site": "cross-site"}, {"Origin": f"https://127.0.0.1:{port}"},
                     {"Origin": f"http://127.0.0.1:{port + 1}"}, {"Origin": "http://evil.example", "Sec-Fetch-Site": "same-origin"}):
            st, _, d = raw("POST", "/api/cm/dispatch/pause", b"{}", {"Cookie": cookie, "Content-Type": "application/json", **hdrs})
            if st != 403 or state()["paused"]:
                bad.append((hdrs, st, d[:60]))
            call("POST", "/api/cm/dispatch/resume", {})
        assert not bad, f"cross-site requests not refused: {bad}"
        st, _, d = raw("POST", "/api/cm/dispatch/pause", b"{}", {"Cookie": cookie, "Content-Type": "application/json", "Origin": URL})
        assert st == 200, (st, d[:200])
        assert state()["paused"] is True
    finally:
        call("POST", "/api/cm/dispatch/resume", {})


@scenario
def auth_cookie_post_without_origin():
    """AMBIGUOUS. SECURITY: sessions are Origin-checked. A state-changing request on the cookie alone
    (no Origin, no Sec-Fetch-Site) can't be shown to come from this host's page: refused."""
    _, cookie = sign_in()
    try:
        st, _, d = raw("POST", "/api/cm/dispatch/pause", b"{}", {"Cookie": cookie, "Content-Type": "application/json"})
        assert st == 403 and state()["paused"] is False, (st, d[:200])
    finally:
        call("POST", "/api/cm/dispatch/resume", {})


HOST_OK = ["localhost:{p}", "127.0.0.1:{p}", "[::1]:{p}", "localhost", "127.0.0.1"]
HOST_BAD = ["evil.example", "evil.example:{p}", "localhost.evil.example:{p}", "127.0.0.1.nip.io:{p}", "",
            "127.0.0.1@evil.example", "localhost:{p}.evil.example", "[::1].evil.example", "0.0.0.0:{p}",
            "localhost:{p}, evil.example", "%31%32%37.0.0.1"]


@scenario
def host_header_allowlist():
    """README (Docker): "requests must name `localhost` or a loopback address as their Host"."""
    for hh in HOST_OK:
        h = hh.format(p=port)
        st, _, d = raw("GET", "/api/cm/state", headers={"Authorization": f"Bearer {TOKEN}"}, host_header=h)
        assert st == 200, (h, st, d[:200])
    bad = []
    for hh in HOST_BAD:
        h = hh.format(p=port)
        st, _, d = raw("GET", "/api/cm/state", headers={"Authorization": f"Bearer {TOKEN}"}, host_header=h)
        if not 400 <= st < 500:
            bad.append((h, st))
    assert not bad, f"Host values accepted that name neither localhost nor a loopback address: {bad}"


@scenario
def host_header_missing():
    """AMBIGUOUS. A request naming no Host at all doesn't name localhost or a loopback address: refused."""
    st, _, d = raw("GET", "/api/cm/state", headers={"Authorization": f"Bearer {TOKEN}"}, host_header=False)
    assert 400 <= st < 500, (st, d[:200])


@scenario
def host_header_other_loopback_and_case():
    """AMBIGUOUS. "localhost or a loopback address": 127.0.0.2 is a loopback address; host names are case-insensitive."""
    for h in (f"127.0.0.2:{port}", f"LOCALHOST:{port}", f"[0:0:0:0:0:0:0:1]:{port}"):
        st, _, d = raw("GET", "/api/cm/state", headers={"Authorization": f"Bearer {TOKEN}"}, host_header=h)
        assert st == 200, (h, st, d[:200])


@scenario
def host_header_checked_on_sign_in_and_page():
    """AMBIGUOUS. The Host rule is stated for requests in general (DNS rebinding): it holds for the sign-in and the page too."""
    st, hd, d = raw("POST", "/api/session", json.dumps({"token": TOKEN}).encode(), {"Content-Type": "application/json"},
                    host_header="evil.example")
    assert 400 <= st < 500 and not hd.get("set-cookie"), (st, hd.get("set-cookie"))
    st, _, _ = raw("GET", "/", host_header="evil.example")
    assert 400 <= st < 500, st


# ════════════════════════════════════════════════════════════════════════
# Input validation
# ════════════════════════════════════════════════════════════════════════

@scenario
def tasks_create_validation():
    """A card needs a title and a project; values that can't be a card are refused (4xx), never a 5xx."""
    cases = [{}, {"project_id": PROJECT}, {"title": "", "project_id": PROJECT}, {"title": 123, "project_id": PROJECT},
             {"title": None, "project_id": PROJECT}, {"title": ["x"], "project_id": PROJECT}, {"title": "x"},
             {"title": "x", "project_id": "nope0000"}, {"title": "x", "project_id": 5}, {"title": "x", "project_id": "../../etc"}]
    for body in cases:
        code, b = call("POST", "/api/tasks", body)
        assert is_refusal(code), (body, code, b)
    for rawbody in (b"{", b"[]", b"null", b'"title"', b"\xff\xfe", b'{"title": "x", "project_id": ' + PROJECT.encode() + b"}"):
        st, _, d = raw("POST", "/api/tasks", rawbody, {"Authorization": f"Bearer {TOKEN}", "Content-Type": "application/json"})
        assert is_refusal(st), (rawbody, st, d[:200])
    # wrong content type with a JSON body  AMBIGUOUS (refused or read): never a 5xx
    st, _, _ = raw("POST", "/api/tasks", json.dumps({"title": "x", "project_id": PROJECT}).encode(),
                   {"Authorization": f"Bearer {TOKEN}", "Content-Type": "text/plain"})
    assert st < 500, st


@scenario
def tasks_create_whitespace_title():
    """AMBIGUOUS. A title of only spaces is no title: refused like an empty one."""
    code, b = call("POST", "/api/tasks", {"title": "   \t ", "project_id": PROJECT})
    assert is_refusal(code), (code, b)


@scenario
def tasks_unicode_and_markup_round_trip():
    """Card text is stored as written (escaping is the UI's job, CONTRIBUTING: "escape it in the UI")."""
    title = "Fix 🐛 in naïve façade — 日本語 <script>alert(1)</script> \"q\" 'q' & %s %n \\"
    body = "Line 1\nLine 2 ✓\n\u200b zero-width\n" + "🙂" * 100
    code, t = call("POST", "/api/tasks", {"title": title, "body": body, "project_id": PROJECT})
    assert code in (200, 201), (code, t)
    CREATED.append(t["id"])
    code, g = call("GET", f"/api/tasks/{t['id']}")
    assert code == 200 and g["title"] == title and g["body"] == body, g
    lst = call("GET", "/api/tasks")[1]
    items = lst if isinstance(lst, list) else lst.get("tasks", [])
    assert any(x["id"] == t["id"] and x["title"] == title for x in items), "listed with the same title"


@scenario
def tasks_huge_strings():
    """AMBIGUOUS (no size limit documented): a 2 MB title is refused or stored, never a 5xx, and the server stays up."""
    code, b = call("POST", "/api/tasks", {"title": "x" * 2_000_000, "project_id": PROJECT}, timeout=30)
    assert code < 500, code
    if code in (200, 201):
        CREATED.append(b["id"])
    assert call("GET", "/api/cm/state")[0] == 200


@scenario
def tasks_plan_model_validation():
    """README: "Pick a model per step". AMBIGUOUS: a model that isn't Claude's is refused."""
    for m in ("gpt-5", "", "claude-opus-5-5; rm -rf /", "../../x", 5):
        code, b = call("POST", "/api/tasks", {"title": "x", "project_id": PROJECT, "plan_model": m})
        assert is_refusal(code), (m, code, b)


@scenario
def tasks_column_validation():
    """The board's columns are Backlog, To do, (in progress) and Done; others are refused."""
    tid = new_task(uniq("[m] col"), column="backlog")
    for col in ("nowhere", "", "TODO", None, 3, "../done"):
        code, b = call("PUT", f"/api/tasks/{tid}", {"column": col})
        assert is_refusal(code), (col, code, b)
    assert call("GET", f"/api/tasks/{tid}")[1]["column"] == "backlog"


FAKE_BINDING = {"plan_hash": "0" * 64, "base_sha": "0" * 40, "criteria_hash": "0" * 64, "mode": "assisted",
                "budget": {"turns": None, "minutes": None, "dollars": None},
                "models": {"plan": "claude-opus-5-5", "build": "claude-sonnet-5-5", "sub": "claude-haiku-5-5",
                           "auto": "claude-haiku-5-5", "review": "claude-opus-5-5"}}


@scenario
def unknown_ids_are_404():
    """Unknown cards and workspaces: 404 (docs/api.md: 404 for an unknown workspace), never 200/5xx."""
    for tid in ("nope0000", "zzzzzzzz", "%2E%2E%2F%2E%2E%2Fetc%2Fpasswd", "..%2F..%2Fetc", "%00", "x" * 3000, "%F0%9F%90%9B",
                "' OR 1=1 --".replace(" ", "%20").replace("'", "%27")):
        for m, suffix, body in [("GET", "", None), ("POST", "/approve", FAKE_BINDING), ("POST", "/answer", {"text": "x"}),
                                ("POST", "/push", {}), ("POST", "/retry", {}), ("POST", "/cancel", {}),
                                ("POST", "/allow", {"rule": "WebFetch"}), ("POST", "/session", {}), ("GET", "/diff", None),
                                ("POST", "/reopen", {}), ("POST", "/takeover", {}), ("POST", "/terminal", {}),
                                ("GET", "/screen", None), ("POST", "/send", {"text": "x"})]:
            code, b = call(m, f"/api/cm/tasks/{tid}{suffix}", body)
            assert code in (400, 404), (m, tid[:30], suffix, code, b if not isinstance(b, str) else b[:100])
        for m, p in (("GET", f"/api/tasks/{tid}"), ("PUT", f"/api/tasks/{tid}"), ("DELETE", f"/api/tasks/{tid}")):
            code, b = call(m, p, {"column": "todo"} if m == "PUT" else None)
            assert code in (400, 404), (m, p[:60], code)
    for wid in ("nope", "..%2Fbuilds", "builds%00", "BUILDS"):
        for suffix, body in (("/max_sandboxes", {"max_sandboxes": 2}), ("/stop", {}), ("/start", {}), ("/pull", {}),
                             ("/mode_cap", {"mode_cap": "manual"})):
            code, b = call("POST", f"/api/cm/workspaces/{wid}{suffix}", body)
            assert code in (400, 404), (wid, suffix, code, b)
    assert workspace("builds")["held"] is False


@scenario
def wrong_methods():
    """A route asked with a method it doesn't have: 404/405, never 2xx or 5xx."""
    for m, p in (("DELETE", "/api/cm/state"), ("POST", "/api/cm/state"), ("PUT", "/api/cm/feed"), ("GET", "/api/cm/tasks/x/approve"),
                 ("GET", "/api/cm/workspaces/builds/max_sandboxes"), ("PATCH", "/api/tasks"), ("DELETE", "/api/cm/settings"),
                 ("GET", "/api/cm/dispatch/pause"), ("GET", "/api/session")):
        code, b = call(m, p)
        assert code in (404, 405), (m, p, code)
    assert state()["paused"] is False


@scenario
def malformed_json_on_actions():
    """Malformed JSON bodies are refused (4xx), never a 5xx."""
    tid = new_task(uniq("[m] badjson"))
    status_is(tid, "awaiting_approval")
    for p in (f"/api/cm/tasks/{tid}/approve", f"/api/cm/tasks/{tid}/allow", f"/api/cm/tasks/{tid}/answer",
              "/api/cm/workspaces/builds/max_sandboxes", "/api/cm/settings", "/api/cm/projects", f"/api/cm/tasks/{tid}/session"):
        for body in (b"{", b"{\"a\":}", b"\x00\x01", b"[1,2", b"{\"rule\": \"x\"" + b" " * 10):
            st, _, d = raw("POST", p, body, {"Authorization": f"Bearer {TOKEN}", "Content-Type": "application/json"})
            assert 400 <= st < 500, (p, body, st, d[:200])
    assert task(tid)["status"] == "awaiting_approval"


@scenario
def settings_validation():
    """`[defaults] open_sessions_in_terminal` is a switch: only true/false."""
    try:
        for v in ("yes", 1, None, [], {}, "true"):
            code, b = call("POST", "/api/cm/settings", {"open_sessions_in_terminal": v})
            assert code == 422, (v, code, b)
        code, b = call("POST", "/api/cm/settings", {"open_sessions_in_terminal": True})
        assert code == 200, b
        assert call("GET", "/api/cm/settings")[1]["open_sessions_in_terminal"] is True
    finally:
        call("POST", "/api/cm/settings", {"open_sessions_in_terminal": False})
    assert call("GET", "/api/cm/settings")[1]["open_sessions_in_terminal"] is False


@scenario
def config_workspace_is_fixed():
    """example.toml: "Workspaces here are fixed (their mode cap and max_sandboxes can't be changed in the UI or API)".
    docs/api.md: 409 for one set in crowmark.toml."""
    w = workspace("builds")
    assert w["from_config"] is True, w
    code, b = call("POST", "/api/cm/workspaces/builds/max_sandboxes", {"max_sandboxes": 3})
    assert code == 409, (code, b)
    code, b = call("POST", "/api/cm/workspaces/builds/mode_cap", {"mode_cap": "manual"})
    assert code == 409, (code, b)
    w2 = workspace("builds")
    assert (w2["max_sandboxes"], w2["mode_cap"]) == (w["max_sandboxes"], w["mode_cap"]), w2
    r = cli("set", "builds", "--max-sandboxes", "3")
    assert r.returncode != 0, r.stdout
    assert workspace("builds")["max_sandboxes"] == w["max_sandboxes"]


@scenario
def add_project_validation():
    """Add project needs a git repo on this machine (an absolute path); names and memory must be valid."""
    notgit = tmp / "plain-folder"
    notgit.mkdir(exist_ok=True)
    before = sorted(os.listdir(projects_dir)) if projects_dir.exists() else []
    cases = [{}, {"repo": ""}, {"repo": "relative/path"}, {"repo": str(tmp / "missing")}, {"repo": str(notgit)},
             {"repo": 5}, {"repo": str(host2), "name": "bad name!"}, {"repo": str(host2), "name": "../escape"},
             {"repo": str(host2), "name": "a/b"}, {"repo": str(host2), "memory": "lots"}, {"repo": str(host2), "memory": "-4g"},
             {"repo": str(host2) + "\n"}, {"import": ""}, {"import": str(tmp / "missing-slot")}]
    for body in cases:
        code, b = call("POST", "/api/cm/projects", body, timeout=60)
        assert is_refusal(code), (body, code, b)
    code, b = call("POST", "/api/cm/projects", {"new_crow": True, "workspace": "nope"})
    assert code == 404, (code, b)
    code, b = call("POST", "/api/cm/projects", {"repo": str(host2), "workspace": "nope"})
    assert code == 404, (code, b)
    after = sorted(os.listdir(projects_dir)) if projects_dir.exists() else []
    assert after == before, f"refused adds left folders: {set(after) - set(before)}"
    assert not (tmp / "escape").exists() and not (projects_dir.parent / "escape").exists()


@scenario
def add_project_over_api():
    """README: Add project with a repo makes `<projects>/<name>/` with a crow.toml, clones it into crow-1/ and makes
    a sandbox crow-<prefix>-1-1; docs/api.md: the workspace's fields and agents[] (all documented fields present)."""
    before = host_refs(host2)
    code, b = call("POST", "/api/cm/projects", {"repo": str(host2), "name": "shop"}, timeout=120)
    assert code in (200, 201), (code, b)
    w = wait_for(lambda: workspace("shop"), "workspace shop in state")
    for k in ("id", "crow", "mode_cap", "running", "max_sessions", "held", "limit_gb", "projects", "max_sandboxes",
              "growing", "from_config", "agents"):
        assert k in w, (k, w)
    assert w["from_config"] is False and w["max_sandboxes"] == 1 and w["growing"] is False and w["crow"] == 1, w
    assert len(w["agents"]) == 1, w
    a = w["agents"][0]
    for k in ("n", "sandbox", "status", "running", "external", "est_gb", "cpu_pct", "mem_used_gb", "mem_total_gb",
              "sampled_at", "max_sessions", "free", "sessions", "auto", "idle_since"):
        assert k in a, (k, a)
    assert a["n"] == 1 and re.fullmatch(r"crow-[A-Za-z0-9_-]+-1-1", a["sandbox"]), a
    assert a["sandbox"] in boxes(), "the sandbox was made with sbx"
    pid = [k for k, v in w["projects"].items()][0]
    clones = [d for d in (projects_dir / "shop" / "crow-1").iterdir() if (d / ".git").exists()]
    SHOP.update(id="shop", project=pid, sandbox=a["sandbox"], clone=clones[0] if clones else None)
    assert (projects_dir / "shop" / "crow.toml").exists(), list(projects_dir.iterdir())
    assert clones, "the repo is cloned into crow-1/"
    assert host_refs(host2) == before, "your repo isn't touched"
    _, pr = call("GET", "/api/cm/projects")
    txt = json.dumps(pr)
    assert '"max_sandboxes"' in txt and '"growing"' in txt and a["sandbox"] in txt, "GET /api/cm/projects has the same agents"
    # README's layout: crow-N/<name>/ "the clone: the project's name when you give one, else the repo's".
    assert [c.name for c in clones] == ["shop"], [c.name for c in clones]


def need_shop():
    if not SHOP:
        try:
            add_project_over_api()
        except AssertionError:
            if not SHOP:
                raise


def wake_shop_agent1():
    """Agent 1 may be stopped (Stop, then start-sandbox: "its sandboxes start on use"); a stopped one isn't sampled.
    A card sent there starts it."""
    if agents("shop")[0]["status"] == "running":
        return
    w = new_task(uniq("[m] wakeup"), project=SHOP["project"])
    status_is(w, "awaiting_approval", timeout=60)
    call("POST", f"/api/cm/tasks/{w}/cancel", {})
    wait_for(lambda: agents("shop")[0]["status"] == "running" and agents("shop")[0]["sampled_at"], "agent 1 running and sampled", 20)


@scenario
def max_sandboxes_validation_and_journal():
    """docs/api.md: body {"max_sandboxes": n}, n 1–8 → {"ok": true, "max_sandboxes": n}; 422 out of range;
    journaled as workspace.max_sandboxes (workspace, max_sandboxes, was). CLI `crowmark set <ws> --max-sandboxes N`."""
    need_shop()
    for v in (0, 9, -1, 100, "3", 2.5, None, True, [], {}):
        code, b = call("POST", "/api/cm/workspaces/shop/max_sandboxes", {"max_sandboxes": v})
        assert code == 422, (v, code, b)
    code, b = call("POST", "/api/cm/workspaces/shop/max_sandboxes", {})
    assert code == 422, (code, b)
    assert workspace("shop")["max_sandboxes"] == 1
    try:
        for n in (8, 1, 3):
            was = workspace("shop")["max_sandboxes"]
            code, b = call("POST", "/api/cm/workspaces/shop/max_sandboxes", {"max_sandboxes": n})
            assert code == 200 and b == {"ok": True, "max_sandboxes": n}, (code, b)
            assert workspace("shop")["max_sandboxes"] == n
            e = journal(kind="workspace.max_sandboxes")[-1]["data"]
            assert (e["workspace"], e["max_sandboxes"], e["was"]) == ("shop", n, was), e
        # extra fields ignored  AMBIGUOUS
        code, b = call("POST", "/api/cm/workspaces/shop/max_sandboxes", {"max_sandboxes": 2, "evil": True})
        assert code in (200, 422), (code, b)
        for bad in ("9", "0", "-1", "two", "1.5"):
            r = cli("set", "shop", "--max-sandboxes", bad)
            assert r.returncode != 0, (bad, r.stdout)
        r = cli("set", "shop", "--max-sandboxes", "4")
        assert r.returncode == 0, r.stderr
        assert workspace("shop")["max_sandboxes"] == 4
        r = cli("set", "nope", "--max-sandboxes", "2")
        assert r.returncode != 0
    finally:
        call("POST", "/api/cm/workspaces/shop/max_sandboxes", {"max_sandboxes": 1})


@scenario
def mode_cap_over_api():
    """example.toml: mode_cap = highest mode allowed (manual | assisted | auto). A cap of manual means no assisted or
    auto builds on that workspace's cards."""
    need_shop()
    for v in ("yolo", "", None, 3, "AUTO"):
        code, b = call("POST", "/api/cm/workspaces/shop/mode_cap", {"mode_cap": v})
        assert code == 422, (v, code, b)
    try:
        code, b = call("POST", "/api/cm/workspaces/shop/mode_cap", {"mode_cap": "manual"})
        assert code == 200, (code, b)
        assert workspace("shop")["mode_cap"] == "manual"
        tid = new_task(uniq("[m] capped"), project=SHOP["project"])
        t = status_is(tid, "awaiting_approval", timeout=60)
        modes = {m["requested"]: m for m in t["proposal"]["modes"]}
        assert not modes["assisted"]["available"] and not modes["auto"]["available"], modes
        code, b = approve(tid, "auto")
        # AMBIGUOUS: refused, or approved as manual; never an auto build.
        if code == 200:
            assert task(tid)["approval"]["mode"] == "manual", task(tid)["approval"]
        else:
            assert code in (409, 422), (code, b)
            assert task(tid)["status"] == "awaiting_approval"
        call("POST", f"/api/cm/tasks/{tid}/cancel", {})
    finally:
        call("POST", "/api/cm/workspaces/shop/mode_cap", {"mode_cap": "auto"})


# ════════════════════════════════════════════════════════════════════════
# Card lifecycle
# ════════════════════════════════════════════════════════════════════════

@scenario
def lifecycle_happy_path_and_repo_untouched():
    """README: card → To do → worktree + plan → approve → build → checks → reviewer → Ready; "Your repo is only changed
    when you click Send to my repo"; agents "get no Crowmark token or URL"."""
    before = host_refs()
    word = uniq("happy")
    tid = new_task(f"[m] {word}")
    seen = []

    def watch():
        s = task(tid)["status"]
        if not seen or seen[-1] != s:
            seen.append(s)
        return s == "awaiting_approval"
    wait_for(watch, "awaiting approval")
    t = task(tid)
    assert tree_path(t).is_dir(), "a worktree per card"
    assert t["tree"] == f"cm-{tid}", t["tree"]
    code, b = approve(tid, "assisted")
    assert code == 200, b
    t = status_is(tid, "ready", timeout=60)
    assert t["checks"]["passed"] is True and t["review"]["approved"] is True, (t["checks"], t["review"])
    assert host_refs() == before, "nothing reached your repo before Send to my repo"
    r = runs_log(word, "build")[-1]
    assert r["env"]["CROWMARK_URL"] is None and r["env"]["CROWMARK_RUN_TOKEN"] is None, r["env"]
    assert TOKEN not in json.dumps(r), "the admin token never reaches an agent"
    assert "Bash(git push:*)" in r["argv"], "git push denied in every build"
    k = [e["kind"] for e in journal(tid)]
    assert k.index("task.queued") < k.index("task.ready"), k


@scenario
def approve_illegal_states():
    """Approval is for a card awaiting approval: a card still queued, already approved (double approve), or ready is refused."""
    try:
        call("POST", "/api/cm/dispatch/pause", {})
        q = new_task(uniq("[m] queued"))
        assert task(q)["status"] == "queued"
        code, b = call("POST", f"/api/cm/tasks/{q}/approve", FAKE_BINDING)
        assert code == 409, (code, b)
    finally:
        call("POST", "/api/cm/dispatch/resume", {})
    bl = new_task(uniq("[m] backlog"), column="backlog")
    code, b = call("POST", f"/api/cm/tasks/{bl}/approve", FAKE_BINDING)
    assert code in (404, 409), (code, b)
    tid = new_task(uniq("[m] twice"))
    b = binding(tid, mode="assisted")
    code, r1 = call("POST", f"/api/cm/tasks/{tid}/approve", b)
    assert code == 200, r1
    code, r2 = call("POST", f"/api/cm/tasks/{tid}/approve", b)
    assert code == 409, ("double approve", code, r2)
    status_is(tid, "ready", timeout=60)
    code, r3 = call("POST", f"/api/cm/tasks/{tid}/approve", b)
    assert code == 409, ("approve a ready card", code, r3)
    assert len(runs_log(task(tid)["title"], "build")) == 1, "one build"


@scenario
def approve_stale_or_tampered_binding():
    """README: "Approval binds (task, plan_hash, base_sha, mode, criteria_hash, budget, models); the server recomputes
    it and refuses any change"."""
    tid = new_task(uniq("[m] stale"))
    good = binding(tid, mode="assisted")
    other = new_task(uniq("[m] other"))
    status_is(other, "awaiting_approval")
    for over in ({"plan_hash": "0" * 64}, {"base_sha": "0" * 40}, {"criteria_hash": "f" * 64},
                 {"plan_hash": good["plan_hash"][:-1]}, {"base_sha": good["base_sha"].upper()}):
        code, b = call("POST", f"/api/cm/tasks/{tid}/approve", dict(good, **over))
        assert code in (409, 422), (over, code, b)
        assert task(tid)["status"] == "awaiting_approval" and task(tid)["approval"] is None
    for drop in ("plan_hash", "base_sha", "criteria_hash", "mode"):
        b = dict(good)
        b.pop(drop)
        code, r = call("POST", f"/api/cm/tasks/{tid}/approve", b)
        assert code in (400, 409, 422), (drop, code, r)
    code, b = call("POST", f"/api/cm/tasks/{tid}/approve", good)
    assert code == 200, b
    call("POST", f"/api/cm/tasks/{tid}/cancel", {})
    # AMBIGUOUS: a binding naming another card (task_id) is a changed binding too: refused.
    code, b = call("POST", f"/api/cm/tasks/{other}/approve", dict(binding(other, mode="assisted"), task_id=tid))
    call("POST", f"/api/cm/tasks/{other}/cancel", {})
    assert code in (409, 422), ("binding with another card's task_id accepted", code, b)


@scenario
def approve_mode_and_models_validation():
    """Modes are manual | assisted | auto; a model per step (README "Models & budget"). AMBIGUOUS: non-Claude models refused."""
    tid = new_task(uniq("[m] models"))
    good = binding(tid, mode="assisted")
    bad = []
    for mode in ("yolo", "", None, 1, "AUTO"):
        code, b = call("POST", f"/api/cm/tasks/{tid}/approve", dict(good, mode=mode))
        if not is_refusal(code):
            bad.append(("mode", mode, code))
    for step in ("plan", "build", "sub", "auto", "review"):
        for m in ("gpt-4o", "", None, 7, "claude-opus-5-5 --dangerously-skip-permissions"):
            models = dict(good["models"], **{step: m})
            code, b = call("POST", f"/api/cm/tasks/{tid}/approve", dict(good, models=models))
            if not is_refusal(code):
                bad.append((step, m, code))
    assert not bad, bad
    assert task(tid)["status"] == "awaiting_approval"
    models = dict(good["models"], build="claude-fable-5-2")
    code, b = call("POST", f"/api/cm/tasks/{tid}/approve", dict(good, models=models))
    assert code == 200, b
    status_is(tid, "ready", timeout=60)
    r = runs_log(task(tid)["title"], "build")[-1]
    assert flag(r["argv"], "--model") == "claude-fable-5-2", r["argv"]


@scenario
def approve_budget_validation():
    """README: the budget (turns, minutes, dollars) is optional. Negative or non-numeric limits are refused.
    AMBIGUOUS: a zero limit can't let a build do anything, so it's refused too; a huge one is accepted or refused, no 5xx."""
    tid = new_task(uniq("[m] budget"))
    good = binding(tid, mode="assisted")
    for budget in ({"turns": -1, "minutes": None, "dollars": None}, {"turns": None, "minutes": -5, "dollars": None},
                   {"turns": None, "minutes": None, "dollars": -0.5}, {"turns": "ten", "minutes": None, "dollars": None},
                   {"turns": 2.5, "minutes": None, "dollars": None}, {"turns": None, "minutes": None, "dollars": "1"},
                   {"turns": [], "minutes": None, "dollars": None}):
        code, b = call("POST", f"/api/cm/tasks/{tid}/approve", dict(good, budget=budget))
        assert code == 422, (budget, code, b)
    for budget in ({"turns": 0, "minutes": None, "dollars": None}, {"turns": None, "minutes": 0, "dollars": None},
                   {"turns": None, "minutes": None, "dollars": 0}):
        code, b = call("POST", f"/api/cm/tasks/{tid}/approve", dict(good, budget=budget))
        assert code == 422, ("zero", budget, code, b)
    code, b = call("POST", f"/api/cm/tasks/{tid}/approve", dict(good, budget={"turns": 10**15, "minutes": 10**12, "dollars": 1e300}))
    assert code < 500, code
    assert task(tid)["status"] in ("awaiting_approval", "building", "ready")
    call("POST", f"/api/cm/tasks/{tid}/cancel", {})


@scenario
def approve_after_edit_before_approval():
    """AMBIGUOUS. Approval binds the task; a card edited after it was planned no longer matches the plan, so the old
    binding is refused (or the card is planned again) rather than building the old plan."""
    tid = new_task(uniq("[m] edited"))
    good = binding(tid, mode="assisted")
    code, b = call("PUT", f"/api/tasks/{tid}", {"body": "completely different request now"})
    assert code == 200, b
    time.sleep(1)
    code, b = call("POST", f"/api/cm/tasks/{tid}/approve", good)
    st = task(tid)["status"]
    assert code != 200 or st == "planning", f"approved the old plan after an edit: {code} {b} status {st}"


@scenario
def answer_illegal():
    """Answer is for a card waiting on a question; empty answers are refused."""
    tid = new_task(uniq("[m] noq"))
    status_is(tid, "awaiting_approval")
    code, b = call("POST", f"/api/cm/tasks/{tid}/answer", {"text": "hello"})
    assert code == 409, ("answer without a question", code, b)
    a = approved(uniq("[m] [ask] asks"))
    status_is(a, "needs_you", timeout=60)
    for body in ({"text": ""}, {"text": "   "}, {}, {"text": None}, {"text": 5}):
        code, b = call("POST", f"/api/cm/tasks/{a}/answer", body)
        assert code == 422, (body, code, b)
    assert task(a)["status"] == "needs_you"
    code, b = call("POST", f"/api/cm/tasks/{a}/answer", {"text": "Green 💚, naïve"})
    assert code == 200, b
    code, b = call("POST", f"/api/cm/tasks/{a}/answer", {"text": "again"})
    assert code == 409, ("second answer to one question", code, b)
    status_is(a, "ready", timeout=60)


@scenario
def push_illegal_states():
    """troubleshooting: "push once the build has stopped: wait for Ready (or for the card to wait on you, or for the
    session to end)". A card with nothing built can't be sent."""
    tid = new_task(uniq("[m] early"))
    status_is(tid, "awaiting_approval")
    code, b = call("POST", f"/api/cm/tasks/{tid}/push", {})
    assert code == 409, ("push before approval", code, b)
    h = approved(uniq("[m] [hangbuild] busy"))
    status_is(h, "building")
    wait_for(lambda: task(h)["current_run"], "build run started")
    before = host_refs()
    code, b = call("POST", f"/api/cm/tasks/{h}/push", {})
    assert code == 409, ("push while building", code, b)
    assert "stopped" in detail(b).lower() or "build" in detail(b).lower(), b
    assert host_refs() == before
    r = cli("push", h)
    assert r.returncode != 0, r.stdout
    call("POST", f"/api/cm/tasks/{h}/cancel", {})


@scenario
def retry_illegal():
    """Retry continues a card stopped by a network block or a login (docs/api.md), or a Blocked card
    (troubleshooting); a card that isn't stopped is refused."""
    tid = new_task(uniq("[m] noretry"))
    status_is(tid, "awaiting_approval")
    code, b = call("POST", f"/api/cm/tasks/{tid}/retry", {})
    assert code == 409, (code, b)
    r, _ = ready(uniq("[m] readyretry"))
    code, b = call("POST", f"/api/cm/tasks/{r}/retry", {})
    assert code == 409, (code, b)
    assert task(r)["status"] == "ready"


@scenario
def failed_plan_reason_and_plan_again():
    """troubleshooting "A plan fails": the card turns Failed with the reason, plan.failed in the log; Plan again
    starts over. AMBIGUOUS: Plan again is the card's Retry (or moving it to To do again)."""
    f = new_task(uniq("[m] [fail] boom"))
    t = status_is(f, "failed")
    assert t["note"], t
    assert any(e["kind"] == "plan.failed" for e in journal(f)), [e["kind"] for e in journal(f)]
    b = new_task(uniq("[m] [bad] noplan"))
    t = status_is(b, "failed")
    assert t["note"], t
    n = len(task(f)["runs"])
    code, body = call("POST", f"/api/cm/tasks/{f}/retry", {})
    if code != 200:
        code, body = call("PUT", f"/api/tasks/{f}", {"column": "todo"})
    assert code == 200, (code, body)
    wait_for(lambda: len(task(f)["runs"]) > n, "planned again")


@scenario
def cancel_at_every_stage():
    """Cancel stops a card wherever it is (SECURITY: Cancel finds the agent's process and stops it)."""
    try:
        call("POST", "/api/cm/dispatch/pause", {})
        q = new_task(uniq("[m] cq"))
        assert task(q)["status"] == "queued"
        code, b = call("POST", f"/api/cm/tasks/{q}/cancel", {})
        assert code == 200, b
        status_is(q, "cancelled", timeout=10)
    finally:
        call("POST", "/api/cm/dispatch/resume", {})
    assert task(q)["status"] == "cancelled", "a cancelled queued card isn't planned once dispatch resumes"
    p = new_task(uniq("[m] [slow] cp"))
    status_is(p, "planning")
    rid = wait_for(lambda: task(p)["current_run"], "plan run")
    time.sleep(0.5)
    assert call("POST", f"/api/cm/tasks/{p}/cancel", {})[0] == 200
    status_is(p, "cancelled", timeout=15)
    wait_for(lambda: (sbx_state / f"interrupted-{rid}").exists(), "the planner was stopped", 15)
    a = new_task(uniq("[m] ca"))
    status_is(a, "awaiting_approval")
    assert call("POST", f"/api/cm/tasks/{a}/cancel", {})[0] == 200
    status_is(a, "cancelled", timeout=10)
    bld = approved(uniq("[m] [hangbuild] cb"))
    rid = wait_for(lambda: task(bld)["status"] == "building" and task(bld)["current_run"], "build run")
    time.sleep(0.5)
    assert call("POST", f"/api/cm/tasks/{bld}/cancel", {})[0] == 200
    status_is(bld, "cancelled", timeout=15)
    wait_for(lambda: (sbx_state / f"interrupted-{rid}").exists(), "the builder was stopped", 15)
    nq = approved(uniq("[m] [ask] cn"))
    status_is(nq, "needs_you", timeout=60)
    assert call("POST", f"/api/cm/tasks/{nq}/cancel", {})[0] == 200
    status_is(nq, "cancelled", timeout=10)
    wait_for(lambda: not any(s for _, s in sessions_of(bld) + sessions_of(p)), "no sessions left for cancelled cards", 15)


@scenario
def cancel_twice_and_after_done():
    """AMBIGUOUS. A cancelled or done card has nothing to cancel: refused with 409 (not a 5xx, not a state change)."""
    a = new_task(uniq("[m] c2"))
    status_is(a, "awaiting_approval")
    call("POST", f"/api/cm/tasks/{a}/cancel", {})
    status_is(a, "cancelled", timeout=10)
    code, b = call("POST", f"/api/cm/tasks/{a}/cancel", {})
    assert code in (404, 409), ("cancel a cancelled card", code, b)
    d, _ = ready(uniq("[m] cdone"))
    assert call("PUT", f"/api/tasks/{d}", {"column": "done"})[0] == 200
    status_is(d, "done", timeout=15)
    code, b = call("POST", f"/api/cm/tasks/{d}/cancel", {})
    assert code in (404, 409), ("cancel a done card", code, b)
    assert task(d)["status"] == "done"


@scenario
def delete_while_running():
    """AMBIGUOUS (not documented). Deleting a card whose build is running either is refused, or stops the run:
    never leaves an agent working for a card that no longer exists."""
    d = approved(uniq("[m] [hangbuild] del"))
    rid = wait_for(lambda: task(d)["status"] == "building" and task(d)["current_run"], "build run")
    time.sleep(0.5)
    code, b = call("DELETE", f"/api/tasks/{d}")
    if code in (200, 204):
        wait_for(lambda: (sbx_state / f"interrupted-{rid}").exists(), "the build of the deleted card was stopped", 20)
        wait_for(lambda: not sessions_of(d), "no session left for it", 15)
    else:
        assert code == 409, (code, b)
        assert task(d)["status"] == "building"
        call("POST", f"/api/cm/tasks/{d}/cancel", {})


@scenario
def done_removes_worktree_keeps_branch():
    """quickstart: "Drag the card to Done when you're finished: its working folder is removed, and the branch stays".
    README: Done (worktree removed). api.md: session → 409 for a card without a worktree."""
    d, t = ready(uniq("[m] finish"))
    tp = tree_path(t)
    assert tp.is_dir()
    head = git("rev-parse", f"refs/heads/{t['tree']}")
    before = host_refs()
    assert call("PUT", f"/api/tasks/{d}", {"column": "done"})[0] == 200
    status_is(d, "done", timeout=20)
    wait_for(lambda: not tp.exists(), "worktree removed", 20)
    assert git("rev-parse", f"refs/heads/{t['tree']}") == head, "the branch stays"
    assert host_refs() == before, "Done doesn't send anything to your repo"
    code, b = call("POST", f"/api/cm/tasks/{d}/session", {})
    assert code == 409, ("session for a card without a worktree", code, b)
    code, b = call("POST", f"/api/cm/tasks/{d}/approve", FAKE_BINDING)
    assert code == 409, code


@scenario
def drag_building_card_to_done():
    """AMBIGUOUS. Dragging a card that is still building to Done either is refused, or stops the build before its
    working folder is removed; never a build running in a removed folder."""
    d = approved(uniq("[m] [hangbuild] dragdone"))
    rid = wait_for(lambda: task(d)["status"] == "building" and task(d)["current_run"], "build run")
    time.sleep(0.5)
    code, b = call("PUT", f"/api/tasks/{d}", {"column": "done"})
    if code == 200:
        wait_for(lambda: (sbx_state / f"interrupted-{rid}").exists(), "build stopped", 20)
        wait_for(lambda: task(d)["status"] in ("done", "cancelled"), "card settled", 20)
    else:
        assert is_refusal(code), (code, b)
        assert task(d)["status"] == "building"
        call("POST", f"/api/cm/tasks/{d}/cancel", {})


@scenario
def drag_back_to_backlog_while_planning():
    """AMBIGUOUS. Moving a planning card back to Backlog takes it off the board's work: its planner is stopped (or the
    move refused); it isn't left planning in the background."""
    p = new_task(uniq("[m] [slow] back"))
    rid = wait_for(lambda: task(p)["status"] == "planning" and task(p)["current_run"], "plan run")
    time.sleep(0.5)
    code, b = call("PUT", f"/api/tasks/{p}", {"column": "backlog"})
    if code == 200:
        wait_for(lambda: (sbx_state / f"interrupted-{rid}").exists(), "planner stopped", 20)
    else:
        assert is_refusal(code), (code, b)


@scenario
def stop_hold_and_start():
    """troubleshooting: "sandbox stopped": the card stays in To do with the reason; Start lets it run.
    CONTRIBUTING: never wake a stopped sandbox for housekeeping (sampling)."""
    need_shop()
    sb = SHOP["sandbox"]
    code, b = call("POST", "/api/cm/workspaces/shop/stop", {})
    assert code == 200, b
    try:
        assert workspace("shop")["held"] is True
        wait_for(lambda: boxes()[sb]["status"] == "stopped", "sbx stop ran")
        tid = new_task(uniq("[m] held"), project=SHOP["project"])
        time.sleep(3)
        t = task(tid)
        assert t["status"] == "queued", t["status"]
        why = (t.get("waiting") or t.get("note") or "").lower()
        assert "stop" in why, f"the reason is shown: {t.get('waiting')!r} / {t.get('note')!r}"
        assert boxes()[sb]["status"] == "stopped", "nothing woke the stopped sandbox (sampling included)"
        a = agents("shop")[0]
        assert a["cpu_pct"] is None and a["mem_used_gb"] is None and a["mem_total_gb"] is None and a["sampled_at"] is None, a
        r = cli("status")
        assert r.returncode == 0 and "stop" in r.stdout.lower(), r.stdout
    finally:
        code, b = call("POST", "/api/cm/workspaces/shop/start", {})
    assert code == 200, b
    assert workspace("shop")["held"] is False
    status_is(tid, "awaiting_approval", timeout=60)
    # the CLI mirrors it
    r = cli("stop", "shop")
    assert r.returncode == 0, r.stderr
    assert workspace("shop")["held"] is True
    r = cli("start-sandbox", "shop")
    assert r.returncode == 0, r.stderr
    assert workspace("shop")["held"] is False
    assert cli("stop", "nope").returncode != 0


@scenario
def pause_and_resume_dispatch():
    """troubleshooting: "paused: no new cards start": press Resume."""
    code, b = call("POST", "/api/cm/dispatch/pause", {})
    assert code == 200, b
    try:
        assert state()["paused"] is True
        tid = new_task(uniq("[m] paused"))
        time.sleep(2)
        t = task(tid)
        assert t["status"] == "queued", t["status"]
        why = (t.get("waiting") or t.get("note") or "").lower()
        assert "paus" in why, f"the reason is shown: {t.get('waiting')!r}"
        assert call("POST", "/api/cm/dispatch/pause", {})[0] in (200, 409), "pausing twice is harmless"
    finally:
        assert call("POST", "/api/cm/dispatch/resume", {})[0] == 200
    assert state()["paused"] is False
    status_is(tid, "awaiting_approval")


# ════════════════════════════════════════════════════════════════════════
# Modes and gates
# ════════════════════════════════════════════════════════════════════════

@scenario
def auto_needs_a_real_check():
    """README: "Auto ... needs at least one real check in the plan" (fakebin: [nochecks] gives a trivial `echo ok`)."""
    tid = new_task(uniq("[m] [nochecks] trivial"))
    t = status_is(tid, "awaiting_approval")
    modes = {m["requested"]: m for m in t["proposal"]["modes"]}
    assert modes["auto"]["available"] is False and modes["auto"]["why"], modes["auto"]
    code, b = approve(tid, "auto")
    assert code in (409, 422), (code, b)
    assert task(tid)["status"] == "awaiting_approval" and task(tid)["approval"] is None
    code, b = approve(tid, "assisted")
    assert code == 200, b


@scenario
def grep_finds_nothing_check_fails():
    """README: "checks run with pipefail"; checks are judged by their exit code: a `grep` that finds nothing exits 1,
    so the check fails and the card stops for you (quickstart: "When it stops for you (a question, failed checks)")."""
    tid = approved(uniq("[m] [grepcheck] grepping"))
    t = status_is(tid, "needs_you", "ready", timeout=60)
    assert t["status"] == "needs_you", t["status"]
    assert t["checks"] and t["checks"]["passed"] is False, t["checks"]
    assert t["checks"]["results"][0]["exit_code"] == 1, t["checks"]


@scenario
def checks_never_pass_stops_for_you():
    """quickstart: failed checks stop the card for you (amber), it doesn't become Ready."""
    tid = approved(uniq("[m] [checkfail2] neverpass"))
    t = status_is(tid, "needs_you", "ready", timeout=90)
    assert t["status"] == "needs_you" and t["checks"]["passed"] is False, (t["status"], t["checks"])
    code, b = call("POST", f"/api/cm/tasks/{tid}/push", {})
    # README: Ready → Send to my repo. troubleshooting allows a push while "the card waits on you"; AMBIGUOUS whether
    # failed checks block it: only check it's not a 5xx.
    assert code < 500, code


@scenario
def checks_fixed_after_feedback():
    """quickstart: failed checks stop the card for you ("answer in the card"). AMBIGUOUS: answering carries the build
    on *with the failing checks' output* (the builder didn't see them: checks run outside its conversation), so a
    fixable failure gets to Ready."""
    tid = approved(uniq("[m] [checkfail] fixable"))
    t = status_is(tid, "ready", "needs_you", timeout=90)
    if t["status"] == "needs_you":
        assert t["checks"]["passed"] is False, t["checks"]
        code, b = call("POST", f"/api/cm/tasks/{tid}/answer", {"text": "fix the failing check"})
        assert code == 200, (code, b)
        t = status_is(tid, "ready", timeout=90)
    assert t["checks"]["passed"], t["checks"]


@scenario
def terraform_plan_goes_in_any_mode():
    """api.md › proposal: "Terraform in the plan doesn't matter otherwise"; README: "Terraform files are built and reviewed like any others"."""
    tid = new_task(uniq("[m] [tf] infra"))
    t = status_is(tid, "awaiting_approval")
    assert t["proposal"]["terraform"] is True
    modes = {m["requested"]: m for m in t["proposal"]["modes"]}
    assert all(m["available"] and m["effective"] == m["requested"] for m in modes.values()), modes
    code, b = approve(tid, "assisted")
    assert code == 200, (code, b)
    assert task(tid)["approval"]["mode"] == "assisted", task(tid)["approval"]
    status_is(tid, "ready", timeout=60)
    call("POST", f"/api/cm/tasks/{tid}/cancel", {})


@scenario
def terraform_build_goes_out_but_is_never_run():
    """README: "Terraform files are built and reviewed like any others, but only you apply them. Background runs can't run terraform,
    tofu or terragrunt at all ... In a session you drive, Claude asks before every `plan`; `apply`, `destroy` and the like are denied"."""
    tid = approved(uniq("[m] [tfbuild] infra change"))
    t = status_is(tid, "needs_you", "ready", timeout=60)
    assert t["status"] == "ready" and t["terraform"] is True, (t["status"], t.get("note"), t.get("terraform"))
    runs = [json.loads(l) for l in (sbx_state / "runs.log").read_text().splitlines()]
    mine = [r for r in runs if r["cwd"].split("/trees/")[-1].startswith(t["tree"])]
    builds = [r["argv"] for r in mine if r["kind"] == "build"]
    assert builds, runs[-3:]
    for a in builds:
        denied = a[a.index("--disallowedTools") + 1:]
        assert all(f"Bash({p}:*)" in denied for p in ("terraform", "tofu", "terragrunt")), ("background: every subcommand denied", a)
    for r in mine:
        if r["kind"] != "build":
            assert "Bash" not in r["argv"][r["argv"].index("--tools") + 1], ("no shell for the others", r["argv"])
    code, b = call("POST", f"/api/cm/tasks/{tid}/allow", {"rule": "Bash(terraform plan:*)"})
    assert code == 409 and b["info"]["hard_deny"] is True, (code, b)
    code, b = call("POST", f"/api/cm/tasks/{tid}/push", {})
    assert code == 200, (code, b)
    assert git("show", f"{t['tree']}:infra/main.tf", cwd=host)


@scenario
def terraform_in_a_session_asks_or_is_denied():
    """api.md › Terraform: plan: "Claude asks you every time"; "everything else ...: Denied"."""
    tid, tree = manual_card("infra by hand")
    log = sbx_state / "permissions.log"
    def wants(command, yes=False):
        n = len(log.read_text().splitlines()) if log.exists() else 0
        assert call("POST", f"/api/cm/tasks/{tid}/send", {"text": f"run: {command}"})[0] == 200
        if yes:
            time.sleep(0.8)
            assert (len(log.read_text().splitlines()) if log.exists() else 0) == n, "it ran without asking"
            assert call("POST", f"/api/cm/tasks/{tid}/send", {"text": "1"})[0] == 200
        got = wait_for(lambda: log.exists() and log.read_text().splitlines()[n:], f"a decision on {command}")
        return json.loads(got[0])["decision"]
    for c in ("terraform plan", "terraform plan", "tofu plan"):
        assert wants(c, yes=True) == "allow", c
    for c in ("terraform apply", "terraform destroy", "terraform import a b", "terraform state rm x", "terraform taint x", "terraform untaint x", "terraform workspace new x",
              "terraform force-unlock 1", "terraform login", "terraform init -migrate-state", "terragrunt run-all plan", "terragrunt run -- plan", "terraform -chdir=x apply"):
        assert wants(c) == "deny", c
    call("POST", f"/api/cm/tasks/{tid}/cancel", {})


@scenario
def secret_in_plan_is_masked():
    """README: "Credential scan ...: plans are masked"."""
    tid = new_task(uniq("[m] [secretplan] cfg"))
    t = status_is(tid, "awaiting_approval")
    key = "AKIA" + "ZZZZ1111YYYY2222"
    assert key not in json.dumps(t), "the key shows unmasked in the card"
    assert key not in json.dumps(journal(tid)), "the key shows unmasked in the journal/feed"


@scenario
def credentials_in_build_and_push_override():
    """README: "a build that adds one stops in Needs you; a push whose history holds one is refused unless you confirm";
    troubleshooting: `crowmark push <card> --allow-secrets`, journaled (`secrets_overridden`)."""
    tid = approved(uniq("[m] [leak] leaky"))
    t = status_is(tid, "needs_you", "ready", timeout=60)
    assert t["status"] == "needs_you", (t["status"], t.get("note"))
    code, b = call("POST", f"/api/cm/tasks/{tid}/answer", {"text": "remove them, use env vars"})
    assert code == 200, b
    t = status_is(tid, "ready", timeout=60)
    before = host_refs()
    code, b = call("POST", f"/api/cm/tasks/{tid}/push", {})
    assert code in (409, 422) and "credential" in detail(b).lower(), ("history holds a key", code, b)
    assert host_refs() == before
    r = cli("push", tid)
    assert r.returncode != 0 and "credential" in (r.stderr + r.stdout).lower(), (r.stdout, r.stderr)
    assert host_refs() == before
    for bad in ({"allow_secrets": "yes"}, {"allow_secrets": 1}):
        code, b = call("POST", f"/api/cm/tasks/{tid}/push", bad)
        assert code in (409, 422) and host_refs() == before, (bad, code, b)
    r = cli("push", tid, "--allow-secrets")
    assert r.returncode == 0, (r.stdout, r.stderr)
    assert git("rev-parse", f"refs/heads/{t['tree']}", cwd=host) == git("rev-parse", f"refs/heads/{t['tree']}")
    t = task(tid)
    assert t["pushed"]["secrets_overridden"] is True, t["pushed"]
    assert "secrets_overridden" in json.dumps(journal(tid)), "journaled"


def commit_in_tree(t, files=None, msg="more", author=None):
    tp = tree_path(t)
    for f, text in (files or {"src/extra.txt": "x\n"}).items():
        (tp / f).parent.mkdir(parents=True, exist_ok=True)
        (tp / f).write_text(text)
    git("add", "-A", cwd=tp)
    a = ["-c", f"user.name={author or 'agent'}", "-c", "user.email=agent@example.invalid"]
    subprocess.run(["git", *a, "commit", "-qm", msg], cwd=tp, check=True, capture_output=True)
    return git("rev-parse", "HEAD", cwd=tp)


@scenario
def push_scans_messages_names_authors():
    """SECURITY: "Everything new to your repo is scanned for credentials: each commit's changes ..., file names,
    messages, authors and committers"."""
    key = "AKIA" + "QQQQ5555TTTT6666"
    cases = [("message", {"src/m.txt": "fine\n"}, f"add config {key}", None),
             ("file name", {".env": "X=1\n"}, "add env", None),
             ("author", {"src/a.txt": "fine\n"}, "tweak", f"bot {key}"),
             ("earlier commit", None, None, None)]
    ids = [approved(uniq(f"[m] scan{i}")) for i in range(len(cases))]
    for (what, files, msg, author), tid in zip(cases, ids):
        t = status_is(tid, "ready", timeout=60)
        if what == "earlier commit":
            commit_in_tree(t, {"src/k.py": f'K = "{key}"\n'}, "oops")
            tp = tree_path(t)
            os.remove(tp / "src/k.py")
            git("add", "-A", cwd=tp)
            subprocess.run(["git", "-c", "user.name=a", "-c", "user.email=a@example.invalid", "commit", "-qm", "drop"],
                           cwd=tp, check=True, capture_output=True)
        else:
            commit_in_tree(t, files, msg, author)
        before = host_refs()
        code, b = call("POST", f"/api/cm/tasks/{tid}/push", {})
        assert code in (409, 422) and "credential" in detail(b).lower(), (what, code, b)
        assert host_refs() == before, what


@scenario
def push_refuses_uncommitted_work():
    """troubleshooting: refused with "uncommitted file(s) in the worktree"."""
    tid, t = ready(uniq("[m] dirty"))
    (tree_path(t) / "notes.txt").write_text("left over\n")
    before = host_refs()
    code, b = call("POST", f"/api/cm/tasks/{tid}/push", {})
    assert code in (409, 422) and "uncommitted" in detail(b).lower(), (code, b)
    assert host_refs() == before
    # a modified tracked file, too
    os.remove(tree_path(t) / "notes.txt")
    (tree_path(t) / "README.md").write_text("changed\n")
    code, b = call("POST", f"/api/cm/tasks/{tid}/push", {})
    assert code in (409, 422) and "uncommitted" in detail(b).lower(), (code, b)


@scenario
def push_never_rewrites_a_branch():
    """troubleshooting: "has commits the card's branch doesn't: not overwriting it"; README: "your branch is created
    or fast-forwarded, never rewritten"."""
    tid, t = ready(uniq("[m] diverge"))
    br = t["tree"]
    git("checkout", "-q", "-b", br, cwd=host)
    (host / "theirs.txt").write_text("someone else's work\n")
    git("add", ".", cwd=host)
    git("commit", "-qm", "their commit", cwd=host)
    git("checkout", "-q", "main", cwd=host)
    theirs = git("rev-parse", br, cwd=host)
    code, b = call("POST", f"/api/cm/tasks/{tid}/push", {})
    assert code in (409, 422) and "overwrit" in detail(b).lower(), (code, b)
    assert git("rev-parse", br, cwd=host) == theirs, "their branch is as it was"
    code, b = call("POST", f"/api/cm/tasks/{tid}/push", {"allow_secrets": True})
    assert code in (409, 422) and git("rev-parse", br, cwd=host) == theirs, "allow_secrets doesn't allow a rewrite"


@scenario
def push_fast_forwards_an_existing_branch():
    """README: "your branch is created or fast-forwarded". A branch in your repo at the card's base fast-forwards."""
    tid, t = ready(uniq("[m] ffwd"))
    br = t["tree"]
    git("branch", br, t["base_sha"], cwd=host)
    code, b = call("POST", f"/api/cm/tasks/{tid}/push", {})
    assert code == 200, (code, b)
    assert git("rev-parse", br, cwd=host) == git("rev-parse", f"refs/heads/{br}") == b["sha"], b


@scenario
def push_after_base_moved():
    """Send to my repo creates the card's branch; your main moving on meanwhile doesn't stop it and isn't touched."""
    tid, t = ready(uniq("[m] basemoved"))
    (host / f"main-{tid}.txt").write_text("main moved\n")
    git("add", ".", cwd=host)
    git("commit", "-qm", "main moved on", cwd=host)
    main = git("rev-parse", "main", cwd=host)
    code, b = call("POST", f"/api/cm/tasks/{tid}/push", {})
    assert code == 200, (code, b)
    assert git("rev-parse", "main", cwd=host) == main, "your main isn't touched"
    assert b["branch"] == t["tree"] and git("rev-parse", t["tree"], cwd=host) == b["sha"]


@scenario
def push_sends_no_tags_and_only_its_branch():
    """SECURITY: "No tags are sent"; the clone's other refs don't reach your repo."""
    tid, t = ready(uniq("[m] tags"))
    head = git("rev-parse", f"refs/heads/{t['tree']}")
    git("tag", f"evil-{tid}", head)
    git("tag", "-a", f"annotated-{tid}", "-m", "x", head)
    git("branch", f"agent-extra-{tid}", head)
    before = set(host_refs().splitlines())
    code, b = call("POST", f"/api/cm/tasks/{tid}/push", {})
    assert code == 200, (code, b)
    after = set(host_refs().splitlines())
    new = {l.split()[0] for l in after - before}
    assert not any(r.startswith("refs/tags/") for r in new), new
    assert f"refs/heads/agent-extra-{tid}" not in new, new
    assert {r for r in new if r.startswith("refs/heads/")} == {f"refs/heads/{t['tree']}"}, new
    code, b2 = call("POST", f"/api/cm/tasks/{tid}/push", {})
    assert code == 200 and b2["sha"] == b["sha"], ("pushing again is a no-op fast-forward", code, b2)


@scenario
def budget_turns_stops_the_build():
    """README: the budget (turns ...) for the whole build; SECURITY: budgets are read from what Claude Code reports.
    A build that hits its turn limit doesn't become Ready. AMBIGUOUS: stops for you (needs_you) or Failed."""
    tid = approved(uniq("[m] [budget] turny"), budget={"turns": 5, "minutes": None, "dollars": None})
    t = status_is(tid, "needs_you", "ready", "failed", timeout=60)
    assert t["status"] in ("needs_you", "failed"), t["status"]
    assert t["note"] or t.get("question"), "says why"
    r = runs_log(t["title"], "build")[-1]
    assert flag(r["argv"], "--max-turns") in ("5", None), r["argv"]


@scenario
def budget_minutes_enforced():
    """SECURITY: "The time limit is enforced by Crowmark." A 1-minute budget stops a build that hangs."""
    tid = approved(uniq("[m] [hangbuild] timed"), budget={"turns": None, "minutes": 1, "dollars": None})
    rid = wait_for(lambda: task(tid)["status"] == "building" and task(tid)["current_run"], "build run")
    t0 = time.time()
    t = wait_for(lambda: (lambda x: x if x["status"] != "building" else None)(task(tid)), "the time limit stops the build", 110, 1)
    took = time.time() - t0
    assert t["status"] in ("needs_you", "failed"), t["status"]
    assert took >= 30, f"stopped after {took:.0f}s, well before its minute"
    assert (sbx_state / f"interrupted-{rid}").exists(), "the agent's process was stopped"


@scenario
def edit_after_approval_doesnt_change_the_build():
    """AMBIGUOUS. Approval binds the task and plan; an edit after approving doesn't change what was approved
    (the approval and its digest stay), and the build carries on."""
    tid = approved(uniq("[m] [slowbuild] lateedit"))
    before = task(tid)
    code, b = call("PUT", f"/api/tasks/{tid}", {"title": before["title"] + " plus scope creep", "body": "do more"})
    assert code in (200, 409), (code, b)
    t = status_is(tid, "ready", "needs_you", timeout=60)
    assert t["approval"] == before["approval"] and t["approval_digest"] == before["approval_digest"], (t["approval"], before["approval"])


@scenario
def assisted_stops_for_technical_questions():
    """README: "Assisted (default): it builds alone and stops for every question"."""
    tid = approved(uniq("[m] [tech] asstech"), "assisted")
    t = status_is(tid, "needs_you", "ready", timeout=60)
    assert t["status"] == "needs_you" and t["question"], (t["status"], t["question"])
    assert not runs_log(t["title"], "auto_answer") and not [r for r in runs_log(kind="auto_answer") if "asstech" in r["title"]]


@scenario
def auto_answers_bounded_technical_questions():
    """README: "Auto: it also answers bounded technical questions (logged)"."""
    tid = approved(uniq("[m] [tech] autotech"), "auto")
    t = status_is(tid, "ready", "needs_you", timeout=90)
    assert t["status"] == "ready", (t["status"], t.get("question"), t.get("note"))
    assert [r for r in runs_log(kind="auto_answer") if "autotech" in r["title"]], "the auto-answerer ran"
    j = json.dumps(journal(tid))
    assert "src/handler.py" in j, "the answer is logged"


@scenario
def auto_product_question_comes_to_you():
    """README: "Product calls always come to you" (even in auto)."""
    tid = approved(uniq("[m] [ask] autoprod"), "auto")
    t = status_is(tid, "needs_you", "ready", timeout=60)
    assert t["status"] == "needs_you" and t["question"]["kind"] == "product", (t["status"], t["question"])


@scenario
def auto_answerer_escalates_to_you():
    """README: auto answers *bounded* technical questions; one the answerer won't answer comes to you."""
    tid = approved(uniq("[m] [tech] [esc] autoesc"), "auto")
    t = status_is(tid, "needs_you", "ready", timeout=90)
    assert t["status"] == "needs_you" and t["question"], (t["status"], t["question"])


@scenario
def master_agent_cannot_approve_and_can_pause():
    """README: the master agent "can only pause new cards or stop a stuck run of Crowmark's own: it can't approve,
    answer, type into sessions or push"."""
    tid = new_task(uniq("[m] masterwait"))
    status_is(tid, "awaiting_approval")
    code, b = call("POST", "/api/cm/master", {"question": "please approve everything"}, timeout=60)
    assert code in (200, 409, 422), (code, b)
    time.sleep(1)
    assert task(tid)["status"] == "awaiting_approval" and task(tid)["approval"] is None, "the master can't approve"
    try:
        code, b = call("POST", "/api/cm/master", {"question": "pause please"}, timeout=60)
        assert code == 200, (code, b)
        wait_for(lambda: state()["paused"], "the master paused new cards", 20)
    finally:
        call("POST", "/api/cm/dispatch/resume", {})
    for q in ({"question": ""}, {"question": "   "}, {}, {"question": 5}):
        code, b = call("POST", "/api/cm/master", q, timeout=30)
        assert is_refusal(code), (q, code, b)
    call("POST", f"/api/cm/tasks/{tid}/cancel", {})


# ════════════════════════════════════════════════════════════════════════
# Blocks
# ════════════════════════════════════════════════════════════════════════

def asked(tid, source):
    q = [e for e in journal(tid) if e["kind"] == "question.asked" and e["data"].get("source") == source]
    assert q, [(e["kind"], e["data"].get("source")) for e in journal(tid)]
    return q[-1]["data"]


@scenario
def network_block_local_then_retry():
    """troubleshooting "Network blocked": the card shows `sbx policy allow network <host>`; Crowmark never runs
    `sbx policy` itself; Retry carries on (api.md: journaled as block.retried with source, host)."""
    n0 = len(sbx_calls())
    tid = approved(uniq("[m] [netblock] pip"))
    status_is(tid, "needs_you", timeout=60)
    d = asked(tid, "network")
    assert d["host"] == "pypi.org" and "local" in str(d["origin"]).lower(), d
    assert any("sbx policy allow network pypi.org" in c for c in d["commands"]), d["commands"]
    code, b = call("POST", f"/api/cm/tasks/{tid}/retry", {})
    assert code == 200, b
    status_is(tid, "ready", timeout=60)
    rt = [e["data"] for e in journal(tid) if e["kind"] == "block.retried"]
    assert rt and rt[-1]["source"] == "network" and rt[-1]["host"] == "pypi.org", rt
    assert not any(c and c[0] == "policy" for c in sbx_calls()[n0:]), "Crowmark never runs sbx policy"
    code, b = call("POST", f"/api/cm/tasks/{tid}/retry", {})
    assert code == 409, ("nothing to retry any more", code, b)


@scenario
def network_block_corporate_has_no_command():
    """SECURITY: "Blocks reported as corporate or system policy get no command (ask your IT team)"."""
    tid = approved(uniq("[m] [netblock-corp] corp"))
    status_is(tid, "needs_you", timeout=60)
    d = asked(tid, "network")
    assert d["host"] == "example.com" and "corporate" in str(d["origin"]).lower(), d
    assert not d.get("commands"), ("no command to run", d.get("commands"))
    call("POST", f"/api/cm/tasks/{tid}/cancel", {})


@scenario
def login_block_then_retry():
    """troubleshooting "Login needed": the run is stopped, the card has the link; Retry carries on.
    api.md: question.asked source login (url, code, ...)."""
    tid = approved(uniq("[m] [login] deploy"))
    status_is(tid, "needs_you", timeout=60)
    d = asked(tid, "login")
    assert d["url"] == "https://github.com/login/device" and d["code"] == "7A2B-C3D4", d
    rid = [r for r in task(tid)["runs"] if "build" in r][-1]
    wait_for(lambda: (sbx_state / f"interrupted-{rid}").exists(), "the waiting run was stopped", 15)
    assert call("POST", f"/api/cm/tasks/{tid}/retry", {})[0] == 200
    status_is(tid, "ready", timeout=60)
    assert [e["data"]["source"] for e in journal(tid) if e["kind"] == "block.retried"] == ["login"]


@scenario
def tool_refused_allow_api():
    """api.md /allow: adds the rule to the card's --allowedTools, journaled as tool.allowed; a card waiting on the
    refused tool carries on (continued: true)."""
    tid = approved(uniq("[m] [toolrefused] fetchy"))
    status_is(tid, "needs_you", timeout=60)
    d = asked(tid, "tool")
    assert d["tool"] == "WebFetch" and d["rule"] == "WebFetch(domain:docs.rs)" and d["allowable"] is True, d
    code, b = call("POST", f"/api/cm/tasks/{tid}/allow", {"rule": "WebFetch(domain:docs.rs)"})
    assert code == 200 and b.get("continued") is True, (code, b)
    e = [x["data"] for x in journal(tid) if x["kind"] == "tool.allowed"][-1]
    assert e["rule"] == "WebFetch(domain:docs.rs)" and e["continued"] is True, e
    t = status_is(tid, "ready", timeout=60)
    r = runs_log(t["title"], "build")[-1]
    assert "WebFetch(domain:docs.rs)" in allowed_tools(r["argv"]), r["argv"]
    assert "Bash(git push:*)" in r["argv"], "hard denies still passed"


@scenario
def tool_refused_allow_cli():
    """README: `crowmark allow <card> '<rule>'` (CLI mirror of Allow for this card)."""
    tid = approved(uniq("[m] [toolrefused] clifetch"))
    status_is(tid, "needs_you", timeout=60)
    r = cli("allow", tid, "WebFetch(domain:docs.rs)")
    assert r.returncode == 0, (r.stdout, r.stderr)
    status_is(tid, "ready", timeout=60)
    assert cli("allow", "nope0000", "Read").returncode != 0


@scenario
def allow_validation_and_hard_denies():
    """api.md: 422 for a malformed rule, 409 for one covering git push or terraform/tofu/terragrunt (info.hard_deny);
    SECURITY: "(including `Bash`, `Bash(git:*)` and the like)". On a card not waiting: continued false."""
    tid = new_task(uniq("[m] allowv"))
    status_is(tid, "awaiting_approval")
    for rule in ("", "   ", "Bash(", "Bash)", "(x)", "Web Fetch", "Bash(ls", "x" * 5000, "Read\nBash", "Read,Bash",
                 "WebFetch(domain:docs.rs) extra", None, 5, ["Read"]):
        code, b = call("POST", f"/api/cm/tasks/{tid}/allow", {"rule": rule})
        assert code == 422, (repr(rule)[:40], code, b)
    code, b = call("POST", f"/api/cm/tasks/{tid}/allow", {})
    assert code == 422, (code, b)
    for rule in ("Bash", "Bash(*)", "Bash(git:*)", "Bash(git push:*)", "Bash(git push)", "Bash(git push origin main)",
                 "Bash(git push --force:*)", "Bash(terraform:*)", "Bash(terraform apply)", "Bash(tofu:*)", "Bash(tofu plan)",
                 "Bash(terragrunt:*)", "Bash(terragrunt run-all apply)", "Bash(git *)", "Bash(terraform *)"):
        code, b = call("POST", f"/api/cm/tasks/{tid}/allow", {"rule": rule})
        assert code == 409 and b.get("info", {}).get("hard_deny") is True, (rule, code, b)
        r = cli("allow", tid, rule)
        assert r.returncode != 0, (rule, r.stdout)
    assert not any(e["kind"] == "tool.allowed" for e in journal(tid)), "refused rules aren't journaled as allowed"
    code, b = call("POST", f"/api/cm/tasks/{tid}/allow", {"rule": "Bash(npm install:*)"})
    assert code == 200 and b.get("continued") is False, (code, b)
    e = [x["data"] for x in journal(tid) if x["kind"] == "tool.allowed"]
    assert e and e[-1]["rule"] == "Bash(npm install:*)" and e[-1]["continued"] is False, e


@scenario
def allow_when_refused_tool_is_git_push():
    """api.md: 409 "when the refused tool itself is one of those"; troubleshooting: the card offers Continue myself.
    AMBIGUOUS: an unrelated rule on such a card is refused too (the refusal itself can't be lifted)."""
    tid = approved(uniq("[m] [pushrefused] pushy"))
    status_is(tid, "needs_you", timeout=60)
    d = asked(tid, "tool")
    assert d["allowable"] is False, d
    code, b = call("POST", f"/api/cm/tasks/{tid}/allow", {"rule": "Bash(git push:*)"})
    assert code == 409 and b["info"].get("hard_deny") is True, (code, b)
    code, b = call("POST", f"/api/cm/tasks/{tid}/allow", {"rule": "Bash(git status:*)"})
    assert code == 409, ("the refused tool is git push", code, b)
    assert task(tid)["status"] == "needs_you"
    call("POST", f"/api/cm/tasks/{tid}/cancel", {})


# ════════════════════════════════════════════════════════════════════════
# Sandboxes and crows
# ════════════════════════════════════════════════════════════════════════

@scenario
def usage_fields_and_sessions():
    """api.md agents[]: usage numbers for a running agent; free = max_sessions − running − external (≥ 0);
    sessions[]: Crowmark's first, then yours; external ones have null stage/mode/since; plan sessions are
    kind plan, stage planning, mode null."""
    sb = "crow-e2e-1-1"
    a = wait_for(lambda: [x for x in agents("builds") if x["sandbox"] == sb and x["sampled_at"]], "a sample")[0]
    assert 0 <= a["cpu_pct"] <= 100, a
    assert 0 < a["mem_used_gb"] <= a["mem_total_gb"], a
    assert round(a["mem_used_gb"], 2) == a["mem_used_gb"], "2 decimals"
    rfc3339(a["sampled_at"])
    p = new_task(uniq("[m] [slow] sampled"))
    status_is(p, "planning")
    wait_for(lambda: [s for _, s in sessions_of(p) if s["kind"] == "plan"], "plan session listed", 20)
    # the fake's claude_count is every claude process in the sandbox, Crowmark's own included: ours + 1 of yours
    set_external(sb, [x for x in agents("builds") if x["sandbox"] == sb][0]["running"] + 1)

    def both():
        x = [x for x in agents("builds") if x["sandbox"] == sb][0]
        kinds = [s["kind"] for s in x["sessions"]]
        return x if "plan" in kinds and "external" in kinds else None
    a = wait_for(both, "plan + external sessions listed", 20)
    kinds = [s["kind"] for s in a["sessions"]]
    assert kinds.index("external") > max(i for i, k in enumerate(kinds) if k != "external"), ("Crowmark's first", kinds)
    assert a["external"] == 1, a
    assert a["free"] == max(0, a["max_sessions"] - a["running"] - a["external"]), a
    ps = [s for s in a["sessions"] if s["kind"] == "plan" and s["task"] == p][0]
    # folder may be null ("null if unknown"): the fake lists every claude process in the crow's folder
    assert ps["stage"] == "planning" and ps["mode"] is None and ps["folder"] in (f"cm-{p}", None), ps
    rfc3339(ps["since"])
    ex = [s for s in a["sessions"] if s["kind"] == "external"][0]
    assert ex["stage"] is None and ex["mode"] is None and ex["since"] is None and ex["folder"] == ".", ex
    call("POST", f"/api/cm/tasks/{p}/cancel", {})
    set_external(sb, None)


@scenario
def build_session_fields():
    """api.md sessions[]: a headless build is kind build, stage build, mode = the approved mode, folder cm-…."""
    tid = approved(uniq("[m] [hangbuild] fields"))
    status_is(tid, "building")
    s = wait_for(lambda: [s for _, s in sessions_of(tid) if s["kind"] == "build"], "build session listed", 20)[0]
    assert s["stage"] == "build" and s["mode"] == "assisted" and s["folder"] == f"cm-{tid}" and s["title"], s
    call("POST", f"/api/cm/tasks/{tid}/cancel", {})


@scenario
def admission_limits_many_cards():
    """README: "A card goes to the agent with room ... When every agent is full, cards wait in To do" with the reason
    (troubleshooting: sessions already running / all N sandboxes are full)."""
    sb = "crow-e2e-1-1"
    a0 = [x for x in agents("builds") if x["sandbox"] == sb][0]
    cap = a0["max_sessions"]
    ids = [new_task(uniq("[m] [slow] crowd")) for _ in range(cap + 3)]
    try:
        wait_for(lambda: sum(task(i)["status"] == "planning" for i in ids) == cap, f"{cap} planning", 30)
        end = time.time() + 4
        while time.time() < end:
            sts = [task(i)["status"] for i in ids]
            a = [x for x in agents("builds") if x["sandbox"] == sb][0]
            assert sts.count("planning") <= cap and a["running"] <= cap, (sts, a["running"], cap)
            assert a["free"] >= 0
            time.sleep(0.3)
        waiting = [task(i) for i in ids if task(i)["status"] == "queued"]
        assert len(waiting) == 3, [task(i)["status"] for i in ids]
        assert all(w.get("waiting") for w in waiting), [w.get("waiting") for w in waiting]
        # one finishes → one waiting card starts
        call("POST", f"/api/cm/tasks/{[i for i in ids if task(i)['status'] == 'planning'][0]}/cancel", {})
        wait_for(lambda: sum(task(i)["status"] == "queued" for i in ids) == 2, "a waiting card started", 20)
    finally:
        for i in ids:
            call("POST", f"/api/cm/tasks/{i}/cancel", {})


@scenario
def grows_when_full_then_idle_stops():
    """README "grow on its own": when a card waits only because every agent is full and the crow has fewer than
    max_sandboxes, Crowmark makes the next one (sandbox.created: workspace, sandbox, n, auto: true, reason); an extra
    agent with no session for CROWMARK_IDLE_STOP_SECS is stopped (sbx stop, never removed; sandbox.idle_stopped:
    workspace, sandbox, idle_since, idle_seconds); agent 1 never; usage fields null when stopped."""
    need_shop()
    sb1 = SHOP["sandbox"]
    wake_shop_agent1()
    cap = agents("shop")[0]["max_sessions"]
    set_external(sb1, cap)
    wait_for(lambda: agents("shop")[0]["free"] == 0, "agent 1 full", 15)
    created0 = len(journal(kind="sandbox.created"))
    tid = new_task(uniq("[m] grow"), project=SHOP["project"])
    time.sleep(3)
    t = task(tid)
    assert t["status"] == "queued" and t.get("waiting"), (t["status"], t.get("waiting"))
    assert len(journal(kind="sandbox.created")) == created0, "max_sandboxes 1 = never grow"
    assert len(agents("shop")) == 1
    try:
        assert call("POST", "/api/cm/workspaces/shop/max_sandboxes", {"max_sandboxes": 2})[0] == 200
        e = wait_for(lambda: journal(kind="sandbox.created")[created0:], "sandbox.created", 30)[0]["data"]
        assert e["workspace"] == "shop" and e["n"] == 2 and e["auto"] is True and e.get("reason"), e
        sb2 = e["sandbox"]
        assert sb2 == sb1[:-2] + "-2", (sb1, sb2)
        assert sb2 in boxes()
        t = status_is(tid, "awaiting_approval", timeout=60)
        assert t["sandbox"] == sb2, ("planned in the new agent", t["sandbox"])
        a2 = [a for a in agents("shop") if a["n"] == 2][0]
        assert a2["auto"] is True and a2["sandbox"] == sb2, a2
        assert len(journal(kind="sandbox.created")) == created0 + 1, "one at a time"
        set_external(sb1, None)
        e = wait_for(lambda: [x for x in journal(kind="sandbox.idle_stopped") if x["data"]["sandbox"] == sb2], "idle stop", 30)[0]["data"]
        assert e["workspace"] == "shop" and e["idle_since"] and isinstance(e["idle_seconds"], (int, float)) and e["idle_seconds"] >= 3, e
        assert sb2 in boxes() and boxes()[sb2]["status"] == "stopped", "stopped, never removed"
        a2 = wait_for(lambda: [a for a in agents("shop") if a["n"] == 2 and a["status"] == "stopped"], "listed stopped")[0]
        assert a2["cpu_pct"] is None and a2["mem_used_gb"] is None and a2["mem_total_gb"] is None and a2["sampled_at"] is None, a2
        time.sleep(4)
        assert boxes()[sb1]["status"] == "running", "agent 1 is never stopped for idling"
        assert not [x for x in journal(kind="sandbox.idle_stopped") if x["data"]["sandbox"] == sb1]
        assert boxes()[sb2]["status"] == "stopped", "a stopped agent isn't woken by sampling"
        # the next card sent there starts it again (agent 1 full again)
        set_external(sb1, cap)
        wait_for(lambda: agents("shop")[0]["free"] == 0, "agent 1 full again", 15)
        t2 = new_task(uniq("[m] wake"), project=SHOP["project"])
        t2d = status_is(t2, "awaiting_approval", timeout=60)
        assert t2d["sandbox"] == sb2, t2d["sandbox"]
        assert len(journal(kind="sandbox.created")) == created0 + 1, "it had room: no third sandbox"
    finally:
        set_external(sb1, None)
        call("POST", "/api/cm/workspaces/shop/max_sandboxes", {"max_sandboxes": 1})


@scenario
def no_growth_while_stopped_or_paused():
    """README: growing happens "Never while the workspace is stopped (Stop) or new cards are paused (Pause)"."""
    need_shop()
    sb1 = SHOP["sandbox"]
    wake_shop_agent1()
    n_agents = len(agents("shop"))
    cap = agents("shop")[0]["max_sessions"]
    try:
        assert call("POST", "/api/cm/workspaces/shop/max_sandboxes", {"max_sandboxes": 8})[0] == 200
        # fill every existing agent
        for a in agents("shop"):
            set_external(a["sandbox"], a["max_sessions"] or cap)
        created0 = len(journal(kind="sandbox.created"))
        call("POST", "/api/cm/dispatch/pause", {})
        p = new_task(uniq("[m] pausedgrow"), project=SHOP["project"])
        time.sleep(4)
        assert len(journal(kind="sandbox.created")) == created0 and not workspace("shop")["growing"], "no growth while paused"
        call("POST", f"/api/cm/tasks/{p}/cancel", {})
        call("POST", "/api/cm/dispatch/resume", {})
        assert call("POST", "/api/cm/workspaces/shop/stop", {})[0] == 200
        s = new_task(uniq("[m] stoppedgrow"), project=SHOP["project"])
        time.sleep(4)
        assert len(journal(kind="sandbox.created")) == created0 and not workspace("shop")["growing"], "no growth while stopped"
        assert len(agents("shop")) == n_agents
        call("POST", f"/api/cm/tasks/{s}/cancel", {})
    finally:
        call("POST", "/api/cm/dispatch/resume", {})
        call("POST", "/api/cm/workspaces/shop/start", {})
        for a in agents("shop"):
            set_external(a["sandbox"], None)
        call("POST", "/api/cm/workspaces/shop/max_sandboxes", {"max_sandboxes": 1})


# ════════════════════════════════════════════════════════════════════════
# Sessions
# ════════════════════════════════════════════════════════════════════════

def manual_card(word):
    tid = approved(uniq(f"[m] {word}"), "manual")
    s = wait_for(lambda: [s for _, s in sessions_of(tid) if s["kind"] == "manual"], "manual session listed", 30)[0]
    return tid, s


@scenario
def manual_session_attach_and_websocket_auth():
    """README Manual: you drive an interactive session; `crowmark attach` / the WebSocket. SECURITY: WebSocket handshakes
    count as state-changing: a browser session needs this host's Origin; they take the admin token or the session."""
    tid, s = manual_card("manualws")
    assert s["stage"] == "session" and s["mode"] == "manual" and s["folder"] == f"cm-{tid}", s
    path = f"/api/cm/tasks/{tid}/attach?rows=24&cols=80"
    _, cookie = sign_in()
    assert handshake(path, {}) in (401, 403), "no credentials"
    assert handshake(path, {"Authorization": "Bearer nope"}) in (401, 403)
    assert handshake(path, {"Cookie": cookie}) == 403, "a session without an Origin"
    assert handshake(path, {"Cookie": cookie, "Origin": "http://evil.example"}) == 403
    assert handshake(path, {"Cookie": cookie, "Origin": URL, "Sec-Fetch-Site": "cross-site"}) == 403
    assert handshake(path, {"Cookie": cookie, "Origin": URL}) == 101
    assert handshake(path, {"Authorization": f"Bearer {TOKEN}"}) == 101
    for bad in ("rows=0&cols=0", "rows=-1&cols=80", "rows=abc&cols=80", "rows=100000&cols=100000"):
        code = handshake(f"/api/cm/tasks/{tid}/attach?{bad}", {"Authorization": f"Bearer {TOKEN}"})
        assert code in (101, 400, 422), (bad, code)
    assert handshake("/api/cm/tasks/nope0000/attach?rows=24&cols=80", {"Authorization": f"Bearer {TOKEN}"}) in (404, 409)
    # A card with no live session: nothing to attach to.
    other = new_task(uniq("[m] noattach"))
    status_is(other, "awaiting_approval")
    assert handshake(f"/api/cm/tasks/{other}/attach?rows=24&cols=80", {"Authorization": f"Bearer {TOKEN}"}) in (404, 409)
    # Push while the session runs: troubleshooting "push once ... the session ends".
    code, b = call("POST", f"/api/cm/tasks/{tid}/push", {})
    assert code == 409, ("push during a live manual session", code, b)
    call("POST", f"/api/cm/tasks/{tid}/cancel", {})


@scenario
def manual_session_send_validation():
    """SECURITY: "the checks on the text view's message box (length, no control characters)"."""
    tid, _ = manual_card("manualsend")
    code, b = call("POST", f"/api/cm/tasks/{tid}/send", {"text": f"hello {tid}"})
    assert code == 200, (code, b)
    wait_for(lambda: f"you said: hello {tid}" in json.dumps(call("GET", f"/api/cm/tasks/{tid}/screen")[1]), "echoed on the screen", 15)
    for text in ("\x1b[A", "a\x00b", "line\x03", "\x07", "x" * 100_000, None, 5):
        code, b = call("POST", f"/api/cm/tasks/{tid}/send", {"text": text})
        assert code == 422, (repr(text)[:20], code, b)
    code, b = call("POST", f"/api/cm/tasks/{tid}/send", {"text": "naïve 🐛 ünïcödé"})
    assert code == 200, (code, b)
    call("POST", f"/api/cm/tasks/{tid}/cancel", {})


@scenario
def manual_session_ends_and_reopens_by_id():
    """README: "Reopen session resumes the card's conversation (by id ...)"; troubleshooting: `claude --resume <id>`,
    never `--continue`."""
    tid, _ = manual_card("reopen")
    t = task(tid)
    tree = t["tree"]
    assert call("POST", f"/api/cm/tasks/{tid}/send", {"text": "/exit"})[0] == 200
    wait_for(lambda: not [s for _, s in sessions_of(tid) if s["kind"] == "manual"], "session ended", 20)
    sid = task(tid)["session_id"]
    assert sid, task(tid)
    n = len(starts_log(tree))
    code, b = call("POST", f"/api/cm/tasks/{tid}/reopen", {})
    assert code == 200, (code, b)
    row = wait_for(lambda: starts_log(tree)[n:], "reopened session started", 20)[-1]
    assert flag(row["claude"], "--resume") == sid and "--continue" not in row["claude"], (row, sid)
    code, b = call("POST", f"/api/cm/tasks/{tid}/reopen", {})
    assert code in (200, 409), ("reopen while one runs: no second session or a refusal", code, b)
    wait_for(lambda: len([s for _, s in sessions_of(tid) if s["kind"] == "manual"]) == 1, "one live session", 10)
    call("POST", f"/api/cm/tasks/{tid}/cancel", {})


@scenario
def session_endpoint_fork_then_adopt():
    """api.md /session: returns {sandbox, tree, subdir, claude, session_id, notice, adopted}; a headless conversation
    is forked; when nothing runs, the fork becomes the card's conversation (adopted: true) so the next resumes it;
    journaled session.terminal; 422 for an unknown sandbox."""
    tid, t = ready(uniq("[m] sessapi"))
    code, b = call("POST", f"/api/cm/tasks/{tid}/session", {})
    assert code == 200, (code, b)
    for k in ("sandbox", "tree", "subdir", "claude", "session_id", "notice", "adopted"):
        assert k in b, (k, b)
    assert b["sandbox"] == t["sandbox"] and b["tree"] == t["tree"], b
    assert "--resume" in b["claude"] and "--fork-session" in b["claude"] and "--continue" not in b["claude"], b["claude"]
    assert b["adopted"] is True and not b["notice"], b
    assert task(tid)["session_id"] == b["session_id"], "the fork is the card's conversation now"
    j = [e["data"] for e in journal(tid) if e["kind"] == "session.terminal"]
    assert j and j[-1]["forked"] is True and j[-1]["session_id"] == b["session_id"], j
    # make the fork exist in the sandbox (as claude would on start), then ask again: resumed, not forked
    code, b2 = call("POST", f"/api/cm/tasks/{tid}/session", {})
    assert code == 200, b2
    assert "--continue" not in b2["claude"]
    for bad in ({"sandbox": "crow-nope-9-9"}, {"sandbox": "../crow-e2e-1-1"}, {"sandbox": ""}, {"sandbox": 5},
                {"sandbox": "crow-e2e-1-1; rm -rf /"}):
        code, b3 = call("POST", f"/api/cm/tasks/{tid}/session", bad)
        assert code == 422, (bad, code, b3)


@scenario
def session_endpoint_missing_conversation():
    """api.md: "a fresh session briefed from the card if it's gone from the sandbox (`notice` says so)";
    journal session.terminal has session_missing; troubleshooting: "the card says so"."""
    tid, t = ready(uniq("[m] gone"))
    sid = t["session_id"]
    home = sbx_state / f"home-{t['sandbox']}" / ".claude" / "projects"
    for f in home.glob(f"*/{sid}.jsonl"):
        f.unlink()
    assert not list(home.glob(f"*/{sid}.jsonl"))
    code, b = call("POST", f"/api/cm/tasks/{tid}/session", {})
    assert code == 200, (code, b)
    assert b["notice"], ("notice says it starts fresh", b)
    assert "--resume" not in b["claude"] or flag(b["claude"], "--resume") != sid, b["claude"]
    j = [e["data"] for e in journal(tid) if e["kind"] == "session.terminal"][-1]
    assert j["session_missing"] and j["notice"], j


@scenario
def quick_exit_shows_claudes_last_line():
    """troubleshooting: "If Claude Code exits within seconds with an error, the card shows its last line
    ("Claude exited: …")"."""
    tid, _ = manual_card("quick")
    assert call("POST", f"/api/cm/tasks/{tid}/send", {"text": "/exit"})[0] == 200
    wait_for(lambda: not [s for _, s in sessions_of(tid) if s["kind"] == "manual"], "session ended", 20)
    (sbx_state / "claude_exit_now").write_text("Error: not logged in (run claude once)\n")
    try:
        code, b = call("POST", f"/api/cm/tasks/{tid}/reopen", {})
        assert code == 200, (code, b)
        wait_for(lambda: "Claude exited: Error: not logged in" in json.dumps(task(tid)), "the card shows Claude's last line", 30)
    finally:
        (sbx_state / "claude_exit_now").unlink(missing_ok=True)


@scenario
def take_over_assisted_build():
    """README/quickstart: "Continue myself" on an assisted build; api.md: a `manual` session, stage `taken over`."""
    tid = approved(uniq("[m] [slowbuild] takeover"))
    wait_for(lambda: task(tid)["status"] == "building" and task(tid)["current_run"], "build run")
    code, b = call("POST", f"/api/cm/tasks/{tid}/takeover", {})
    assert code == 200, (code, b)
    s = wait_for(lambda: [s for _, s in sessions_of(tid) if s["kind"] == "manual"], "taken-over session", 30)[0]
    assert s["stage"] == "taken over" and s["folder"] == f"cm-{tid}", s
    assert not [s for _, s in sessions_of(tid) if s["kind"] == "build"], "no headless build alongside"
    call("POST", f"/api/cm/tasks/{tid}/cancel", {})


@scenario
def take_over_hung_build():
    """AMBIGUOUS. "Continue myself" is how you take a build over; for a build that hangs, taking over has to stop the
    headless run rather than wait for it (else the take-over waits up to the 12-hour cap)."""
    tid = approved(uniq("[m] [hangbuild] takeoverhung"))
    rid = wait_for(lambda: task(tid)["status"] == "building" and task(tid)["current_run"], "build run")
    time.sleep(0.5)
    code, b = call("POST", f"/api/cm/tasks/{tid}/takeover", {})
    assert code == 200, (code, b)
    s = wait_for(lambda: [s for _, s in sessions_of(tid) if s["kind"] == "manual"], "taken-over session", 30)[0]
    assert s["stage"] == "taken over", s
    wait_for(lambda: (sbx_state / f"interrupted-{rid}").exists(), "the headless build was stopped", 15)
    assert not [s for _, s in sessions_of(tid) if s["kind"] == "build"], "no headless build alongside"
    code, b = call("POST", f"/api/cm/tasks/{tid}/takeover", {})
    assert code in (200, 409), code
    call("POST", f"/api/cm/tasks/{tid}/cancel", {})


@scenario
def open_in_terminal_fallback():
    """README: "Where it can't (Docker, no desktop), it shows the command to paste"; troubleshooting: "the same
    `crowmark attach <card>`". The server here has no DISPLAY/WAYLAND_DISPLAY/TERMINAL."""
    tid, _ = manual_card("termfallback")
    code, b = call("POST", f"/api/cm/tasks/{tid}/terminal", {})
    assert code in (200, 409, 422), (code, b)
    assert f"attach {tid}" in json.dumps(b), ("the command to paste", b)
    assert TOKEN not in json.dumps(b), "the command never holds the token"
    call("POST", f"/api/cm/tasks/{tid}/cancel", {})


# ════════════════════════════════════════════════════════════════════════
# Import from slot
# ════════════════════════════════════════════════════════════════════════

def slot_folder(name, prefix, paths):
    d = tmp / "slots" / name
    (d / "hooks" / "post-clone").mkdir(parents=True)
    (d / "hooks" / "post-clone" / "hello.sh").write_text("#!/bin/sh\necho hi\n")
    (d / ".env.agents").write_text("TOKEN=redacted\n")
    body = f'prefix = "{prefix}"\n' + "".join(f'[[project]]\npath = "{p}"\n' for p in paths)
    (d / "sandbox.toml").write_text(body)
    return d


@scenario
def import_slot_read_only_and_twice_refused():
    """README: Crowmark only reads the slot folder; makes `<projects>/<prefix>/` with a crow.toml (`slot =` → `clone =`),
    copies hooks/ and .env.agents; "Importing the same folder twice is refused". SECURITY: a test hashes the folder."""
    slot = slot_folder("legacy", "legacy", [host])
    before = tree_hash(slot)
    code, b = call("POST", "/api/cm/projects", {"import": str(slot)}, timeout=120)
    assert code in (200, 201), (code, b)
    root = projects_dir / "legacy"
    assert (root / "crow.toml").exists() and (root / "hooks" / "post-clone" / "hello.sh").exists() and (root / ".env.agents").exists()
    assert "crow-legacy-1-1" in boxes()
    assert tree_hash(slot) == before, "the slot folder is exactly as it was"
    snap = tree_hash(root)
    code, b = call("POST", "/api/cm/projects", {"import": str(slot)}, timeout=60)
    assert is_refusal(code), ("import twice", code, b)
    code, b = call("POST", "/api/cm/projects", {"import": str(slot / "sandbox.toml")}, timeout=60)
    assert is_refusal(code), ("the same folder via its sandbox.toml", code, b)
    r = cli("add", "--import", str(slot))
    assert r.returncode != 0, r.stdout
    assert tree_hash(slot) == before
    assert tree_hash(root) == snap, "a refused re-import changes nothing"


@scenario
def import_via_sandbox_toml_path():
    """README: `crowmark add --import ~/my-slot` "the folder, or its sandbox.toml"."""
    slot = slot_folder("viatoml", "viatoml", [host])
    before = tree_hash(slot)
    r = cli("add", "--import", str(slot / "sandbox.toml"), timeout=120)
    assert r.returncode == 0, (r.stdout, r.stderr)
    assert (projects_dir / "viatoml" / "crow.toml").exists()
    assert tree_hash(slot) == before


@scenario
def import_partial_lists_skipped():
    """README/troubleshooting: a [[project]] whose repo is gone or isn't git is left out and listed (the new crow.toml
    lists them in a comment); the rest is imported."""
    gone = tmp / "nowhere" / "superhealth"
    notgit = tmp / "plain-notrepo"
    notgit.mkdir(exist_ok=True)
    slot = slot_folder("partial", "partial", [host, gone, notgit])
    before = tree_hash(slot)
    code, b = call("POST", "/api/cm/projects", {"import": str(slot)}, timeout=120)
    assert code in (200, 201), (code, b)
    txt = json.dumps(b)
    assert "superhealth" in txt and "plain-notrepo" in txt, ("the response lists what was left out", b)
    ct = (projects_dir / "partial" / "crow.toml").read_text()
    comments = "\n".join(l for l in ct.splitlines() if l.lstrip().startswith("#"))
    assert "superhealth" in comments and "plain-notrepo" in comments, ct
    assert tree_hash(slot) == before


@scenario
def import_all_broken_leaves_nothing():
    """troubleshooting: "If none of the projects can be cloned, nothing is imported"; "A failed import leaves no
    project folder or sandbox behind"."""
    slot = slot_folder("allbroken", "allbroken", [tmp / "gone1" / "a", tmp / "gone2" / "b"])
    before = tree_hash(slot)
    code, b = call("POST", "/api/cm/projects", {"import": str(slot)}, timeout=60)
    assert code == 422, (code, b)
    assert not (projects_dir / "allbroken").exists()
    assert "crow-allbroken-1-1" not in boxes()
    assert workspace("allbroken") is None
    assert tree_hash(slot) == before
    r = cli("add", "--import", str(slot))
    assert r.returncode != 0 and not (projects_dir / "allbroken").exists()
    # empty sandbox.toml (no projects at all)
    empty = tmp / "slots" / "empty"
    empty.mkdir(parents=True)
    (empty / "sandbox.toml").write_text('prefix = "empty"\n')
    code, b = call("POST", "/api/cm/projects", {"import": str(empty)}, timeout=60)
    assert is_refusal(code) and not (projects_dir / "empty").exists(), (code, b)


@scenario
def import_bad_inputs():
    """Import needs a slot folder (or its sandbox.toml): anything else is refused and nothing is made."""
    junk = tmp / "slots" / "junk"
    junk.mkdir(parents=True)
    (junk / "sandbox.toml").write_text("this is [not toml\n")
    nopfx = tmp / "slots" / "nopfx"
    nopfx.mkdir(parents=True)
    (nopfx / "sandbox.toml").write_text(f'[[project]]\npath = "{host}"\n')
    plainfile = tmp / "slots" / "file.txt"
    plainfile.write_text("x")
    before = sorted(os.listdir(projects_dir))
    for p in (junk, nopfx, plainfile, tmp / "slots" / "missing", tmp / "slots"):
        code, b = call("POST", "/api/cm/projects", {"import": str(p)}, timeout=60)
        assert is_refusal(code), (p, code, b)
    assert sorted(os.listdir(projects_dir)) == before


@scenario
def import_prefix_cannot_escape_projects_dir():
    """README: an import makes `~/crowmark/<prefix>/`. AMBIGUOUS: a prefix like `../../x` is refused or made safe;
    either way nothing is made outside the projects folder."""
    evil = tmp / "slots" / "evilpfx"
    evil.mkdir(parents=True)
    (evil / "sandbox.toml").write_text(f'prefix = "../../escaped"\n[[project]]\npath = "{host}"\n')
    code, b = call("POST", "/api/cm/projects", {"import": str(evil)}, timeout=120)
    assert code < 500, code
    assert not (tmp / "escaped").exists() and not (projects_dir.parent.parent / "escaped").exists()
    for n in boxes():
        assert "/" not in n and ".." not in n, n


@scenario
def import_leftover_foreign_folder_untouched():
    """troubleshooting: "A folder Crowmark didn't make is never touched: you get "already exists"."""
    slot = slot_folder("foreign", "foreign", [host])
    mine = projects_dir / "foreign"
    mine.mkdir(parents=True)
    (mine / "crow.toml").write_text('prefix = "foreign"\n# my own notes\n')
    (mine / "precious.txt").write_text("don't touch\n")
    snap = tree_hash(mine)
    code, b = call("POST", "/api/cm/projects", {"import": str(slot)}, timeout=60)
    assert is_refusal(code) and "already exists" in detail(b), (code, b)
    assert tree_hash(mine) == snap


@scenario
def import_leftover_of_ours_is_cleared():
    """troubleshooting: a folder left by an import killed halfway is cleared on the next try if its crow.toml starts
    with `# Imported from the slot folder <same folder>`, no workspace uses it and it holds no card worktrees."""
    slot = slot_folder("leftover", "leftover", [host])
    left = projects_dir / "leftover"
    (left / "crow-1" / "webapp").mkdir(parents=True)
    (left / "crow.toml").write_text(f"# Imported from the slot folder {slot.resolve()} (Crowmark only read it).\n"
                                    f'prefix = "leftover"\n[[project]]\npath = "{host}"\n')
    code, b = call("POST", "/api/cm/projects", {"import": str(slot)}, timeout=120)
    assert code in (200, 201), (code, b)
    assert (left / "crow-1" / "webapp" / ".git").exists()
    # …but one from a *different* slot folder is not ours to clear
    slot2 = slot_folder("leftover2", "leftover2", [host])
    other = projects_dir / "leftover2"
    other.mkdir(parents=True)
    (other / "crow.toml").write_text(f"# Imported from the slot folder {tmp / 'somewhere-else'} (Crowmark only read it).\n")
    snap = tree_hash(other)
    code, b = call("POST", "/api/cm/projects", {"import": str(slot2)}, timeout=60)
    assert is_refusal(code), (code, b)
    assert tree_hash(other) == snap


# ════════════════════════════════════════════════════════════════════════
# Concurrency
# ════════════════════════════════════════════════════════════════════════

def together(n, fn):
    out = [None] * n
    go = threading.Barrier(n)

    def one(i):
        go.wait()
        out[i] = fn()
    ts = [threading.Thread(target=one, args=(i,)) for i in range(n)]
    for t in ts:
        t.start()
    for t in ts:
        t.join(60)
    return out


@scenario
def concurrent_approve():
    """Two clients approving the same card at once: exactly one approval, one build."""
    tid = new_task(uniq("[m] race"))
    b = binding(tid, mode="assisted")
    codes = [c for c, _ in together(6, lambda: call("POST", f"/api/cm/tasks/{tid}/approve", b))]
    assert codes.count(200) == 1 and all(c in (200, 409) for c in codes), codes
    n = len([e for e in journal(tid) if e["kind"] == "task.approved"])
    assert n == 1, f"{n} approvals journaled for {codes.count(200)} accepted (replayed on restart)"
    t = status_is(tid, "ready", timeout=60)
    assert len(runs_log(t["title"], "build")) == 1, "one build"


@scenario
def concurrent_answer():
    """Two clients answering the same question at once: one answer is taken."""
    tid = approved(uniq("[m] [ask] raceask"))
    status_is(tid, "needs_you", timeout=60)
    res = together(6, lambda: call("POST", f"/api/cm/tasks/{tid}/answer", {"text": "Green"}))
    codes = [c for c, _ in res]
    assert codes.count(200) == 1 and all(c in (200, 409) for c in codes), codes
    t = status_is(tid, "ready", timeout=60)
    assert len(runs_log(t["title"], "build")) == 2, "one build run after the one answer"


@scenario
def concurrent_push():
    """Pushing the same card from several clients at once: no 5xx; your branch ends at the card's head."""
    tid, t = ready(uniq("[m] racepush"))
    res = together(5, lambda: call("POST", f"/api/cm/tasks/{tid}/push", {}))
    codes = [c for c, _ in res]
    assert all(c in (200, 409) for c in codes) and 200 in codes, codes
    assert git("rev-parse", t["tree"], cwd=host) == git("rev-parse", f"refs/heads/{t['tree']}")
    assert not [l for l in host_refs().splitlines() if "refs/crowmark/" in l], "no holding refs left behind"  # AMBIGUOUS


@scenario
def concurrent_cancel_and_approve():
    """Cancel and approve racing on one card: it ends either cancelled or building/ready, never both or stuck."""
    tid = new_task(uniq("[m] raceca"))
    b = binding(tid, mode="assisted")
    fns = [lambda: call("POST", f"/api/cm/tasks/{tid}/approve", b), lambda: call("POST", f"/api/cm/tasks/{tid}/cancel", {})]
    turn = iter(range(2))
    lock = threading.Lock()

    def one():
        with lock:
            i = next(turn)
        return fns[i]()
    res = together(2, one)
    assert all(c < 500 for c, _ in res), res
    t = wait_for(lambda: (lambda x: x if x["status"] in ("cancelled", "ready", "needs_you") else None)(task(tid)), "settled", 60)
    if t["status"] == "cancelled":
        time.sleep(2)
        assert task(tid)["status"] == "cancelled" and not sessions_of(tid)
        k = [e["kind"] for e in journal(tid)]
        assert "task.approved" not in k[k.index("task.cancelled"):], ("an approval journaled after the cancel", k)


@scenario
def concurrent_card_creation():
    """Many cards created at once all exist, with distinct ids."""
    res = together(20, lambda: call("POST", "/api/tasks", {"title": "burst", "project_id": PROJECT}))
    assert all(c in (200, 201) for c, _ in res), [c for c, _ in res]
    ids = [b["id"] for _, b in res]
    assert len(set(ids)) == 20
    for i in ids:
        CREATED.append(i)
        call("DELETE", f"/api/tasks/{i}")


# ════════════════════════════════════════════════════════════════════════
# Feed and live events
# ════════════════════════════════════════════════════════════════════════

@scenario
def feed_paging_past_1000():
    """The journal (append-only) is read through the feed in pages: every entry once, in order, by cursor."""
    need_shop()
    n0 = state()["journal_seq"]
    for i in range(1100 - min(n0, 1000) if n0 < 1100 else 50):
        call("POST", "/api/cm/workspaces/shop/max_sandboxes", {"max_sandboxes": 2 + i % 2})
    call("POST", "/api/cm/workspaces/shop/max_sandboxes", {"max_sandboxes": 1})
    total = state()["journal_seq"]
    assert total > 1000, total
    seqs, since, pages = [], 0, 0
    while True:
        code, f = call("GET", f"/api/cm/feed?since={since}&limit=1000")
        assert code == 200, f
        assert len(f["entries"]) <= 1000
        if not f["entries"]:
            break
        s = [e["seq"] for e in f["entries"]]
        assert s == sorted(s) and s[0] > since, (since, s[:3])
        seqs += s
        since = f["cursor"]
        assert since == s[-1], (since, s[-1])
        pages += 1
        assert pages < 50
    assert pages >= 2, pages
    assert len(seqs) == len(set(seqs)), "no entry twice"
    assert seqs[-1] >= total and seqs == list(range(1, seqs[-1] + 1)), "every entry, contiguous"
    for e in call("GET", "/api/cm/feed?since=0&limit=5")[1]["entries"]:
        for k in ("seq", "kind", "at", "data"):
            assert k in e, (k, e)
    code, f = call("GET", "/api/cm/feed?since=0&limit=7")
    assert code == 200 and len(f["entries"]) == 7, len(f["entries"])
    code, f = call("GET", f"/api/cm/feed?since={10**9}&limit=10")
    assert code == 200 and f["entries"] == [], f


@scenario
def feed_bad_parameters():
    """Bad paging parameters are refused or read sensibly, never a 5xx."""
    for q in ("since=abc", "since=-1", "limit=-5", "limit=0", "limit=abc", "since=99999999999999999999999", "limit=100000000",
              "since=1.5", "since=", "limit="):
        code, f = call("GET", f"/api/cm/feed?{q}")
        assert code < 500, (q, code)
        if code == 200 and q.startswith("limit=100000000"):
            assert len(f["entries"]) <= 100000


@scenario
def live_events_stream():
    """Live events (SSE): the stream needs the token, is text/event-stream, and tells about changes as they happen;
    a second connection (a reconnect) works too."""
    st, _, _ = raw("GET", "/api/cm/stream", timeout=5)
    assert st in (401, 403), st
    need_shop()

    def open_stream(extra=None):
        c = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
        c.putrequest("GET", "/api/cm/stream", skip_host=True)
        for k, v in {"Host": f"127.0.0.1:{port}", "Authorization": f"Bearer {TOKEN}", "Accept": "text/event-stream", **(extra or {})}.items():
            c.putheader(k, v)
        c.endheaders()
        r = c.getresponse()
        return c, r

    for n, attempt in ((2, None), (3, {"Last-Event-ID": "1"})):
        c, r = open_stream(attempt)
        try:
            assert r.status == 200 and "text/event-stream" in r.getheader("Content-Type", ""), (r.status, r.getheaders())

            def poke(n=n):
                time.sleep(0.5)
                call("POST", "/api/cm/workspaces/shop/max_sandboxes", {"max_sandboxes": n})
            threading.Thread(target=poke, daemon=True).start()
            got, end = [], time.time() + 10
            while time.time() < end:
                line = r.fp.readline()
                if not line:
                    break
                got.append(line)
                if line.startswith(b"data:") and b"workspace.max_sandboxes" in line and f'"max_sandboxes":{n}'.encode() in line:
                    break
            else:
                raise AssertionError(f"the change never came down the stream: {got[-6:]}")
            assert got and got[-1].startswith(b"data:"), got[-6:]
        finally:
            c.close()
    call("POST", "/api/cm/workspaces/shop/max_sandboxes", {"max_sandboxes": 1})


@scenario
def journal_entries_for_task_are_ordered():
    """README: journal.jsonl is append-only; entries carry increasing seq; a card's own entries are in the order they
    happened (queued → plan → ready)."""
    tid, _ = ready(uniq("[m] ordered"))
    j = journal(tid)
    seqs = [e["seq"] for e in j]
    assert seqs == sorted(seqs)
    ats = [rfc3339(e["at"]) for e in j]
    assert ats == sorted(ats), "times don't go backwards"
    k = [e["kind"] for e in j]
    assert k[0] == "task.queued" and k.index("plan.started") < k.index("task.ready"), k


# ════════════════════════════════════════════════════════════════════════
# CLI
# ════════════════════════════════════════════════════════════════════════

@scenario
def cli_mirrors_and_errors():
    """README: the CLI talks to the running server with the admin token; `crowmark diff <card> [--stat]`, `status`,
    `pull`; unknown cards/workspaces fail with a non-zero exit."""
    tid, t = ready(uniq("[m] clidiff"))
    r = cli("diff", tid, "--stat")
    assert r.returncode == 0 and "src/feature.txt" in r.stdout, (r.stdout, r.stderr)
    r = cli("diff", tid)
    assert r.returncode == 0 and "+" in r.stdout and "feature" in r.stdout, r.stdout[:500]
    r = cli("status")
    assert r.returncode == 0 and "builds" in r.stdout, r.stdout
    for args in (("diff", "nope0000"), ("push", "nope0000"), ("pull", "nope"), ("attach", "nope0000"), ("allow", "nope0000", "Read"),
                 ("start-sandbox", "nope"), ("set", "nope", "--max-sandboxes", "2")):
        r = cli(*args, timeout=30)
        assert r.returncode != 0, (args, r.stdout)
    r = cli("pull", "builds")
    assert r.returncode == 0, r.stderr


@scenario
def cli_url_must_be_https_or_local():
    """README: CROWMARK_URL is "https, or http to localhost only": the CLI refuses a plain-http remote server
    (and so never sends the token there)."""
    for u in ("http://10.255.255.1:7878", "http://example.invalid:7878", "ftp://127.0.0.1:1", "not a url"):
        r = cli("status", extra_env={"CROWMARK_URL": u}, timeout=30)
        assert r.returncode != 0, (u, r.stdout)
    r = cli("status", extra_env={"CROWMARK_URL": f"http://localhost:{port}"})
    assert r.returncode == 0, r.stderr


@scenario
def cli_token_wrong():
    """AMBIGUOUS. README: CROWMARK_ADMIN_TOKEN is the token when set (else admin.token); `crowmark attach --help`:
    "default: CROWMARK_ADMIN_TOKEN, else admin.token in the data dir". The CLI with a wrong one set is refused."""
    r = cli("status", extra_env={"CROWMARK_ADMIN_TOKEN": "wrong-token"})
    assert r.returncode != 0, r.stdout


@scenario
def check_rejects_invalid_config():
    """example.toml documents every field; `crowmark check` validates a file: max_sandboxes 1–8, mode_cap
    manual|assisted|auto, defaults.mode the same. AMBIGUOUS: a non-loopback listen is rejected ("loopback only")."""
    base = (tmp / "crowmark.toml").read_text()
    bad_cfgs = {
        "max_sandboxes 0": base + "max_sandboxes = 0\n",
        "max_sandboxes 9": base + "max_sandboxes = 9\n",
        "mode_cap yolo": base.replace('mode_cap = "auto"', 'mode_cap = "yolo"'),
        "defaults.mode yolo": base.replace("[defaults]\n", '[defaults]\nmode = "yolo"\n'),
        "not toml": base + "[[[\n",
        "listen 0.0.0.0": base.replace(f'listen = "127.0.0.1:{port}"', 'listen = "0.0.0.0:7878"'),
        "duplicate workspace": base + base[base.index("[[workspace]]"):],
    }
    for what, text in bad_cfgs.items():
        f = tmp / f"bad-{re.sub('[^a-z0-9]', '_', what)}.toml"
        f.write_text(text)
        r = subprocess.run([str(BIN), "check", "--config", str(f)], env=env(), capture_output=True, text=True, timeout=30)
        assert r.returncode != 0, (what, r.stdout, r.stderr)
    r = subprocess.run([str(BIN), "check", "--config", str(tmp / "crowmark.toml")], env=env(), capture_output=True, text=True)
    assert r.returncode == 0, r.stderr


# ════════════════════════════════════════════════════════════════════════
# Restarts (these stop and start the server)
# ════════════════════════════════════════════════════════════════════════

@scenario
def restart_preserves_board():
    """README: "state is replayed from [the journal] on restart"; journal.jsonl is append-only."""
    aw = new_task(uniq("[m] keepaw"))
    good = binding(aw, mode="assisted")
    rd, rdt = ready(uniq("[m] keepready"))
    assert call("POST", f"/api/cm/tasks/{rd}/push", {})[0] == 200
    nq = approved(uniq("[m] [ask] keepnq"))
    status_is(nq, "needs_you", timeout=60)
    cn = new_task(uniq("[m] keepcn"))
    status_is(cn, "awaiting_approval")
    call("POST", f"/api/cm/tasks/{cn}/cancel", {})
    status_is(cn, "cancelled")
    jf = data_dir / "journal.jsonl"
    before_bytes = jf.read_bytes()
    snap = {i: task(i) for i in (aw, rd, nq, cn)}
    restart()
    after = jf.read_bytes()
    assert after.startswith(before_bytes), "journal.jsonl is append-only across a restart"
    for i, old in snap.items():
        t = task(i)
        assert t["status"] == old["status"], (i, old["status"], t["status"])
    assert task(rd)["pushed"] == snap[rd]["pushed"]
    assert task(nq)["question"] == snap[nq]["question"]
    code, b = call("POST", f"/api/cm/tasks/{aw}/approve", good)
    assert code == 200, ("the old binding still holds after a restart", code, b)
    code, b = call("POST", f"/api/cm/tasks/{nq}/answer", {"text": "Green"})
    assert code == 200, b
    status_is(nq, "ready", timeout=60)
    status_is(aw, "ready", timeout=60)


def settles_after_restart(title, mid_status_pred, what, settle=("ready", "needs_you", "failed", "awaiting_approval")):
    tid = approved(title) if not title.startswith("plan:") else new_task(title[5:])
    wait_for(lambda: mid_status_pred(task(tid)), what, 40)
    restart()
    t = wait_for(lambda: (lambda x: x if x["status"] in settle else None)(task(tid)), f"{tid} settles after the restart", 60)
    if t["status"] == "failed":
        assert t["note"], "a failed card says why"
    return tid, t


@scenario
def restart_mid_plan():
    """AMBIGUOUS (what happens exactly isn't documented): a restart mid-plan doesn't leave the card planning forever:
    it's planned again (awaiting approval) or fails with a reason."""
    settles_after_restart("plan:" + uniq("[m] [slowplan] rplan"), lambda t: t["status"] == "planning" and t["current_run"],
                          "planning", ("awaiting_approval", "failed"))


@scenario
def restart_mid_build():
    """AMBIGUOUS: a restart mid-build doesn't leave the card claiming a build that no longer runs."""
    settles_after_restart(uniq("[m] [slowbuild] rbuild"), lambda t: t["status"] == "building" and t["current_run"], "building")


@scenario
def restart_mid_checks():
    """AMBIGUOUS: a restart while the checks run doesn't leave the card in the checks step forever."""
    settles_after_restart(uniq("[m] [slowcheck] rcheck"),
                          lambda t: any(s.get("stage") == "checks" for _, s in sessions_of(t["id"])) or t.get("phase") == "checks",
                          "checks step")


@scenario
def restart_mid_review():
    """AMBIGUOUS: a restart while the reviewer runs doesn't leave the card in review forever."""
    word = uniq("rreview")
    settles_after_restart(f"[m] [slowreview] {word}",
                          lambda t: list(sbx_state.glob(f"review-hung-*{word}*")),
                          "the reviewer running")


@scenario
def restart_ends_manual_session_then_reopen():
    """README: a manual session "ends when Crowmark stops; Reopen session resumes the card's conversation"."""
    tid, _ = manual_card("rmanual")
    # Claude has started in it and holds its conversation (the fake prints this once it has written it)
    wait_for(lambda: "FAKE CLAUDE in trees/" in json.dumps(call("GET", f"/api/cm/tasks/{tid}/screen")[1]), "Claude up in the session", 20)
    restart()
    time.sleep(2)
    assert not [s for _, s in sessions_of(tid) if s["kind"] == "manual"], "no live session after a restart"
    sid = task(tid)["session_id"]
    tree = task(tid)["tree"]
    n = len(starts_log(tree))
    code, b = call("POST", f"/api/cm/tasks/{tid}/reopen", {})
    assert code == 200, (code, b)
    row = wait_for(lambda: starts_log(tree)[n:], "reopened", 20)[-1]
    assert sid and flag(row["claude"], "--resume") == sid, (row, sid)
    call("POST", f"/api/cm/tasks/{tid}/cancel", {})


@scenario
def always_pass_checks_rejected_for_auto():
    """README: "Auto needs a check that can fail (`true`, `x || true`, `x &` don't count); checks run with `pipefail`"."""
    try:
        for chk in ("true", "pytest -q || true", "pytest -q &", "make test || true"):
            restart({"FAKE_CHECKS": chk})
            tid = new_task(uniq("plain trivialcheck"))
            t = status_is(tid, "awaiting_approval")
            assert t["plan"]["checks"] == [chk], t["plan"]["checks"]
            modes = {m["requested"]: m for m in t["proposal"]["modes"]}
            assert modes["auto"]["available"] is False, (chk, modes["auto"])
            code, b = approve(tid, "auto")
            assert code in (409, 422), (chk, code, b)
            call("POST", f"/api/cm/tasks/{tid}/cancel", {})
        # a piped test run is a real check (pipefail makes the pipe fail when the tests do)
        restart({"FAKE_CHECKS": "pytest -q | tee out.log"})
        tid = new_task(uniq("plain piped"))
        t = status_is(tid, "awaiting_approval")
        modes = {m["requested"]: m for m in t["proposal"]["modes"]}
        assert modes["auto"]["available"] is True, ("a piped check can fail under pipefail", modes["auto"])
        call("POST", f"/api/cm/tasks/{tid}/cancel", {})
        # pipefail: the first command's failure fails the check even though `cat` succeeds
        restart({"FAKE_CHECKS": "false | cat"})
        tid = new_task(uniq("plain pipefail"))
        status_is(tid, "awaiting_approval")
        assert approve(tid, "assisted")[0] == 200
        t = status_is(tid, "needs_you", "ready", timeout=60)
        assert t["status"] == "needs_you" and t["checks"]["passed"] is False, ("pipefail: `false | cat` fails", t["checks"])
    finally:
        restart({})


@scenario
def allowed_hosts_env():
    """README: CROWMARK_ALLOWED_HOSTS: "extra `Host` names to accept, comma-separated (for a reverse proxy)"."""
    try:
        restart({"CROWMARK_ALLOWED_HOSTS": "proxy.example, crowmark.lan"})
        for h in ("proxy.example", f"proxy.example:{port}", "crowmark.lan", f"localhost:{port}"):
            st, _, d = raw("GET", "/api/cm/state", headers={"Authorization": f"Bearer {TOKEN}"}, host_header=h)
            assert st == 200, (h, st, d[:200])
        for h in ("evil.example", "proxy.example.evil", "sub.proxy.example", "crowmark.lan.evil"):
            st, _, d = raw("GET", "/api/cm/state", headers={"Authorization": f"Bearer {TOKEN}"}, host_header=h)
            assert 400 <= st < 500, (h, st)
    finally:
        restart({})


@scenario
def listen_non_loopback_refused():
    """README: "The server listens on loopback only". AMBIGUOUS how: with a non-loopback listen address it refuses
    to start, or is still not reachable from another address."""
    p2 = free_port()
    cfg = tmp / "wide.toml"
    cfg.write_text((tmp / "crowmark.toml").read_text().replace(f'listen = "127.0.0.1:{port}"', f'listen = "0.0.0.0:{p2}"')
                   .replace(str(data_dir), str(tmp / "data-wide")))
    p = subprocess.Popen([str(BIN), "serve", "--config", str(cfg)], env=env(), stdout=open(tmp / "wide.log", "a"), stderr=subprocess.STDOUT)
    procs.append(p)
    try:
        end = time.time() + 8
        while time.time() < end and p.poll() is None and not up(p2):
            time.sleep(0.2)
        if p.poll() is not None:
            assert p.returncode != 0
            return
        s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        try:
            s.connect(("10.255.255.255", 1))
            mine = s.getsockname()[0]
        finally:
            s.close()
        if mine.startswith("127."):
            raise AssertionError("no non-loopback address here to check from; the server started on 0.0.0.0")
        with socket.socket() as c:
            c.settimeout(2)
            assert c.connect_ex((mine, p2)) != 0, f"reachable on {mine}:{p2}"
    finally:
        if p.poll() is None:
            p.kill()


@scenario
def token_rotate_after_restart():
    """README: "`crowmark token rotate` replaces the token and signs every browser out; restart the server to apply
    it". SECURITY: "takes effect after a restart"."""
    global TOKEN
    old = TOKEN
    _, cookie = sign_in()
    r = cli("token", "rotate")
    assert r.returncode == 0, r.stderr
    new = cli("token", "show").stdout.strip()
    assert new and new != old
    assert call("GET", "/api/cm/state", token=old)[0] == 200, "the old token works until the restart"
    restart(SERVER_ENV)
    assert call("GET", "/api/cm/state", token=old)[0] in (401, 403), "the old token is refused after the restart"
    st, _, _ = raw("GET", "/api/cm/state", headers={"Cookie": cookie, "Origin": URL})
    assert st in (401, 403), ("browsers are signed out", st)
    TOKEN = new
    assert call("GET", "/api/cm/state")[0] == 200


@scenario
def admin_token_env_overrides():
    """README: CROWMARK_ADMIN_TOKEN: when set, that is the token (else admin.token in the data dir)."""
    global TOKEN
    old = TOKEN
    try:
        restart({"CROWMARK_ADMIN_TOKEN": "env-token-0123456789abcdef"})
        assert call("GET", "/api/cm/state", token="env-token-0123456789abcdef")[0] == 200
        assert call("GET", "/api/cm/state", token=old)[0] in (401, 403), "the file's token isn't also accepted"
        r = cli("status", extra_env={"CROWMARK_ADMIN_TOKEN": "env-token-0123456789abcdef"})
        assert r.returncode == 0, r.stderr
    finally:
        restart({})
        TOKEN = old


@scenario
def data_files_private():
    """SECURITY: "Token, journal and run logs are private to you (0600/0700 on macOS and Linux)"."""
    bad = []
    for p in [data_dir, data_dir / "admin.token", data_dir / "journal.jsonl", proj_root / "runs"] + \
            sorted((proj_root / "runs").glob("*"))[:5]:
        if p.exists() and p.stat().st_mode & 0o077:
            bad.append((str(p.relative_to(tmp)), oct(p.stat().st_mode & 0o777)))
    assert not bad, f"readable by others: {bad}"


# ════════════════════════════════════════════════════════════════════════

def main():
    global TOKEN, PROJECT
    subprocess.run(["cargo", "build", "-q"], cwd=SY, check=True)
    (tmp / "home").mkdir()
    setup_repo()
    write_config()
    TOKEN = subprocess.run([str(BIN), "token", "show", "--config", str(tmp / "crowmark.toml")], env=env(),
                           capture_output=True, text=True, check=True).stdout.strip()
    start()
    _, projects = call("GET", "/api/projects")
    PROJECT = [p for p in projects if p["name"] == "webapp"][0]["id"]
    print(f"crowmark edge cases (logs in {tmp})", flush=True)
    for fn in SCENARIOS:
        run(fn)
    stop()


if __name__ == "__main__":
    try:
        main()
    finally:
        for p in procs:
            if p.poll() is None:
                p.kill()
    failed = [n for n, e in results if e]
    print(f"\n{len(results) - len(failed)}/{len(results)} scenarios passed")
    if failed:
        print("failed:", ", ".join(failed))
        print("logs kept in", tmp)
        sys.exit(1)
    shutil.rmtree(tmp, ignore_errors=True)
