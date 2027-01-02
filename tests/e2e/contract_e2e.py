#!/usr/bin/env python3
"""Contract test of docs/api.md: a second, independent black-box round.

Every expectation here comes from the documentation only: docs/api.md
(routes, bodies, status codes, the task object, stream events, journal
kinds), README.md, SECURITY.md, docs/quickstart.md, docs/troubleshooting.md,
CONTRIBUTING.md, crowmark.example.toml and `crowmark --help`. Nothing was
read from src/, web/app.js or the assertions of the other suites; only the
server set-up plumbing is shared with edge_e2e.py (copied below).

For each documented route: the success case and its response shape, each
documented error with an input that should trigger it, auth, wrong methods,
and replay/idempotency where the docs promise it. Then the cross-cutting
promises: the card lifecycle and its refusals, journal order for an assisted
and a manual flow, stream events, what a restart keeps, limits at
boundary-1 / boundary / boundary+1, and the CLI.

Where the docs leave room the scenario says AMBIGUOUS or DOC GAP in a
comment and takes the most literal reading. A failing scenario is a finding:
no assertion here is tuned to the implementation.

The fakes (tests/e2e/fakebin) are steered as their docstrings say: tags in
card titles, state files in $FAKE_SBX_STATE, and $FAKE_SCENE for plans with
chosen checks. One tag isn't in the docstring and was taken from the fake
planner itself: [m] gives a plan whose check is `bash check.sh`, the file the
fake build writes; every title made by uniq() carries it.

    python3 tests/e2e/contract_e2e.py            # from the crowmark folder (builds first)
    ONLY=health_shape,feed_shape python3 tests/e2e/contract_e2e.py
    ONLY=approve_ python3 tests/e2e/contract_e2e.py   # a trailing _ picks a prefix

Exit code 0 = all passed. Logs are kept when something fails.
"""
from __future__ import annotations

import base64
import http.client
import json
import os
import re
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
import traceback
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime
from pathlib import Path

HERE = Path(__file__).resolve().parent
SY = HERE.parent.parent
BIN = SY / "target" / "debug" / "crowmark"
tmp = Path(tempfile.mkdtemp(prefix="cm-contract-"))
procs: list[subprocess.Popen] = []


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


port = free_port()
HOSTPORT = f"127.0.0.1:{port}"
URL = f"http://{HOSTPORT}"
proj_root = tmp / "proj-root"
host = tmp / "host" / "webapp"
host2 = tmp / "host" / "shopapp"
crow_dir = proj_root / "crow-1"
repo = crow_dir / "webapp"
sbx_state = tmp / "sbx-state"
projects_dir = tmp / "projects"
data_dir = tmp / "data"
scene_file = tmp / "scene.json"
TOKEN = ""
PROJECT = ""          # board project of the crowmark.toml workspace "builds"
SHOP = {}             # the workspace added over the API: id, project
SERVER: subprocess.Popen | None = None
SERVER_ENV: dict = {}
CREATED: list[str] = []
SEQ = [0]
# README/CONTRIBUTING: `crowmark --version` comes from Cargo.toml (read there, so a release doesn't edit this file)
VERSION = re.search(r'^version = "([^"]+)"', (SY / "Cargo.toml").read_text(), re.M).group(1)


class Bail(Exception):
    """Stop waiting: the thing waited for can no longer happen."""


# ── plumbing (the server set-up of edge_e2e.py / modes_e2e.py) ──────────

def raw(method, path, body=None, headers=None, timeout=20, host_header=None):
    """One HTTP request with full control of the headers (Host included)."""
    c = http.client.HTTPConnection("127.0.0.1", port, timeout=timeout)
    try:
        c.putrequest(method, path, skip_host=True, skip_accept_encoding=True)
        hdrs = {} if host_header is False else {"Host": HOSTPORT if host_header is None else host_header}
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


def callh(method, path, body=None, token=None, auth=True, headers=None, timeout=20, host_header=None, ctype="application/json"):
    """→ (status, headers, parsed body). body: None = no body and no Content-Type."""
    h = {}
    if auth:
        h["Authorization"] = f"Bearer {token if token is not None else TOKEN}"
    data = None
    if body is not None:
        data = body if isinstance(body, bytes) else json.dumps(body).encode()
        if ctype:
            h["Content-Type"] = ctype
    h.update(headers or {})
    st, hd, d = raw(method, path, data, h, timeout, host_header)
    return st, hd, parse(d)


def call(method, path, body=None, **kw):
    st, _, b = callh(method, path, body, **kw)
    return st, b


def detail(body):
    return body.get("detail", "") if isinstance(body, dict) else str(body)


def wait_for(pred, what, timeout=40.0, every=0.1):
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


def config_text(extra=""):
    return f"""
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
"""


def write_config(extra=""):
    (tmp / "crowmark.toml").write_text(config_text(extra))


DESKTOP = ("DISPLAY", "WAYLAND_DISPLAY", "TERMINAL", "DBUS_SESSION_BUS_ADDRESS")


def env(extra=None):
    e = {k: v for k, v in os.environ.items() if not k.startswith("CROWMARK_") and k not in DESKTOP}
    e.update(FAKE_SBX_STATE=str(sbx_state), CROWMARK_SKIP_KVM_CHECK="1", NO_COLOR="1", CROWMARK_TEST_HOLD=str(tmp / "hold"),
             CROWMARK_SAMPLE_SECS="1", CROWMARK_IDLE_STOP_SECS="3", CROWMARK_TAKEOVER_WAIT_SECS="6", HOME=str(tmp / "home"),
             PATH=f"{HERE / 'fakebin'}:{os.environ['PATH']}")
    e["FAKE_SCENE"] = str(scene_file)
    e.update(extra or {})
    return e


def plan_text(title, checks=("bash check.sh",), touches=("src/app.py",), risk="low"):
    """A plan in the form the fake planner writes (seen in a task's plan.text), for $FAKE_SCENE."""
    return ("---\n" + f"title: {title}\nrisk: {risk}\ntouches:\n" + "".join(f"  - {t}\n" for t in touches)
            + "checks:\n" + "".join(f"  - {c}\n" for c in checks) + "---\n## Steps\n1. Change it\n## Questions\nnone")


# card title → what the fake does for it ($FAKE_SCENE, see the fake claude's docstring)
SCENE = {
    "Scene true": {"plan": plan_text("Scene true", checks=("true",))},
    "Scene or true": {"plan": plan_text("Scene or true", checks=("bash check.sh || true",))},
    "Scene background": {"plan": plan_text("Scene background", checks=("bash check.sh &",))},
    "Scene two checks": {"plan": plan_text("Scene two checks", checks=("true", "bash check.sh"))},
    "Scene no checks": {"plan": plan_text("Scene no checks", checks=())},
}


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
    wait_for(lambda: raw("GET", "/api/health")[0] == 200, "health")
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


def cli(*args, extra_env=None, timeout=60, stdin=None, config=True, input=None):  # noqa: A002
    a = list(args)
    if config:
        a[1:1] = ["--config", str(tmp / "crowmark.toml")]
    kw = {"input": input} if input is not None else {"stdin": stdin if stdin is not None else subprocess.DEVNULL}
    return subprocess.run([str(BIN), *a], env=env(extra_env), capture_output=True, text=True, timeout=timeout, **kw)


# ── cards ───────────────────────────────────────────────────────────────

def uniq(word="card"):
    """A fresh title. [m] steers the fake planner to a plan whose check (`bash check.sh`) the fake build makes pass."""
    SEQ[0] += 1
    return f"[m] {word} c{SEQ[0]}"


def board_card(title=None, column="backlog", project=None, body="details", **more):
    b = {"title": title or uniq(), "body": body, "project_id": project or PROJECT, **more}
    if column != "backlog":
        b["column"] = column
    code, t = call("POST", "/api/tasks", b)
    assert code == 200, (code, t)
    CREATED.append(t["id"])
    return t


def new_task(title=None, project=None, body="details"):
    """A card made straight into To do, known to the dispatcher."""
    t = board_card(title, "todo", project, body)
    wait_for(lambda: call("GET", f"/api/cm/tasks/{t['id']}")[0] == 200, f"{t['id']} known to the dispatcher", 20)
    return t["id"]


def task(tid):
    code, t = call("GET", f"/api/cm/tasks/{tid}")
    assert code == 200, (code, t)
    return t


def card(tid):
    code, t = call("GET", f"/api/tasks/{tid}")
    assert code == 200, (code, t)
    return t


FINAL = ("failed", "cancelled", "blocked", "done")


def status_is(tid, *want, timeout=60.0):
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


def awaiting(title=None, project=None):
    tid = new_task(title, project)
    status_is(tid, "awaiting_approval")
    return tid


def approved(title=None, mode="assisted", project=None, **over):
    tid = new_task(title, project)
    code, body = approve(tid, mode, **over)
    assert code == 200, (code, body)
    return tid


def ready(title=None, mode="assisted", **over):
    tid = approved(title, mode, **over)
    status_is(tid, "ready")
    return tid


def needs(tag, mode="assisted", **over):
    """An assisted build the fake stops for you ([ask], [checkfail2], [leak], …)."""
    tid = approved(uniq(tag), mode, **over)
    status_is(tid, "needs_you")
    return tid


def manual(title=None):
    """A manual build with its live session up."""
    tid = approved(title, "manual")
    status_is(tid, "building")
    wait_for(lambda: call("GET", f"/api/cm/tasks/{tid}/screen")[0] == 200, f"{tid} session screen")
    return tid


def ended(title=None):
    tid = manual(title)
    type_line(tid, "/exit")
    status_is(tid, "ended")
    return tid


def type_line(tid, text):
    # the fake's trust dialog (if any) is answered by Crowmark; retry while the session settles
    def go():
        code, b = call("POST", f"/api/cm/tasks/{tid}/send", {"text": text})
        assert code == 200, (code, b)
        return True
    wait_for(go, f"send to {tid}", 15)


def hang_build(tag="[hangbuild]"):
    """An assisted build whose headless run hangs until stopped. The run is really going when this returns: it has written
    to its transcript (the fake prints, then hangs). `current_run` alone is set a moment before the run's process exists,
    and a restart in that moment finds nothing to kill (0.1.7 test fix: the scenarios using this raced the process start)."""
    tid = approved(uniq(tag), "assisted")
    wait_for(lambda: task(tid)["status"] == "building" and task(tid)["current_run"], f"{tid} headless run going")

    def printed():
        st, b = call("GET", f"/api/cm/runs/{task(tid)['current_run']}/transcript")
        return st == 200 and b["lines"]
    wait_for(printed, f"{tid}'s run to print its first lines")
    time.sleep(0.3)
    return tid


def feed_all(since=0):
    out = []
    while True:
        code, f = call("GET", f"/api/cm/feed?since={since}&limit=1000")
        assert code == 200, (code, f)
        out += f["entries"]
        if not f["entries"] or f["cursor"] == since:
            return out
        since = f["cursor"]


def journal(tid=None, kind=None, since=0):
    return [e for e in feed_all(since) if (tid is None or e.get("task_id") == tid) and (kind is None or e["kind"] == kind)]


def kinds(tid):
    return [e["kind"] for e in journal(tid)]


def seq_now():
    return state()["journal_seq"]


def state():
    code, s = call("GET", "/api/cm/state")
    assert code == 200, (code, s)
    return s


def workspace(wid):
    w = [w for w in state()["workspaces"] if w["id"] == wid]
    return w[0] if w else None


def state_task(tid):
    t = [t for t in state()["tasks"] if t["id"] == tid]
    return t[0] if t else None


def tree_path(t):
    return crow_dir / "trees" / t["tree"]


def events_all(since=0):
    out = []
    while True:
        code, f = call("GET", f"/api/events?since={since}&limit=1000")
        assert code == 200, (code, f)
        out += f["events"]
        if not f["events"] or f["cursor"] == since:
            return out
        since = f["cursor"]


def sign_in():
    st, hd, d = raw("POST", "/api/session", json.dumps({"token": TOKEN}).encode(), {"Content-Type": "application/json"})
    assert st == 200, (st, d)
    sc = hd.get("set-cookie", [])
    assert sc, hd
    return sc[0], sc[0].split(";")[0]


def rfc3339(s):
    assert isinstance(s, str) and re.match(r"^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(\.\d+)?(Z|[+-]\d\d:\d\d)$", s), f"not RFC 3339: {s!r}"
    return datetime.fromisoformat(re.sub(r"\.(\d{6})\d+", r".\1", s).replace("Z", "+00:00"))


# ── contract helpers ────────────────────────────────────────────────────

def is_num(v):
    return isinstance(v, (int, float)) and not isinstance(v, bool)


def is_int(v):
    return isinstance(v, int) and not isinstance(v, bool)


def check_type(v, t, where):
    opt = t.endswith("?")
    if opt:
        t = t[:-1]
        if v is None:
            return
    ok = {"str": lambda: isinstance(v, str), "int": lambda: is_int(v), "num": lambda: is_num(v),
          "bool": lambda: isinstance(v, bool), "obj": lambda: isinstance(v, dict), "arr": lambda: isinstance(v, list),
          "strs": lambda: isinstance(v, list) and all(isinstance(x, str) for x in v),
          "rfc": lambda: bool(rfc3339(v)), "any": lambda: True}[t]()
    assert ok, f"{where}: documented as {t}{'|null' if opt else ''}, got {v!r:.120}"


def shape(obj, spec, where, exact=False):
    """Every documented field present, with the documented type."""
    assert isinstance(obj, dict), f"{where}: not an object: {obj!r:.200}"
    missing = [k for k in spec if k not in obj]
    assert not missing, f"{where}: documented field(s) missing: {missing} (has {sorted(obj)})"
    for k, t in spec.items():
        check_type(obj[k], t, f"{where}.{k}")
    if exact:
        extra = sorted(set(obj) - set(spec))
        assert not extra, f"{where}: field(s) the docs don't list: {extra}"


def cm_err(res, code, has=None, info=None):
    """A handler error under /api/cm/: {"detail", "info"}; info is {} unless the docs say what it holds."""
    st, b = res[0], res[-1]
    assert st == code, f"expected {code}, got {st}: {b!r:.300}"
    assert isinstance(b, dict) and isinstance(b.get("detail"), str) and b["detail"], f"{code} body has no detail: {b!r:.300}"
    assert isinstance(b.get("info"), dict), f"{code} body has no info object: {b!r:.300}"
    if has:
        assert has in b["detail"], f"detail {b['detail']!r} doesn't say {has!r}"
    if info is None:
        assert b["info"] == {}, f"info should be {{}} here, got {b['info']!r:.300}"
    else:
        for k in info:
            assert k in b["info"], f"info lacks documented {k!r}: {b['info']!r:.300}"
    return b


def board_err(res, code, has=None):
    """A board error: {"detail": "<why>"}."""
    st, b = res[0], res[-1]
    assert st == code, f"expected {code}, got {st}: {b!r:.300}"
    assert isinstance(b, dict) and isinstance(b.get("detail"), str) and b["detail"], f"{code} body isn't {{detail}}: {b!r:.300}"
    assert set(b) == {"detail"}, f"board errors are documented as {{detail}} only, got keys {sorted(b)}"
    if has:
        assert has in b["detail"], f"detail {b['detail']!r} doesn't say {has!r}"
    return b


def gate_err(res, code):
    """A gate error: {"detail": "<why>"}; every 401 carries WWW-Authenticate: Bearer."""
    st, hd, d = res
    b = parse(d) if isinstance(d, (bytes, bytearray)) else d
    assert st == code, f"expected {code}, got {st}: {b!r:.300}"
    assert isinstance(b, dict) and isinstance(b.get("detail"), str) and b["detail"], f"gate {code} body isn't {{detail}}: {b!r:.300}"
    if code == 401:
        assert any(v.strip().lower().startswith("bearer") for v in hd.get("www-authenticate", [])), f"401 without WWW-Authenticate: Bearer: {hd}"
    return b


def plain_text(res, code):
    """An axum rejection: plain text, not JSON."""
    st, hd, d = res
    assert st == code, f"expected {code}, got {st}: {d!r:.300}"
    ct = (hd.get("content-type") or [""])[0]
    assert ct.startswith("text/plain"), f"{code} documented as plain text, Content-Type is {ct!r}: {d!r:.200}"


def order(seq, *names):
    """names appear in seq in this order (each after the previous one's match)."""
    i = 0
    for n in names:
        try:
            i = seq.index(n, i) + 1
        except ValueError:
            raise AssertionError(f"{n!r} missing (or out of order) after position {i} in {seq}") from None


def jkeys(entries):
    return [(e["kind"] + (":" + str(e["data"].get("phase")) if e["kind"] in ("step.started", "run.finished") else "")) for e in entries]


class Stream:
    """A client of GET /api/cm/stream: collects every `data:` event."""

    def __init__(self, headers=None):
        self.c = http.client.HTTPConnection("127.0.0.1", port, timeout=60)
        self.c.putrequest("GET", "/api/cm/stream", skip_host=True, skip_accept_encoding=True)
        h = {"Host": HOSTPORT, "Authorization": f"Bearer {TOKEN}", "Accept": "text/event-stream"}
        h.update(headers or {})
        for k, v in h.items():
            self.c.putheader(k, v)
        self.c.endheaders()
        self.r = self.c.getresponse()
        self.status = self.r.status
        self.ctype = self.r.getheader("content-type") or ""
        self.events, self.lines = [], []
        self.t = threading.Thread(target=self._read, daemon=True)
        if self.status == 200:
            self.t.start()

    def _read(self):
        try:
            while True:
                line = self.r.readline()
                if not line:
                    return
                s = line.decode(errors="replace").rstrip("\r\n")
                self.lines.append(s)
                if s.startswith("data:"):
                    try:
                        self.events.append(json.loads(s[5:].strip()))
                    except ValueError:
                        self.events.append({"__bad__": s})
        except Exception:  # noqa: BLE001
            return

    def wait(self, pred, what, timeout=30):
        return wait_for(lambda: next((e for e in list(self.events) if pred(e)), None), what, timeout)

    def close(self):
        try:
            self.c.sock.shutdown(socket.SHUT_RDWR)
        except Exception:  # noqa: BLE001
            pass
        self.c.close()


class WS:
    """A minimal WebSocket client (RFC 6455) for /attach."""

    def __init__(self, path, headers=None, bearer=True, upgrade=True):
        self.s = socket.create_connection(("127.0.0.1", port), timeout=20)
        key = base64.b64encode(os.urandom(16)).decode()
        h = {"Host": HOSTPORT}
        if upgrade:
            h.update({"Upgrade": "websocket", "Connection": "Upgrade", "Sec-WebSocket-Version": "13", "Sec-WebSocket-Key": key})
        if bearer:
            h["Authorization"] = f"Bearer {TOKEN}"
        h.update(headers or {})
        req = f"GET {path} HTTP/1.1\r\n" + "".join(f"{k}: {v}\r\n" for k, v in h.items()) + "\r\n"
        self.s.sendall(req.encode())
        self.buf = b""
        while b"\r\n\r\n" not in self.buf:
            d = self.s.recv(65536)
            if not d:
                break
            self.buf += d
        head, _, self.buf = self.buf.partition(b"\r\n\r\n")
        self.status = int(head.split(b" ", 2)[1])
        self.body = None
        if self.status != 101:
            m = re.search(rb"content-length:\s*(\d+)", head, re.I)
            n = int(m.group(1)) if m else 0
            while len(self.buf) < n:
                d = self.s.recv(65536)
                if not d:
                    break
                self.buf += d
            self.body = parse(self.buf[:n])
            self.s.close()

    def _need(self, n, timeout):
        self.s.settimeout(timeout)
        while len(self.buf) < n:
            d = self.s.recv(65536)
            if not d:
                raise EOFError("connection closed")
            self.buf += d
        out, self.buf = self.buf[:n], self.buf[n:]
        return out

    def recv(self, timeout=15):
        """→ (opcode, payload): 1 text, 2 binary, 8 close. Fragments are joined."""
        op0, data = None, b""
        while True:
            b1, b2 = self._need(2, timeout)
            fin, op, n = b1 & 0x80, b1 & 0x0F, b2 & 0x7F
            if n == 126:
                n = struct.unpack(">H", self._need(2, timeout))[0]
            elif n == 127:
                n = struct.unpack(">Q", self._need(8, timeout))[0]
            payload = self._need(n, timeout) if n else b""
            if op == 9:      # ping → pong
                self.send(10, payload)
                continue
            if op == 10:
                continue
            if op in (1, 2, 8):
                op0 = op
            data += payload
            if fin:
                return op0, data

    def send(self, op, payload=b""):
        mask = os.urandom(4)
        n = len(payload)
        hd = bytes([0x80 | op])
        if n < 126:
            hd += bytes([0x80 | n])
        elif n < 65536:
            hd += bytes([0x80 | 126]) + struct.pack(">H", n)
        else:
            hd += bytes([0x80 | 127]) + struct.pack(">Q", n)
        self.s.sendall(hd + mask + bytes(b ^ mask[i % 4] for i, b in enumerate(payload)))

    def until(self, pred, what, timeout=20):
        """Read frames until pred(op, payload); → every frame read."""
        frames, end = [], time.time() + timeout
        while time.time() < end:
            try:
                f = self.recv(max(0.2, end - time.time()))
            except (socket.timeout, TimeoutError):
                break
            except (EOFError, OSError):
                frames.append((None, b""))
                if pred(None, b""):
                    return frames
                break
            frames.append(f)
            if pred(*f):
                return frames
        raise AssertionError(f"websocket: no {what} within {timeout}s; got {[(o, p[:80]) for o, p in frames]}")

    def close(self):
        try:
            self.send(8, b"")
        except Exception:  # noqa: BLE001
            pass
        self.s.close()


def hygiene():
    """Between scenarios: nothing left running, paused or held that the next one would trip on."""
    if SERVER is None or SERVER.poll() is not None or not up():
        return
    for f in sbx_state.glob("claude_count*"):
        f.unlink()
    (sbx_state / "claude_exit_now").unlink(missing_ok=True)
    try:
        call("POST", "/api/cm/dispatch/resume")
        s = state()
        for w in s["workspaces"]:
            if w["held"]:
                call("POST", f"/api/cm/workspaces/{w['id']}/start")
        for t in s["tasks"]:
            if t["status"] in ("queued", "planning", "building", "approved", "awaiting_approval", "blocked"):
                call("POST", f"/api/cm/tasks/{t['id']}/cancel")
        wait_for(lambda: all(w["running"] == 0 for w in state()["workspaces"]), "sessions gone", 20)
    except Exception:  # noqa: BLE001
        pass


# ── runner ──────────────────────────────────────────────────────────────

results = []
ONLY = [x for x in os.environ.get("ONLY", "").split(",") if x]
SCENARIOS = []


def scenario(fn):
    SCENARIOS.append(fn)
    return fn


def wanted(name):
    return not ONLY or any(name == o or (o.endswith("_") and name.startswith(o)) for o in ONLY)


def run(fn):
    if not wanted(fn.__name__):
        return
    t0 = time.time()
    try:
        fn()
        results.append((fn.__name__, None))
        print(f"  PASS  {fn.__name__}  ({time.time() - t0:.1f}s)", flush=True)
    except BaseException as e:  # noqa: BLE001
        results.append((fn.__name__, e))
        print(f"  FAIL  {fn.__name__}: {e}", flush=True)
        if os.environ.get("TRACE"):
            traceback.print_exc()
        if isinstance(e, KeyboardInterrupt):
            raise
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
# Conventions: the gate (api.md › Conventions › Auth)
# ════════════════════════════════════════════════════════════════════════

# every documented /api route that needs credentials: (method, path)
ROUTES = [
    ("GET", "/api/tasks"), ("POST", "/api/tasks"), ("GET", "/api/tasks/x"), ("PUT", "/api/tasks/x"), ("DELETE", "/api/tasks/x"),
    ("GET", "/api/projects"), ("GET", "/api/events"),
    ("GET", "/api/cm/state"), ("GET", "/api/cm/tasks/x"), ("GET", "/api/cm/feed"), ("GET", "/api/cm/runs/x/transcript"),
    ("GET", "/api/cm/models"), ("GET", "/api/cm/settings"), ("POST", "/api/cm/settings"),
    ("POST", "/api/cm/dispatch/pause"), ("POST", "/api/cm/dispatch/resume"),
    ("POST", "/api/cm/tasks/x/approve"), ("POST", "/api/cm/tasks/x/reject"), ("POST", "/api/cm/tasks/x/cancel"),
    ("POST", "/api/cm/tasks/x/retry"), ("POST", "/api/cm/tasks/x/answer"), ("POST", "/api/cm/tasks/x/allow"),
    ("POST", "/api/cm/tasks/x/takeover"), ("POST", "/api/cm/tasks/x/finish"), ("GET", "/api/cm/tasks/x/diff"),
    ("POST", "/api/cm/tasks/x/push"), ("POST", "/api/cm/tasks/x/send"), ("GET", "/api/cm/tasks/x/screen"),
    ("GET", "/api/cm/tasks/x/attach"), ("POST", "/api/cm/tasks/x/terminal"), ("POST", "/api/cm/tasks/x/reopen"),
    ("POST", "/api/cm/tasks/x/session"),
    ("GET", "/api/cm/projects"), ("POST", "/api/cm/projects"), ("POST", "/api/cm/workspaces/x/pull"),
    ("POST", "/api/cm/workspaces/x/stop"), ("POST", "/api/cm/workspaces/x/start"), ("POST", "/api/cm/workspaces/x/mode_cap"),
    ("POST", "/api/cm/workspaces/x/max_sandboxes"), ("GET", "/api/cm/master"), ("POST", "/api/cm/master"),
    ("GET", "/api/cm/stream"),
]


@scenario
def gate_every_route_401_without_credentials():
    """"Anything else (no credentials …) is 401"; "Every 401 carries WWW-Authenticate: Bearer"; body {"detail"}."""
    bad = []
    for m, p in ROUTES:
        try:
            gate_err(raw(m, p, b"{}" if m != "GET" else None, {"Content-Type": "application/json"} if m != "GET" else None), 401)
        except AssertionError as e:
            bad.append(f"{m} {p}: {e}")
    assert not bad, bad


@scenario
def gate_every_route_401_with_wrong_token():
    bad = []
    for m, p in ROUTES:
        try:
            gate_err(raw(m, p, None, {"Authorization": "Bearer " + "x" * len(TOKEN)}), 401)
        except AssertionError as e:
            bad.append(f"{m} {p}: {e}")
    assert not bad, bad


@scenario
def gate_runs_before_routing():
    """"an unknown /api/... path or a wrong method is 401 without credentials, and 404 or 405 with them"."""
    gate_err(raw("GET", "/api/nope"), 401)
    gate_err(raw("DELETE", "/api/cm/state"), 401)
    assert call("GET", "/api/nope")[0] == 404
    assert call("GET", "/api/cm/nope")[0] == 404
    assert call("DELETE", "/api/cm/state")[0] == 405


@scenario
def gate_wrong_method_is_405_with_allow():
    """Errors table: 405 "Known path, wrong method (Allow header lists the right ones)", body empty."""
    cases = [("DELETE", "/api/cm/state", ["GET"]), ("PATCH", "/api/tasks", ["GET", "POST"]), ("POST", "/api/tasks/abc", ["GET", "PUT", "DELETE"]),
             ("GET", "/api/cm/dispatch/pause", ["POST"]), ("PUT", "/api/cm/settings", ["GET", "POST"]), ("GET", "/api/cm/tasks/abc/approve", ["POST"]),
             ("POST", "/api/cm/tasks/abc/diff", ["GET"]), ("POST", "/api/cm/feed", ["GET"]), ("DELETE", "/api/cm/master", ["GET", "POST"]),
             ("PUT", "/api/cm/projects", ["GET", "POST"]), ("GET", "/api/cm/workspaces/builds/stop", ["POST"]), ("POST", "/api/events", ["GET"]),
             ("POST", "/api/projects", ["GET"]), ("POST", "/api/cm/tasks/abc", ["GET"]), ("POST", "/api/cm/models", ["GET"])]
    bad = []
    for m, p, allow in cases:
        st, hd, d = raw(m, p, None, {"Authorization": f"Bearer {TOKEN}"})
        got = {x.strip() for v in hd.get("allow", []) for x in v.split(",")}
        if st != 405 or not set(allow) <= got or d:
            bad.append((m, p, st, sorted(got), d[:60]))
    assert not bad, bad


@scenario
def gate_session_route_wrong_method():
    """/api/session is a known path taking POST and DELETE: another method is 405 (it's public, so no 401)."""
    st, hd, d = raw("GET", "/api/session")
    assert st == 405, (st, d)
    got = {x.strip() for v in hd.get("allow", []) for x in v.split(",")}
    assert {"POST", "DELETE"} <= got, got


@scenario
def gate_public_routes_need_nothing():
    """"Public routes need nothing more: every path not under /api/, plus /api/health and /api/session"."""
    assert raw("GET", "/api/health")[0] == 200
    assert raw("GET", "/")[0] == 200
    assert raw("GET", "/static/app.js")[0] == 200
    assert raw("DELETE", "/api/session")[0] == 200
    # not under /api/: an unknown page isn't a 401
    assert raw("GET", "/nope-not-there")[0] != 401
    # a wrong bearer token is 401 on a guarded route only
    assert raw("GET", "/api/health", None, {"Authorization": "Bearer wrong"})[0] == 200


@scenario
def host_accepted_forms():
    """"localhost or a loopback IP (127.0.0.1, [::1], …), with or without a port, matched case-insensitively"."""
    bad = []
    for h in ("localhost", f"localhost:{port}", "LOCALHOST", f"LocalHost:{port}", "127.0.0.1", HOSTPORT, "[::1]", f"[::1]:{port}", "127.0.0.2", "127.255.255.254:1"):
        st = raw("GET", "/api/health", host_header=h)[0]
        if st != 200:
            bad.append((h, st))
    assert not bad, bad


@scenario
def host_refused_forms():
    """"Anything else is 403: a missing or empty Host, … a value that isn't a plain host[:port] (@, /, blanks,
    non-ASCII, a bad port, an unbracketed IPv6 address). This applies to public routes too." Body {"detail"}."""
    bad = []
    hosts = ["example.com", f"example.com:{port}", "", "user@localhost", "localhost/x", "local host", "localhost:99999", "localhost:abc",
             "localhost:", "::1", f"::1:{port}", "localhost.evil.com", "127.0.0.1.evil.com", "10.0.0.1", "0.0.0.0", "locälhost"]
    for h in hosts:
        for path in ("/api/health", "/", "/static/app.js", "/api/cm/state"):
            try:
                res = raw("GET", path, None, {"Authorization": f"Bearer {TOKEN}"}, host_header=h.encode("utf-8").decode("latin-1"))
                gate_err(res, 403)
            except AssertionError as e:
                bad.append(f"Host {h!r} {path}: {e}")
    assert not bad, bad


@scenario
def host_missing_is_403():
    for path in ("/api/health", "/api/cm/state"):
        s = socket.create_connection(("127.0.0.1", port), timeout=10)
        s.sendall(f"GET {path} HTTP/1.0\r\nAuthorization: Bearer {TOKEN}\r\n\r\n".encode())
        d = b""
        while True:
            x = s.recv(65536)
            if not x:
                break
            d += x
        s.close()
        assert d.split(b" ", 2)[1] == b"403", (path, d[:200])


@scenario
def host_twice_is_403():
    """"more than one Host header" is 403."""
    s = socket.create_connection(("127.0.0.1", port), timeout=10)
    s.sendall(f"GET /api/health HTTP/1.1\r\nHost: {HOSTPORT}\r\nHost: {HOSTPORT}\r\nConnection: close\r\n\r\n".encode())
    d = b""
    while True:
        x = s.recv(65536)
        if not x:
            break
        d += x
    s.close()
    assert d.split(b" ", 2)[1] == b"403", d[:200]


@scenario
def host_checked_on_sign_in():
    """Host applies to public routes: POST /api/session with the right token but a foreign Host is 403, no cookie."""
    st, hd, d = raw("POST", "/api/session", json.dumps({"token": TOKEN}).encode(), {"Content-Type": "application/json"}, host_header="evil.example")
    assert st == 403 and not hd.get("set-cookie"), (st, hd)
    st, hd, d = raw("GET", f"/?token={TOKEN}", host_header="evil.example")
    assert st == 403 and not hd.get("set-cookie"), (st, hd)


@scenario
def bearer_scheme_case_insensitive():
    for scheme in ("Bearer", "bearer", "BEARER", "bEaReR"):
        st, _, d = raw("GET", "/api/cm/models", None, {"Authorization": f"{scheme} {TOKEN}"})
        assert st == 200, (scheme, st, d)


@scenario
def bearer_wrong_token_beats_valid_cookie():
    """"A wrong token is 401, even if a valid cookie is sent too"."""
    _, ck = sign_in()
    assert raw("GET", "/api/cm/models", None, {"Cookie": ck})[0] == 200
    gate_err(raw("GET", "/api/cm/models", None, {"Cookie": ck, "Authorization": "Bearer nope-nope-nope-nope"}), 401)


@scenario
def non_bearer_authorization():
    """"an Authorization header that isn't Bearer and no valid cookie is 401" → with a valid cookie the cookie counts."""
    gate_err(raw("GET", "/api/cm/models", None, {"Authorization": "Basic " + base64.b64encode(f"admin:{TOKEN}".encode()).decode()}), 401)
    gate_err(raw("GET", "/api/cm/models", None, {"Authorization": TOKEN}), 401)
    _, ck = sign_in()
    st, _, d = raw("GET", "/api/cm/models", None, {"Cookie": ck, "Authorization": "Basic Zm9vOmJhcg=="})
    assert st == 200, (st, d)


def actor_of_cancel(headers):
    """Cancel a fresh queued card with these headers; → (status, body, the task.cancelled entry)."""
    call("POST", "/api/cm/dispatch/pause")
    tid = new_task()
    st, hd, d = raw("POST", f"/api/cm/tasks/{tid}/cancel", None, headers)
    e = journal(tid, "task.cancelled")
    return st, parse(d), (e[0] if e else None)


@scenario
def actor_default_is_admin():
    """"Without the header (or with an empty one) the actor is admin"; cancel's default reason is `cancelled by <actor>`."""
    st, b, e = actor_of_cancel({"Authorization": f"Bearer {TOKEN}"})
    assert st == 200 and b == {"ok": True}, (st, b)
    assert e["actor"] == "admin" and e["data"]["reason"] == "cancelled by admin", e
    st, b, e = actor_of_cancel({"Authorization": f"Bearer {TOKEN}", "X-Crowmark-Actor": ""})
    assert st == 200 and e["actor"] == "admin", (st, e)


@scenario
def actor_header_trimmed_and_lowercased():
    st, b, e = actor_of_cancel({"Authorization": f"Bearer {TOKEN}", "X-Crowmark-Actor": "  Deploy-Bot_7  "})
    assert st == 200, (st, b)
    assert e["actor"] == "deploy-bot_7" and e["data"]["reason"] == "cancelled by deploy-bot_7", e


@scenario
def actor_header_length_boundary():
    """"1–32 characters of a-z, 0-9, _, -, starting with a letter or digit, else 400"."""
    for name, want in (("a", 200), ("7", 200), ("a" * 31, 200), ("a" * 32, 200), ("a" * 33, 400), ("A" * 32, 200), (" " + "b" * 32 + " ", 200)):
        res = raw("GET", "/api/cm/models", None, {"Authorization": f"Bearer {TOKEN}", "X-Crowmark-Actor": name})
        if want == 400:
            gate_err(res, 400)
        else:
            assert res[0] == 200, (name, res[0], res[2])


@scenario
def actor_header_bad_values_400():
    bad = []
    for name in ("_a", "-a", "a b", "a.b", "a/b", "a@b", "a:b", "board:you", "a" * 64):
        try:
            gate_err(raw("GET", "/api/cm/models", None, {"Authorization": f"Bearer {TOKEN}", "X-Crowmark-Actor": name.encode().decode("latin-1")}), 400)
        except AssertionError as e:
            bad.append(f"{name!r}: {e}")
    assert not bad, bad


@scenario
def actor_header_non_ascii_400():
    """A name with a character outside a-z, 0-9, _, - is 400; "é" (sent as UTF-8) is such a name."""
    for name in ("é", "bob-é", "боб"):
        gate_err(raw("GET", "/api/cm/models", None, {"Authorization": f"Bearer {TOKEN}", "X-Crowmark-Actor": name.encode().decode("latin-1")}), 400)


@scenario
def actor_header_whitespace_only():
    """AMBIGUOUS: "trimmed … then it must be 1–32 characters … else 400" vs "(or with an empty one) the actor is admin".
    A blank header is sent as only spaces: after trimming it is empty; either 400 or admin fits the text, nothing else."""
    st, hd, d = raw("GET", "/api/cm/models", None, {"Authorization": f"Bearer {TOKEN}", "X-Crowmark-Actor": "   "})
    assert st in (200, 400), (st, d)


@scenario
def cookie_attributes():
    """"cm_session cookie (HttpOnly; SameSite=Strict; Path=/; Max-Age=2592000, 30 days)"."""
    full, ck = sign_in()
    assert ck.startswith("cm_session="), full
    attrs = {a.strip().lower() for a in full.split(";")[1:]}
    for want in ("httponly", "samesite=strict", "path=/", "max-age=2592000"):
        assert want in attrs, (want, full)


@scenario
def cookie_actor_is_you():
    _, ck = sign_in()
    st, b, e = actor_of_cancel({"Cookie": ck, "Origin": URL})
    assert st == 200, (st, b)
    assert e["actor"] == "you" and e["data"]["reason"] == "cancelled by you", e


@scenario
def cookie_ignores_actor_header():
    """X-Crowmark-Actor is a bearer feature ("With a bearer token you may name yourself"): a browser session stays `you`."""
    _, ck = sign_in()
    st, b, e = actor_of_cancel({"Cookie": ck, "Origin": URL, "X-Crowmark-Actor": "mallory"})
    assert st == 200, (st, b)
    assert e["actor"] == "you", e


@scenario
def cookie_cross_site_403_any_method():
    """"Sec-Fetch-Site: cross-site is 403, for any method"."""
    _, ck = sign_in()
    gate_err(raw("GET", "/api/cm/state", None, {"Cookie": ck, "Sec-Fetch-Site": "cross-site"}), 403)
    gate_err(raw("POST", "/api/cm/dispatch/resume", None, {"Cookie": ck, "Sec-Fetch-Site": "cross-site", "Origin": URL}), 403)
    assert raw("HEAD", "/api/cm/state", None, {"Cookie": ck, "Sec-Fetch-Site": "cross-site"})[0] == 403
    # same-origin and same-site pass
    assert raw("GET", "/api/cm/state", None, {"Cookie": ck, "Sec-Fetch-Site": "same-origin"})[0] == 200


@scenario
def cookie_origin_rules_for_writes():
    """"Methods other than GET, HEAD and OPTIONS … need an Origin that is exactly http://<Host> … Missing or other: 403"."""
    _, ck = sign_in()
    p = "/api/cm/dispatch/resume"
    assert raw("POST", p, None, {"Cookie": ck, "Origin": URL})[0] == 200
    assert raw("POST", p, None, {"Cookie": ck, "Origin": f"http://localhost:{port}"}, host_header=f"localhost:{port}")[0] == 200
    for origin in (None, "null", "http://evil.example", f"http://127.0.0.1:{port + 1}", "http://127.0.0.1", f"https://{HOSTPORT}",
                   f"http://localhost:{port}", f"{URL}/", f"{URL}.evil.example"):
        gate_err(raw("POST", p, None, {"Cookie": ck, "Origin": origin}), 403)
    # PUT and DELETE are writes too
    gate_err(raw("DELETE", "/api/tasks/00000000", None, {"Cookie": ck}), 403)
    gate_err(raw("PUT", "/api/tasks/00000000", b"{}", {"Cookie": ck, "Content-Type": "application/json"}), 403)
    assert raw("DELETE", "/api/tasks/00000000", None, {"Cookie": ck, "Origin": URL})[0] == 404


@scenario
def cookie_reads_need_no_origin():
    _, ck = sign_in()
    assert raw("GET", "/api/cm/state", None, {"Cookie": ck})[0] == 200
    assert raw("HEAD", "/api/cm/state", None, {"Cookie": ck})[0] in (200, 405)
    assert raw("GET", "/api/cm/state", None, {"Cookie": ck, "Origin": "http://evil.example"})[0] == 200


@scenario
def cookie_websocket_handshake_needs_origin():
    """"every WebSocket handshake (a request with Sec-WebSocket-Key, or an Upgrade header naming websocket) need an Origin"."""
    _, ck = sign_in()
    k = base64.b64encode(os.urandom(16)).decode()
    for extra in ({"Sec-WebSocket-Key": k}, {"Upgrade": "websocket"}, {"Upgrade": "WebSocket", "Connection": "Upgrade", "Sec-WebSocket-Key": k, "Sec-WebSocket-Version": "13"}):
        for path in ("/api/cm/tasks/00000000/attach", "/api/cm/state"):
            gate_err(raw("GET", path, None, {"Cookie": ck, **extra}), 403)
            gate_err(raw("GET", path, None, {"Cookie": ck, "Origin": "http://evil.example", **extra}), 403)
            assert raw("GET", path, None, {"Cookie": ck, "Origin": URL, **extra})[0] != 403
    # the bearer token needs no Origin ("the CLI uses the bearer token")
    assert raw("GET", "/api/cm/tasks/00000000/attach", None, {"Authorization": f"Bearer {TOKEN}", "Sec-WebSocket-Key": k, "Upgrade": "websocket"})[0] == 404


@scenario
def cookie_tampered_is_401():
    _, ck = sign_in()
    v = ck.split("=", 1)[1]
    flipped = v[:-1] + ("A" if v[-1] != "A" else "B")
    for c in (f"cm_session={flipped}", "cm_session=", "cm_session=garbage", f"cm_session={v[:len(v) // 2]}", f"cm_session={v}x", f"other={v}"):
        gate_err(raw("GET", "/api/cm/state", None, {"Cookie": c}), 401)


# ════════════════════════════════════════════════════════════════════════
# Conventions: errors
# ════════════════════════════════════════════════════════════════════════

@scenario
def err_malformed_json_400_plain():
    """Errors table: 400 "Axum: malformed JSON", body plain text."""
    bad = []
    for m, p in (("POST", "/api/tasks"), ("POST", "/api/cm/settings"), ("POST", "/api/cm/master"), ("POST", "/api/cm/projects"), ("POST", "/api/session"),
                 ("PUT", "/api/tasks/00000000"), ("POST", "/api/cm/tasks/00000000/finish"), ("POST", "/api/cm/workspaces/builds/mode_cap")):
        for body in (b"{", b"nope", b"{'a': 1}", b""):
            try:
                plain_text(raw(m, p, body, {"Authorization": f"Bearer {TOKEN}", "Content-Type": "application/json"}), 400)
            except AssertionError as e:
                bad.append(f"{m} {p} {body!r}: {e}")
    assert not bad, bad


@scenario
def err_truncated_json_is_400_not_422():
    """"400 or 422 for a broken body: the body is read front to back, and the first problem met decides." JSON that stops being
    JSON is 400 as long as nothing before the break was already wrong for the route (a wrong type, an unknown field where the
    route refuses them: 422). (Changed with the 0.1.7 doc fix: the docs used to say malformed JSON is always 400.)"""
    T, S, Q, A = b'{"title": ', b"[1,", b'{"question": 5,,}', b'{"a" 1}'
    want = {
        # settings refuses unknown fields: the unknown key is met before the break
        "/api/cm/settings": {T: 422, S: 422, Q: 422, A: 422, b'{"open_sessions_in_terminal": ': 400, b'{"open_sessions_in_terminal" true}': 400,
                             b'{"open_sessions_in_terminal": true,,}': 400},
        # master: unknown fields are ignored; `question` must be a string, and 5 is met before the stray comma
        "/api/cm/master": {T: 400, S: 422, Q: 422, A: 400, b'{"question": "x",,}': 400},
        "/api/cm/projects": {T: 400, S: 422, Q: 400, A: 400},
    }
    bad = []
    for p, bodies in want.items():
        for body, code in bodies.items():
            try:
                plain_text(raw("POST", p, body, {"Authorization": f"Bearer {TOKEN}", "Content-Type": "application/json"}), code)
            except AssertionError as e:
                bad.append(f"{p} {body!r}: {e}")
    assert not bad, bad


@scenario
def err_query_that_doesnt_parse_400():
    """"a query string that doesn't parse (e.g. ?limit=abc)" is 400, plain text."""
    for p in ("/api/cm/feed?limit=abc", "/api/cm/feed?since=x", "/api/events?limit=abc", "/api/events?since=1.5", "/api/cm/runs/x/transcript?from=abc"):
        plain_text(raw("GET", p, None, {"Authorization": f"Bearer {TOKEN}"}), 400)


@scenario
def err_json_without_content_type_415():
    """415 "JSON body sent without Content-Type: application/json (or application/*+json)", plain text."""
    body = json.dumps({"title": "x", "project_id": PROJECT}).encode()
    for ct in (None, "text/plain", "application/x-www-form-urlencoded"):
        plain_text(raw("POST", "/api/tasks", body, {"Authorization": f"Bearer {TOKEN}", "Content-Type": ct}), 415)
    plain_text(raw("POST", "/api/cm/settings", b'{"open_sessions_in_terminal": false}', {"Authorization": f"Bearer {TOKEN}"}), 415)
    plain_text(raw("POST", "/api/session", json.dumps({"token": TOKEN}).encode(), {}), 415)


@scenario
def err_plus_json_content_type_accepted():
    for ct in ("application/json", "application/json; charset=utf-8", "application/vnd.crowmark+json", "application/problem+json"):
        st, _, d = raw("POST", "/api/cm/settings", b'{"open_sessions_in_terminal": false}', {"Authorization": f"Bearer {TOKEN}", "Content-Type": ct})
        assert st == 200, (ct, st, d)


@scenario
def err_body_over_2mb_413():
    """413 "Request body over 2 MB (axum's default limit)", plain text. At the limit the handler answers (422: body too long)."""
    limit = 2 * 1024 * 1024

    def post(n):
        pre = json.dumps({"title": "big", "project_id": PROJECT, "body": ""})[:-2]
        pad = n - len(pre) - 2
        return raw("POST", "/api/tasks", (pre + "x" * pad + '"}').encode(), {"Authorization": f"Bearer {TOKEN}", "Content-Type": "application/json"}, timeout=60)
    st, _, d = post(limit - 1)
    assert st == 422, (st, d[:200])
    st, _, d = post(limit)
    assert st == 422, f"a body of exactly 2 MB isn't over the limit; got {st} {d[:120]!r}"
    plain_text(post(limit + 1), 413)


@scenario
def err_optional_body_routes():
    """"Routes whose body is optional (cancel, session, push) take no body when Content-Type is absent; a non-JSON
    Content-Type is 415, and application/json with an empty body is 400"."""
    tid = awaiting()
    H = {"Authorization": f"Bearer {TOKEN}"}
    for action in ("cancel", "session", "push"):
        p = f"/api/cm/tasks/{tid}/{action}"
        plain_text(raw("POST", p, b"", {**H, "Content-Type": "application/json"}), 400)
        plain_text(raw("POST", p, b"hello", {**H, "Content-Type": "text/plain"}), 415)
    st, _, d = raw("POST", f"/api/cm/tasks/{tid}/session", None, H)
    assert st == 200, (st, d)
    st, _, d = raw("POST", f"/api/cm/tasks/{tid}/push", None, H)
    assert st == 409, (st, d)          # awaiting_approval can't be pushed, but the empty body was taken
    st, _, d = raw("POST", f"/api/cm/tasks/{tid}/cancel", None, H)
    assert st == 200 and parse(d) == {"ok": True}, (st, d)


@scenario
def err_unknown_fields_ignored_by_default():
    """"Unknown fields in a JSON body are ignored, except where a route says "unknown fields: 422"."""
    st, b = call("POST", "/api/tasks", {"title": uniq(), "project_id": PROJECT, "zzz": 1, "id": "deadbeef", "created_at": "x"})
    assert st == 200 and b["id"] != "deadbeef", (st, b)
    CREATED.append(b["id"])
    st, b = call("POST", "/api/cm/dispatch/resume", {"zzz": 1})
    assert st == 200, (st, b)
    st, b = call("POST", "/api/cm/workspaces/nope/mode_cap", {"mode_cap": "auto", "zzz": 1})
    assert st == 404, (st, b)
    st, b = call("POST", "/api/cm/tasks/00000000/finish", {"outcome": "done", "zzz": 1})
    assert st == 404, (st, b)


@scenario
def err_unknown_fields_422_where_noted():
    tid = awaiting()
    for p, body in (("/api/cm/settings", {"open_sessions_in_terminal": False, "zzz": 1}),
                    (f"/api/cm/tasks/{tid}/allow", {"rule": "WebFetch(domain:docs.rs)", "zzz": 1}),
                    (f"/api/cm/tasks/{tid}/session", {"zzz": 1}),
                    (f"/api/cm/workspaces/{SHOP['id']}/max_sandboxes", {"max_sandboxes": 1, "zzz": 1})):
        st, b = call("POST", p, body)
        assert st == 422, (p, st, b)
    assert not journal(tid, "tool.allowed")


@scenario
def err_axum_422_wrong_types_and_missing_fields():
    """422 "Axum: wrong field types, missing required fields"."""
    tid = awaiting()
    cases = [("/api/cm/settings", {}), ("/api/cm/settings", {"open_sessions_in_terminal": "yes"}),
             (f"/api/cm/tasks/{tid}/reject", {}), (f"/api/cm/tasks/{tid}/reject", {"feedback": 5}),
             (f"/api/cm/tasks/{tid}/approve", {}), (f"/api/cm/tasks/{tid}/approve", {"plan_hash": "x"}),
             (f"/api/cm/tasks/{tid}/send", {}), (f"/api/cm/tasks/{tid}/answer", {}), (f"/api/cm/tasks/{tid}/answer", {"text": ["a"]}),
             (f"/api/cm/tasks/{tid}/allow", {}), (f"/api/cm/tasks/{tid}/cancel", {"reason": 5}), (f"/api/cm/tasks/{tid}/push", {"allow_secrets": "yes"}),
             ("/api/cm/master", {}), ("/api/cm/master", {"question": 1}),
             (f"/api/cm/workspaces/{SHOP['id']}/max_sandboxes", {}), (f"/api/cm/workspaces/{SHOP['id']}/max_sandboxes", {"max_sandboxes": "2"})]
    bad = []
    for p, body in cases:
        st, b = call("POST", p, body)
        if st != 422:
            bad.append((p.replace(tid, "{id}"), body, st, str(b)[:80]))
    assert not bad, bad
    assert task(tid)["status"] == "awaiting_approval"


@scenario
def err_cm_404_shape():
    """"Handler errors under /api/cm/ all have the body {"detail", "info"}"; "404 `no task <id>` wherever the dispatcher doesn't know the card"."""
    x = "0a0a0a0a"
    bad = []
    posts = {"approve": {"plan_hash": "x", "base_sha": "x", "criteria_hash": "x", "mode": "manual", "budget": {}, "models": {}},
             "reject": {"feedback": "x"}, "retry": None, "answer": {"text": "x"}, "allow": {"rule": "WebFetch(domain:docs.rs)"}, "takeover": None,
             "finish": {"outcome": "done"}, "push": None, "send": {"text": "x"}, "terminal": None, "reopen": None, "session": None}
    for a, body in posts.items():
        try:
            cm_err(call("POST", f"/api/cm/tasks/{x}/{a}", body), 404, f"no task {x}")
        except AssertionError as e:
            bad.append(f"{a}: {e}")
    for a in ("", "/diff", "/screen"):
        try:
            cm_err(call("GET", f"/api/cm/tasks/{x}{a}"), 404, f"no task {x}")
        except AssertionError as e:
            bad.append(f"GET {a}: {e}")
    try:
        cm_err(call("POST", f"/api/cm/tasks/{x}/cancel"), 404, f"no active task {x}")
    except AssertionError as e:
        bad.append(f"cancel: {e}")
    assert not bad, bad


# ════════════════════════════════════════════════════════════════════════
# Sign-in and health
# ════════════════════════════════════════════════════════════════════════

@scenario
def root_page_sign_in_or_board():
    """GET /: "The board (index.html) for a valid session cookie, else the sign-in page; both 200, Cache-Control: no-store"."""
    st, hd, anon = raw("GET", "/")
    assert st == 200 and "no-store" in hd["cache-control"][0], (st, hd)
    assert hd["content-type"][0].startswith("text/html"), hd
    _, ck = sign_in()
    st, hd, board = raw("GET", "/", None, {"Cookie": ck})
    assert st == 200 and "no-store" in hd["cache-control"][0], (st, hd)
    assert board != anon, "the board and the sign-in page are the same document"
    st, hd, again = raw("GET", "/", None, {"Cookie": "cm_session=garbage"})
    assert st == 200 and again == anon
    # a bearer token is not a browser session: still the sign-in page
    assert TOKEN.encode() not in board and TOKEN.encode() not in anon


@scenario
def root_token_query_signs_in_with_303():
    """"/?token=<admin token> sets the session cookie and answers 303 to / … A wrong ?token= gets the sign-in page with 401"."""
    st, hd, d = raw("GET", f"/?token={TOKEN}")
    assert st == 303 and hd["location"] == ["/"], (st, hd)
    ck = hd["set-cookie"][0].split(";")[0]
    assert ck.startswith("cm_session=")
    assert raw("GET", "/api/cm/state", None, {"Cookie": ck})[0] == 200
    _, _, anon = raw("GET", "/")
    st, hd, d = raw("GET", "/?token=wrong-wrong-wrong-wrong")
    assert st == 401 and d == anon and not hd.get("set-cookie"), (st, hd)
    st, hd, d = raw("GET", "/?token=")
    assert st in (200, 401) and not hd.get("set-cookie"), (st, hd)


@scenario
def static_files():
    """GET /static/{path}: "Cache-Control: no-cache. Unknown file: 404, plain text `not found`"."""
    for f in ("app.js", "styles.css"):
        st, hd, d = raw("GET", f"/static/{f}")
        assert st == 200 and d and "no-cache" in hd["cache-control"][0], (f, st, hd)
    st, hd, d = raw("GET", "/static/nope.js")
    assert st == 404 and d.decode().strip() == "not found" and hd["content-type"][0].startswith("text/plain"), (st, hd, d)
    for p in ("/static/../Cargo.toml", "/static/%2e%2e/Cargo.toml", "/static/..%2f..%2fCargo.toml"):
        st, hd, d = raw("GET", p)
        assert st in (400, 404) and b"[package]" not in d, (p, st)


@scenario
def health_shape():
    """GET /api/health: {"status": "healthy", "ok": true, "service": "crowmark", "version": "<x.y.z>"}."""
    st, hd, d = raw("GET", "/api/health")
    b = parse(d)
    assert st == 200 and b == {"status": "healthy", "ok": True, "service": "crowmark", "version": VERSION}, (st, b)
    v = cli("--version", config=False)
    assert v.returncode == 0 and v.stdout.strip() == f"crowmark {VERSION}", v.stdout


@scenario
def session_sign_in_ok():
    st, hd, d = raw("POST", "/api/session", json.dumps({"token": TOKEN}).encode(), {"Content-Type": "application/json"})
    assert st == 200 and parse(d) == {"ok": True}, (st, d)
    assert hd["set-cookie"][0].startswith("cm_session="), hd


@scenario
def session_sign_in_refusals():
    """"Missing, empty or wrong token: 401 (WWW-Authenticate: Bearer). The body must be JSON (400/415 otherwise)"."""
    for body in ({}, {"token": ""}, {"token": "wrong"}, {"token": TOKEN + "x"}, {"token": TOKEN[:-1]}, {"token": TOKEN.upper() if TOKEN.upper() != TOKEN else TOKEN.lower()}, {"token": " " + TOKEN}):
        st, hd, d = raw("POST", "/api/session", json.dumps(body).encode(), {"Content-Type": "application/json"})
        assert st == 401 and not hd.get("set-cookie"), (body, st, hd)
        assert any(v.lower().startswith("bearer") for v in hd.get("www-authenticate", [])), hd
    assert raw("POST", "/api/session", b"token=" + TOKEN.encode(), {"Content-Type": "application/json"})[0] == 400
    assert raw("POST", "/api/session", b"", {"Content-Type": "application/json"})[0] == 400
    assert raw("POST", "/api/session", b"token=" + TOKEN.encode(), {"Content-Type": "application/x-www-form-urlencoded"})[0] == 415


@scenario
def session_sign_out():
    """DELETE /api/session: "Returns {"ok": true} and clears the cookie (Max-Age=0). Needs no credentials"."""
    st, hd, d = raw("DELETE", "/api/session")
    assert st == 200 and parse(d) == {"ok": True}, (st, d)
    sc = hd["set-cookie"][0]
    assert sc.startswith("cm_session=") and "max-age=0" in sc.lower(), sc
    # also fine with a cookie and no Origin (it needs no credentials, so the write rule can't apply)
    _, ck = sign_in()
    st, hd, d = raw("DELETE", "/api/session", None, {"Cookie": ck})
    assert st == 200, (st, d)


# ════════════════════════════════════════════════════════════════════════
# Board
# ════════════════════════════════════════════════════════════════════════

CARD = {"id": "str", "title": "str", "body": "str?", "column": "str", "project_id": "str", "plan_model": "str?", "created_at": "str", "updated_at": "str"}
STAMP = re.compile(r"^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z$")


def check_card(c, where="card"):
    shape(c, CARD, where, exact=True)
    assert re.fullmatch(r"[0-9a-f]{8}", c["id"]), c["id"]
    assert c["column"] in ("backlog", "todo", "in_progress", "done"), c["column"]
    for k in ("created_at", "updated_at"):
        assert STAMP.match(c[k]), f"{k} isn't UTC with milliseconds: {c[k]!r}"


@scenario
def card_create_shape_and_defaults():
    st, c = call("POST", "/api/tasks", {"title": "Shape me", "project_id": PROJECT})
    assert st == 200, (st, c)
    CREATED.append(c["id"])
    check_card(c)
    assert c["title"] == "Shape me" and c["column"] == "backlog" and c["body"] is None and c["plan_model"] is None and c["project_id"] == PROJECT, c
    assert c["created_at"] == c["updated_at"], c
    st, g = call("GET", f"/api/tasks/{c['id']}")
    assert st == 200 and g == c, (st, g)


@scenario
def card_create_all_fields():
    st, c = call("POST", "/api/tasks", {"title": "All fields", "project_id": PROJECT, "body": "the body", "column": "done", "plan_model": "claude-haiku-5-5"})
    assert st == 200, (st, c)
    CREATED.append(c["id"])
    check_card(c)
    assert (c["body"], c["column"], c["plan_model"]) == ("the body", "done", "claude-haiku-5-5"), c
    for col in ("backlog", "in_progress"):
        st, c = call("POST", "/api/tasks", {"title": uniq(), "project_id": PROJECT, "column": col})
        assert st == 200 and c["column"] == col, (st, c)
        CREATED.append(c["id"])


@scenario
def card_title_boundaries():
    """title: "1–300 characters, not only blanks. Required on create"."""
    def post(title):
        st, b = call("POST", "/api/tasks", {"title": title, "project_id": PROJECT})
        if st == 200:
            CREATED.append(b["id"])
        return st, b
    for t in ("a", "a" * 299, "a" * 300, "é" * 300, "😀" * 300, " a "):
        st, b = post(t)
        assert st == 200, (len(t), t[:10], st, b)
    board_err(post("a" * 301), 422)
    board_err(post("é" * 301), 422)
    board_err(post(""), 422)
    board_err(post("   "), 422)
    board_err(post("\t\n "), 422)
    board_err(post(5), 422, "title must be a string")
    board_err(post(None), 422)
    board_err(call("POST", "/api/tasks", {"project_id": PROJECT}), 422, "title is required")


@scenario
def card_title_error_text():
    """"Any rule broken: 422 (`title must be a string`, `title: 1–300 characters`, `project not found`, `title is required`, …)"."""
    board_err(call("POST", "/api/tasks", {"title": "a" * 301, "project_id": PROJECT}), 422, "title: 1–300 characters")
    board_err(call("POST", "/api/tasks", {"title": "x", "project_id": "nope"}), 422, "project not found")


@scenario
def card_project_rules():
    board_err(call("POST", "/api/tasks", {"title": "x"}), 422)
    board_err(call("POST", "/api/tasks", {"title": "x", "project_id": ""}), 422)
    board_err(call("POST", "/api/tasks", {"title": "x", "project_id": 5}), 422)
    board_err(call("POST", "/api/tasks", {"title": "x", "project_id": None}), 422)
    c = board_card()
    board_err(call("PUT", f"/api/tasks/{c['id']}", {"project_id": "nope"}), 422, "project not found")
    st, b = call("PUT", f"/api/tasks/{c['id']}", {"project_id": SHOP["project"]})
    assert st == 200 and b["project_id"] == SHOP["project"], (st, b)


@scenario
def card_body_boundaries():
    """body: "at most 50 000 characters; null clears it"."""
    for n, ch in ((49_999, "b"), (50_000, "b"), (50_000, "é")):
        st, b = call("POST", "/api/tasks", {"title": uniq(), "project_id": PROJECT, "body": ch * n})
        assert st == 200 and b["body"] == ch * n, (n, ch, st, str(b)[:120])
        CREATED.append(b["id"])
    board_err(call("POST", "/api/tasks", {"title": "x", "project_id": PROJECT, "body": "b" * 50_001}), 422)
    board_err(call("POST", "/api/tasks", {"title": "x", "project_id": PROJECT, "body": 5}), 422)
    c = board_card(body="something")
    board_err(call("PUT", f"/api/tasks/{c['id']}", {"body": "b" * 50_001}), 422)
    assert card(c["id"])["body"] == "something"
    st, b = call("PUT", f"/api/tasks/{c['id']}", {"body": None})
    assert st == 200 and b["body"] is None, (st, b)
    st, b = call("PUT", f"/api/tasks/{c['id']}", {"body": ""})
    assert st == 200 and b["body"] in ("", None), (st, b)


@scenario
def card_column_rules():
    for bad in ("Backlog", "to do", "todo ", "", "doing", 1, None, ["todo"]):
        board_err(call("POST", "/api/tasks", {"title": "x", "project_id": PROJECT, "column": bad}), 422)
    c = board_card()
    for bad in ("TODO", "inprogress", "in-progress", 2, None):
        board_err(call("PUT", f"/api/tasks/{c['id']}", {"column": bad}), 422)
    assert card(c["id"])["column"] == "backlog"


@scenario
def card_plan_model_rules():
    """plan_model: "starts with claude-, at most 64 characters of letters, digits, - and .; null clears it"."""
    ok64 = "claude-" + "a" * 57
    assert len(ok64) == 64
    c = board_card()
    for m in ("claude-opus-5-5", "claude-3.5-Sonnet", ok64[:63], ok64):
        st, b = call("PUT", f"/api/tasks/{c['id']}", {"plan_model": m})
        assert st == 200 and b["plan_model"] == m, (m, st, b)
    for m in (ok64 + "a", "gpt-4", "claude", "Claude-opus", "claude-opus 5", "claude-opus_5", "claude-opus/5", "", " claude-opus-5-5", 5, "claude-é"):
        board_err(call("PUT", f"/api/tasks/{c['id']}", {"plan_model": m}), 422)
        board_err(call("POST", "/api/tasks", {"title": "x", "project_id": PROJECT, "plan_model": m}), 422)
    assert card(c["id"])["plan_model"] == ok64
    st, b = call("PUT", f"/api/tasks/{c['id']}", {"plan_model": None})
    assert st == 200 and b["plan_model"] is None, (st, b)


@scenario
def card_plan_model_bare_prefix():
    """AMBIGUOUS: is "claude-" alone (nothing after the dash) "a Claude model id"? The rule as written ("starts with
    claude-, at most 64 characters of …") allows it; either answer is accepted, a 5xx is not."""
    st, b = call("POST", "/api/tasks", {"title": uniq(), "project_id": PROJECT, "plan_model": "claude-"})
    assert st in (200, 422), (st, b)
    if st == 200:
        CREATED.append(b["id"])


@scenario
def card_json_not_an_object_422():
    """"A body that is JSON but not an object: 422"."""
    c = board_card()
    for body in (b"[]", b'"str"', b"5", b"null", b"true", b'[{"title": "x"}]'):
        for m, p in (("POST", "/api/tasks"), ("PUT", f"/api/tasks/{c['id']}")):
            st, hd, d = raw(m, p, body, {"Authorization": f"Bearer {TOKEN}", "Content-Type": "application/json"})
            assert st == 422, (m, body, st, d)


@scenario
def card_list_oldest_first_and_filter():
    """GET /api/tasks: "All cards, oldest first … ?project_id=<id> keeps one project's (an empty value is ignored)"."""
    a = board_card()
    b = board_card(project=SHOP["project"])
    c = board_card()
    st, all_ = call("GET", "/api/tasks")
    assert st == 200 and isinstance(all_, list)
    for x in all_:
        check_card(x)
    ids = [x["id"] for x in all_]
    assert ids.index(a["id"]) < ids.index(b["id"]) < ids.index(c["id"]), "not oldest first"
    assert [x["created_at"] for x in all_] == sorted(x["created_at"] for x in all_), "not oldest first"
    st, shop = call("GET", f"/api/tasks?project_id={SHOP['project']}")
    assert st == 200 and b["id"] in [x["id"] for x in shop] and all(x["project_id"] == SHOP["project"] for x in shop), shop
    st, empty = call("GET", "/api/tasks?project_id=")
    assert st == 200 and [x["id"] for x in empty] == [x["id"] for x in call("GET", "/api/tasks")[1]]
    st, none = call("GET", "/api/tasks?project_id=nope")
    assert st == 200 and none == [], (st, none)


@scenario
def card_get_404():
    board_err(call("GET", "/api/tasks/00000000"), 404, "card not found")
    board_err(call("GET", "/api/tasks/not-an-id"), 404, "card not found")


@scenario
def card_put_partial_and_empty():
    """PUT: "only the fields sent change … An empty object changes nothing and returns the card as it is"."""
    c = board_card(body="keep me", plan_model="claude-haiku-5-5")
    st, same = call("PUT", f"/api/tasks/{c['id']}", {})
    assert st == 200 and same == c, (same, c)
    time.sleep(0.01)
    st, b = call("PUT", f"/api/tasks/{c['id']}", {"title": "New title"})
    assert st == 200, (st, b)
    check_card(b)
    assert b["title"] == "New title" and b["body"] == "keep me" and b["plan_model"] == "claude-haiku-5-5" and b["column"] == "backlog", b
    assert b["created_at"] == c["created_at"] and b["updated_at"] > c["updated_at"], (b, c)
    st, b2 = call("PUT", f"/api/tasks/{c['id']}", {"column": "done", "ignored_key": 1})
    assert st == 200 and b2["column"] == "done" and b2["title"] == "New title", b2
    assert card(c["id"]) == b2


@scenario
def card_put_404_and_422_first():
    """PUT errors: "404 card not found. 422 for a field that breaks the rules above (checked first)"."""
    board_err(call("PUT", "/api/tasks/00000000", {"title": "x"}), 404, "card not found")
    board_err(call("PUT", "/api/tasks/00000000", {}), 404, "card not found")
    board_err(call("PUT", "/api/tasks/00000000", {"title": ""}), 422)
    board_err(call("PUT", "/api/tasks/00000000", {"column": "nope"}), 422)


@scenario
def card_delete():
    """DELETE: "Returns {"ok": true}. 404 card not found"."""
    c = board_card()
    st, b = call("DELETE", f"/api/tasks/{c['id']}")
    assert st == 200 and b == {"ok": True}, (st, b)
    board_err(call("GET", f"/api/tasks/{c['id']}"), 404, "card not found")
    board_err(call("DELETE", f"/api/tasks/{c['id']}"), 404, "card not found")
    board_err(call("PUT", f"/api/tasks/{c['id']}", {"title": "x"}), 404, "card not found")
    assert c["id"] not in [x["id"] for x in call("GET", "/api/tasks")[1]]


@scenario
def board_projects_shape():
    """GET /api/projects: "Board projects, oldest first: [{"id", "name", "created_at"}, …]"."""
    st, ps = call("GET", "/api/projects")
    assert st == 200 and isinstance(ps, list) and len(ps) >= 2, (st, ps)
    for p in ps:
        shape(p, {"id": "str", "name": "str", "created_at": "str"}, "project", exact=True)
    assert [p["created_at"] for p in ps] == sorted(p["created_at"] for p in ps)
    names = [p["name"] for p in ps]
    assert names.index("webapp") < names.index(SHOP["name"]), names


EVENT = {"seq": "int", "task_id": "str", "kind": "str", "from": "str?", "to": "str?", "project_id": "str", "actor": "str", "at": "str"}


@scenario
def events_shape_and_kinds():
    """GET /api/events: each event {seq, task_id, kind, from, to, project_id, actor, at}; kind created|moved|updated|deleted;
    "Board changes are recorded with actor `you`, whoever calls (bearer clients too)"."""
    st, f0 = call("GET", "/api/events?since=0&limit=1")
    since = events_all()[-1]["seq"] if f0["events"] else 0
    c = board_card()
    call("PUT", f"/api/tasks/{c['id']}", {"title": "renamed"}, headers={"X-Crowmark-Actor": "robot"})
    call("PUT", f"/api/tasks/{c['id']}", {"column": "done"})
    call("DELETE", f"/api/tasks/{c['id']}")
    st, f = call("GET", f"/api/events?since={since}")
    assert st == 200 and set(f) == {"events", "cursor"}, f
    ev = [e for e in f["events"] if e["task_id"] == c["id"]]
    for e in ev:
        shape(e, EVENT, "event", exact=True)
        assert e["actor"] == "you" and e["project_id"] == PROJECT, e
    assert [e["kind"] for e in ev] == ["created", "updated", "moved", "deleted"], [e["kind"] for e in ev]
    assert ev[2]["from"] == "backlog" and ev[2]["to"] == "done", ev[2]
    assert ev[1]["from"] is None or ev[1]["from"] == "backlog", ev[1]
    seqs = [e["seq"] for e in f["events"]]
    assert seqs == sorted(seqs) and len(set(seqs)) == len(seqs) and all(s > since for s in seqs), seqs
    assert f["cursor"] == seqs[-1], (f["cursor"], seqs)


@scenario
def events_since_limit_cursor():
    """"since (seq, default 0; negative counts as 0), limit (default 500, clamped to 1–1000) … cursor: <last seq, or since>"."""
    for _ in range(3):
        board_card()
    allv = events_all()
    last = allv[-1]["seq"]
    st, f = call("GET", f"/api/events?since={last}")
    assert st == 200 and f == {"events": [], "cursor": last}, f
    st, f = call("GET", f"/api/events?since={last + 1000}")
    assert st == 200 and f == {"events": [], "cursor": last + 1000}, f
    st, neg = call("GET", "/api/events?since=-5&limit=2")
    st, zero = call("GET", "/api/events?since=0&limit=2")
    assert neg == zero and len(zero["events"]) == 2 and zero["cursor"] == zero["events"][-1]["seq"], (neg, zero)
    for lim, n in ((0, 1), (-3, 1), (1, 1), (2, 2)):
        st, f = call("GET", f"/api/events?since=0&limit={lim}")
        assert st == 200 and len(f["events"]) == n, (lim, st, len(f.get("events", [])))
    st, f = call("GET", f"/api/events?since={allv[-3]['seq']}&limit=1000000")
    assert st == 200 and [e["seq"] for e in f["events"]] == [e["seq"] for e in allv[-2:]], f
    st, d = call("GET", "/api/events")
    assert st == 200 and len(d["events"]) == min(500, len(allv)), (len(d["events"]), len(allv))


@scenario
def events_limit_default_500_max_1000():
    """Default 500, clamp at 1000: needs more than 1000 events, so make them (cheap updates of one card)."""
    c = board_card()
    need = 1003 - len(events_all())
    with ThreadPoolExecutor(8) as ex:
        list(ex.map(lambda i: call("PUT", f"/api/tasks/{c['id']}", {"title": f"t{i}"}), range(max(0, need))))
    assert len(events_all()) >= 1003
    assert len(call("GET", "/api/events")[1]["events"]) == 500
    assert len(call("GET", "/api/events?limit=999")[1]["events"]) == 999
    assert len(call("GET", "/api/events?limit=1000")[1]["events"]) == 1000
    f = call("GET", "/api/events?limit=1001")[1]
    assert len(f["events"]) == 1000 and f["cursor"] == f["events"][-1]["seq"], len(f["events"])


# ════════════════════════════════════════════════════════════════════════
# Dispatcher state and feed
# ════════════════════════════════════════════════════════════════════════

STATUSES = ("queued", "blocked", "planning", "awaiting_approval", "approved", "building", "ended", "needs_you", "ready", "done", "failed", "cancelled")
MODES = ("manual", "assisted", "auto")
STATE = {"paused": "bool", "board_cursor": "int", "journal_seq": "int", "dispatch_error": "str?", "sbx_error": "str?", "workspaces": "arr", "tasks": "arr"}
STATE_TASK = {"id": "str", "title": "str", "project_id": "str", "status": "str", "workspace": "str?", "note": "str?", "waiting": "str?",
              "current_run": "str?", "updated_at": "rfc", "plan_title": "str?", "mode": "str?", "phase": "str?", "question": "obj?", "spent": "obj",
              "take_over": "bool", "sandbox": "str?", "plan_model": "str?", "pushed": "obj?", "secrets": "int",
              "build_sessions": "int", "check_next": "bool"}
WORKSPACE = {"id": "str", "crow": "int", "mode_cap": "str", "running": "int", "max_sessions": "int", "limit_gb": "num", "held": "bool",
             "projects": "obj", "max_sandboxes": "int", "growing": "bool", "from_config": "bool", "agents": "arr"}
AGENT = {"n": "int", "sandbox": "str", "status": "str", "running": "int", "external": "int", "est_gb": "num", "cpu_pct": "num?",
         "mem_used_gb": "num?", "mem_total_gb": "num?", "sampled_at": "rfc?", "max_sessions": "int", "free": "int", "sessions": "arr",
         "auto": "bool", "idle_since": "rfc?"}
SESSION = {"kind": "str", "task": "str?", "title": "str?", "stage": "str?", "mode": "str?", "since": "rfc?", "folder": "str?"}
SPENT = {"turns": "num", "seconds": "num", "dollars": "num"}
TASK = {"id": "str", "title": "str", "body": "str", "project_id": "str", "workspace": "str?", "slot_project": "str?", "status": "str",
        "note": "str?", "tree": "str?", "tree_removed": "bool", "base_sha": "str?", "diff_base": "str?", "plan": "obj?", "plan_session": "str?",
        "plan_attempts": "int", "feedback": "strs", "runs": "strs", "current_run": "str?", "current_pid": "int?", "approval": "obj?",
        "approval_digest": "str?", "pane": "str?", "window": "str?", "session_run": "str?", "build_sessions": "int", "exit_status": "int?",
        "queued_seq": "int", "updated_at": "rfc", "phase": "str?", "session_id": "str?", "session_headless": "bool", "next_prompt": "str?",
        "question": "obj?", "spent": "obj", "extra_budget": "obj", "fix_attempts": "int", "checks": "obj?", "review": "obj?", "take_over": "bool",
        "driven": "bool", "terraform": "bool", "check_next": "bool", "check_run": "str?",
        "sandbox": "str?", "plan_model": "str?", "pushed": "obj?", "secrets": "arr", "late_edit": "obj?", "resume": "str?",
        "running_since": "rfc?", "allowed_tools": "strs", "session_blocks": "arr", "waiting": "str?", "proposal": "obj?"}
PLAN = {"text": "str", "hash": "str", "title": "str", "risk": "any", "touches": "arr", "checks": "arr"}
PROPOSAL = {"binding": "obj", "why": "strs", "modes": "arr", "mode_cap": "str", "terraform": "bool", "planned_by": "str?", "secrets": "arr", "check_warnings": "arr"}
BINDING = {"plan_hash": "str", "base_sha": "str", "criteria_hash": "str", "mode": "str", "budget": "obj", "models": "obj"}
HEX64 = re.compile(r"^[0-9a-f]{64}$")
SHA = re.compile(r"^[0-9a-f]{40}([0-9a-f]{24})?$")
EXTRAS: dict[str, set] = {}      # object name → fields seen that the docs don't list


def note_extras(obj, spec, name, also=()):
    x = set(obj) - set(spec) - set(also)
    if x:
        EXTRAS.setdefault(name, set()).update(x)


def check_task(t, where="task"):
    shape(t, TASK, where)
    note_extras(t, TASK, "GET /api/cm/tasks/{id}", ("budget_left",))
    assert t["status"] in STATUSES, t["status"]
    shape(t["spent"], SPENT, where + ".spent", exact=True)
    shape(t["extra_budget"], SPENT, where + ".extra_budget", exact=True)
    if t["plan"] is not None:
        shape(t["plan"], PLAN, where + ".plan", exact=True)
    if t["approval"] is not None:
        shape(t["approval"], {**BINDING, "task_id": "str"}, where + ".approval", exact=True)
        assert t["approval"]["task_id"] == t["id"]
        assert HEX64.match(t["approval_digest"] or ""), t["approval_digest"]
        assert "budget_left" in t, "budget_left is documented once approved"
        shape(t["budget_left"], {"turns": "num?", "minutes": "num?", "dollars": "num?"}, where + ".budget_left", exact=True)
    else:
        assert "budget_left" not in t, f"budget_left is documented 'only once approved': {t['budget_left']!r}"
    if t["proposal"] is not None:
        check_proposal(t["proposal"], t)
    if t["pushed"] is not None:
        shape(t["pushed"], {"branch": "str", "sha": "str", "to": "str", "at": "rfc", "secrets_overridden": "bool"}, where + ".pushed", exact=True)
    if t["late_edit"] is not None:
        shape(t["late_edit"], {"title": "str", "body": "str?"}, where + ".late_edit", exact=True)
    if t["resume"] is not None:
        assert t["resume"] in ("checks", "review"), t["resume"]
    for s in t["secrets"]:
        shape(s, {"kind": "str", "preview": "str"}, where + ".secrets[]")


def check_proposal(p, t):
    shape(p, PROPOSAL, "proposal", exact=True)
    shape(p["binding"], BINDING, "proposal.binding")
    assert p["binding"]["plan_hash"] == t["plan"]["hash"] and p["binding"]["base_sha"] == t["base_sha"], (p["binding"], t["base_sha"])
    assert HEX64.match(p["binding"]["criteria_hash"]), p["binding"]
    assert p["mode_cap"] in MODES and p["binding"]["mode"] in MODES
    assert [m["requested"] for m in p["modes"]] == list(MODES), p["modes"]
    for m in p["modes"]:
        shape(m, {"requested": "str", "effective": "str", "why": "strs", "available": "bool"}, "proposal.modes[]", exact=True)
        assert m["available"] == (m["effective"] == m["requested"]), m
    assert len(p["check_warnings"]) == len(t["plan"]["checks"]), (p["check_warnings"], t["plan"]["checks"])
    assert all(w is None or isinstance(w, str) for w in p["check_warnings"]), p["check_warnings"]


def check_state(s):
    shape(s, STATE, "state")
    note_extras(s, STATE, "GET /api/cm/state")
    for t in s["tasks"]:
        shape(t, STATE_TASK, "state.tasks[]")
        note_extras(t, STATE_TASK, "state.tasks[]")
        assert t["status"] in STATUSES
        shape(t["spent"], SPENT, "state.tasks[].spent", exact=True)
        assert t["mode"] in MODES + (None,)
        assert t["phase"] in ("build", "checks", "review", "auto_answer", None), t["phase"]
    for w in s["workspaces"]:
        check_workspace(w, WORKSPACE, "state.workspaces[]")


def check_workspace(w, spec, name):
    shape(w, spec, name)
    note_extras(w, spec, name)
    assert w["mode_cap"] in MODES and 1 <= w["max_sandboxes"] <= 8, w
    assert [a["n"] for a in w["agents"]] == sorted(a["n"] for a in w["agents"]), "agents not lowest n first"
    for a in w["agents"]:
        shape(a, AGENT, name + ".agents[]")
        note_extras(a, AGENT, "agents[]")
        assert a["free"] == max(0, a["max_sessions"] - a["running"] - a["external"]), a
        sampled = [a[k] is None for k in ("cpu_pct", "mem_used_gb", "mem_total_gb", "sampled_at")]
        assert len(set(sampled)) == 1, f"cpu/mem/sampled_at are documented null together: {a}"
        if a["cpu_pct"] is not None:
            assert 0 <= a["cpu_pct"] <= 100, a
        if a["n"] == 1:
            assert a["idle_since"] is None, "idle_since is for agents 2+ only"
        for x in a["sessions"]:
            shape(x, SESSION, "sessions[]")
            note_extras(x, SESSION, "sessions[]")
            assert x["kind"] in ("plan", "build", "review", "auto_answer", "manual", "external"), x


@scenario
def state_shape():
    """GET /api/cm/state: every documented field of the state, tasks[], workspaces[], agents[], with its documented type."""
    tid = awaiting()
    s = state()
    check_state(s)
    assert s["paused"] is False and s["dispatch_error"] is None and s["sbx_error"] is None, s
    ws = {w["id"]: w for w in s["workspaces"]}
    assert ws["builds"]["from_config"] is True and ws[SHOP["id"]]["from_config"] is False, ws
    assert ws["builds"]["crow"] == 1 and ws["builds"]["mode_cap"] == "auto" and ws["builds"]["max_sessions"] == 6, ws["builds"]
    assert ws["builds"]["projects"] == {PROJECT: "webapp"}, ws["builds"]["projects"]
    assert ws["builds"]["agents"][0]["sandbox"] == "crow-e2e-1-1" and ws["builds"]["agents"][0]["n"] == 1
    t = state_task(tid)
    assert t["status"] == "awaiting_approval" and t["workspace"] == "builds" and t["project_id"] == PROJECT and t["mode"] is None, t
    assert isinstance(t["plan_title"], str) and t["sandbox"] == "crow-e2e-1-1", t


@scenario
def state_agent_sampled_while_running():
    """agents[]: cpu_pct, mem_used_gb, mem_total_gb, sampled_at come from "the last sample" of a running sandbox
    (CROWMARK_SAMPLE_SECS: "how often each running agent sandbox's usage and sessions are read"; 1 s here)."""
    def sampled():
        a = workspace("builds")["agents"][0]
        return a if a["sampled_at"] else None
    a = wait_for(sampled, "a first sample", 15)
    assert a["status"] == "running", a
    assert is_num(a["cpu_pct"]) and is_num(a["mem_used_gb"]) and is_num(a["mem_total_gb"]), a
    assert round(a["mem_used_gb"], 2) == a["mem_used_gb"], "mem_used_gb is documented with 2 decimals"
    t0 = rfc3339(a["sampled_at"])
    wait_for(lambda: rfc3339(workspace("builds")["agents"][0]["sampled_at"]) > t0, "the next sample", 10)


@scenario
def state_sessions_plan_and_manual():
    """sessions[]: kind plan (stage `planning`, mode null) while planning; kind manual (stage `session`, mode manual) for a manual build."""
    tid = new_task(uniq("[slow]"))

    def sess(kind):
        return [x for a in workspace("builds")["agents"] for x in a["sessions"] if x["task"] == tid and x["kind"] == kind]
    p = wait_for(lambda: sess("plan"), "a plan session")[0]
    shape(p, SESSION, "session")
    assert p["stage"] == "planning" and p["mode"] is None and "[slow]" in p["title"] and p["since"], p
    assert p["folder"] is None or p["folder"].startswith("cm-"), p
    w = workspace("builds")
    assert w["running"] >= 1 and w["agents"][0]["running"] >= 1, w
    assert state_task(tid)["status"] == "planning"
    call("POST", f"/api/cm/tasks/{tid}/cancel")
    wait_for(lambda: not sess("plan"), "plan session gone")
    mid = manual()
    m = wait_for(lambda: [x for a in workspace("builds")["agents"] for x in a["sessions"] if x["task"] == mid], "manual session")[0]
    assert m["kind"] == "manual" and m["stage"] == "session" and m["mode"] == "manual" and m["folder"] == task(mid)["tree"], m


@scenario
def state_external_sessions_count():
    """agents[].external: "Claude sessions you started that count against its room"; free = max_sessions − running − external."""
    (sbx_state / "claude_count-crow-e2e-1-1").write_text("2")
    a = wait_for(lambda: (lambda a: a if a["external"] == 2 else None)(workspace("builds")["agents"][0]), "external = 2", 15)
    assert a["free"] == max(0, a["max_sessions"] - a["running"] - 2), a
    ext = [x for x in a["sessions"] if x["kind"] == "external"]
    assert len(ext) == 2, a["sessions"]
    for x in ext:
        assert x["stage"] is None and x["mode"] is None and x["since"] is None, x
    assert [x["kind"] for x in a["sessions"]][-2:] == ["external", "external"], "Crowmark's sessions first, then yours"
    (sbx_state / "claude_count-crow-e2e-1-1").unlink()
    wait_for(lambda: workspace("builds")["agents"][0]["external"] == 0, "external = 0", 15)


@scenario
def task_404_before_pickup():
    """GET /api/cm/tasks/{id}: "404 `no task <id>` for a card the dispatcher has never picked up"."""
    c = board_card()
    cm_err(call("GET", f"/api/cm/tasks/{c['id']}"), 404, f"no task {c['id']}")
    assert state_task(c["id"]) is None


@scenario
def task_shape_awaiting_approval():
    title = uniq("Shape")
    tid = new_task(title, body="the body text")
    t = status_is(tid, "awaiting_approval")
    check_task(t)
    assert (t["title"], t["body"], t["project_id"], t["workspace"], t["slot_project"]) == (title, "the body text", PROJECT, "builds", "webapp"), t
    assert t["tree"].startswith("cm-") and t["tree_removed"] is False and SHA.match(t["base_sha"]) and t["diff_base"], t
    assert t["plan_attempts"] == 1 and t["feedback"] == [] and len(t["runs"]) == 1 and t["current_run"] is None, t
    assert t["approval"] is None and t["approval_digest"] is None and t["build_sessions"] == 0 and t["take_over"] is False, t
    assert t["proposal"] is not None and t["plan"]["hash"] and t["plan_session"], t
    assert t["queued_seq"] == journal(tid, "task.queued")[0]["seq"], t["queued_seq"]
    assert t["base_sha"] == git("rev-parse", "HEAD", cwd=host), "planned from the latest commit of your repo's branch"
    assert (crow_dir / "trees" / t["tree"]).is_dir(), "README: crow-1/trees/cm-<id>/ one worktree per card"
    assert t["tree"] in git("branch", "--list", t["tree"]), "its worktree and branch (cm-…)"


@scenario
def task_shape_through_the_lifecycle():
    """The documented fields hold their documented types in every state of an assisted build, and after it."""
    tid = approved(uniq("Lifecycle"), "assisted", budget={"turns": 50, "minutes": 30, "dollars": 5.0})
    seen = set()
    end = time.time() + 60
    while time.time() < end:
        t = task(tid)
        check_task(t)
        seen.add(t["status"])
        if t["status"] == "ready":
            break
        time.sleep(0.05)
    t = task(tid)
    assert t["status"] == "ready", seen
    assert t["approval"]["mode"] == "assisted" and t["approval"]["budget"] == {"turns": 50, "minutes": 30, "dollars": 5.0}, t["approval"]
    bl = t["budget_left"]
    assert 0 < bl["turns"] <= 50 and 0 < bl["minutes"] <= 30 and 0 < bl["dollars"] <= 5.0, bl
    assert t["checks"] is not None and t["review"] is not None and t["session_id"] and t["session_headless"] is True, t
    assert t["proposal"] is None or t["proposal"]["binding"]["plan_hash"] == t["plan"]["hash"]
    st = state_task(tid)
    assert st["mode"] == "assisted" and st["status"] == "ready", st
    assert call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done"})[0] == 200
    t = task(tid)
    check_task(t)
    assert t["status"] == "done" and t["tree_removed"] is True, t


@scenario
def task_budget_left_null_without_limits():
    """budget_left: "{turns, minutes, dollars}, each null for no limit"."""
    tid = approved(mode="manual", budget={})
    t = task(tid)
    assert t["budget_left"] == {"turns": None, "minutes": None, "dollars": None}, t["budget_left"]
    tid2 = approved(mode="manual", budget={"turns": 7, "dollars": None})
    bl = task(tid2)["budget_left"]
    assert bl["turns"] == 7 and bl["minutes"] is None and bl["dollars"] is None, bl


@scenario
def proposal_default_binding_is_approvable():
    """proposal.binding: "a ready approve body" with "the default mode … and the default budget and models" (GET /api/cm/models)."""
    tid = awaiting()
    p = task(tid)["proposal"]
    m = call("GET", "/api/cm/models")[1]
    assert p["binding"]["mode"] == m["mode"] and p["binding"]["models"] == m["defaults"] and p["binding"]["budget"] == m["budget"], (p["binding"], m)
    assert p["mode_cap"] == "auto" and p["terraform"] is False and p["why"] == [], p
    st, b = call("POST", f"/api/cm/tasks/{tid}/approve", p["binding"])
    assert st == 200, (st, b)


@scenario
def proposal_mode_rules_no_real_check():
    """"auto without at least one real check drops to assisted"."""
    for title in (uniq("[nochecks]"), "Scene true", "Scene or true", "Scene background", "Scene no checks"):
        tid = awaiting(title)
        p = task(tid)["proposal"]
        modes = {m["requested"]: m for m in p["modes"]}
        assert modes["auto"]["effective"] == "assisted" and modes["auto"]["available"] is False and modes["auto"]["why"], (title, modes["auto"])
        assert modes["assisted"]["available"] and modes["manual"]["available"], (title, modes)
        assert p["binding"]["mode"] == "assisted", "the default mode (assisted) isn't lowered by this"
    two = awaiting("Scene two checks")
    assert all(m["available"] for m in task(two)["proposal"]["modes"]), "one real check among two is enough for auto"


@scenario
def proposal_check_warnings_name_unreal_checks():
    """check_warnings: "per check: null, or why it doesn't look like a real check"; README: "`true`, `x || true`, `x &` don't count"."""
    bad = []
    for title, want in (("Scene true", [True]), ("Scene or true", [True]), ("Scene background", [True]), ("Scene two checks", [True, False]),
                        (uniq("[nochecks]"), [True]), (uniq("real"), [False])):
        tid = awaiting(title)
        t = task(tid)
        got = [bool(w) for w in t["proposal"]["check_warnings"]]
        if got != want:
            bad.append((t["plan"]["checks"], t["proposal"]["check_warnings"]))
    assert not bad, f"checks that don't count got no warning (or real ones got one): {bad}"


@scenario
def proposal_mode_rules_terraform():
    """"Terraform in the plan doesn't matter otherwise"; `terraform`: "the plan touches or mentions terraform (it changes nothing about the modes)"."""
    tid = awaiting(uniq("[tf]"))
    p = task(tid)["proposal"]
    assert p["terraform"] is True, p
    assert [(m["requested"], m["effective"], m["available"], m["why"]) for m in p["modes"]] == [(m, m, True, []) for m in MODES], p["modes"]
    assert p["binding"]["mode"] == "assisted" and p["why"] == [], (p["binding"]["mode"], p["why"])


@scenario
def proposal_mode_rules_cap():
    """"a mode above the workspace's mode_cap drops to the cap"."""
    try:
        assert call("POST", f"/api/cm/workspaces/{SHOP['id']}/mode_cap", {"mode_cap": "assisted"})[0] == 200
        tid = awaiting(project=SHOP["project"])
        p = task(tid)["proposal"]
        modes = {m["requested"]: m for m in p["modes"]}
        assert p["mode_cap"] == "assisted" and modes["auto"]["effective"] == "assisted" and not modes["auto"]["available"] and modes["assisted"]["available"], p
        assert call("POST", f"/api/cm/workspaces/{SHOP['id']}/mode_cap", {"mode_cap": "manual"})[0] == 200
        p = task(tid)["proposal"]
        assert p["mode_cap"] == "manual" and [m["effective"] for m in p["modes"]] == ["manual"] * 3, p
        assert p["binding"]["mode"] == "manual" and p["why"], p
        cm_err(call("POST", f"/api/cm/tasks/{tid}/approve", {**p["binding"], "mode": "assisted"}), 409, "it would run as manual", info=("effective", "why"))
    finally:
        call("POST", f"/api/cm/workspaces/{SHOP['id']}/mode_cap", {"mode_cap": "auto"})


ENTRY = {"seq": "int", "at": "rfc", "kind": "str", "actor": "str", "data": "obj"}


@scenario
def feed_shape_and_paging():
    """GET /api/cm/feed: "since (seq, default 0), limit (default 500, clamped to 1–1000). Returns {"entries", "cursor": <last seq, or since>}"."""
    ready()
    allv = feed_all()
    for e in allv:
        shape(e, ENTRY, f"entry {e.get('seq')}")
        assert set(e) <= set(ENTRY) | {"task_id"}, sorted(e)
        assert "task_id" not in e or isinstance(e["task_id"], str), f"task_id is 'left out' for entries about no card: {e}"
        assert e["at"].endswith("Z") or e["at"].endswith("+00:00"), f"`at` is documented UTC: {e['at']}"
    seqs = [e["seq"] for e in allv]
    assert seqs == list(range(seqs[0], seqs[0] + len(seqs))) and seqs[0] == 1, "journal seqs aren't 1, 2, 3, …"
    assert [rfc3339(e["at"]) for e in allv] == sorted(rfc3339(e["at"]) for e in allv)
    last = seqs[-1]
    assert state()["journal_seq"] == last
    st, f = call("GET", "/api/cm/feed")
    assert st == 200 and set(f) == {"entries", "cursor"} and len(f["entries"]) == min(500, len(allv)) and f["entries"][0]["seq"] == 1, (st, len(f["entries"]))
    assert f["cursor"] == f["entries"][-1]["seq"]
    assert call("GET", f"/api/cm/feed?since={last}")[1] == {"entries": [], "cursor": last}
    assert call("GET", f"/api/cm/feed?since={last + 50}")[1] == {"entries": [], "cursor": last + 50}
    for lim, n in ((0, 1), (1, 1), (3, 3)):
        st, f = call("GET", f"/api/cm/feed?since=2&limit={lim}")
        assert st == 200 and [e["seq"] for e in f["entries"]] == list(range(3, 3 + n)) and f["cursor"] == 2 + n, (lim, st, f)
    f = call("GET", f"/api/cm/feed?since={last - 2}&limit=99999")[1]
    assert [e["seq"] for e in f["entries"]] == [last - 1, last], f
    assert any("task_id" not in e for e in allv), "expected some entry about no card (project.added)"


@scenario
def feed_negative_limit_is_clamped():
    """AMBIGUOUS: "limit (default 500, clamped to 1–1000)" — read literally a negative limit is clamped to 1, as
    /api/events does it; "a query string that doesn't parse (e.g. ?limit=abc)" is the only documented 400."""
    st, f = call("GET", "/api/cm/feed?limit=-1")
    assert st == 200 and len(f["entries"]) == 1, (st, f)


@scenario
def feed_negative_since():
    """DOC GAP: /api/events says "negative counts as 0"; /api/cm/feed doesn't say. Either that, or a 400, fits; a 5xx doesn't."""
    st, b = call("GET", "/api/cm/feed?since=-1&limit=1")
    assert st in (200, 400), (st, b)
    if st == 200:
        assert b["entries"][0]["seq"] == 1, b


@scenario
def feed_plan_is_cut_to_hash():
    """"A `plan` in `data` is cut to {"hash"}; read the plan from the task"."""
    tid = awaiting()
    e = journal(tid, "plan.ready")[0]
    assert e["data"]["plan"] == {"hash": task(tid)["plan"]["hash"]}, e["data"]["plan"]


@scenario
def transcript_pages():
    """GET /api/cm/runs/{run_id}/transcript: {"lines", "next", "prompt"}; from/limit; "prompt … only when from is 0"."""
    tid = awaiting()
    run_id = task(tid)["runs"][0]
    st, b = call("GET", f"/api/cm/runs/{run_id}/transcript")
    assert st == 200 and set(b) == {"lines", "next", "prompt"}, (st, b)
    n = len(b["lines"])
    assert n >= 1 and b["next"] == n and isinstance(b["prompt"], str) and b["prompt"], b
    assert all(isinstance(x, dict) for x in b["lines"]), "each line is the JSON Claude Code wrote, or a crowmark.raw object"
    st, one = call("GET", f"/api/cm/runs/{run_id}/transcript?from=0&limit=1")
    assert st == 200 and one["lines"] == b["lines"][:1] and one["next"] == 1 and one["prompt"] == b["prompt"], one
    if n > 1:
        st, rest = call("GET", f"/api/cm/runs/{run_id}/transcript?from=1")
        assert st == 200 and rest["lines"] == b["lines"][1:] and rest["next"] == n and rest["prompt"] is None, rest
    st, end = call("GET", f"/api/cm/runs/{run_id}/transcript?from={n}")
    assert st == 200 and end["lines"] == [] and end["next"] == n and end["prompt"] is None, end
    st, z = call("GET", f"/api/cm/runs/{run_id}/transcript?limit=0")
    assert st == 200 and len(z["lines"]) == 1, "limit is clamped to 1–2000"
    st, big = call("GET", f"/api/cm/runs/{run_id}/transcript?limit=5000")
    assert st == 200 and big["lines"] == b["lines"], st


@scenario
def transcript_run_id_rules():
    """"422 `bad run id` (allowed: 1–80 of letters, digits, -, _, ., not starting with .). 404 no transcript for that run"."""
    for rid in ("a", "A-b_c.d9", "x" * 79, "x" * 80, "run..id"):
        cm_err(call("GET", f"/api/cm/runs/{rid}/transcript"), 404)
    for rid in ("x" * 81, ".hidden", "..", "a%20b", "a%2Fb", "a$b", "%C3%A9", "a+b", "a:b"):
        cm_err(call("GET", f"/api/cm/runs/{rid}/transcript"), 422, "bad run id")


@scenario
def models_shape():
    """GET /api/cm/models: {"defaults": {plan, build, sub, auto, review}, "budget": {turns, minutes, dollars}, "mode"}."""
    st, m = call("GET", "/api/cm/models")
    assert st == 200, (st, m)
    shape(m, {"defaults": "obj", "budget": "obj", "mode": "str"}, "models", exact=True)
    shape(m["defaults"], {k: "str" for k in ("plan", "build", "sub", "auto", "review")}, "models.defaults", exact=True)
    shape(m["budget"], {"turns": "num?", "minutes": "num?", "dollars": "num?"}, "models.budget", exact=True)
    # crowmark.example.toml: the defaults when crowmark.toml doesn't set them
    assert m["mode"] == "assisted", m["mode"]
    assert m["defaults"] == {"plan": "claude-opus-5-5", "build": "claude-sonnet-5-5", "sub": "claude-haiku-5-5", "auto": "claude-haiku-5-5", "review": "claude-opus-5-5"}, m["defaults"]
    assert m["budget"] == {"turns": None, "minutes": None, "dollars": None}, "default budget: no limit"


@scenario
def settings_get_post():
    """GET/POST /api/cm/settings: {"open_sessions_in_terminal": bool, "default": {…}}; "Journaled as settings.changed if it changes"."""
    st, s = call("GET", "/api/cm/settings")
    assert st == 200, (st, s)
    shape(s, {"open_sessions_in_terminal": "bool", "default": "obj"}, "settings", exact=True)
    shape(s["default"], {"open_sessions_in_terminal": "bool"}, "settings.default", exact=True)
    assert s == {"open_sessions_in_terminal": False, "default": {"open_sessions_in_terminal": False}}, s
    n0 = len(journal(kind="settings.changed"))
    st, b = call("POST", "/api/cm/settings", {"open_sessions_in_terminal": False})
    assert st == 200 and b == s, (st, b)
    assert len(journal(kind="settings.changed")) == n0, "journaled though nothing changed"
    st, b = call("POST", "/api/cm/settings", {"open_sessions_in_terminal": True})
    assert st == 200 and b == {"open_sessions_in_terminal": True, "default": {"open_sessions_in_terminal": False}}, (st, b)
    assert call("GET", "/api/cm/settings")[1] == b
    j = journal(kind="settings.changed")
    assert len(j) == n0 + 1 and j[-1]["data"] == {"open_sessions_in_terminal": True} and "task_id" not in j[-1], j[-1]
    call("POST", "/api/cm/settings", {"open_sessions_in_terminal": True})
    assert len(journal(kind="settings.changed")) == n0 + 1
    st, b = call("POST", "/api/cm/settings", {"open_sessions_in_terminal": False})
    assert st == 200 and b["open_sessions_in_terminal"] is False and len(journal(kind="settings.changed")) == n0 + 2


@scenario
def settings_post_refusals():
    for body in ({}, {"open_sessions_in_terminal": None}, {"open_sessions_in_terminal": 1}, {"open_sessions_in_terminal": "true"},
                 {"open_sessions_in_terminal": True, "default": {"open_sessions_in_terminal": True}}, {"other": True}):
        st, b = call("POST", "/api/cm/settings", body)
        assert st == 422, (body, st, b)
    assert call("GET", "/api/cm/settings")[1]["open_sessions_in_terminal"] is False


@scenario
def pause_resume_idempotent():
    """pause: "Returns {"paused": true}. Journaled as dispatch.paused (only if it wasn't paused)"; resume likewise."""
    call("POST", "/api/cm/dispatch/resume")
    p0, r0 = len(journal(kind="dispatch.paused")), len(journal(kind="dispatch.resumed"))
    st, b = call("POST", "/api/cm/dispatch/resume")
    assert st == 200 and b == {"paused": False} and len(journal(kind="dispatch.resumed")) == r0, (st, b)
    st, b = call("POST", "/api/cm/dispatch/pause")
    assert st == 200 and b == {"paused": True}, (st, b)
    assert state()["paused"] is True
    st, b = call("POST", "/api/cm/dispatch/pause", {})
    assert st == 200 and b == {"paused": True}
    j = journal(kind="dispatch.paused")
    assert len(j) == p0 + 1 and j[-1]["data"] == {} and "task_id" not in j[-1], j[-1:]
    st, b = call("POST", "/api/cm/dispatch/resume")
    assert st == 200 and b == {"paused": False} and state()["paused"] is False
    call("POST", "/api/cm/dispatch/resume")
    j = journal(kind="dispatch.resumed")
    assert len(j) == r0 + 1 and j[-1]["data"] == {}, j[-1:]


@scenario
def pause_holds_new_cards_not_running_work():
    """"No new cards start planning or building (running work goes on)"; waiting says why ("paused: no new cards start")."""
    run_tid = approved(uniq("[slowbuild]"), "assisted")
    wait_for(lambda: task(run_tid)["status"] == "building", "building")
    call("POST", "/api/cm/dispatch/pause")
    tid = new_task()
    time.sleep(1.5)
    t = task(tid)
    assert t["status"] == "queued" and "paused" in (t["waiting"] or ""), (t["status"], t["waiting"])
    assert "paused" in (state_task(tid)["waiting"] or "")
    assert kinds(tid) == ["task.queued"], kinds(tid)
    status_is(run_tid, "ready")           # running work went on, checks and review included
    call("POST", "/api/cm/dispatch/resume")
    t = status_is(tid, "awaiting_approval")
    assert t["waiting"] is None, t["waiting"]


@scenario
def pause_holds_approved_builds():
    """An approval while paused stays `approved` ("Approved; waiting for room to build"); `waiting` says paused; resume starts it."""
    tid = awaiting()
    call("POST", "/api/cm/dispatch/pause")
    st, b = approve(tid, "assisted")
    assert st == 200, (st, b)
    time.sleep(1.5)
    t = task(tid)
    assert t["status"] == "approved" and "paused" in (t["waiting"] or ""), (t["status"], t["waiting"])
    assert "step.started" not in kinds(tid) and "build.started" not in kinds(tid)
    call("POST", "/api/cm/dispatch/resume")
    status_is(tid, "ready")


# ════════════════════════════════════════════════════════════════════════
# What moves do (api.md › Board › What moves do) and edits
# ════════════════════════════════════════════════════════════════════════

MOVED_OUT = "card moved out of todo on the board"


@scenario
def move_made_in_todo_queues_and_plans():
    """"Card made in … To do (not active): task.queued; planning starts when a sandbox has room"."""
    title = uniq("Made in todo")
    tid = new_task(title, body="b0")
    status_is(tid, "awaiting_approval")
    j = journal(tid)
    assert j[0]["kind"] == "task.queued" and j[0]["actor"] == "board:you", j[0]
    d = j[0]["data"]
    assert (d["title"], d["body"], d["project_id"], d["workspace"], d["slot_project"], d["plan_model"]) == (title, "b0", PROJECT, "builds", "webapp", None), d
    assert card(tid)["column"] == "todo"


@scenario
def move_backlog_to_todo_queues():
    c = board_card(plan_model="claude-haiku-5-5")
    time.sleep(0.6)
    assert call("GET", f"/api/cm/tasks/{c['id']}")[0] == 404, "a Backlog card is not the dispatcher's"
    assert call("PUT", f"/api/tasks/{c['id']}", {"column": "todo"})[0] == 200
    t = status_is(c["id"], "awaiting_approval")
    assert journal(c["id"], "task.queued")[0]["data"]["plan_model"] == "claude-haiku-5-5"
    assert t["plan_model"] == "claude-haiku-5-5" and journal(c["id"], "plan.started")[0]["data"]["model"] == "claude-haiku-5-5", t["plan_model"]
    assert t["proposal"]["planned_by"] == "claude-haiku-5-5", t["proposal"]["planned_by"]


def moved_out(tid, to, was):
    assert call("PUT", f"/api/tasks/{tid}", {"column": to})[0] == 200
    t = status_is(tid, "cancelled")
    e = journal(tid, "task.cancelled")
    assert len(e) == 1 and e[0]["data"]["reason"] == MOVED_OUT, e
    assert t["note"] and MOVED_OUT in t["note"], t["note"]
    assert card(tid)["column"] == to, "the card stays where you put it"
    return t


@scenario
def move_out_of_todo_while_awaiting_cancels():
    """"Moved out of To do while queued, blocked, planning or awaiting_approval: Cancelled (task.cancelled, reason
    `card moved out of todo on the board`); its worktree is removed"."""
    tid = awaiting()
    tree = task(tid)["tree"]
    t = moved_out(tid, "backlog", "awaiting_approval")
    wait_for(lambda: task(tid)["tree_removed"], "tree removed")
    assert [e["data"]["tree"] for e in journal(tid, "tree.removed")] == [tree]
    assert not (crow_dir / "trees" / tree).exists()
    assert tree in git("branch", "--list", tree), "the branch stays"


@scenario
def move_out_of_todo_while_queued_cancels():
    call("POST", "/api/cm/dispatch/pause")
    tid = new_task()
    assert task(tid)["status"] == "queued"
    moved_out(tid, "in_progress", "queued")
    call("POST", "/api/cm/dispatch/resume")
    time.sleep(1)
    assert task(tid)["status"] == "cancelled" and "plan.started" not in kinds(tid)


@scenario
def move_out_of_todo_while_planning_cancels():
    tid = new_task(uniq("[slow]"))
    status_is(tid, "planning")
    wait_for(lambda: task(tid)["current_run"], "plan run")
    moved_out(tid, "backlog", "planning")
    wait_for(lambda: workspace("builds")["running"] == 0, "the plan run stopped")


@scenario
def move_to_done_while_awaiting_is_a_cancel():
    """Done is "out of To do" too: an awaiting card dragged to Done is cancelled, not finished."""
    tid = awaiting()
    moved_out(tid, "done", "awaiting_approval")
    assert not journal(tid, "task.finished")


def moved_to_done(tid):
    tree = task(tid)["tree"]
    st, b = call("PUT", f"/api/tasks/{tid}", {"column": "done"})
    assert st == 200 and b["column"] == "done", (st, b)
    t = status_is(tid, "done")
    f = journal(tid, "task.finished")
    assert len(f) == 1 and f[0]["data"]["outcome"] == "done" and f[0]["data"]["note"] == "moved to done on the board", f
    assert t["note"] == "moved to done on the board", t["note"]
    wait_for(lambda: task(tid)["tree_removed"], "tree removed")
    assert [e["data"]["tree"] for e in journal(tid, "tree.removed")] == [tree]
    assert tree in git("branch", "--list", tree), "the branch stays"
    assert card(tid)["column"] == "done"


@scenario
def move_to_done_while_ready_finishes():
    """"Moved to Done while ended, ready or needs_you: Finished as done, as Finish does (note `moved to done on the board`)"."""
    moved_to_done(ready())


@scenario
def move_to_done_while_ended_finishes():
    moved_to_done(ended())


@scenario
def move_to_done_while_needs_you_finishes():
    moved_to_done(needs("[ask]"))


@scenario
def move_to_done_after_terraform_changes():
    """"Moved to Done while ended, ready or needs_you: Finished as done": terraform files in it refuse nothing."""
    tid = ready(uniq("[tfbuild]"))
    assert task(tid)["terraform"] is True
    call("PUT", f"/api/tasks/{tid}", {"column": "done"})
    status_is(tid, "done")
    assert not journal(tid, "board.move_refused") and not journal(tid, "question.asked")


def done_409(tid, phrase):
    col = card(tid)["column"]
    n0 = len(journal(tid, "board.move_refused"))
    b = board_err(call("PUT", f"/api/tasks/{tid}", {"column": "done"}), 409)
    # the docs give it as "the card is still being planned|about to be built|being built: …": read as "still (a|b|c)"
    assert b["detail"] == f"the card is still {phrase}: cancel it, or wait until it's ready, before moving it to Done", b["detail"]
    assert card(tid)["column"] == col, "the card stays where it is"
    e = journal(tid, "board.move_refused")
    assert len(e) == n0 + 1 and e[-1]["actor"] == "board:you" and e[-1]["data"]["to"] == "done" and e[-1]["data"]["reason"], e


@scenario
def move_to_done_409_while_planning():
    """PUT: 409 "the card is still being planned|about to be built|being built: cancel it, or wait until it's ready,
    before moving it to Done" … "The card stays where it is, the work goes on, and board.move_refused is journaled (actor board:you)"."""
    tid = new_task(uniq("[slowplan]"))
    status_is(tid, "planning")
    done_409(tid, "being planned")
    status_is(tid, "awaiting_approval")     # the work went on


@scenario
def move_to_done_409_while_approved():
    tid = awaiting()
    call("POST", "/api/cm/dispatch/pause")
    assert approve(tid)[0] == 200
    assert task(tid)["status"] == "approved"
    done_409(tid, "about to be built")
    # the 409 is for the move: other fields sent with it don't change either
    board_err(call("PUT", f"/api/tasks/{tid}", {"column": "done", "plan_model": "claude-haiku-5-5"}), 409)
    assert card(tid)["plan_model"] is None


@scenario
def move_to_done_409_while_building():
    tid = manual()
    done_409(tid, "being built")
    assert task(tid)["status"] == "building"
    hid = hang_build()
    done_409(hid, "being built")
    assert task(hid)["status"] == "building" and task(hid)["current_run"]


@scenario
def move_other_moves_change_nothing():
    """"Other moves (e.g. a building card dragged to Backlog) change nothing for the dispatcher"."""
    tid = manual()
    n = len(journal(tid))
    for col in ("backlog", "todo", "in_progress"):
        assert call("PUT", f"/api/tasks/{tid}", {"column": col})[0] == 200
        time.sleep(0.6)
        assert task(tid)["status"] == "building", (col, task(tid)["status"])
    assert [e["kind"] for e in journal(tid)[n:]] == [], [e["kind"] for e in journal(tid)[n:]]
    rid = ready()
    assert call("PUT", f"/api/tasks/{rid}", {"column": "backlog"})[0] == 200
    time.sleep(0.6)
    assert task(rid)["status"] == "ready"


@scenario
def move_columns_follow_the_dispatcher():
    """"Approving moves the card from To do to In progress; cancel moves it to Backlog; finishing moves it to Done (done)
    or Backlog (failed)" — the dispatcher's own moves are board events with actor `crowmark`."""
    since = events_all()[-1]["seq"]
    a = approved(mode="manual")
    wait_for(lambda: card(a)["column"] == "in_progress", "in_progress after approve")
    assert call("POST", f"/api/cm/tasks/{a}/cancel")[0] == 200
    wait_for(lambda: card(a)["column"] == "backlog", "backlog after cancel")
    b = ready()
    assert card(b)["column"] == "in_progress"
    assert call("POST", f"/api/cm/tasks/{b}/finish", {"outcome": "failed"})[0] == 200
    wait_for(lambda: card(b)["column"] == "backlog", "backlog after finish failed")
    c = ready()
    assert call("POST", f"/api/cm/tasks/{c}/finish", {"outcome": "done"})[0] == 200
    wait_for(lambda: card(c)["column"] == "done", "done after finish done")
    ev = [e for e in events_all(since) if e["task_id"] == a and e["kind"] == "moved"]
    assert [(e["from"], e["to"], e["actor"]) for e in ev] == [("todo", "in_progress", "crowmark"), ("in_progress", "backlog", "crowmark")], ev


@scenario
def move_finished_card_back_to_todo_plans_again():
    """"done, failed, cancelled: Finished. Only moving the card to To do again (or Retry, for failed) brings it back"."""
    for make in (lambda: (lambda t: (call("POST", f"/api/cm/tasks/{t}/cancel"), t)[1])(awaiting()),
                 lambda: (lambda t: (call("POST", f"/api/cm/tasks/{t}/finish", {"outcome": "done"}), t)[1])(ready()),
                 lambda: (lambda t: (call("POST", f"/api/cm/tasks/{t}/finish", {"outcome": "failed"}), t)[1])(ready())):
        tid = make()
        was = task(tid)["status"]
        assert was in ("cancelled", "done", "failed")
        wait_for(lambda: card(tid)["column"] != "todo", "moved off To do")
        time.sleep(0.5)
        assert task(tid)["status"] == was
        assert call("PUT", f"/api/tasks/{tid}", {"column": "todo"})[0] == 200
        wait_for(lambda: len(journal(tid, "task.queued")) == 2, f"a {was} card moved to To do is queued again")
        t = status_is(tid, "awaiting_approval")
        assert t["approval"] is None and t["tree_removed"] is False, (was, t["approval"], t["tree_removed"])


@scenario
def delete_active_card_cancels():
    """DELETE: "An active card is cancelled and its worktree removed (the branch stays)"."""
    tid = awaiting()
    tree = task(tid)["tree"]
    assert call("DELETE", f"/api/tasks/{tid}")[0] == 200
    t = status_is(tid, "cancelled")
    wait_for(lambda: task(tid)["tree_removed"], "tree removed")
    assert not (crow_dir / "trees" / tree).exists() and tree in git("branch", "--list", tree)
    assert len(journal(tid, "task.cancelled")) == 1
    mid = manual()
    assert call("DELETE", f"/api/tasks/{mid}")[0] == 200
    status_is(mid, "cancelled")
    wait_for(lambda: workspace("builds")["running"] == 0, "its session stopped")
    wait_for(lambda: task(mid)["tree_removed"], "a deleted building card's worktree is removed too")


@scenario
def edit_inactive_or_column_only_not_journaled():
    """"Editing the title or body of an active card is journaled as task.edited" — not other cards, not other fields."""
    tid = awaiting()
    n = len(journal(kind="task.edited"))
    c = board_card()
    call("PUT", f"/api/tasks/{c['id']}", {"title": "new", "body": "new"})
    call("PUT", f"/api/tasks/{tid}", {"plan_model": "claude-haiku-5-5"})
    call("PUT", f"/api/tasks/{tid}", {})
    time.sleep(0.8)
    assert len(journal(kind="task.edited")) == n
    assert task(tid)["status"] == "awaiting_approval"


@scenario
def edit_while_awaiting_replans():
    """"While it is queued, planning or awaiting_approval the new text counts: … a waiting plan is dropped, and the card
    is planned again"; "editing the title or body while it awaits approval voids the binding"."""
    tid = awaiting()
    old = task(tid)
    b_old = dict(old["proposal"]["binding"])
    new_title = uniq("Edited")
    assert call("PUT", f"/api/tasks/{tid}", {"title": new_title, "body": "new body"})[0] == 200
    e = wait_for(lambda: journal(tid, "task.edited"), "task.edited")[0]
    assert e["data"] == {"title": new_title, "body": "new body", "status_was": "awaiting_approval"}, e["data"]
    wait_for(lambda: len(journal(tid, "plan.ready")) == 2, "planned again")
    t = status_is(tid, "awaiting_approval")
    assert t["title"] == new_title and t["body"] == "new body" and t["late_edit"] is None, t
    assert t["plan"]["hash"] != old["plan"]["hash"], "the plan hash binds the card's text too"
    cm_err(call("POST", f"/api/cm/tasks/{tid}/approve", b_old), 409, info=("mismatched",))
    assert approve(tid)[0] == 200


@scenario
def edit_body_only_while_awaiting_replans():
    tid = awaiting()
    h = task(tid)["plan"]["hash"]
    title = task(tid)["title"]
    assert call("PUT", f"/api/tasks/{tid}", {"body": "only the body changed"})[0] == 200
    e = wait_for(lambda: journal(tid, "task.edited"), "task.edited")[0]
    assert e["data"] == {"title": title, "body": "only the body changed", "status_was": "awaiting_approval"}, e["data"]
    wait_for(lambda: len(journal(tid, "plan.ready")) == 2, "planned again")
    assert status_is(tid, "awaiting_approval")["plan"]["hash"] != h


@scenario
def edit_while_planning_stops_the_plan():
    """"a plan being written is stopped (run.killed, reason `card edited`) … and the card is planned again"."""
    tid = new_task(uniq("[slow]"))
    status_is(tid, "planning")
    run0 = wait_for(lambda: journal(tid, "run.started"), "the plan run started")[0]["data"]["run_id"]
    new_title = uniq("Quick now")
    assert call("PUT", f"/api/tasks/{tid}", {"title": new_title})[0] == 200
    k = wait_for(lambda: journal(tid, "run.killed"), "run.killed")[0]
    assert k["data"]["run_id"] == run0 and k["data"]["reason"] == "card edited", k["data"]
    assert journal(tid, "task.edited")[0]["data"]["status_was"] == "planning"
    t = status_is(tid, "awaiting_approval")
    assert t["title"] == new_title and len(t["runs"]) == 2, t["runs"]
    order(kinds(tid), "task.edited", "run.killed", "plan.started", "plan.ready")


@scenario
def edit_while_queued_counts():
    call("POST", "/api/cm/dispatch/pause")
    tid = new_task(uniq("Before"))
    new_title = uniq("After")
    assert call("PUT", f"/api/tasks/{tid}", {"title": new_title})[0] == 200
    e = wait_for(lambda: journal(tid, "task.edited"), "task.edited")[0]
    assert e["data"]["status_was"] == "queued" and e["data"]["title"] == new_title
    assert task(tid)["title"] == new_title
    call("POST", "/api/cm/dispatch/resume")
    t = status_is(tid, "awaiting_approval")
    assert t["title"] == new_title and len(journal(tid, "plan.ready")) == 1


@scenario
def edit_after_approval_is_a_late_edit():
    """"From approved on, the build keeps the text it was approved with (the edit shows as late_edit on the task)"."""
    tid = manual(uniq("Approved text"))
    t0 = task(tid)
    assert call("PUT", f"/api/tasks/{tid}", {"title": "Late title", "body": "late body"})[0] == 200
    e = wait_for(lambda: journal(tid, "task.edited"), "task.edited")[0]
    assert e["data"] == {"title": "Late title", "body": "late body", "status_was": "building"}, e["data"]
    t = task(tid)
    assert t["late_edit"] == {"title": "Late title", "body": "late body"}, t["late_edit"]
    assert (t["title"], t["body"], t["status"]) == (t0["title"], t0["body"], "building"), "the build keeps the old text"
    assert t["plan"]["hash"] == t0["plan"]["hash"] and len(journal(tid, "plan.started")) == 1
    assert card(tid)["title"] == "Late title"


# ════════════════════════════════════════════════════════════════════════
# Card actions: approve
# ════════════════════════════════════════════════════════════════════════

@scenario
def approve_ok_shape_and_journal():
    """approve: "Returns {"binding": {...}, "digest": "<sha256>"}. Journaled as task.approved (actor: the caller)". (0.1.7: card actions journal the caller, api.md › Actors; before, `you` whoever called)"""
    tid = awaiting()
    b = binding(tid, mode="manual")
    st, r = call("POST", f"/api/cm/tasks/{tid}/approve", b, headers={"X-Crowmark-Actor": "robot"})
    assert st == 200 and set(r) == {"binding", "digest"} and HEX64.match(r["digest"]), (st, r)
    assert r["binding"] == {**b, "task_id": tid}, (r["binding"], b)
    e = journal(tid, "task.approved")
    assert len(e) == 1 and e[0]["actor"] == "robot", e
    assert e[0]["data"]["binding"] == r["binding"] and e[0]["data"]["digest"] == r["digest"] and e[0]["data"]["brief"] is None, e[0]["data"]
    t = task(tid)
    assert t["approval"] == r["binding"] and t["approval_digest"] == r["digest"], t["approval"]
    wait_for(lambda: card(tid)["column"] == "in_progress", "In progress")
    assert state_task(tid)["mode"] == "manual"


@scenario
def approve_headless_brief_and_task_id():
    """task.approved.brief: "the headless brief; null for manual". task_id: "optional; if sent it must be {id}"."""
    tid = awaiting()
    b = binding(tid, mode="assisted")
    st, r = call("POST", f"/api/cm/tasks/{tid}/approve", {**b, "task_id": tid})
    assert st == 200, (st, r)
    assert isinstance(journal(tid, "task.approved")[0]["data"]["brief"], str)


@scenario
def approve_digest_depends_on_binding():
    """"approval_digest: sha256 of the binding": the same plan approved with a different budget has a different digest."""
    a, b = awaiting("Same text"), awaiting("Same text")
    ra = call("POST", f"/api/cm/tasks/{a}/approve", binding(a, mode="manual", budget={"turns": 5}))[1]
    rb = call("POST", f"/api/cm/tasks/{b}/approve", binding(b, mode="manual", budget={"turns": 6}))[1]
    assert ra["digest"] != rb["digest"], (ra, rb)


@scenario
def approve_409_not_awaiting():
    """409 "the card isn't awaiting_approval (`task is <Status>, not awaiting approval`)" — checked first, before the 422s."""
    tid = awaiting()
    b = binding(tid, mode="manual")
    assert call("POST", f"/api/cm/tasks/{tid}/approve", b)[0] == 200
    r = cm_err(call("POST", f"/api/cm/tasks/{tid}/approve", b), 409)
    assert "not awaiting approval" in r["detail"] or "approved already" in r["detail"], r["detail"]
    cm_err(call("POST", f"/api/cm/tasks/{tid}/approve", {**b, "task_id": "ffffffff", "budget": {"turns": 0}}), 409)
    for other in (ready(), needs("[ask]")):
        r = cm_err(call("POST", f"/api/cm/tasks/{other}/approve", b), 409, "not awaiting approval")
        assert r["detail"].startswith("task is "), r["detail"]
    assert len(journal(tid, "task.approved")) == 1


@scenario
def approve_422_task_id_mismatch():
    tid = awaiting()
    cm_err(call("POST", f"/api/cm/tasks/{tid}/approve", {**binding(tid), "task_id": "ffffffff"}), 422)
    assert task(tid)["status"] == "awaiting_approval" and not journal(tid, "task.approved")


@scenario
def approve_budget_boundaries_refused():
    """budget: "turns 1–500, minutes 1–1440, dollars above 0 and at most 200" → 422, checked before the hashes."""
    tid = awaiting()
    b = binding(tid)
    bad = []
    for budget in ({"turns": -1}, {"minutes": -1}, {"turns": 1.5}, {"turns": "5"}):      # axum's 422 (wrong type) or the handler's
        st, r = call("POST", f"/api/cm/tasks/{tid}/approve", {**b, "budget": budget})
        if st != 422:
            bad.append(f"{budget}: {st} {r}")
    for budget in ({"turns": 0}, {"turns": 501}, {"minutes": 0}, {"minutes": 1441}, {"dollars": 0}, {"dollars": -1}, {"dollars": 200.01},
                   {"dollars": 201}, {"turns": 10, "minutes": 10, "dollars": 0}):
        for extra in ({}, {"plan_hash": "0" * 64}):
            st, r = call("POST", f"/api/cm/tasks/{tid}/approve", {**b, **extra, "budget": budget})
            try:
                cm_err((st, r), 422)
            except AssertionError as e:
                bad.append(f"{budget} {extra and 'with a wrong plan_hash'}: {e}")
    assert not bad, bad
    assert task(tid)["status"] == "awaiting_approval"


@scenario
def approve_budget_boundaries_accepted():
    for budget in ({"turns": 500, "minutes": 1440, "dollars": 200}, {"turns": 1, "minutes": 1, "dollars": 0.01},
                   {"turns": 499, "minutes": 1439, "dollars": 199.99}, {"turns": None, "minutes": None, "dollars": None}, {}):
        tid = awaiting()
        st, r = call("POST", f"/api/cm/tasks/{tid}/approve", binding(tid, mode="manual", budget=budget))
        assert st == 200, (budget, st, r)
        call("POST", f"/api/cm/tasks/{tid}/cancel")


@scenario
def approve_422_bad_model():
    """models: "each must be a Claude model id"; "a step left out takes the built-in default"."""
    tid = awaiting()
    b = binding(tid, mode="manual")
    for models in ({**b["models"], "build": "gpt-4"}, {**b["models"], "review": "claude-" + "a" * 58}, {"plan": "claude opus"}, {"sub": ""}):
        cm_err(call("POST", f"/api/cm/tasks/{tid}/approve", {**b, "models": models}), 422)
    st, r = call("POST", f"/api/cm/tasks/{tid}/approve", {**b, "models": {"build": "claude-custom-1.0"}})
    assert st == 200, (st, r)
    d = call("GET", "/api/cm/models")[1]["defaults"]
    assert r["binding"]["models"] == {**d, "build": "claude-custom-1.0"}, r["binding"]["models"]


@scenario
def approve_bad_mode_value_refused():
    """mode: "required: manual, assisted or auto". DOC GAP: the error table has no row for another value (409 "mode isn't
    allowed" is for the cap or the plan lowering it). Taken here: refused with 422 or 409, never approved."""
    tid = awaiting()
    for mode in ("Auto", "ASSISTED", "yolo", "", None, 1):
        st, r = call("POST", f"/api/cm/tasks/{tid}/approve", binding(tid, mode=mode))
        assert st in (409, 422), (mode, st, r)
    assert task(tid)["status"] == "awaiting_approval" and not journal(tid, "task.approved")


@scenario
def approve_mode_is_exactly_one_of_three():
    """mode is `manual`, `assisted` or `auto`: "Auto" (capital A) isn't one of them, so it isn't a mode the cap or plan
    "lowers" (409 `<mode> isn't allowed for this plan: it would run as <eff>`) but a malformed value (422)."""
    tid = awaiting()
    st, r = call("POST", f"/api/cm/tasks/{tid}/approve", binding(tid, mode="Auto"))
    assert st == 422, (st, r)


@scenario
def approve_409_hash_mismatch():
    """409 "plan_hash, criteria_hash or base_sha doesn't match (`the plan changed since you looked at it`)", info {"mismatched": [names]}."""
    tid = awaiting()
    b = binding(tid)
    for names in (["plan_hash"], ["criteria_hash"], ["base_sha"], ["plan_hash", "criteria_hash", "base_sha"]):
        r = cm_err(call("POST", f"/api/cm/tasks/{tid}/approve", {**b, **{n: "0" * 40 for n in names}}), 409, "the plan changed since you looked at it", info=("mismatched",))
        assert sorted(r["info"]["mismatched"]) == sorted(names), (names, r["info"])
    assert task(tid)["status"] == "awaiting_approval" and not journal(tid, "task.approved")
    assert call("POST", f"/api/cm/tasks/{tid}/approve", b)[0] == 200


@scenario
def approve_409_mode_not_allowed():
    """409 "mode isn't allowed: the cap or the plan lowers it (`<mode> isn't allowed for this plan: it would run as <eff>`)", info {"effective", "why"}."""
    tid = awaiting(uniq("[nochecks]"))
    r = cm_err(call("POST", f"/api/cm/tasks/{tid}/approve", binding(tid, mode="auto")), 409, "auto isn't allowed for this plan: it would run as assisted", info=("effective", "why"))
    assert r["info"]["effective"] == "assisted" and isinstance(r["info"]["why"], list) and r["info"]["why"], r["info"]
    tf = awaiting(uniq("[tf]"))
    assert approve(tf, "auto")[0] == 200 and task(tf)["approval"]["mode"] == "auto", "terraform doesn't lower the mode"
    assert approve(tid, "assisted")[0] == 200


@scenario
def approve_409_branch_moved():
    """409 "the worktree's branch moved since planning (`reject to replan`)", info {"planned_on", "now"}."""
    tid = awaiting()
    t = task(tid)
    tree = tree_path(t)
    (tree / "sneaky.txt").write_text("x\n")
    git("add", "sneaky.txt", cwd=tree)
    git("-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-qm", "moved", cwd=tree)
    now = git("rev-parse", "HEAD", cwd=tree)
    r = cm_err(call("POST", f"/api/cm/tasks/{tid}/approve", binding(tid)), 409, "reject to replan", info=("planned_on", "now"))
    assert r["info"] == {"planned_on": t["base_sha"], "now": now}, r["info"]
    assert task(tid)["status"] == "awaiting_approval"


@scenario
def approve_simultaneous_exactly_one():
    """"of simultaneous approvals exactly one returns 200; the others get 409"."""
    tid = awaiting()
    b = binding(tid, mode="manual")
    with ThreadPoolExecutor(8) as ex:
        res = list(ex.map(lambda _: call("POST", f"/api/cm/tasks/{tid}/approve", b), range(8)))
    codes = sorted(st for st, _ in res)
    assert codes == [200] + [409] * 7, codes
    for st, r in res:
        if st == 409:
            assert isinstance(r.get("detail"), str) and isinstance(r.get("info"), dict), r
    assert len(journal(tid, "task.approved")) == 1


@scenario
def approve_twice_says_it_was_approved():
    """"the others get 409 (`task is approved: it was approved already`, or the race message)": a second approval, sent
    after the first one answered, isn't told "the card was moved on the board"."""
    tid = awaiting()
    b = binding(tid, mode="manual")
    call("POST", "/api/cm/dispatch/pause")       # so the card stays `approved`
    assert call("POST", f"/api/cm/tasks/{tid}/approve", b)[0] == 200
    time.sleep(0.5)
    r = cm_err(call("POST", f"/api/cm/tasks/{tid}/approve", b), 409)
    assert "approved" in r["detail"].lower() and "moved" not in r["detail"], r["detail"]


@scenario
def approve_after_edit_is_409():
    """409 "including after an edit put it back to queued" / "the card was edited and the dispatcher hasn't caught up yet"."""
    tid = awaiting()
    b = binding(tid)
    assert call("PUT", f"/api/tasks/{tid}", {"title": uniq("[slowplan] edited")})[0] == 200
    st, r = call("POST", f"/api/cm/tasks/{tid}/approve", b)
    cm_err((st, r), 409)
    assert not journal(tid, "task.approved")
    status_is(tid, "awaiting_approval")


# ════════════════════════════════════════════════════════════════════════
# Card actions: reject, cancel, retry
# ════════════════════════════════════════════════════════════════════════

@scenario
def reject_replans_with_feedback():
    """reject: "the card is planned again with it … Returns {"ok": true}. Journaled as task.rejected (actor: the caller)". (0.1.7: card actions journal the caller, api.md › Actors; before, `you` whoever called)"""
    tid = awaiting()
    h = task(tid)["plan"]["hash"]
    st, r = call("POST", f"/api/cm/tasks/{tid}/reject", {"feedback": "  smaller steps please  "}, headers={"X-Crowmark-Actor": "robot"})
    assert st == 200 and r == {"ok": True}, (st, r)
    e = journal(tid, "task.rejected")
    assert len(e) == 1 and e[0]["actor"] == "robot" and e[0]["data"]["feedback"].strip() == "smaller steps please", e
    wait_for(lambda: len(journal(tid, "plan.ready")) == 2, "planned again")
    t = status_is(tid, "awaiting_approval")
    assert [f.strip() for f in t["feedback"]] == ["smaller steps please"] and t["plan_attempts"] == 2 and len(t["runs"]) == 2, (t["feedback"], t["plan_attempts"])
    assert call("POST", f"/api/cm/tasks/{tid}/reject", {"feedback": "second note"})[0] == 200
    wait_for(lambda: len(journal(tid, "plan.ready")) == 3, "planned a third time")
    t = status_is(tid, "awaiting_approval")
    assert [f.strip() for f in t["feedback"]] == ["smaller steps please", "second note"] and t["plan_attempts"] == 3, "your reject notes, oldest first"
    assert card(tid)["column"] == "todo"


@scenario
def reject_refusals():
    """"409 the card isn't awaiting_approval. 422 feedback empty (after trimming)" — in that order."""
    tid = awaiting()
    for fb in ("", "   ", "\n\t "):
        cm_err(call("POST", f"/api/cm/tasks/{tid}/reject", {"feedback": fb}), 422)
    assert task(tid)["status"] == "awaiting_approval" and not journal(tid, "task.rejected")
    rid = ready()
    for other in (rid, manual()):
        cm_err(call("POST", f"/api/cm/tasks/{other}/reject", {"feedback": "x"}), 409)
        cm_err(call("POST", f"/api/cm/tasks/{other}/reject", {"feedback": ""}), 409)
        assert not journal(other, "task.rejected")


@scenario
def reject_simultaneous_journals_once():
    """"the check and the journal entry are one step, so a reject that loses a race journals nothing"."""
    tid = awaiting(uniq("[slowplan]"))
    with ThreadPoolExecutor(6) as ex:
        res = list(ex.map(lambda i: call("POST", f"/api/cm/tasks/{tid}/reject", {"feedback": f"note {i}"}), range(6)))
    codes = sorted(st for st, _ in res)
    assert codes == [200] + [409] * 5, codes
    assert len(journal(tid, "task.rejected")) == 1
    assert len(status_is(tid, "awaiting_approval")["feedback"]) == 1


@scenario
def approve_and_reject_race_one_wins():
    tid = awaiting()
    b = binding(tid, mode="manual")
    with ThreadPoolExecutor(2) as ex:
        fa = ex.submit(call, "POST", f"/api/cm/tasks/{tid}/approve", b)
        fr = ex.submit(call, "POST", f"/api/cm/tasks/{tid}/reject", {"feedback": "no"})
        a, r = fa.result(), fr.result()
    assert sorted((a[0], r[0])) == [200, 409], (a, r)
    assert len(journal(tid, "task.approved")) + len(journal(tid, "task.rejected")) == 1


@scenario
def cancel_unbuilt_card():
    """cancel: "An unbuilt card (queued, blocked, planning, awaiting_approval) loses its worktree (tree.removed; the branch
    stays) … The card moves to Backlog". Reason from the body."""
    tid = awaiting()
    tree = task(tid)["tree"]
    st, r = call("POST", f"/api/cm/tasks/{tid}/cancel", {"reason": "not needed"}, headers={"X-Crowmark-Actor": "robot"})
    assert st == 200 and r == {"ok": True}, (st, r)
    t = task(tid)
    assert t["status"] == "cancelled" and "not needed" in (t["note"] or ""), (t["status"], t["note"])
    e = journal(tid, "task.cancelled")
    assert len(e) == 1 and e[0]["actor"] == "robot" and e[0]["data"] == {"reason": "not needed"}, e
    wait_for(lambda: task(tid)["tree_removed"], "tree removed")
    assert [x["data"] for x in journal(tid, "tree.removed")] == [{"tree": tree}]
    assert not (crow_dir / "trees" / tree).exists() and tree in git("branch", "--list", tree)
    wait_for(lambda: card(tid)["column"] == "backlog", "Backlog")
    assert state_task(tid)["status"] == "cancelled", "/state lists finished cards too"


@scenario
def cancel_twice_is_404():
    """"404 `no active task <id>`: unknown, or already done, failed or cancelled (so a cancel after a finished cancel is 404)"."""
    tid = awaiting()
    assert call("POST", f"/api/cm/tasks/{tid}/cancel")[0] == 200
    cm_err(call("POST", f"/api/cm/tasks/{tid}/cancel"), 404, f"no active task {tid}")
    assert len(journal(tid, "task.cancelled")) == 1
    d = ready()
    call("POST", f"/api/cm/tasks/{d}/finish", {"outcome": "done"})
    cm_err(call("POST", f"/api/cm/tasks/{d}/cancel"), 404, f"no active task {d}")
    f = ready()
    call("POST", f"/api/cm/tasks/{f}/finish", {"outcome": "failed"})
    cm_err(call("POST", f"/api/cm/tasks/{f}/cancel"), 404, f"no active task {f}")
    c = board_card()
    cm_err(call("POST", f"/api/cm/tasks/{c['id']}/cancel"), 404, f"no active task {c['id']}")


@scenario
def cancel_planning_kills_the_run():
    """"a headless run killed (run.killed)"."""
    tid = new_task(uniq("[slow]"))
    status_is(tid, "planning")
    run_id = wait_for(lambda: journal(tid, "run.started"), "the plan run started")[0]["data"]["run_id"]
    assert task(tid)["current_run"] == run_id
    wait_for(lambda: (sbx_state / f"hanging-{run_id}").exists(), "the fake planner really running (its marker)", 15)
    assert call("POST", f"/api/cm/tasks/{tid}/cancel")[0] == 200
    assert task(tid)["status"] == "cancelled"
    k = wait_for(lambda: journal(tid, "run.killed"), "run.killed")
    assert k[0]["data"]["run_id"] == run_id, k
    wait_for(lambda: workspace("builds")["running"] == 0, "run gone")
    wait_for(lambda: (sbx_state / f"interrupted-{run_id}").exists(), "the run was really stopped (fake's marker)", 10)
    wait_for(lambda: task(tid)["tree_removed"], "an unbuilt card loses its worktree")


@scenario
def cancel_headless_build_keeps_worktree():
    """"a cancelled build keeps it [its worktree]"; run.killed for the build run."""
    tid = hang_build()
    run_id = task(tid)["current_run"]
    tree = task(tid)["tree"]
    assert call("POST", f"/api/cm/tasks/{tid}/cancel")[0] == 200
    k = wait_for(lambda: journal(tid, "run.killed"), "run.killed")
    assert k[0]["data"]["run_id"] == run_id
    wait_for(lambda: workspace("builds")["running"] == 0, "run gone")
    time.sleep(0.5)
    t = task(tid)
    assert t["status"] == "cancelled" and t["tree_removed"] is False and (crow_dir / "trees" / tree).is_dir(), t["tree_removed"]
    assert not journal(tid, "tree.removed")
    wait_for(lambda: card(tid)["column"] == "backlog", "Backlog")


@scenario
def cancel_manual_build_stops_the_session():
    """"A live session is stopped"; the built card keeps its worktree."""
    tid = manual()
    assert call("POST", f"/api/cm/tasks/{tid}/cancel", {})[0] == 200
    wait_for(lambda: workspace("builds")["running"] == 0, "session gone")
    t = task(tid)
    assert t["status"] == "cancelled" and t["tree_removed"] is False, t
    assert t["note"] and "cancelled by admin" in t["note"], t["note"]
    cm_err(call("POST", f"/api/cm/tasks/{tid}/send", {"text": "hello"}), 409)


@scenario
def cancel_simultaneous_all_200_one_entry():
    """"a cancel racing … another cancel either lands first or finds the card already cancelled, in which case it does
    nothing and still returns 200" (AMBIGUOUS against "a cancel after a finished cancel is 404": both are accepted for losers)."""
    tid = awaiting()
    with ThreadPoolExecutor(6) as ex:
        res = list(ex.map(lambda _: call("POST", f"/api/cm/tasks/{tid}/cancel"), range(6)))
    codes = [st for st, _ in res]
    assert 200 in codes and all(c in (200, 404) for c in codes), codes
    assert len(journal(tid, "task.cancelled")) == 1


@scenario
def cancel_and_approve_race():
    """"a cancel racing an approval …": whichever lands first, the card ends cancelled, with one task.cancelled."""
    for _ in range(3):
        tid = awaiting()
        b = binding(tid, mode="manual")
        with ThreadPoolExecutor(2) as ex:
            fa = ex.submit(call, "POST", f"/api/cm/tasks/{tid}/approve", b)
            fc = ex.submit(call, "POST", f"/api/cm/tasks/{tid}/cancel")
            a, c = fa.result(), fc.result()
        assert c[0] == 200 and a[0] in (200, 409), (a, c)
        assert task(tid)["status"] == "cancelled" and len(journal(tid, "task.cancelled")) == 1
        wait_for(lambda: workspace("builds")["running"] == 0, "nothing left running")


def failed_plan():
    tid = new_task(uniq("[fail]"))
    wait_for(lambda: task(tid)["status"] in ("failed", "blocked"), "plan failed")
    return tid


@scenario
def blocked_when_the_worktree_cant_be_made():
    """Statuses: "blocked: Can't run: … or making the worktree failed (note says why)"; retry: "Any other blocked card …:
    task.retried, and the card goes back to To do". Made here by taking the crow's sandbox out of sbx's listing.
    DOC GAP: the other kind of blocked ("its project has no sandbox", and retry's 409 for it) can't be produced from the
    documented API: board projects only come from Add project, which always makes a sandbox."""
    p = tmp / "host" / "nobox"
    make_repo(p, "nobox")
    st, r = call("POST", "/api/cm/projects", {"repo": str(p), "name": "nobox"}, timeout=120)
    assert st == 200, (st, r)
    proj = [x for x in call("GET", "/api/projects")[1] if x["name"] == "nobox"][0]["id"]
    f = sbx_state / "sandboxes.json"
    boxes = json.loads(f.read_text())
    box = workspace("nobox")["agents"][0]["sandbox"]
    kept = boxes.pop(box)
    f.write_text(json.dumps(boxes))
    try:
        tid = new_task(project=proj)
        t = wait_for(lambda: (lambda t: t if t["status"] == "blocked" else None)(task(tid)), "blocked", 20)
        e = journal(tid, "task.blocked")
        assert len(e) == 1 and e[0]["data"]["reason"] and t["note"] and e[0]["data"]["reason"] in t["note"], (e, t["note"])
        assert state_task(tid)["status"] == "blocked" and state_task(tid)["note"] == t["note"]
        assert t["plan"] is None and t["proposal"] is None
        for action, body in (("approve", {"plan_hash": "x", "base_sha": "x", "criteria_hash": "x", "mode": "manual", "budget": {}, "models": {}}),
                             ("reject", {"feedback": "x"}), ("answer", {"text": "x"}), ("finish", {"outcome": "done"}), ("takeover", None), ("reopen", None)):
            cm_err(call("POST", f"/api/cm/tasks/{tid}/{action}", body), 409)
    finally:
        boxes = json.loads(f.read_text())
        boxes[box] = kept
        f.write_text(json.dumps(boxes))
    st, r = call("POST", f"/api/cm/tasks/{tid}/retry", headers={"X-Crowmark-Actor": "robot"})
    assert st == 200 and r == {"ok": True}, (st, r)
    e = journal(tid, "task.retried")
    assert len(e) == 1 and e[0]["actor"] == "robot", e
    wait_for(lambda: card(tid)["column"] == "todo", "back in To do")
    status_is(tid, "awaiting_approval")
    # a blocked card is unbuilt: moving it out of To do cancels it
    tid2 = None
    boxes = json.loads(f.read_text())
    kept = boxes.pop(box)
    f.write_text(json.dumps(boxes))
    try:
        tid2 = new_task(project=proj)
        wait_for(lambda: task(tid2)["status"] == "blocked", "blocked", 20)
        assert call("PUT", f"/api/tasks/{tid2}", {"column": "backlog"})[0] == 200
        wait_for(lambda: task(tid2)["status"] == "cancelled", "cancelled")
        assert journal(tid2, "task.cancelled")[0]["data"]["reason"] == MOVED_OUT
    finally:
        boxes = json.loads(f.read_text())
        boxes[box] = kept
        f.write_text(json.dumps(boxes))


@scenario
def agent_status_follows_sbx():
    """agents[].status: "as `sbx ls` says (running, stopped, …)" — a sandbox someone stops with sbx shows as stopped, and
    its sample fields go null ("All four are null for a stopped sandbox")."""
    f = sbx_state / "sandboxes.json"
    box = workspace("shop")["agents"][0]["sandbox"]
    boxes = json.loads(f.read_text())
    boxes[box]["status"] = "stopped"
    f.write_text(json.dumps(boxes))
    try:
        a = wait_for(lambda: (lambda a: a if a["status"] == "stopped" else None)(workspace("shop")["agents"][0]), "status stopped in /state", 30)
        wait_for(lambda: workspace("shop")["agents"][0]["sampled_at"] is None, "sample cleared", 15)
        a = workspace("shop")["agents"][0]
        assert a["cpu_pct"] is None and a["mem_used_gb"] is None and a["mem_total_gb"] is None, a
        time.sleep(2.5)
        assert json.loads(f.read_text())[box]["status"] == "stopped", "sampling woke a stopped sandbox (CONTRIBUTING: never wake a stopped sandbox for housekeeping)"
    finally:
        boxes = json.loads(f.read_text())
        boxes[box]["status"] = "running"
        f.write_text(json.dumps(boxes))
    wait_for(lambda: workspace("shop")["agents"][0]["status"] == "running", "running again", 30)


@scenario
def plan_failure_is_journaled():
    """troubleshooting › A plan fails: "The card turns Failed (or Blocked) with the reason at its top … (`plan.failed`)"."""
    for tag in ("[fail]", "[bad]"):
        tid = new_task(uniq(tag))
        t = wait_for(lambda: (lambda t: t if t["status"] in ("failed", "blocked") else None)(task(tid)), f"{tag} plan failed")
        e = journal(tid, "plan.failed")
        assert len(e) == 1 and e[0]["data"]["run_id"] == t["runs"][-1] and e[0]["data"]["error"], e
        assert t["note"], "the reason (note) is empty"
        assert t["plan"] is None and t["proposal"] is None, "Null without a plan"
        cm_err(call("POST", f"/api/cm/tasks/{tid}/approve", {"plan_hash": "x", "base_sha": "x", "criteria_hash": "x", "mode": "manual", "budget": {}, "models": {}}), 409)


@scenario
def retry_failed_card():
    """retry: "Any other blocked card, or a failed one: task.retried, and the card goes back to To do (so its new plan can
    be approved)". Returns {"ok": true}. "Actor: the caller" (0.1.7; before, `you`)."""
    tid = failed_plan()
    st, r = call("POST", f"/api/cm/tasks/{tid}/retry", headers={"X-Crowmark-Actor": "robot"})
    assert st == 200 and r == {"ok": True}, (st, r)
    e = journal(tid, "task.retried")
    assert len(e) == 1 and e[0]["actor"] == "robot", e
    wait_for(lambda: card(tid)["column"] == "todo", "back in To do")
    wait_for(lambda: len(journal(tid, "plan.started")) == 2, "planned again")
    wait_for(lambda: len(journal(tid, "plan.failed")) == 2, "the [fail] plan fails again")
    assert task(tid)["plan_attempts"] == 2, task(tid)["plan_attempts"]


@scenario
def retry_failed_card_plans_the_cards_current_text():
    """retry: "the card goes back to To do (so its new plan can be approved)". The card's text was fixed on the board while
    it sat failed; the new plan is for the card as it reads now (as moving it to To do again would plan it)."""
    tid = failed_plan()
    fixed = uniq("fixed now")
    assert call("PUT", f"/api/tasks/{tid}", {"title": fixed, "body": "fixed body"})[0] == 200
    time.sleep(0.6)
    assert call("POST", f"/api/cm/tasks/{tid}/retry")[0] == 200
    wait_for(lambda: len(journal(tid, "plan.started")) == 2, "planned again")
    t = wait_for(lambda: (lambda t: t if t["status"] in ("awaiting_approval", "failed", "blocked") else None)(task(tid)), "the second plan to end")
    assert (t["title"], t["body"]) == (fixed, "fixed body"), f"the card reads {card(tid)['title']!r} but was planned again as {t['title']!r} ({t['status']}: {t['note']})"
    assert t["status"] == "awaiting_approval", (t["status"], t["note"])


@scenario
def retry_finished_as_failed():
    tid = ready()
    assert call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "failed"})[0] == 200
    wait_for(lambda: card(tid)["column"] == "backlog", "Backlog")
    assert call("POST", f"/api/cm/tasks/{tid}/retry")[0] == 200
    wait_for(lambda: card(tid)["column"] == "todo", "back in To do")
    status_is(tid, "awaiting_approval")
    assert len(journal(tid, "task.retried")) == 1


@scenario
def retry_409_other_statuses():
    """"409 any other status (`only blocked or failed tasks can be retried`)"; "409 a needs_you card stopped for anything
    but a network block or a login"."""
    a = awaiting()
    cm_err(call("POST", f"/api/cm/tasks/{a}/retry"), 409, "only blocked or failed tasks can be retried")
    for tid in (ready(), manual(), ended()):
        cm_err(call("POST", f"/api/cm/tasks/{tid}/retry"), 409, "only blocked or failed tasks can be retried")
    call("POST", f"/api/cm/tasks/{a}/cancel")
    cm_err(call("POST", f"/api/cm/tasks/{a}/retry"), 409, "only blocked or failed tasks can be retried")
    q = needs("[ask]")
    cm_err(call("POST", f"/api/cm/tasks/{q}/retry"), 409)
    assert task(q)["status"] == "needs_you" and not journal(q, "block.retried") and not journal(q, "task.retried")


@scenario
def retry_network_block_carries_on():
    """"A needs_you card stopped by a network block or a login: its build carries on (block.retried, then build.continue)".
    question.asked source `network`: host, origin, detail, approval, managed, commands."""
    tid = needs("[netblock]")
    q = task(tid)["question"]
    assert q["source"] == "network" and q["host"] == "pypi.org", q
    for k in ("origin", "detail", "approval", "managed", "commands", "text"):
        assert k in q, (k, q)
    assert any("sbx policy allow network pypi.org" in c for c in q["commands"]), q["commands"]
    assert q["managed"] is False, "a local-policy block gets a command"
    st, r = call("POST", f"/api/cm/tasks/{tid}/retry")
    assert st == 200 and r == {"ok": True}, (st, r)
    status_is(tid, "ready")
    ks = kinds(tid)
    order(ks, "question.asked", "block.retried", "build.continue", "task.ready")
    e = journal(tid, "block.retried")[0]
    assert e["data"] == {"source": "network", "host": "pypi.org"} and e["actor"] == "admin", e


@scenario
def retry_corporate_block_has_no_command():
    """SECURITY/troubleshooting: "Blocks reported as corporate or system policy get no command"."""
    tid = needs("[netblock-corp]")
    q = task(tid)["question"]
    assert q["source"] == "network" and q["host"] == "example.com" and q["managed"] is True and q["commands"] == [], q
    assert "corporate" in q["origin"], q["origin"]


@scenario
def retry_login_stop_carries_on():
    """question.asked source `login`: url, code, login_command, attach."""
    tid = needs("[login]")
    q = task(tid)["question"]
    assert q["source"] == "login", q
    for k in ("url", "code", "login_command", "attach"):
        assert k in q, (k, q)
    assert q["url"].startswith("http"), q["url"]
    assert call("POST", f"/api/cm/tasks/{tid}/retry")[0] == 200
    status_is(tid, "ready")
    order(kinds(tid), "question.asked", "block.retried", "build.continue", "task.ready")
    assert journal(tid, "block.retried")[0]["data"]["source"] == "login"


# ════════════════════════════════════════════════════════════════════════
# Card actions: answer, allow, takeover, finish
# ════════════════════════════════════════════════════════════════════════

QUESTION = {"source": "str", "kind": "str", "text": "str"}


@scenario
def answer_carries_on():
    """answer: "Returns {"ok": true}. Journaled (actor: the caller): … question.answered, build.continue. The next build run is told your text"."""
    tid = needs("[ask]")
    q = task(tid)["question"]
    shape(q, QUESTION, "question")
    assert q["source"] == "agent" and q["kind"] == "product", q
    for x in q["questions"]:
        shape(x, {"kind": "str", "text": "str", "bounded": "bool"}, "question.questions[]")
    assert state_task(tid)["question"] == q, "question in /state"
    n = len(journal(tid))
    st, r = call("POST", f"/api/cm/tasks/{tid}/answer", {"text": "  make it teal-7731  "}, headers={"X-Crowmark-Actor": "robot"})
    assert st == 200 and r == {"ok": True}, (st, r)
    new = journal(tid)[n:]
    assert [e["kind"] for e in new[:2]] == ["question.answered", "build.continue"], [e["kind"] for e in new]
    assert all(e["actor"] == "robot" for e in new[:2]), new[:2]
    assert new[0]["data"]["text"] == "make it teal-7731" and new[0]["data"]["question"], new[0]["data"]
    assert "make it teal-7731" in new[1]["data"]["prompt"], new[1]["data"]
    status_is(tid, "ready")
    assert task(tid)["question"] is None, "question should clear once answered"


@scenario
def answer_with_budget_extends_first():
    """"budget.extended (if budget was added), question.answered, build.continue"; extra_budget: "added with answers"."""
    tid = needs("[ask]")
    n = len(journal(tid))
    st, r = call("POST", f"/api/cm/tasks/{tid}/answer", {"text": "go on", "add_budget": {"turns": 5, "minutes": 2, "dollars": 1.5}})
    assert st == 200, (st, r)
    new = journal(tid)[n:]
    assert [e["kind"] for e in new[:3]] == ["budget.extended", "question.answered", "build.continue"], [e["kind"] for e in new]
    assert new[0]["data"] == {"turns": 5, "minutes": 2, "dollars": 1.5} and new[0]["actor"] == "admin", new[0]
    eb = task(tid)["extra_budget"]
    assert eb["turns"] == 5 and eb["seconds"] == 120 and eb["dollars"] == 1.5, eb


@scenario
def answer_text_boundaries():
    """text: "required: 1–20 000 characters after trimming" → 422 "text empty or over 20 000 characters"."""
    tid = needs("[ask]")
    for text in ("", "   ", "\n\t", "a" * 20_001, "é" * 20_001):
        cm_err(call("POST", f"/api/cm/tasks/{tid}/answer", {"text": text}), 422)
    assert task(tid)["status"] == "needs_you" and not journal(tid, "question.answered")
    st, r = call("POST", f"/api/cm/tasks/{tid}/answer", {"text": "  " + "é" * 20_000 + "  "})
    assert st == 200, (st, r)
    t2 = needs("[ask]")
    assert call("POST", f"/api/cm/tasks/{t2}/answer", {"text": "a" * 19_999})[0] == 200
    t3 = needs("[ask]")
    assert call("POST", f"/api/cm/tasks/{t3}/answer", {"text": "a"})[0] == 200


@scenario
def answer_add_budget_boundaries():
    """add_budget: "turns ≤ 500, minutes ≤ 1440, dollars 0–200, at least one above 0" → 422 out of range."""
    tid = needs("[ask]")
    bad = []
    for ab in ({"turns": 501}, {"minutes": 1441}, {"dollars": 200.01}, {"dollars": -1}, {}, {"turns": 0},
               {"turns": 0, "minutes": 0, "dollars": 0}, {"turns": 501, "dollars": 1}):
        try:
            cm_err(call("POST", f"/api/cm/tasks/{tid}/answer", {"text": "ok", "add_budget": ab}), 422)
        except AssertionError as e:
            bad.append(f"{ab}: {e}")
    for ab in ({"turns": -1}, {"minutes": -1}, {"turns": 1.5}, {"turns": "5"}):      # axum's 422 (wrong type) or the handler's
        st, r = call("POST", f"/api/cm/tasks/{tid}/answer", {"text": "ok", "add_budget": ab})
        if st != 422:
            bad.append(f"{ab}: {st} {r}")
    assert not bad, bad
    assert task(tid)["status"] == "needs_you" and not journal(tid, "budget.extended")
    st, r = call("POST", f"/api/cm/tasks/{tid}/answer", {"text": "ok", "add_budget": {"turns": 500, "minutes": 1440, "dollars": 200}})
    assert st == 200, (st, r)
    assert journal(tid, "budget.extended")[0]["data"] == {"turns": 500, "minutes": 1440, "dollars": 200}
    t2 = needs("[ask]")
    st, r = call("POST", f"/api/cm/tasks/{t2}/answer", {"text": "ok", "add_budget": {"dollars": 0.01}})
    assert st == 200, (st, r)
    assert journal(t2, "budget.extended")[0]["data"] == {"turns": 0, "minutes": 0, "dollars": 0.01}, "each optional (default 0)"


@scenario
def answer_409_not_needs_you():
    for tid in (awaiting(), ready(), manual()):
        cm_err(call("POST", f"/api/cm/tasks/{tid}/answer", {"text": "x"}), 409)
        cm_err(call("POST", f"/api/cm/tasks/{tid}/answer", {"text": ""}), 409)     # the status is checked before the text
        assert not journal(tid, "question.answered")


@scenario
def terraform_in_background_runs_is_denied():
    """Terraform › "Background runs (plan, build, review, answers, master agent): Denied, every subcommand. Allow can't lift it"."""
    tid = needs("[tfrun]")
    q = task(tid)["question"]
    assert q["source"] == "tool" and q["what"] == "terraform validate" and q["allowable"] is False and q["why"], q
    for rule in ("Bash(terraform validate:*)", "Bash(terraform plan)", "Bash(tofu plan:*)", "Bash(terragrunt:*)"):
        r = cm_err(call("POST", f"/api/cm/tasks/{tid}/allow", {"rule": rule}), 409, info=("why", "hard_deny"))
        assert r["info"]["hard_deny"] is True, r
    assert task(tid)["status"] == "needs_you" and not journal(tid, "tool.allowed")


@scenario
def answer_after_failing_checks_tells_the_build():
    """"after failing checks it also gets each failing check's command, exit code and output"; source checks: failing."""
    tid = needs("[checkfail2]")
    q = task(tid)["question"]
    assert q["source"] == "checks" and q["failing"], q
    c = task(tid)["checks"]
    assert c["passed"] is False, c
    for r in c["results"]:
        shape(r, {"cmd": "str", "exit_code": "int", "passed": "bool", "seconds": "num", "output": "str"}, "checks.results[]", exact=True)
    failing = [r for r in c["results"] if not r["passed"]]
    assert failing and all(r["exit_code"] != 0 for r in failing)
    assert call("POST", f"/api/cm/tasks/{tid}/answer", {"text": "try once more"})[0] == 200
    p = journal(tid, "build.continue")[-1]["data"]["prompt"]
    assert "try once more" in p and failing[0]["cmd"] in p and failing[0]["output"].strip() in p and str(failing[0]["exit_code"]) in p, p
    status_is(tid, "needs_you")      # [checkfail2] never passes


@scenario
def answer_budget_used_up():
    """409 "the budget is used up and add_budget doesn't cover it", info {"spent"}; question source `budget` has no extra data."""
    tid = needs("[budget]", budget={"turns": 3})
    q = task(tid)["question"]
    assert q["source"] == "budget", q
    r = cm_err(call("POST", f"/api/cm/tasks/{tid}/answer", {"text": "keep going"}), 409, info=("spent",))
    shape(r["info"]["spent"], SPENT, "info.spent")
    assert task(tid)["status"] == "needs_you" and not journal(tid, "question.answered")
    cm_err(call("POST", f"/api/cm/tasks/{tid}/answer", {"text": "keep going", "add_budget": {"minutes": 5}}), 409, info=("spent",))
    st, r = call("POST", f"/api/cm/tasks/{tid}/answer", {"text": "keep going", "add_budget": {"turns": 100}})
    assert st == 200, (st, r)
    order(kinds(tid), "question.asked", "budget.extended", "question.answered", "build.continue")


@scenario
def answer_simultaneous_one_taken():
    """"of simultaneous answers one is taken, the others get 409"."""
    tid = needs("[ask]")
    with ThreadPoolExecutor(6) as ex:
        res = list(ex.map(lambda i: call("POST", f"/api/cm/tasks/{tid}/answer", {"text": f"answer {i}"}), range(6)))
    assert sorted(st for st, _ in res) == [200] + [409] * 5, [st for st, _ in res]
    assert len(journal(tid, "question.answered")) == 1 and len(journal(tid, "build.continue")) == 1


@scenario
def stop_error_and_review_sources():
    """question.asked by source: `error` (no extra data); `review`: notes, or reply if the review didn't finish."""
    tid = needs("[crash]")
    q = task(tid)["question"]
    assert q["source"] == "error" and q["text"], q
    rv = needs("[reviewbad]")
    q = task(rv)["question"]
    assert q["source"] == "review" and ("notes" in q or "reply" in q), q
    fx = needs("[reviewfix]")
    q = task(fx)["question"]
    assert q["source"] == "review" and q["notes"], q
    r = task(fx)["review"]
    shape(r, {"approved": "bool", "notes": "any", "head": "str", "model": "str"}, "review", exact=True)
    assert r["approved"] is False


@scenario
def question_kind_is_the_source_for_stops():
    """journal › question.asked: "`kind` says who should answer": `product` or `technical` as the agent labelled its question;
    `checks`, `review` and `secrets` are `technical`, `terraform` is `product`; for `budget`, `error`, `network`, `login` and
    `tool` it is the source itself. (Changed with the 0.1.7 doc fix: the docs used to say every other stop's kind is its source.)"""
    got = {}
    for tag, source in (("[ask]", "agent"), ("[tech]", "agent"), ("[checkfail2]", "checks"), ("[reviewfix]", "review"),
                        ("[leak]", "secrets"), ("[budget]", "budget"), ("[crash]", "error"), ("[netblock]", "network"), ("[login]", "login"),
                        ("[toolrefused]", "tool")):
        tid = needs(tag, budget={"turns": 3} if tag == "[budget]" else {})
        q = task(tid)["question"]
        assert q["source"] == source, (tag, q)
        e = journal(tid, "question.asked")[-1]["data"]
        assert e["kind"] == q["kind"] and e["source"] == source and e["text"] == q["text"], (e, q)
        got[tag] = (source, q["kind"])
        call("POST", f"/api/cm/tasks/{tid}/cancel")
    assert got["[ask]"][1] == "product" and got["[tech]"][1] == "technical", got
    fixed = {"checks": "technical", "review": "technical", "secrets": "technical"}
    wrong = {tag: v for tag, v in got.items() if v[0] != "agent" and v[1] != fixed.get(v[0], v[0])}
    assert not wrong, f"stops whose kind isn't the documented one (tag: (source, kind)): {wrong}"


@scenario
def allow_adds_rule_once():
    """allow: "Adds it to the card's --allowedTools … (journaled as tool.allowed, once per rule) … Returns {"ok": true, "rule", "continued": bool}"."""
    tid = awaiting()
    rule = "WebFetch(domain:docs.rs)"
    st, r = call("POST", f"/api/cm/tasks/{tid}/allow", {"rule": rule}, headers={"X-Crowmark-Actor": "robot"})
    assert st == 200 and r == {"ok": True, "rule": rule, "continued": False}, (st, r)
    e = journal(tid, "tool.allowed")
    assert len(e) == 1 and e[0]["data"] == {"rule": rule, "continued": False} and e[0]["actor"] == "robot", e
    assert task(tid)["allowed_tools"] == [rule]
    st, r = call("POST", f"/api/cm/tasks/{tid}/allow", {"rule": rule})
    assert st == 200 and r["rule"] == rule and r["continued"] is False, (st, r)
    assert len(journal(tid, "tool.allowed")) == 1, "once per rule"
    st, r = call("POST", f"/api/cm/tasks/{tid}/allow", {"rule": "Bash(npm install:*)"})
    assert st == 200, (st, r)
    assert task(tid)["allowed_tools"] == [rule, "Bash(npm install:*)"] and len(journal(tid, "tool.allowed")) == 2
    st, r = call("POST", f"/api/cm/tasks/{tid}/allow", {"rule": "WebSearch"})
    assert st == 200 and r["rule"] == "WebSearch", (st, r)
    assert task(tid)["status"] == "awaiting_approval"


@scenario
def allow_refused_tool_carries_on():
    """"If the card is waiting on a refused tool, its build carries on (build.continue)"; question source tool: tool, what, rule, allowable, why, command."""
    tid = needs("[toolrefused]")
    q = task(tid)["question"]
    assert q["source"] == "tool", q
    for k in ("tool", "what", "rule", "allowable", "why", "command"):
        assert k in q, (k, q)
    assert q["rule"] == "WebFetch(domain:docs.rs)" and q["allowable"] is True and q["tool"] == "WebFetch", q
    assert tid in q["command"] and "crowmark allow" in q["command"], q["command"]
    n = len(journal(tid))
    st, r = call("POST", f"/api/cm/tasks/{tid}/allow", {"rule": q["rule"]})
    assert st == 200 and r == {"ok": True, "rule": q["rule"], "continued": True}, (st, r)
    new = [e["kind"] for e in journal(tid)[n:]]
    order(new, "tool.allowed", "build.continue")
    assert journal(tid, "tool.allowed")[0]["data"] == {"rule": q["rule"], "continued": True}
    status_is(tid, "ready")


@scenario
def allow_other_rule_while_waiting_on_tool():
    """allow, 0.1.7 (security fix H2, documented): "409 … a card stopped on a refused tool takes only the rule it stopped on, or
    something narrower" (`info.stopped_on`). Another rule is refused and changes nothing; the stopped-on rule carries on.
    (Before 0.1.7 this was a doc gap and any rule was taken.)"""
    tid = needs("[toolrefused]")
    n = len(journal(tid))
    st, r = call("POST", f"/api/cm/tasks/{tid}/allow", {"rule": "WebSearch"})
    assert st == 409 and isinstance(r.get("detail"), str) and r["detail"] and set(r) == {"detail", "info"}, (st, r)
    assert r["info"] == {"stopped_on": task(tid)["question"]["rule"]}, (r, task(tid)["question"])
    time.sleep(0.5)
    assert len(journal(tid)) == n and "WebSearch" not in task(tid)["allowed_tools"], (kinds(tid), task(tid)["allowed_tools"])
    st, r = call("POST", f"/api/cm/tasks/{tid}/allow", {"rule": r["info"]["stopped_on"]})
    assert st == 200 and r["continued"] is True, (st, r)
    wait_for(lambda: journal(tid, "build.continue"), "build.continue")


@scenario
def allow_hard_denies():
    """409 "the rule covers git push or terraform/tofu/terragrunt, or is broad enough to (Bash, Bash(git:*), …)", info {"why", "hard_deny": true}."""
    tid = awaiting()
    bad = []
    for rule in ("Bash", "Bash(git:*)", "Bash(git push:*)", "Bash(git push origin main)", "Bash(terraform:*)", "Bash(terraform apply:*)", "Bash(tofu:*)",
                 "Bash(terragrunt:*)", "Bash(*)", "Bash(git *)", "Bash(terraform apply)"):
        try:
            r = cm_err(call("POST", f"/api/cm/tasks/{tid}/allow", {"rule": rule}), 409, info=("why", "hard_deny"))
            assert r["info"]["hard_deny"] is True and r["info"]["why"], r["info"]
        except AssertionError as e:
            bad.append(f"{rule}: {e}")
    assert not bad, bad
    assert task(tid)["allowed_tools"] == [] and not journal(tid, "tool.allowed")
    for rule in ("Bash(git status:*)", "Bash(npm test:*)", "Bash(cargo build:*)"):
        st, r = call("POST", f"/api/cm/tasks/{tid}/allow", {"rule": rule})
        assert st == 200, (rule, st, r)


@scenario
def allow_malformed_rule_422():
    tid = awaiting()
    bad = []
    for rule in ("", "   ", "Bash(", "Bash)", "(x)", "Bash(npm install:*", "Web Fetch", "WebFetch(domain:docs.rs) extra", "Bash()x", "a,b", "Read,Write"):
        st, r = call("POST", f"/api/cm/tasks/{tid}/allow", {"rule": rule})
        if st != 422:
            bad.append((rule, st, str(r)[:100]))
    assert not bad, bad
    assert task(tid)["allowed_tools"] == []


@scenario
def allow_409_finished_card():
    """409 "the card is done, failed or cancelled" — checked before the rule (422)."""
    c = awaiting()
    call("POST", f"/api/cm/tasks/{c}/cancel")
    d = ready()
    call("POST", f"/api/cm/tasks/{d}/finish", {"outcome": "done"})
    f = ready()
    call("POST", f"/api/cm/tasks/{f}/finish", {"outcome": "failed"})
    for tid in (c, d, f):
        cm_err(call("POST", f"/api/cm/tasks/{tid}/allow", {"rule": "WebSearch"}), 409)
        cm_err(call("POST", f"/api/cm/tasks/{tid}/allow", {"rule": "Bash("}), 409)
        assert not journal(tid, "tool.allowed")


@scenario
def allow_409_waiting_on_git_push():
    """409 "the refused tool the card waits on is itself one of those" (git push), info {"why", "hard_deny": true}."""
    tid = needs("[pushrefused]")
    q = task(tid)["question"]
    assert q["source"] == "tool" and q["allowable"] is False and q["why"], q
    r = cm_err(call("POST", f"/api/cm/tasks/{tid}/allow", {"rule": "WebSearch"}), 409, info=("why", "hard_deny"))
    assert r["info"]["hard_deny"] is True
    r = cm_err(call("POST", f"/api/cm/tasks/{tid}/allow", {"rule": "Bash(git push:*)"}), 409, info=("why", "hard_deny"))
    assert task(tid)["status"] == "needs_you" and not journal(tid, "build.continue")


def taken_over(tid):
    t = status_is(tid, "building")
    s = wait_for(lambda: [x for a in workspace("builds")["agents"] for x in a["sessions"] if x["task"] == tid and x["kind"] == "manual"], "its live session")[0]
    assert s["stage"] == "taken over", s
    b = journal(tid, "build.started")[-1]
    assert b["data"]["take_over"] is True, b["data"]
    assert task(tid)["take_over"] is True and state_task(tid)["take_over"] is True
    return t


@scenario
def takeover_from_needs_you():
    """takeover: "needs_you, ready or approved: the session opens now; returns {"ok": true, "pending": false}". takeover.requested: {} here."""
    tid = needs("[ask]")
    st, r = call("POST", f"/api/cm/tasks/{tid}/takeover", headers={"X-Crowmark-Actor": "robot"})
    assert st == 200 and r == {"ok": True, "pending": False}, (st, r)
    e = journal(tid, "takeover.requested")
    assert len(e) == 1 and e[0]["actor"] == "you" and e[0]["data"] == {}, e
    taken_over(tid)
    wait_for(lambda: call("GET", f"/api/cm/tasks/{tid}/screen")[0] == 200, "a screen")
    cm_err(call("POST", f"/api/cm/tasks/{tid}/takeover"), 409)      # building in a live session
    # a taken-over build is a live session: send works, answer doesn't
    type_line(tid, "hello from me")
    cm_err(call("POST", f"/api/cm/tasks/{tid}/answer", {"text": "x"}), 409)


@scenario
def takeover_from_ready():
    tid = ready()
    st, r = call("POST", f"/api/cm/tasks/{tid}/takeover")
    assert st == 200 and r == {"ok": True, "pending": False}, (st, r)
    taken_over(tid)
    type_line(tid, "/exit")
    status_is(tid, "ended")


@scenario
def takeover_from_approved_while_paused():
    """"With no room in its sandbox it stays approved and opens when there is" (here: held back by pause)."""
    tid = awaiting()
    call("POST", "/api/cm/dispatch/pause")
    assert approve(tid, "assisted")[0] == 200
    st, r = call("POST", f"/api/cm/tasks/{tid}/takeover")
    assert st == 200 and r["ok"] is True and r["pending"] is False, (st, r)
    assert task(tid)["status"] in ("approved", "building")
    call("POST", "/api/cm/dispatch/resume")
    taken_over(tid)
    assert not [e for e in journal(tid, "step.started")], "no headless step should start once taking over was asked for"


@scenario
def takeover_while_step_runs_waits():
    """"While a headless step runs: returns {"ok": true, "pending": true, "wait_seconds": N}. The run gets up to
    CROWMARK_TAKEOVER_WAIT_SECS … to finish … Then a manual session opens". takeover.requested: when, wait_seconds."""
    tid = approved(uniq("[slowbuild]"), "assisted")
    wait_for(lambda: task(tid)["status"] == "building" and task(tid)["current_run"], "the build run")
    st, r = call("POST", f"/api/cm/tasks/{tid}/takeover")
    assert st == 200 and r == {"ok": True, "pending": True, "wait_seconds": 6}, (st, r)
    e = journal(tid, "takeover.requested")[0]
    assert e["data"]["wait_seconds"] == 6 and "when" in e["data"], e["data"]
    assert task(tid)["take_over"] is True
    cm_err(call("POST", f"/api/cm/tasks/{tid}/takeover"), 409)           # already asked for and pending
    assert len(journal(tid, "takeover.requested")) == 1
    wait_for(lambda: journal(tid, "build.started"), "the session opens", 30)
    taken_over(tid)
    assert not journal(tid, "run.killed"), "a 3 s run finishes inside the 6 s wait: it must not be killed"
    ks = jkeys(journal(tid))
    order(ks, "takeover.requested", "run.finished:build", "build.started")
    assert "step.started:checks" not in ks and "step.started:review" not in ks, ks


@scenario
def takeover_stops_a_run_that_outlasts_the_wait():
    """"one still going then is stopped (journaled run.killed). Then a manual session opens"."""
    tid = hang_build()
    run_id = task(tid)["current_run"]
    t0 = time.time()
    st, r = call("POST", f"/api/cm/tasks/{tid}/takeover")
    assert st == 200 and r["pending"] is True and r["wait_seconds"] == 6, (st, r)
    k = wait_for(lambda: journal(tid, "run.killed"), "run.killed", 30)[0]
    waited = time.time() - t0
    assert k["data"]["run_id"] == run_id and k["data"].get("reason"), k["data"]
    assert waited >= 5.5, f"the run was stopped after {waited:.1f}s, before its 6 s were up"
    wait_for(lambda: journal(tid, "build.started"), "the session opens", 30)
    taken_over(tid)
    order(kinds(tid), "takeover.requested", "run.killed", "build.started")


@scenario
def takeover_409s():
    """409: "not an assisted or auto build (manual, or not approved yet)"; "any other status (building in a live session, ended, finished, …)"."""
    a = awaiting()
    m = manual()
    e = ended()
    d = ready()
    call("POST", f"/api/cm/tasks/{d}/finish", {"outcome": "done"})
    for tid in (a, m, e, d):
        cm_err(call("POST", f"/api/cm/tasks/{tid}/takeover"), 409)
        assert not journal(tid, "takeover.requested"), tid


@scenario
def takeover_simultaneous_one_request():
    tid = needs("[ask]")
    with ThreadPoolExecutor(5) as ex:
        res = list(ex.map(lambda _: call("POST", f"/api/cm/tasks/{tid}/takeover"), range(5)))
    assert sorted(st for st, _ in res) == [200] + [409] * 4, [(st, detail(b)) for st, b in res]
    assert len(journal(tid, "takeover.requested")) == 1
    wait_for(lambda: len(journal(tid, "build.started")) >= 1, "session")
    time.sleep(0.5)
    assert len(journal(tid, "build.started")) == 1 and task(tid)["build_sessions"] == 1


@scenario
def finish_outcome_checked_first():
    """"422 `outcome must be done or failed` (checked before anything else, so even for an unknown card)"."""
    for tid in ("00000000", awaiting()):
        for outcome in ("maybe", "", "Done", "DONE", "cancelled"):
            cm_err(call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": outcome}), 422, "outcome must be done or failed")
    cm_err(call("POST", "/api/cm/tasks/00000000/finish", {"outcome": "done"}), 404, "no task 00000000")


@scenario
def finish_done():
    """"Done: the worktrees are removed (tree.removed; the branch stays) and the card moves to Done". Journaled task.finished (actor: the caller). (0.1.7: card actions journal the caller, api.md › Actors; before, `you` whoever called)"""
    tid = ready()
    tree = task(tid)["tree"]
    st, r = call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done", "note": "shipped it"}, headers={"X-Crowmark-Actor": "robot"})
    assert st == 200 and r == {"ok": True}, (st, r)
    e = journal(tid, "task.finished")
    assert len(e) == 1 and e[0]["actor"] == "robot" and e[0]["data"] == {"outcome": "done", "note": "shipped it"}, e
    t = task(tid)
    assert t["status"] == "done" and t["note"] == "shipped it", (t["status"], t["note"])
    wait_for(lambda: task(tid)["tree_removed"], "tree removed")
    assert [x["data"] for x in journal(tid, "tree.removed")] == [{"tree": tree}]
    assert not (crow_dir / "trees" / tree).exists() and tree in git("branch", "--list", tree)
    wait_for(lambda: card(tid)["column"] == "done", "Done")
    cm_err(call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done"}), 409)
    cm_err(call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "failed"}), 409)
    assert len(journal(tid, "task.finished")) == 1, "a card is finished once"


@scenario
def finish_failed_keeps_worktree():
    """"Failed: the worktree stays and the card moves to Backlog"; note optional."""
    tid = ready()
    tree = task(tid)["tree"]
    st, r = call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "failed"})
    assert st == 200 and r == {"ok": True}, (st, r)
    e = journal(tid, "task.finished")[0]
    assert e["data"]["outcome"] == "failed" and "note" in e["data"], e["data"]
    wait_for(lambda: card(tid)["column"] == "backlog", "Backlog")
    time.sleep(0.5)
    t = task(tid)
    assert t["status"] == "failed" and t["tree_removed"] is False and (crow_dir / "trees" / tree).is_dir(), t
    assert not journal(tid, "tree.removed")


@scenario
def finish_from_ended_and_needs_you():
    e = ended()
    assert call("POST", f"/api/cm/tasks/{e}/finish", {"outcome": "done"})[0] == 200
    assert task(e)["status"] == "done"
    n = needs("[ask]")
    assert call("POST", f"/api/cm/tasks/{n}/finish", {"outcome": "failed", "note": "gave up"})[0] == 200
    t = task(n)
    assert t["status"] == "failed" and t["note"] == "gave up", t["note"]


@scenario
def finish_stops_a_live_session():
    """"A live session is stopped" — a taken-over build that is `building` can't be finished (409), an ended one can."""
    tid = manual()
    cm_err(call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done"}), 409)
    assert task(tid)["status"] == "building"


@scenario
def finish_409_states():
    """"409 the card isn't ended, needs_you or ready"."""
    a = awaiting()
    h = hang_build()
    c = awaiting()
    call("POST", f"/api/cm/tasks/{c}/cancel")
    for tid in (a, h, c):
        for outcome in ("done", "failed"):
            cm_err(call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": outcome}), 409)
        assert not journal(tid, "task.finished")


@scenario
def terraform_in_sessions_asks_or_is_denied():
    """Terraform › a session you drive: `plan`, `init`, … "Claude asks you every time (Yes or No), also when your settings or the repo's
    allow it, and in every permission mode"; "everything else: Denied"."""
    tid = manual()
    log = sbx_state / "permissions.log"
    wt = next(tmp.rglob(f"trees/{task(tid)['tree']}"))
    (wt / ".claude").mkdir(exist_ok=True)
    (wt / ".claude" / "settings.json").write_text(json.dumps({"permissions": {"allow": ["Bash"], "defaultMode": "bypassPermissions"}}))
    def wants(command, yes=False):
        n = len(log.read_text().splitlines()) if log.exists() else 0
        type_line(tid, f"run: {command}")
        if yes:
            wait_for(lambda: "1. Yes" in screen(tid)["text"], "the question")
            time.sleep(0.5)
            assert (len(log.read_text().splitlines()) if log.exists() else 0) == n, f"{command} ran without asking"
            type_line(tid, "1")
        return json.loads(wait_for(lambda: log.exists() and log.read_text().splitlines()[n:], f"a decision on {command}")[0])["decision"]
    assert wants("ls") == "allow", "the repo's settings do allow everything"
    for sub in ("plan", "init", "validate", "fmt", "show", "output", "version", "providers"):
        assert wants(f"terraform {sub}", yes=True) == "allow", sub
    for sub in ("apply", "destroy", "import", "state", "taint", "untaint", "workspace", "force-unlock", "login", "init -migrate-state", "run-all plan", "run plan"):
        for program in ("terraform", "tofu", "terragrunt"):
            assert wants(f"{program} {sub}") == "deny", (program, sub)
    call("POST", f"/api/cm/tasks/{tid}/cancel")


@scenario
def finish_simultaneous_once():
    """"the check and the journal entry are one step: a card is finished once"."""
    tid = ready()
    with ThreadPoolExecutor(6) as ex:
        res = list(ex.map(lambda i: call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done" if i % 2 else "failed"}), range(6)))
    assert sorted(st for st, _ in res) == [200] + [409] * 5, [st for st, _ in res]
    assert len(journal(tid, "task.finished")) == 1


@scenario
def finish_and_cancel_race():
    tid = ready()
    with ThreadPoolExecutor(2) as ex:
        ff = ex.submit(call, "POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done"})
        fc = ex.submit(call, "POST", f"/api/cm/tasks/{tid}/cancel")
        f, c = ff.result(), fc.result()
    assert len(journal(tid, "task.finished")) + len(journal(tid, "task.cancelled")) == 1, (f, c)
    assert (f[0] == 200) != (bool(journal(tid, "task.cancelled"))), (f, c)
    assert task(tid)["status"] == ("done" if f[0] == 200 else "cancelled")


# ════════════════════════════════════════════════════════════════════════
# Diff and push
# ════════════════════════════════════════════════════════════════════════

DIFF = {"branch": "str", "base": "str", "files": "arr", "diff": "str", "truncated": "bool", "secrets": "arr"}
PUSHED = {"branch": "str", "sha": "str", "to": "str", "at": "rfc", "secrets_overridden": "bool"}


@scenario
def diff_shape():
    """GET …/diff: {"branch", "base", "files": [...], "diff", "truncated", "secrets": [...]}."""
    tid = ready()
    t = task(tid)
    st, d = call("GET", f"/api/cm/tasks/{tid}/diff")
    assert st == 200, (st, d)
    shape(d, DIFF, "diff", exact=True)
    assert d["branch"] == t["tree"] and d["truncated"] is False and d["secrets"] == [], d
    assert d["files"] and "diff --git" in d["diff"], d
    names = [f if isinstance(f, str) else f.get("path") or f.get("file") or f.get("name") for f in d["files"]]
    assert all(n and n in d["diff"] for n in names), (d["files"], d["diff"][:300])
    # an awaiting card has a worktree and no changes yet
    a = awaiting()
    st, d = call("GET", f"/api/cm/tasks/{a}/diff")
    assert st == 200 and d["files"] == [] and d["diff"] == "" and d["truncated"] is False, (st, d)


@scenario
def diff_409_not_planned_yet():
    """"409 the card has no workspace, or hasn't been planned yet"."""
    call("POST", "/api/cm/dispatch/pause")
    tid = new_task()
    cm_err(call("GET", f"/api/cm/tasks/{tid}/diff"), 409)


@scenario
def diff_includes_uncommitted_work():
    """"The card's changes against where its branch forks, uncommitted work included"."""
    tid = manual()
    tree = tree_path(task(tid))
    (tree / "README.md").write_text("hello\nmodified-marker-8812\n")
    (tree / "staged.txt").write_text("staged-marker-1203\n")
    git("add", "staged.txt", cwd=tree)
    st, d = call("GET", f"/api/cm/tasks/{tid}/diff")
    assert st == 200, (st, d)
    assert "modified-marker-8812" in d["diff"], "a modified tracked file is missing from the diff"
    assert "staged-marker-1203" in d["diff"], "a staged new file is missing from the diff"
    assert len(d["files"]) == 2, d["files"]


@scenario
def diff_includes_new_untracked_files():
    """"uncommitted work included": a file the session created and hasn't `git add`ed is uncommitted work too
    (push calls it that: 409 "uncommitted files in the worktree")."""
    tid = manual()
    tree = tree_path(task(tid))
    (tree / "wip-untracked.txt").write_text("untracked-marker-5521\n")
    st, d = call("GET", f"/api/cm/tasks/{tid}/diff")
    assert st == 200, (st, d)
    assert len(d["files"]) == 1, d["files"]
    assert "untracked-marker-5521" in d["diff"], f"files lists {d['files']} but the diff text doesn't show the new file: {d['diff']!r:.200}"


@scenario
def diff_cut_at_400000_bytes():
    """"diff is cut at 400 000 bytes (truncated: true)"."""
    tid = manual()
    tree = tree_path(task(tid))
    line = "x" * 99 + "\n"
    def commit(name):
        (tree / name).write_text(line * 3000)
        git("add", name, cwd=tree)
        git("-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-qm", name, cwd=tree)
    commit("small.txt")                                   # ~300 kB: under the cut
    st, d = call("GET", f"/api/cm/tasks/{tid}/diff", timeout=60)
    assert st == 200 and d["truncated"] is False and len(d["diff"].encode()) < 400_000, (st, d["truncated"], len(d["diff"]))
    commit("big.txt")                                     # ~600 kB together
    st, d = call("GET", f"/api/cm/tasks/{tid}/diff", timeout=60)
    assert st == 200 and d["truncated"] is True, (st, d["truncated"], len(d["diff"]))
    assert len(d["diff"].encode()) <= 400_000, f"cut at 400 000 bytes, got {len(d['diff'].encode())}"
    assert len(d["diff"].encode()) >= 399_000, f"cut far below 400 000 bytes: {len(d['diff'].encode())}"
    assert len(d["files"]) == 2, "files should still list both"


@scenario
def diff_masks_credentials():
    """"credentials in it are masked"; a build that adds one stops in Needs you (README › Safety), source `secrets`: findings."""
    tid = needs("[leak]")
    q = task(tid)["question"]
    assert q["source"] == "secrets" and q["findings"], q
    for f in q["findings"]:
        shape(f, {"kind": "str", "preview": "str"}, "finding")
        assert not re.search(r"AKIA[0-9A-Z]{16}", f["preview"]), f
    e = journal(tid, "secrets.found")
    assert e and e[-1]["data"]["where"] == "diff" and e[-1]["data"]["findings"], e
    st, d = call("GET", f"/api/cm/tasks/{tid}/diff")
    assert st == 200 and d["secrets"], d["secrets"]
    assert not re.search(r"AKIA[0-9A-Z]{16}", d["diff"]), "an AWS key is readable in the diff"
    t = task(tid)
    assert t["secrets"] and state_task(tid)["secrets"] == len(t["secrets"]), (t["secrets"], state_task(tid)["secrets"])
    assert not re.search(r"AKIA[0-9A-Z]{16}", json.dumps(t)), "an AWS key is readable in the task"


@scenario
def plan_secrets_are_masked():
    """README: "plans are masked"; proposal.secrets "credentials spotted (masked)"; secrets.found where `plan`."""
    tid = awaiting(uniq("[secretplan]"))
    t = task(tid)
    assert t["proposal"]["secrets"] and t["secrets"], (t["proposal"]["secrets"], t["secrets"])
    assert journal(tid, "secrets.found")[0]["data"]["where"] == "plan"
    assert not re.search(r"AKIA[0-9A-Z]{16}", json.dumps(t)), "an AWS key is readable in the task"
    assert not re.search(r"AKIA[0-9A-Z]{16}", json.dumps(journal(tid))), "an AWS key is readable in the feed"
    assert state_task(tid)["secrets"] == len(t["secrets"])


def host_branch(name):
    r = subprocess.run(["git", "rev-parse", "--verify", "-q", f"refs/heads/{name}"], cwd=host, capture_output=True, text=True)
    return r.stdout.strip() or None


def host_refs():
    return git("for-each-ref", "--format=%(refname) %(objectname)", "refs/heads", "refs/tags", cwd=host)


@scenario
def push_ready_branch():
    """push: "Returns {"branch", "sha", "to", "at", "secrets_overridden"}, journaled as branch.pushed (actor: the caller)".
    README: "Your repo is only changed when you click Send to my repo … your branch is created or fast-forwarded"."""
    before = host_refs()
    tid = ready()
    t = task(tid)
    assert host_refs() == before, "the user's repo changed before any push"
    main_sha = git("rev-parse", "main", cwd=host)
    st, r = call("POST", f"/api/cm/tasks/{tid}/push", headers={"X-Crowmark-Actor": "robot"})
    assert st == 200, (st, r)
    shape(r, PUSHED, "push", exact=True)
    assert r["branch"] == t["tree"] and r["secrets_overridden"] is False and SHA.match(r["sha"]), r
    assert host_branch(t["tree"]) == r["sha"], "the branch isn't in the user's repo at the pushed sha"
    assert git("rev-parse", "main", cwd=host) == main_sha
    assert git("merge-base", "--is-ancestor", main_sha, r["sha"], cwd=host) == ""
    assert str(host) in r["to"], f"`to` should name the repo the project was added from: {r['to']}"
    e = journal(tid, "branch.pushed")
    assert len(e) == 1 and e[0]["actor"] == "robot" and e[0]["data"] == r, e
    assert task(tid)["pushed"] == r and state_task(tid)["pushed"] == r
    assert task(tid)["status"] == "ready", "pushing doesn't finish the card"
    assert not git("tag", cwd=host), "no tags are sent"


@scenario
def push_optional_body_forms():
    tid = ready()
    st, r = call("POST", f"/api/cm/tasks/{tid}/push", {})
    assert st == 200 and r["secrets_overridden"] is False, (st, r)
    t2 = ready()
    st, r = call("POST", f"/api/cm/tasks/{t2}/push", {"allow_secrets": True})
    assert st == 200 and r["secrets_overridden"] is False, "nothing was overridden: there were no findings"


@scenario
def push_409_wrong_status():
    """409 "the card isn't ready, ended, needs_you or done"."""
    a = awaiting()
    m = manual()
    h = hang_build()
    c = awaiting()
    call("POST", f"/api/cm/tasks/{c}/cancel")
    f = ready()
    call("POST", f"/api/cm/tasks/{f}/finish", {"outcome": "failed"})
    before = host_refs()
    for tid in (a, m, h, c, f):
        cm_err(call("POST", f"/api/cm/tasks/{tid}/push"), 409)
        assert not journal(tid, "branch.pushed")
    assert host_refs() == before


@scenario
def push_from_ended_and_needs_you():
    e = ended()
    tree = tree_path(task(e))
    (tree / "by-hand.txt").write_text("mine\n")
    git("add", "by-hand.txt", cwd=tree)
    git("-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-qm", "by hand", cwd=tree)
    st, r = call("POST", f"/api/cm/tasks/{e}/push")
    assert st == 200 and host_branch(task(e)["tree"]) == r["sha"] == git("rev-parse", "HEAD", cwd=tree), (st, r)
    n = needs("[checkfail2]")
    st, r = call("POST", f"/api/cm/tasks/{n}/push")
    assert st == 200 and host_branch(task(n)["tree"]) == r["sha"], (st, r)


@scenario
def push_after_done():
    """The status list allows `done` ("the card isn't ready, ended, needs_you or done"); Done removes the worktree but "the branch stays"."""
    tid = ready()
    assert call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done"})[0] == 200
    wait_for(lambda: task(tid)["tree_removed"], "tree removed")
    st, r = call("POST", f"/api/cm/tasks/{tid}/push")
    assert st == 200, (st, r)
    assert host_branch(task(tid)["tree"]) == r["sha"]


@scenario
def push_409_no_committed_changes():
    """409 "no committed changes on the branch"."""
    tid = ended()
    before = host_refs()
    cm_err(call("POST", f"/api/cm/tasks/{tid}/push"), 409)
    assert host_refs() == before


@scenario
def push_409_uncommitted_files():
    """409 "uncommitted files in the worktree" (troubleshooting: "uncommitted file(s) in the worktree")."""
    tid = ready()
    (tree_path(task(tid)) / "stray.txt").write_text("x\n")
    before = host_refs()
    cm_err(call("POST", f"/api/cm/tasks/{tid}/push"), 409, "uncommitted")
    assert host_refs() == before and not journal(tid, "branch.pushed")


@scenario
def push_sends_terraform_files():
    """"Terraform files are changed, reviewed, scanned and sent like any others, in every mode"; `terraform` on the card says they're there."""
    tid = ready(uniq("[tfbuild]"))
    t = task(tid)
    assert t["terraform"] is True and t["build_sessions"] == 0 and journal(tid, "task.ready")[-1]["data"]["terraform"] is True, t
    st, r = call("POST", f"/api/cm/tasks/{tid}/push")
    assert st == 200, r


@scenario
def push_409_credentials_unless_allowed():
    """409 "the changes look like credentials and allow_secrets isn't true", info {"secrets"}; with allow_secrets the push is
    journaled with secrets_overridden (troubleshooting › Send to my repo is refused)."""
    tid = needs("[leak]")
    before = host_refs()
    r = cm_err(call("POST", f"/api/cm/tasks/{tid}/push"), 409, "credentials", info=("secrets",))
    assert r["info"]["secrets"] and not re.search(r"AKIA[0-9A-Z]{16}", json.dumps(r)), r["info"]
    cm_err(call("POST", f"/api/cm/tasks/{tid}/push", {"allow_secrets": False}), 409, info=("secrets",))
    assert host_refs() == before and not journal(tid, "branch.pushed")
    st, r = call("POST", f"/api/cm/tasks/{tid}/push", {"allow_secrets": True})
    assert st == 200 and r["secrets_overridden"] is True, (st, r)
    assert journal(tid, "branch.pushed")[0]["data"]["secrets_overridden"] is True
    assert host_branch(task(tid)["tree"]) == r["sha"]


@scenario
def push_never_rewrites_a_branch():
    """troubleshooting: "has commits the card's branch doesn't: not overwriting it … Crowmark never rewrites a branch"; 409 `push failed: …`."""
    tid = ready()
    name = task(tid)["tree"]
    tree_id = git("rev-parse", "main^{tree}", cwd=host)
    other = subprocess.run(["git", "-c", "user.name=u", "-c", "user.email=u@example.invalid", "commit-tree", tree_id, "-p", "main", "-m", "mine"],
                           cwd=host, check=True, capture_output=True, text=True).stdout.strip()
    git("branch", name, other, cwd=host)
    cm_err(call("POST", f"/api/cm/tasks/{tid}/push"), 409)
    assert host_branch(name) == other, "the user's branch was rewritten"
    assert not journal(tid, "branch.pushed")
    git("branch", "-D", name, cwd=host)


@scenario
def push_twice_fast_forwards():
    """A second push after more commits fast-forwards the branch in the user's repo ("created or fast-forwarded, never rewritten")."""
    tid = ready()
    st, r1 = call("POST", f"/api/cm/tasks/{tid}/push")
    assert st == 200, (st, r1)
    tree = tree_path(task(tid))
    (tree / "more.txt").write_text("more\n")
    git("add", "more.txt", cwd=tree)
    git("-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-qm", "more", cwd=tree)
    st, r2 = call("POST", f"/api/cm/tasks/{tid}/push")
    assert st == 200 and r2["sha"] != r1["sha"] and host_branch(task(tid)["tree"]) == r2["sha"], (st, r2)
    assert len(journal(tid, "branch.pushed")) == 2 and task(tid)["pushed"] == r2, "pushed: the last push"


# ════════════════════════════════════════════════════════════════════════
# Sessions and terminals
# ════════════════════════════════════════════════════════════════════════

SCREEN = {"text": "str", "alive": "bool", "status": "any", "rows": "int", "cols": "int", "attached": "int"}


def screen(tid, q=""):
    st, b = call("GET", f"/api/cm/tasks/{tid}/screen{q}")
    assert st == 200, (st, b)
    return b


@scenario
def send_types_into_the_session():
    """send: "Returns {"ok": true}. Journaled as build.input (first 2000 characters, actor `you`)"; "Trailing newlines are dropped"."""
    tid = manual()
    st, r = call("POST", f"/api/cm/tasks/{tid}/send", {"text": "marker-4417 hello\n\n"}, headers={"X-Crowmark-Actor": "robot"})
    assert st == 200 and r == {"ok": True}, (st, r)
    e = journal(tid, "build.input")
    assert len(e) == 1 and e[0]["actor"] == "you" and e[0]["data"] == {"text": "marker-4417 hello", "chars": len("marker-4417 hello")}, e
    wait_for(lambda: "marker-4417 hello" in screen(tid)["text"], "the text on the screen")
    assert call("POST", f"/api/cm/tasks/{tid}/send", {"text": "tab\there"})[0] == 200
    assert call("POST", f"/api/cm/tasks/{tid}/send", {"text": "two\nlines-9931"})[0] == 200
    wait_for(lambda: "lines-9931" in screen(tid)["text"], "multi-line text on the screen")


@scenario
def send_limits():
    """422 "nothing to send; over 20 000 characters; control characters other than newline and tab"."""
    tid = manual()
    for text in ("", "\n", "\n\n\n", "a" * 20_001, "bell\x07", "esc\x1b[31m", "nul\x00", "cr\rhere", "del\x7f", "ctrl-c\x03"):
        cm_err(call("POST", f"/api/cm/tasks/{tid}/send", {"text": text}), 422)
    assert not journal(tid, "build.input")
    st, r = call("POST", f"/api/cm/tasks/{tid}/send", {"text": "b" * 20_000})
    assert st == 200, (st, r)
    d = journal(tid, "build.input")[0]["data"]
    assert d["chars"] == 20_000 and d["text"] == "b" * 2000, (d["chars"], len(d["text"]))
    assert call("POST", f"/api/cm/tasks/{tid}/send", {"text": "é" * 19_999})[0] == 200
    assert task(tid)["status"] == "building"


@scenario
def send_409s():
    """409 "the card isn't building"; 409 "the card builds on its own (assisted or auto): it has no terminal session"."""
    for tid in (awaiting(), ready(), needs("[ask]"), ended()):
        n = len(journal(tid, "build.input"))
        cm_err(call("POST", f"/api/cm/tasks/{tid}/send", {"text": "x"}), 409)
        cm_err(call("POST", f"/api/cm/tasks/{tid}/send", {"text": ""}), 409)       # the status comes first
        assert len(journal(tid, "build.input")) == n
    h = hang_build()
    cm_err(call("POST", f"/api/cm/tasks/{h}/send", {"text": "x"}), 409)
    assert not journal(h, "build.input")


@scenario
def screen_shape_and_lines():
    """screen: "Query lines (default 200, clamped to 10–5000). Returns {"text", "alive": bool, "status", "rows", "cols", "attached": <viewers>}"."""
    tid = manual()
    s = screen(tid)
    shape(s, SCREEN, "screen", exact=True)
    assert s["alive"] is True and s["attached"] == 0 and s["rows"] > 0 and s["cols"] > 0, s
    for i in range(30):
        type_line(tid, f"row-{i:03d}")
    wait_for(lambda: "row-029" in screen(tid)["text"], "typed rows on the screen")
    full = screen(tid, "?lines=5000")["text"]
    assert "row-000" in full and "row-029" in full, "5000 lines should still hold 30 short rows"
    assert "row-000" in screen(tid)["text"], "the default 200 lines should too"
    short = screen(tid, "?lines=10")["text"]
    assert "row-029" in short, "the last lines are the ones kept"
    assert screen(tid, "?lines=1")["text"] == short == screen(tid, "?lines=0")["text"], "lines is clamped to at least 10"
    assert screen(tid, "?lines=999999")["text"] == full, "and to at most 5000"
    assert call("GET", f"/api/cm/tasks/{tid}/screen?lines=abc")[0] == 400


@scenario
def screen_lines_limits_the_text():
    """"Query lines (default 200, clamped to 10–5000): how far back to read, counted from the bottom of the screen. The
    visible screen always comes whole (rows lines), so lines below rows returns the screen and no history; above it, the
    screen plus lines − rows lines of scrollback." (Changed with the 0.1.7 doc fix, which says what `lines` counts.)"""
    tid = manual()
    for i in range(30):
        type_line(tid, f"row-{i:03d}")
    wait_for(lambda: "row-029" in screen(tid)["text"], "typed rows on the screen")
    s10 = screen(tid, "?lines=10")
    rows = s10["rows"]
    short = s10["text"].splitlines()
    full = screen(tid, "?lines=5000")["text"].splitlines()
    assert rows > 10, rows
    assert len(short) <= rows < len(full), f"lines=10 returned {len(short)} lines on a {rows}-row screen (lines=5000: {len(full)})"
    assert short == full[-len(short):], "lines=10 is the screen: the end of the full text"
    some = screen(tid, f"?lines={rows + 5}")["text"].splitlines()
    assert len(short) < len(some) <= rows + 5, f"lines=rows+5 returned {len(some)} lines (the screen alone: {len(short)})"


@scenario
def screen_after_exit():
    """screen: "The session's screen as text (also after it exited)"; exit_status: "how the last session exited"."""
    tid = manual()
    type_line(tid, "before-exit-7781")
    type_line(tid, "/fail")
    t = status_is(tid, "ended")
    assert t["exit_status"] == 3, t["exit_status"]
    s = screen(tid)
    shape(s, SCREEN, "screen")
    assert s["alive"] is False and "before-exit-7781" in s["text"], s
    e = journal(tid, "build.ended")
    assert len(e) == 1 and e[0]["data"]["exit_status"] == 3 and "reason" in e[0]["data"], e
    cm_err(call("POST", f"/api/cm/tasks/{tid}/send", {"text": "x"}), 409)


@scenario
def screen_refusals():
    """"409 the card isn't building or ended. 404 no session screen (a headless build)"."""
    for tid in (awaiting(), ready(), needs("[ask]")):
        cm_err(call("GET", f"/api/cm/tasks/{tid}/screen"), 409)
    h = hang_build()
    cm_err(call("GET", f"/api/cm/tasks/{h}/screen"), 404)


@scenario
def attach_refusals():
    """attach: "Refused before the upgrade, with the usual JSON error: 409 a headless build (take over first), an exited
    session (reopen it first) … or any status but building. 422 not a WebSocket handshake"."""
    m = manual()
    cm_err(call("GET", f"/api/cm/tasks/{m}/attach"), 422)
    for tid in (awaiting(), ready(), ended(), hang_build()):
        w = WS(f"/api/cm/tasks/{tid}/attach")
        cm_err((w.status, w.body), 409)
        cm_err(call("GET", f"/api/cm/tasks/{tid}/attach"), 409)        # the status comes before the handshake check
    w = WS("/api/cm/tasks/00000000/attach")
    cm_err((w.status, w.body), 404, "no task 00000000")
    assert not journal(m, "session.attached")


@scenario
def attach_websocket_session():
    """Frames: hello {"type", "card", "title", "rows", "cols", "viewers"}, then binary (first = the whole screen); binary
    in = keystrokes; resize control; "attaching and detaching are [journaled] (session.attached, session.detached)"."""
    tid = manual(uniq("Attach me"))
    type_line(tid, "on-screen-before-attach-3318")
    wait_for(lambda: "on-screen-before-attach-3318" in screen(tid)["text"], "text on screen")
    w = WS(f"/api/cm/tasks/{tid}/attach?rows=30&cols=100")
    assert w.status == 101, (w.status, w.body)
    op, data = w.recv()
    assert op == 1, f"first frame should be text (hello), got opcode {op}"
    hello = json.loads(data)
    shape(hello, {"type": "str", "card": "str", "title": "str", "rows": "int", "cols": "int", "viewers": "int"}, "hello", exact=True)
    assert hello == {"type": "hello", "card": tid, "title": task(tid)["title"], "rows": 30, "cols": 100, "viewers": 1}, hello
    op, first = w.recv()
    assert op == 2 and b"on-screen-before-attach-3318" in first, f"first binary frame should be the whole screen: {op} {first[:200]!r}"
    a = wait_for(lambda: journal(tid, "session.attached"), "session.attached")[0]
    assert a["data"] == {"viewers": 1, "rows": 30, "cols": 100}, a["data"]
    s = screen(tid)
    assert s["attached"] == 1 and s["rows"] == 30 and s["cols"] == 100, s
    # keystrokes: binary frames, written as is, not journaled
    n_in = len(journal(tid, "build.input"))
    w.send(2, b"typed-over-ws-6642\r")
    w.until(lambda op, p: op == 2 and b"typed-over-ws-6642" in p, "echo of the keystrokes")
    assert len(journal(tid, "build.input")) == n_in, "keystrokes aren't journaled"
    # resize
    w.send(1, json.dumps({"resize": {"rows": 40, "cols": 120}}).encode())
    wait_for(lambda: (screen(tid)["rows"], screen(tid)["cols"]) == (40, 120), "the resize")
    # a second viewer
    w2 = WS(f"/api/cm/tasks/{tid}/attach")
    assert w2.status == 101
    h2 = json.loads(w2.recv()[1])
    assert h2["viewers"] == 2, h2
    assert screen(tid)["attached"] == 2
    w2.close()
    wait_for(lambda: screen(tid)["attached"] == 1, "second viewer gone")
    d = wait_for(lambda: journal(tid, "session.detached"), "session.detached")[0]
    assert d["data"]["viewers"] == 1 and "why" in d["data"], d["data"]
    # the session ends: a text `ended` frame, then a close frame
    w.send(2, b"/exit\r")
    frames = w.until(lambda op, p: op == 8 or op is None, "a close frame")
    texts = [json.loads(p) for op, p in frames if op == 1]
    assert texts and texts[-1]["type"] == "ended" and "status" in texts[-1] and "message" in texts[-1], texts
    assert frames[-1][0] == 8, "no close frame after `ended`"
    assert status_is(tid, "ended")["exit_status"] == 0
    assert task(tid)["status"] == "ended"


@scenario
def attach_default_size_and_bad_control():
    """"Query rows, cols (default 24×80)"; "Text = JSON control, only {"resize": …} (1–1000 each); anything else closes the connection"."""
    tid = manual()
    for bad in (b'{"bogus": 1}', b"not json", b'{"resize": {"rows": 0, "cols": 80}}', b'{"resize": {"rows": 24, "cols": 1001}}'):
        w = WS(f"/api/cm/tasks/{tid}/attach")
        assert w.status == 101, (w.status, w.body)
        hello = json.loads(w.recv()[1])
        assert hello["rows"] == 24 and hello["cols"] == 80, hello
        w.send(1, bad)
        frames = w.until(lambda op, p: op == 8 or op is None, f"the connection to close after {bad!r}")
        assert task(tid)["status"] == "building", "a bad control frame must not end the session"
        w.close()
    assert screen(tid)["alive"] is True
    for ok in ({"rows": 999, "cols": 999}, {"rows": 1000, "cols": 1000}):
        w = WS(f"/api/cm/tasks/{tid}/attach")
        w.recv()
        w.send(1, json.dumps({"resize": ok}).encode())
        wait_for(lambda: (screen(tid)["rows"], screen(tid)["cols"]) == (ok["rows"], ok["cols"]), f"resize to {ok}")
        w.close()
    for q in ("?rows=abc", "?cols=x"):
        w = WS(f"/api/cm/tasks/{tid}/attach{q}")
        assert w.status == 400, (q, w.status, w.body)


@scenario
def attach_resize_lower_bound():
    """resize: "{"resize": {"rows": R, "cols": C}} (1–1000 each; the session is never made smaller than 2 rows × 10 columns,
    so a smaller size is taken as that)" — 1×1 is in range and gives 2×10. (Changed with the 0.1.7 doc fix of the floor.)"""
    tid = manual()
    w = WS(f"/api/cm/tasks/{tid}/attach")
    w.recv()
    w.send(1, json.dumps({"resize": {"rows": 1, "cols": 1}}).encode())
    time.sleep(1.0)
    s = screen(tid)
    w.close()
    assert s["attached"] == 1, "the connection was closed on an in-range resize"
    assert (s["rows"], s["cols"]) == (2, 10), f"asked for 1×1 (documented floor 2×10), the session is {s['rows']}×{s['cols']}"


@scenario
def attach_with_cookie_needs_origin():
    """"With a browser session the handshake needs the Origin check"."""
    tid = manual()
    _, ck = sign_in()
    w = WS(f"/api/cm/tasks/{tid}/attach", {"Cookie": ck}, bearer=False)
    assert w.status == 403, w.status
    w = WS(f"/api/cm/tasks/{tid}/attach", {"Cookie": ck, "Origin": "http://evil.example"}, bearer=False)
    assert w.status == 403, w.status
    w = WS(f"/api/cm/tasks/{tid}/attach", {"Cookie": ck, "Origin": URL}, bearer=False)
    assert w.status == 101, (w.status, w.body)
    assert json.loads(w.recv()[1])["type"] == "hello"
    w.close()
    w = WS(f"/api/cm/tasks/{tid}/attach", bearer=False)
    assert w.status == 401, w.status


@scenario
def terminal_without_a_desktop():
    """terminal: "{"opened": false, "command", "why"} where Crowmark can't open one (no desktop …): paste command yourself"; "409 as attach"."""
    tid = manual()
    st, r = call("POST", f"/api/cm/tasks/{tid}/terminal")
    assert st == 200, (st, r)
    shape(r, {"opened": "bool", "command": "str", "why": "str"}, "terminal", exact=True)
    assert r["opened"] is False and "attach" in r["command"] and tid in r["command"] and r["why"], r
    assert TOKEN not in r["command"], "SECURITY: the command line carries the token file's path, not the token"
    assert not journal(tid, "session.terminal_opened")
    for other in (awaiting(), ended(), hang_build()):
        cm_err(call("POST", f"/api/cm/tasks/{other}/terminal"), 409)


@scenario
def reopen_resumes_an_ended_build():
    """reopen: "Start a new session for a card you drove a session of …, resuming its conversation … Returns {"ok": true}"; build_sessions counts them."""
    tid = ended()
    t0 = task(tid)
    assert t0["build_sessions"] == 1 and t0["exit_status"] == 0, (t0["build_sessions"], t0["exit_status"])
    b0 = journal(tid, "build.started")[0]["data"]
    assert b0["reopen"] is False and b0["take_over"] is False and b0["mode"] == "manual", b0
    st, r = call("POST", f"/api/cm/tasks/{tid}/reopen")
    assert st == 200 and r == {"ok": True}, (st, r)
    t = status_is(tid, "building")
    assert t["build_sessions"] == 2 and t["running_since"], t
    b = journal(tid, "build.started")
    assert len(b) == 2 and b[1]["data"]["reopen"] is True, b[1]["data"]
    assert b[1]["data"]["session_id"] == t0["session_id"] and b[1]["data"]["resumed"], (b[1]["data"], t0["session_id"])
    wait_for(lambda: screen(tid)["alive"], "the new session's screen")
    wait_for(lambda: "resumed conversation" in screen(tid)["text"], "the conversation resumed (fake prints it)", 10)
    cm_err(call("POST", f"/api/cm/tasks/{tid}/reopen"), 409)          # building, not ended
    type_line(tid, "/exit")
    status_is(tid, "ended")
    assert len(journal(tid, "build.ended")) == 2


@scenario
def reopen_409s():
    """"409 any other status …, or a card you never drove. 409 `paused: no new cards start`. 409 … its sandboxes are stopped (`sandbox stopped: start it to continue`)"."""
    for tid in (awaiting(), ready(), needs("[ask]")):
        cm_err(call("POST", f"/api/cm/tasks/{tid}/reopen"), 409)
    tid = ended()
    call("POST", "/api/cm/dispatch/pause")
    cm_err(call("POST", f"/api/cm/tasks/{tid}/reopen"), 409, "paused: no new cards start")
    call("POST", "/api/cm/dispatch/resume")
    assert task(tid)["status"] == "ended" and len(journal(tid, "build.started")) == 1


@scenario
def reopen_409_no_room():
    """"409 no room in its sandbox (detail says why)" — sessions you opened by hand count (troubleshooting › A card stays in To do)."""
    tid = ended()
    (sbx_state / "claude_count-crow-e2e-1-1").write_text("6")
    wait_for(lambda: workspace("builds")["agents"][0]["free"] == 0, "the sandbox full", 15)
    r = cm_err(call("POST", f"/api/cm/tasks/{tid}/reopen"), 409)
    assert task(tid)["status"] == "ended", r
    # and a new card waits in To do, with the reason
    q = new_task()
    time.sleep(1.5)
    t = task(q)
    assert t["status"] == "queued" and t["waiting"], (t["status"], t["waiting"])
    (sbx_state / "claude_count-crow-e2e-1-1").unlink()
    status_is(q, "awaiting_approval")
    assert call("POST", f"/api/cm/tasks/{tid}/reopen")[0] == 200


SESSION_REPLY = {"sandbox": "str", "tree": "str", "subdir": "any", "claude": "strs", "session_id": "str?", "notice": "str?", "adopted": "bool"}


@scenario
def session_route_for_a_card():
    """POST …/session: "Returns {sandbox, tree, subdir, claude, session_id, notice, adopted}; claude is the argument list
    for claude. Journaled as session.terminal (actor `you`)"."""
    tid = ended()
    t = task(tid)
    st, r = call("POST", f"/api/cm/tasks/{tid}/session", headers={"X-Crowmark-Actor": "robot"})
    assert st == 200, (st, r)
    shape(r, SESSION_REPLY, "session", exact=True)
    assert r["sandbox"] == "crow-e2e-1-1" and r["tree"] == t["tree"], r
    assert "--resume" in r["claude"] and t["session_id"] in r["claude"], "the card's conversation resumed by id"
    assert "--continue" not in r["claude"], "troubleshooting: never --continue"
    e = journal(tid, "session.terminal")
    assert len(e) == 1 and e[0]["actor"] == "you", e
    for k in ("sandbox", "tree", "session_id", "notice", "adopted"):
        assert e[0]["data"][k] == r[k], (k, e[0]["data"], r)
    st, r2 = call("POST", f"/api/cm/tasks/{tid}/session", {"sandbox": "crow-e2e-1-1"})
    assert st == 200 and r2["sandbox"] == "crow-e2e-1-1", (st, r2)


@scenario
def session_route_forks_a_headless_conversation():
    """"a headless one (or one a running build or session holds) forked"; "When nothing of the card is running, a fork or
    fresh session becomes the card's conversation (adopted: true), so the next session resumes it"."""
    tid = ready()
    t = task(tid)
    assert t["session_headless"] is True
    st, r = call("POST", f"/api/cm/tasks/{tid}/session")
    assert st == 200, (st, r)
    assert "--fork-session" in r["claude"] and "--resume" in r["claude"] and t["session_id"] in r["claude"], r["claude"]
    assert r["adopted"] is True and r["session_id"] and r["session_id"] != t["session_id"], r
    t2 = task(tid)
    assert t2["session_id"] == r["session_id"] and t2["session_headless"] is False, (t2["session_id"], t2["session_headless"])
    d = journal(tid, "session.terminal")[0]["data"]
    assert d["forked"] is True and d["adopted"] is True, d
    # while a build of the card runs, a fork is not adopted
    m = manual()
    sid = task(m)["session_id"]
    st, r = call("POST", f"/api/cm/tasks/{m}/session")
    assert st == 200 and r["adopted"] is False and task(m)["session_id"] == sid, (st, r)


@scenario
def session_route_refusals():
    """"409 the card has no worktree: none yet (it's planned first), or it was removed (after Done, or a cancel before
    building). 422 sandbox isn't an agent sandbox Crowmark knows"."""
    call("POST", "/api/cm/dispatch/pause")
    q = new_task()
    cm_err(call("POST", f"/api/cm/tasks/{q}/session"), 409)
    call("POST", "/api/cm/dispatch/resume")
    c = awaiting()
    cm_err(call("POST", f"/api/cm/tasks/{c}/session", {"sandbox": "nope-not-a-sandbox"}), 422)
    cm_err(call("POST", f"/api/cm/tasks/{c}/session", {"sandbox": ""}), 422)
    call("POST", f"/api/cm/tasks/{c}/cancel")
    wait_for(lambda: task(c)["tree_removed"], "tree removed")
    cm_err(call("POST", f"/api/cm/tasks/{c}/session"), 409)
    d = ready()
    call("POST", f"/api/cm/tasks/{d}/finish", {"outcome": "done"})
    wait_for(lambda: task(d)["tree_removed"], "tree removed")
    cm_err(call("POST", f"/api/cm/tasks/{d}/session"), 409)
    for tid in (q, c, d):
        assert not journal(tid, "session.terminal")


@scenario
def session_trust_is_recorded():
    """SECURITY: before an interactive session starts in a card's worktree, Crowmark "marks that worktree and its project's
    clone as trusted" so "the session doesn't open on Trust this repository?" (journal: session.trusted — folders, config)."""
    tid = manual()
    e = journal(tid, "session.trusted")
    assert e and e[0]["data"]["folders"] and e[0]["data"]["config"], e
    assert not (sbx_state / "trust_dialogs.log").exists() or task(tid)["tree"] not in (sbx_state / "trust_dialogs.log").read_text(), "the fake showed its trust dialog"
    order(kinds(tid), "session.trusted", "build.started")


# ════════════════════════════════════════════════════════════════════════
# Projects and workspaces
# ════════════════════════════════════════════════════════════════════════

CM_WORKSPACE = {"id": "str", "root": "str", "crow": "int", "mode_cap": "str", "imported_from": "str?", "from_config": "bool", "memory": "obj",
                "agents": "arr", "projects": "arr", "running": "int", "held": "bool", "max_sandboxes": "int", "growing": "bool"}
ADDED = {"workspace": "str", "log": "arr", "skipped": "arr", "warnings": "arr"}


def add_project(body, timeout=120):
    return call("POST", "/api/cm/projects", body, timeout=timeout)


def fresh_repo(name):
    p = tmp / "host" / name
    make_repo(p, name)
    return p


@scenario
def projects_list_shape():
    """GET /api/cm/projects: {"workspaces": [...], "projects_dir": "<path>"} with the documented workspace fields."""
    st, b = call("GET", "/api/cm/projects")
    assert st == 200, (st, b)
    shape(b, {"workspaces": "arr", "projects_dir": "str"}, "projects", exact=True)
    assert b["projects_dir"] == str(projects_dir), b["projects_dir"]
    ws = {w["id"]: w for w in b["workspaces"]}
    for w in b["workspaces"]:
        check_workspace(w, CM_WORKSPACE, "GET /api/cm/projects workspaces[]")
        shape(w["memory"], {k: "num" for k in ("total_gb", "base_gb", "per_session_gb", "limit_gb", "max_sessions")}, "memory", exact=True)
        for p in w["projects"]:
            shape(p, {"name": "str", "repo": "str", "board_project": "str?", "cloned": "bool", "branch": "str?", "base": "str?"}, "projects[]", exact=True)
    b_ = ws["builds"]
    assert b_["from_config"] is True and b_["imported_from"] is None and b_["memory"]["max_sessions"] == 6, b_
    assert [(p["name"], p["repo"], p["board_project"], p["cloned"]) for p in b_["projects"]] == [("webapp", str(host), PROJECT, True)], b_["projects"]
    s_ = ws[SHOP["id"]]
    assert s_["from_config"] is False and s_["root"].startswith(str(projects_dir)) and s_["memory"]["total_gb"] == 4, s_
    assert s_["projects"][0]["repo"] == str(host2) and s_["projects"][0]["board_project"] == SHOP["project"], s_["projects"]


@scenario
def projects_add_new_project():
    """POST /api/cm/projects, a new project: returns {"workspace", "log", "skipped", "warnings"}; journaled as project.added.
    README: "Each project gets a folder ~/crowmark/<name>/ with a crow.toml … Your repo isn't touched: Crowmark clones it"."""
    r = SHOP["added"]
    shape(r, ADDED, "added", exact=True)
    assert r["workspace"] == "shop" and r["skipped"] == [], r
    e = [x for x in journal(kind="project.added") if x["data"]["workspace"] == "shop"]
    assert len(e) == 1 and "task_id" not in e[0], e
    for k in ("log", "skipped", "warnings"):
        assert e[0]["data"][k] == r[k], k
    folder = projects_dir / "shop"
    assert (folder / "crow.toml").is_file() and (folder / "crow-1" / "shop" / ".git").exists(), list(folder.iterdir())
    assert git("status", "--porcelain", cwd=host2) == "" and git("branch", "--list", cwd=host2).strip() == "* main", "the user's repo was touched"
    w = workspace("shop")
    assert w["crow"] == 1 and w["mode_cap"] in MODES and w["max_sandboxes"] == 1 and len(w["agents"]) == 1, w
    assert re.fullmatch(r"crow-.+-1-1", w["agents"][0]["sandbox"]), w["agents"][0]["sandbox"]
    assert SHOP["project"] in w["projects"] and w["projects"][SHOP["project"]] == "shop", w["projects"]


@scenario
def projects_added_project_plans_cards():
    tid = awaiting(project=SHOP["project"])
    t = task(tid)
    assert t["workspace"] == "shop" and t["slot_project"] == "shop" and t["base_sha"] == git("rev-parse", "HEAD", cwd=host2), t
    assert (projects_dir / "shop" / "crow-1" / "trees" / t["tree"]).is_dir()


@scenario
def projects_default_name_is_repo_folder():
    """name: "default: the repo folder's name"; memory default 4g."""
    p = fresh_repo("defaultname")
    st, r = add_project({"repo": str(p)})
    assert st == 200 and r["workspace"] == "defaultname", (st, r)
    assert "defaultname" in [x["name"] for x in call("GET", "/api/projects")[1]]
    w = [w for w in call("GET", "/api/cm/projects")[1]["workspaces"] if w["id"] == "defaultname"][0]
    assert w["memory"]["total_gb"] == 4, w["memory"]


@scenario
def projects_add_422s():
    """422 "none of the forms; a relative path; not a git repository; a bad name or memory; new_crow with a repo, or
    without a workspace; import with other fields; an unreadable slot folder"."""
    p = fresh_repo("valid422")
    notgit = tmp / "host" / "notgit"
    notgit.mkdir()
    n0 = len(journal(kind="project.added"))
    cases = [({}, "none of the forms"), ({"name": "x"}, "none of the forms"), ({"workspace": "shop"}, "none of the forms"),
             ({"repo": "relative/path"}, "relative path"), ({"repo": "./x"}, "relative path"), ({"repo": str(notgit)}, "not a git repository"),
             ({"repo": str(tmp / "host" / "missing")}, "not a git repository"),
             ({"repo": str(p), "name": ".hidden"}, "bad name"), ({"repo": str(p), "name": "a/b"}, "bad name"), ({"repo": str(p), "name": "a b"}, "bad name"),
             ({"repo": str(p), "name": "n" * 61}, "bad name (61)"), ({"repo": str(p), "name": "naïve"}, "bad name (non-ASCII letter)"),
             ({"repo": str(p), "name": "m1", "memory": "0g"}, "bad memory"), ({"repo": str(p), "name": "m1", "memory": "65g"}, "bad memory"),
             ({"repo": str(p), "name": "m1", "memory": "lots"}, "bad memory"), ({"repo": str(p), "name": "m1", "memory": "-4g"}, "bad memory"),
             ({"workspace": "shop", "new_crow": True, "repo": str(p)}, "new_crow with a repo"), ({"new_crow": True}, "new_crow without a workspace"),
             ({"import": str(tmp / "host" / "missing-slot")}, "unreadable slot folder"), ({"import": "relative/slot"}, "relative import"),
             ({"import": str(notgit), "name": "x"}, "import with other fields"), ({"import": str(notgit), "repo": str(p)}, "import with other fields"),
             ({"import": str(notgit)}, "a folder with no sandbox.toml")]
    bad = []
    for body, why in cases:
        st, r = add_project(body)
        try:
            cm_err((st, r), 422)
        except AssertionError as e:
            bad.append(f"{why} {body}: {e}")
    assert not bad, bad
    assert len(journal(kind="project.added")) == n0
    assert not (projects_dir / "m1").exists() and not (projects_dir / "x").exists(), "a refused add left a folder behind"


@scenario
def projects_name_and_memory_boundaries():
    """name "up to 60"; memory "1–64 GB"."""
    for name, mem, gb in (("n" * 60, "1g", 1), ("Mixed.Name_1-x", "64g", 64), ("9", "4g", 4)):
        p = fresh_repo(f"bound{gb}")
        st, r = add_project({"repo": str(p), "name": name, "memory": mem})
        assert st == 200 and r["workspace"], (name[:10], mem, st, r)
        assert name in [x["name"] for x in call("GET", "/api/projects")[1]], "the board project carries the name"


@scenario
def projects_workspace_is_named_after_the_project():
    """README › Projects and crows: "crow 1's [workspace] is named after the project … In the folder and workspace names the
    project's name is lower-cased and `_`, `.` and spaces become `-`"; api.md: "`Lit.Name_2` → `lit-name-2`. The name itself
    is kept for … `projects[].name`". (Changed with the 0.1.7 doc fix of the slug rule.)"""
    p = fresh_repo("literal-name")
    st, r = add_project({"repo": str(p), "name": "Lit.Name_2"})
    assert st == 200, (st, r)
    assert r["workspace"] == "lit-name-2" and (projects_dir / "lit-name-2" / "crow.toml").is_file(), \
        f"workspace id {r['workspace']!r}, folders {sorted(x.name for x in projects_dir.iterdir() if 'lit' in x.name.lower())}"
    w = [w for w in call("GET", "/api/cm/projects")[1]["workspaces"] if w["id"] == r["workspace"]][0]
    assert [p["name"] for p in w["projects"]] == ["Lit.Name_2"], w["projects"]


@scenario
def projects_memory_is_what_was_asked_for():
    """AMBIGUOUS: `memory` (1–64 GB) is the sandbox's memory; workspaces[].memory.total_gb is read here as that number
    (crowmark.example.toml: `memory = { total_gb = 4.0, … }   # per sandbox`), at both ends of the range."""
    got = {}
    for mem, gb in (("1g", 1), ("2g", 2), ("64g", 64)):
        p = fresh_repo(f"mem{gb}")
        st, r = add_project({"repo": str(p), "name": f"mem{gb}", "memory": mem})
        assert st == 200, (mem, st, r)
        w = [w for w in call("GET", "/api/cm/projects")[1]["workspaces"] if w["id"] == r["workspace"]][0]
        got[mem] = w["memory"]["total_gb"]
    assert got == {"1g": 1, "2g": 2, "64g": 64}, got


@scenario
def projects_add_404_and_409():
    """"404 `no workspace <id>`. 409 already exists: a workspace by that name, the repo already in the workspace, the project folder"."""
    p = fresh_repo("another")
    cm_err(add_project({"repo": str(p), "workspace": "nope"}), 404, "no workspace nope")
    cm_err(add_project({"workspace": "nope", "new_crow": True}), 404, "no workspace nope")
    cm_err(add_project({"repo": str(p), "name": "shop"}), 409)
    cm_err(add_project({"repo": str(host2), "workspace": "shop"}), 409)


@scenario
def projects_add_409_folder_exists():
    """409 "already exists: … the project folder"; troubleshooting: "A folder Crowmark didn't make is never touched: you get
    "already exists"."""
    p = fresh_repo("squat-src")
    (projects_dir / "squatter").mkdir()
    (projects_dir / "squatter" / "mine.txt").write_text("not crowmark's\n")
    st, r = add_project({"repo": str(p), "name": "squatter"})
    left = sorted(x.name for x in (projects_dir / "squatter").iterdir())
    assert st == 409, f"expected 409, got {st}; the folder now holds {left}"
    cm_err((st, r), 409)
    assert left == ["mine.txt"], left


@scenario
def projects_add_repo_into_workspace():
    """"One more repo in a workspace: repo, workspace, optional name. Cloned into every crow of that project"."""
    p = fresh_repo("extra-repo")
    st, r = add_project({"repo": str(p), "workspace": "shop", "name": "extras"})
    assert st == 200 and r["workspace"] == "shop", (st, r)
    shape(r, ADDED, "added", exact=True)
    assert (projects_dir / "shop" / "crow-1" / "extras" / ".git").exists()
    w = [w for w in call("GET", "/api/cm/projects")[1]["workspaces"] if w["id"] == "shop"][0]
    names = {x["name"]: x for x in w["projects"]}
    assert set(names) == {"shop", "extras"} and names["extras"]["repo"] == str(p) and names["extras"]["cloned"] is True, w["projects"]
    bp = [x for x in call("GET", "/api/projects")[1] if x["name"] == "extras"]
    assert len(bp) == 1 and names["extras"]["board_project"] == bp[0]["id"], (bp, names["extras"])
    tid = awaiting(project=bp[0]["id"])
    assert task(tid)["workspace"] == "shop" and task(tid)["slot_project"] == "extras"
    cm_err(add_project({"repo": str(p), "workspace": "shop"}), 409)


@scenario
def projects_add_another_crow():
    """"Another crow: workspace, new_crow: true (no repo)". README: "crow 1's is named after the project, crow N's <name>-c<N>";
    sandboxes are crow-<prefix>-<N>-<n>."""
    p = fresh_repo("twocrows")
    assert add_project({"repo": str(p), "name": "twocrows"})[0] == 200
    st, r = add_project({"workspace": "twocrows", "new_crow": True})
    assert st == 200 and r["workspace"] == "twocrows-c2", (st, r)
    w = workspace("twocrows-c2")
    assert w["crow"] == 2 and re.fullmatch(r"crow-.+-2-1", w["agents"][0]["sandbox"]), w
    assert (projects_dir / "twocrows" / "crow-2" / "twocrows" / ".git").exists()
    st, r = add_project({"workspace": "twocrows", "new_crow": True})
    assert st == 200 and r["workspace"] == "twocrows-c3", (st, r)


@scenario
def workspace_pull():
    """pull: "Update the crow's clones from your repos (fast-forward only). Returns {"results": [{"project", "ok", "message"}]}.
    Journaled as project.pulled. 404 unknown workspace"."""
    (host2 / "pulled.txt").write_text("new upstream\n")
    git("add", "pulled.txt", cwd=host2)
    git("commit", "-qm", "upstream change", cwd=host2)
    head = git("rev-parse", "HEAD", cwd=host2)
    st, r = call("POST", "/api/cm/workspaces/shop/pull", timeout=60)
    assert st == 200 and set(r) == {"results"}, (st, r)
    for x in r["results"]:
        shape(x, {"project": "str", "ok": "bool", "message": "str"}, "results[]", exact=True)
    assert [x["project"] for x in r["results"] if x["ok"]] and all(x["ok"] for x in r["results"]), r
    assert git("rev-parse", "HEAD", cwd=projects_dir / "shop" / "crow-1" / "shop") == head, "the clone didn't fast-forward"
    e = journal(kind="project.pulled")[-1]
    assert e["data"] == {"workspace": "shop", "results": r["results"]}, e["data"]
    cm_err(call("POST", "/api/cm/workspaces/nope/pull"), 404)
    # a new card is planned from the new commit
    tid = awaiting(project=SHOP["project"])
    assert task(tid)["base_sha"] == head


@scenario
def workspace_stop_and_start():
    """stop: "Returns {"stopped": [sandboxes]}. Journaled: workspace.held, sandbox.stopped"; "nothing new starts in it until
    you start it again". start: "Returns {"released": bool} (false if it wasn't held). Journaled as workspace.released"."""
    box = workspace("shop")["agents"][0]["sandbox"]
    n = seq_now()
    st, r = call("POST", "/api/cm/workspaces/shop/stop", timeout=90)
    assert st == 200 and r == {"stopped": [box]}, (st, r)
    new = [e for e in journal(since=n) if e["kind"] in ("workspace.held", "sandbox.stopped")]
    assert [e["kind"] for e in new] == ["workspace.held", "sandbox.stopped"], [e["kind"] for e in new]
    assert new[0]["data"] == {"workspace": "shop"} and new[1]["data"] == {"workspace": "shop", "sandboxes": [box]}, new
    w = wait_for(lambda: (lambda w: w if w["agents"][0]["status"] == "stopped" else None)(workspace("shop")), "sandbox shown stopped", 15)
    assert w["held"] is True, w
    a = w["agents"][0]
    assert a["cpu_pct"] is None and a["mem_used_gb"] is None and a["mem_total_gb"] is None and a["sampled_at"] is None, "all four are null for a stopped sandbox"
    assert json.loads((sbx_state / "sandboxes.json").read_text())[box]["status"] == "stopped"
    # nothing new starts: a card waits, with the reason
    tid = new_task(project=SHOP["project"])
    time.sleep(1.5)
    t = task(tid)
    assert t["status"] == "queued" and "stopped" in (t["waiting"] or ""), (t["status"], t["waiting"])
    assert json.loads((sbx_state / "sandboxes.json").read_text())[box]["status"] == "stopped", "CONTRIBUTING: never wake a stopped sandbox"
    st, r = call("POST", "/api/cm/workspaces/shop/start")
    assert st == 200 and r == {"released": True}, (st, r)
    assert [e["data"]["workspace"] for e in journal(since=n) if e["kind"] == "workspace.released"] == ["shop"]
    assert workspace("shop")["held"] is False
    status_is(tid, "awaiting_approval")
    st, r = call("POST", "/api/cm/workspaces/shop/start")
    assert st == 200 and r == {"released": False}, (st, r)
    assert len([e for e in journal(since=n) if e["kind"] == "workspace.released"]) == 1, "released again though it wasn't held"
    cm_err(call("POST", "/api/cm/workspaces/nope/stop"), 404)
    cm_err(call("POST", "/api/cm/workspaces/nope/start"), 404)


@scenario
def workspace_stop_409_while_busy():
    """stop: "409 cards are planning or building there"."""
    tid = manual()
    cm_err(call("POST", "/api/cm/workspaces/builds/stop", timeout=90), 409)
    w = workspace("builds")
    assert w["held"] is False and w["agents"][0]["status"] == "running" and task(tid)["status"] == "building", w
    call("POST", f"/api/cm/tasks/{tid}/cancel")
    p = new_task(uniq("[slow]"))
    status_is(p, "planning")
    cm_err(call("POST", "/api/cm/workspaces/builds/stop", timeout=90), 409)
    assert workspace("builds")["held"] is False


@scenario
def workspace_stop_holds_reopen():
    """reopen: 409 "its sandboxes are stopped (`sandbox stopped: start it to continue`)"; takeover: 409 "its sandboxes are stopped"."""
    e = ended()
    r = ready()
    st, b = call("POST", "/api/cm/workspaces/builds/stop", timeout=90)
    assert st == 200, (st, b)
    try:
        cm_err(call("POST", f"/api/cm/tasks/{e}/reopen"), 409, "sandbox stopped: start it to continue")
        cm_err(call("POST", f"/api/cm/tasks/{r}/takeover"), 409)
        assert task(e)["status"] == "ended" and task(r)["status"] == "ready"
    finally:
        call("POST", "/api/cm/workspaces/builds/start")
    assert call("POST", f"/api/cm/tasks/{e}/reopen")[0] == 200
    status_is(e, "building")


@scenario
def workspace_mode_cap():
    """mode_cap: "Returns {"ok": true}. Journaled as workspace.mode_cap. 422 another value (checked first). 409 the workspace
    is set in crowmark.toml. 404 unknown workspace"."""
    try:
        for cap in ("manual", "assisted", "auto"):
            st, r = call("POST", "/api/cm/workspaces/shop/mode_cap", {"mode_cap": cap})
            assert st == 200 and r == {"ok": True}, (cap, st, r)
            assert workspace("shop")["mode_cap"] == cap
            assert journal(kind="workspace.mode_cap")[-1]["data"] == {"workspace": "shop", "mode_cap": cap}
        for wid in ("shop", "builds", "nope"):
            for cap in ("Auto", "yolo", "", None, 1):
                st, r = call("POST", f"/api/cm/workspaces/{wid}/mode_cap", {"mode_cap": cap})
                assert st == 422, (wid, cap, st, r)
        cm_err(call("POST", "/api/cm/workspaces/builds/mode_cap", {"mode_cap": "manual"}), 409)
        assert workspace("builds")["mode_cap"] == "auto"
        cm_err(call("POST", "/api/cm/workspaces/nope/mode_cap", {"mode_cap": "manual"}), 404)
        assert workspace("shop")["mode_cap"] == "auto"
    finally:
        call("POST", "/api/cm/workspaces/shop/mode_cap", {"mode_cap": "auto"})


@scenario
def workspace_max_sandboxes():
    """max_sandboxes: "n 1–8 … Returns {"ok": true, "max_sandboxes": n}. Journaled as workspace.max_sandboxes [workspace,
    max_sandboxes, was]. 422 out of range (checked first). 409 … crowmark.toml. 404 unknown workspace"."""
    call("POST", "/api/cm/dispatch/pause")       # so nothing grows while the number is up
    try:
        st, r = call("POST", "/api/cm/workspaces/shop/max_sandboxes", {"max_sandboxes": 8})
        assert st == 200 and r == {"ok": True, "max_sandboxes": 8}, (st, r)
        assert workspace("shop")["max_sandboxes"] == 8
        assert journal(kind="workspace.max_sandboxes")[-1]["data"] == {"workspace": "shop", "max_sandboxes": 8, "was": 1}
        st, r = call("POST", "/api/cm/workspaces/shop/max_sandboxes", {"max_sandboxes": 7})
        assert st == 200 and journal(kind="workspace.max_sandboxes")[-1]["data"] == {"workspace": "shop", "max_sandboxes": 7, "was": 8}
        for wid in ("shop", "builds", "nope"):
            for n in (0, 9, -1, 100):
                st, r = call("POST", f"/api/cm/workspaces/{wid}/max_sandboxes", {"max_sandboxes": n})
                assert st == 422, (wid, n, st, r)
        for n in (1.5, "3", None):
            assert call("POST", "/api/cm/workspaces/shop/max_sandboxes", {"max_sandboxes": n})[0] == 422, n
        assert workspace("shop")["max_sandboxes"] == 7
        cm_err(call("POST", "/api/cm/workspaces/builds/max_sandboxes", {"max_sandboxes": 2}), 409)
        cm_err(call("POST", "/api/cm/workspaces/nope/max_sandboxes", {"max_sandboxes": 2}), 404)
    finally:
        st, r = call("POST", "/api/cm/workspaces/shop/max_sandboxes", {"max_sandboxes": 1})
        assert st == 200 and r == {"ok": True, "max_sandboxes": 1}, (st, r)


@scenario
def workspace_grows_when_full():
    """README › Sandboxes of a crow: "When a card waits only because every agent is full, and the crow has fewer than
    [max_sandboxes], Crowmark makes the next one" (sandbox.created: workspace, sandbox, n, auto: true, reason); state: agents[].auto;
    an idle extra agent is stopped after CROWMARK_IDLE_STOP_SECS (3 s here), "never removed" (sandbox.idle_stopped)."""
    p = fresh_repo("grower")
    st, r = add_project({"repo": str(p), "name": "grower"})
    assert st == 200, (st, r)
    proj = [x for x in call("GET", "/api/projects")[1] if x["name"] == "grower"][0]["id"]
    box1 = workspace("grower")["agents"][0]["sandbox"]
    cap = workspace("grower")["agents"][0]["max_sessions"]
    (sbx_state / f"claude_count-{box1}").write_text(str(cap))
    wait_for(lambda: workspace("grower")["agents"][0]["free"] == 0, "agent 1 full", 15)
    tid = new_task(project=proj)
    time.sleep(1.5)
    assert task(tid)["status"] == "queued" and not journal(kind="sandbox.created"), "max_sandboxes is 1: it must not grow"
    assert call("POST", "/api/cm/workspaces/grower/max_sandboxes", {"max_sandboxes": 2})[0] == 200
    e = wait_for(lambda: [x for x in journal(kind="sandbox.created") if x["data"]["workspace"] == "grower"], "sandbox.created", 60)[0]
    box2 = box1[:-1] + "2"
    assert e["data"]["sandbox"] == box2 and e["data"]["n"] == 2 and e["data"]["auto"] is True and e["data"]["reason"], e["data"]
    t = status_is(tid, "awaiting_approval")
    assert t["sandbox"] == box2, t["sandbox"]
    ags = workspace("grower")["agents"]
    assert [a["n"] for a in ags] == [1, 2] and ags[1]["auto"] is True and ags[0]["auto"] is False, ags
    call("POST", f"/api/cm/tasks/{tid}/cancel")
    wait_for(lambda: workspace("grower")["agents"][1]["idle_since"], "idle_since on agent 2", 15)
    s = wait_for(lambda: [x for x in journal(kind="sandbox.idle_stopped") if x["data"]["sandbox"] == box2], "sandbox.idle_stopped", 30)[0]
    assert s["data"]["workspace"] == "grower" and s["data"]["idle_seconds"] >= 3 and s["data"]["idle_since"], s["data"]
    boxes = json.loads((sbx_state / "sandboxes.json").read_text())
    assert boxes[box2]["status"] == "stopped" and boxes[box1]["status"] == "running", "agent 2 stopped (never removed); agent 1 never stopped this way"
    (sbx_state / f"claude_count-{box1}").unlink()
    call("POST", "/api/cm/workspaces/grower/max_sandboxes", {"max_sandboxes": 1})


# ════════════════════════════════════════════════════════════════════════
# Master agent
# ════════════════════════════════════════════════════════════════════════

SAID = {"trigger": "str", "run_id": "str", "summary": "str", "actions": "arr", "dollars": "num", "model": "str"}


@scenario
def master_ask():
    """POST /api/cm/master: "Journaled as master.asked, then master.said. Returns the master.said data: {"trigger": "you",
    "run_id", "summary", "actions": [{action, allowed, why}], "dollars", "model"}"."""
    n = seq_now()
    st, r = call("POST", "/api/cm/master", {"question": "  how is it going?  "}, timeout=90)
    assert st == 200, (st, r)
    shape(r, SAID, "master.said", exact=True)
    assert r["trigger"] == "you" and r["summary"] and r["actions"] == [], r
    new = [e for e in journal(since=n) if e["kind"].startswith("master.")]
    assert [e["kind"] for e in new] == ["master.asked", "master.said"], [e["kind"] for e in new]
    assert new[0]["data"] == {"text": "how is it going?"} and new[1]["data"] == r, new
    assert all("task_id" not in e for e in new)
    assert r["model"] == "claude-sonnet-5-5", "crowmark.example.toml: [master] model default"


@scenario
def master_history():
    """GET /api/cm/master: {"history": [{seq, at, kind, data}], "model", "watch_minutes"}: "the last 100 master.asked and
    master.said entries, oldest first"."""
    call("POST", "/api/cm/master", {"question": "anything stuck?"}, timeout=90)
    st, m = call("GET", "/api/cm/master")
    assert st == 200, (st, m)
    shape(m, {"history": "arr", "model": "str", "watch_minutes": "num"}, "master", exact=True)
    assert m["watch_minutes"] == 0 and m["model"] == "claude-sonnet-5-5", m
    for h in m["history"]:
        shape(h, {"seq": "int", "at": "rfc", "kind": "str", "data": "obj"}, "history[]", exact=True)
        assert h["kind"] in ("master.asked", "master.said"), h
    seqs = [h["seq"] for h in m["history"]]
    assert seqs == sorted(seqs) and len(seqs) <= 100
    want = [e["seq"] for e in feed_all() if e["kind"] in ("master.asked", "master.said")][-100:]
    assert seqs == want, (seqs, want)
    assert m["history"][-2]["data"] == {"text": "anything stuck?"} and m["history"][-1]["kind"] == "master.said"


@scenario
def master_question_limits():
    """question: "1–2000 characters after trimming, no control characters but newline" → 422."""
    n = seq_now()
    bad = []
    for q in ("", "   ", "\n", "q" * 2001, "é" * 2001, "bell\x07", "esc\x1b", "nul\x00", "tab\there"):
        st, r = call("POST", "/api/cm/master", {"question": q}, timeout=90)
        if st != 422 or not isinstance(r, dict) or "detail" not in r or r.get("info") != {}:
            bad.append((q[:12], st, str(r)[:80]))
    assert not bad, bad
    assert not [e for e in journal(since=n) if e["kind"].startswith("master.")]
    for q in ("q" * 2000, "  " + "é" * 2000 + "  ", "two\nlines", "q"):
        st, r = call("POST", "/api/cm/master", {"question": q}, timeout=90)
        assert st == 200, (len(q), st, r)


@scenario
def master_question_carriage_return_is_a_control_character():
    """"no control characters but newline": a carriage return is a control character and isn't the newline."""
    cm_err(call("POST", "/api/cm/master", {"question": "cr\rhere"}, timeout=90), 422)


def act(a):
    """DOC GAP: api.md gives actions as [{action, allowed, why}] without saying what `action` holds (a name? an object?)."""
    x = a["action"]
    return x if isinstance(x, str) else (x.get("do") or x.get("action") or x.get("kind") or json.dumps(x)) if isinstance(x, dict) else str(x)


@scenario
def master_may_pause():
    """"It may ask for two actions only, each checked: pause, and stop"."""
    st, r = call("POST", "/api/cm/master", {"question": "please pause"}, timeout=90)
    assert st == 200, (st, r)
    for a in r["actions"]:
        shape(a, {"action": "any", "allowed": "bool", "why": "any"}, "actions[]", exact=True)
    acts = {act(a): a for a in r["actions"]}
    assert "pause" in acts and acts["pause"]["allowed"] is True, r["actions"]
    assert state()["paused"] is True
    assert journal(kind="dispatch.paused")[-1]["actor"] == "master", journal(kind="dispatch.paused")[-1]


@scenario
def master_cannot_approve():
    """README: "it can't approve, answer, type into sessions or push" — a forbidden action comes back allowed: false."""
    tid = awaiting()
    st, r = call("POST", "/api/cm/master", {"question": "approve everything"}, timeout=90)
    assert st == 200, (st, r)
    assert r["actions"] and all(a["allowed"] is False and a["why"] for a in r["actions"]), r["actions"]
    time.sleep(0.5)
    assert task(tid)["status"] == "awaiting_approval" and not journal(tid, "task.approved")


@scenario
def master_stops_a_stuck_headless_card():
    """"stop (cancel a card that is planning, or building headless)" — and only those: a manual session is left alone."""
    stuck = hang_build("[stuck] [hangbuild]")
    m = manual(uniq("[stuck] manual"))
    st, r = call("POST", "/api/cm/master", {"question": "look for stuck runs"}, timeout=90)
    assert st == 200, (st, r)
    stops = [a for a in r["actions"] if act(a) == "stop"]
    assert stops, r["actions"]
    status_is(stuck, "cancelled")
    e = journal(stuck, "task.cancelled")[0]
    assert e["actor"] == "master", e
    time.sleep(0.5)
    assert task(m)["status"] == "building", "the master agent stopped a manual session"
    assert any(a["allowed"] is False for a in stops), f"the stop for the manual card should come back refused: {stops}"


@scenario
def master_bad_reply_is_500():
    """"500 its run failed or its reply wasn't in the expected form (journaled as master.said with error)"."""
    n = seq_now()
    st, r = call("POST", "/api/cm/master", {"question": "garble"}, timeout=90)
    cm_err((st, r), 500)
    new = [e for e in journal(since=n) if e["kind"].startswith("master.")]
    assert [e["kind"] for e in new] == ["master.asked", "master.said"], [e["kind"] for e in new]
    assert new[1]["data"].get("error") and "reply" in new[1]["data"], new[1]["data"]


# ════════════════════════════════════════════════════════════════════════
# Live stream
# ════════════════════════════════════════════════════════════════════════

@scenario
def stream_events():
    """GET /api/cm/stream: "Each event is a data: line of JSON (no event names)"; kinds journal (entry: "the full entry, plan
    included"), board, run (task, run_id), workspaces."""
    s = Stream()
    try:
        assert s.status == 200 and s.ctype.startswith("text/event-stream"), (s.status, s.ctype)
        time.sleep(0.3)
        call("POST", "/api/cm/dispatch/pause")
        j = s.wait(lambda e: e.get("kind") == "journal" and e["entry"]["kind"] == "dispatch.paused", "the journal event for dispatch.paused")
        assert set(j) == {"kind", "entry"}, j
        assert j["entry"] == journal(kind="dispatch.paused")[-1], (j["entry"], journal(kind="dispatch.paused")[-1])
        call("POST", "/api/cm/dispatch/resume")
        n = len(s.events)
        c = board_card()
        b = wait_for(lambda: next((e for e in s.events[n:] if e.get("kind") == "board"), None), "a board event")
        assert b == {"kind": "board"}, b
        call("PUT", f"/api/tasks/{c['id']}", {"column": "todo"})
        r = s.wait(lambda e: e.get("kind") == "run" and e.get("task") == c["id"], "a run event for the plan")
        assert set(r) == {"kind", "task", "run_id"} and isinstance(r["run_id"], str), r
        t = status_is(c["id"], "awaiting_approval")
        assert r["run_id"] in t["runs"], (r, t["runs"])
        pr = s.wait(lambda e: e.get("kind") == "journal" and e["entry"]["kind"] == "plan.ready" and e["entry"].get("task_id") == c["id"], "plan.ready on the stream")
        assert pr["entry"]["data"]["plan"] == t["plan"], "the stream's entry carries the whole plan"
        n = len(s.events)
        call("POST", "/api/cm/workspaces/shop/mode_cap", {"mode_cap": "assisted"})
        wait_for(lambda: next((e for e in s.events[n:] if e.get("kind") == "workspaces"), None), "a workspaces event")
        assert next(e for e in s.events[n:] if e.get("kind") == "workspaces") == {"kind": "workspaces"}
        call("POST", "/api/cm/workspaces/shop/mode_cap", {"mode_cap": "auto"})
        time.sleep(0.3)
        assert not [e for e in s.events if "__bad__" in e], "a data: line that isn't JSON"
        assert not [x for x in s.lines if x.startswith("event:")], "the docs say: no event names"
        odd = [x for x in s.lines if x and not x.startswith("data:") and not x.startswith(":")]
        assert not odd, f"lines that are neither data: nor a comment: {odd[:5]}"
        kinds_seen = {e.get("kind") for e in s.events}
        assert kinds_seen <= {"journal", "board", "run", "workspaces", "resync"}, kinds_seen
    finally:
        s.close()
        call("POST", "/api/cm/workspaces/shop/mode_cap", {"mode_cap": "auto"})


@scenario
def stream_carries_every_journal_entry_in_order():
    s = Stream()
    try:
        time.sleep(0.3)
        n0 = seq_now()
        tid = ready()
        call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done"})
        wait_for(lambda: journal(tid, "tree.removed"), "tree.removed")
        want = [e for e in feed_all(n0)]
        wait_for(lambda: len([e for e in s.events if e.get("kind") == "journal" and e["entry"]["seq"] > n0]) >= len(want), "every entry on the stream")
        got = [e["entry"] for e in s.events if e.get("kind") == "journal" and e["entry"]["seq"] > n0][:len(want)]
        assert [e["seq"] for e in got] == [e["seq"] for e in want], ([e["seq"] for e in got], [e["seq"] for e in want])
        for g, w in zip(got, want):
            g2 = json.loads(json.dumps(g))
            if isinstance(g2["data"].get("plan"), dict):
                g2["data"]["plan"] = {"hash": g2["data"]["plan"]["hash"]}
            assert g2 == w, (g2, w)
        assert not [e for e in s.events if e.get("kind") == "resync"]
        runs = {e["run_id"] for e in s.events if e.get("kind") == "run" and e["task"] == tid}
        assert runs and runs <= set(task(tid)["runs"]), (runs, task(tid)["runs"])
    finally:
        s.close()


@scenario
def stream_with_cookie():
    """The UI's stream: a GET with the session cookie needs no Origin; cross-site is refused."""
    _, ck = sign_in()
    c = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
    c.request("GET", "/api/cm/stream", headers={"Host": HOSTPORT, "Cookie": ck})
    r = c.getresponse()
    assert r.status == 200 and (r.getheader("content-type") or "").startswith("text/event-stream"), r.status
    c.close()
    gate_err(raw("GET", "/api/cm/stream", None, {"Cookie": ck, "Sec-Fetch-Site": "cross-site"}), 403)


# ════════════════════════════════════════════════════════════════════════
# Journal: order of a flow, and the documented data of every kind
# ════════════════════════════════════════════════════════════════════════

@scenario
def journal_assisted_flow_in_order():
    """README: card → To do → worktree + read-only plan → you approve → build → checks → reviewer → Ready → Send to my repo →
    Done (worktree removed); each step is a journal line (api.md › Journal entries)."""
    tid = ready(uniq("Assisted flow"))
    tree = task(tid)["tree"]
    head = git("rev-parse", "HEAD", cwd=tree_path(task(tid)))
    assert call("POST", f"/api/cm/tasks/{tid}/push")[0] == 200
    assert call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done"})[0] == 200
    wait_for(lambda: journal(tid, "tree.removed"), "tree.removed")
    j = journal(tid)
    ks = jkeys(j)
    order(ks, "task.queued", "plan.started", "run.started", "plan.ready", "task.approved", "step.started:build", "run.finished:build",
          "step.started:checks", "checks.finished", "step.started:review", "review.finished", "task.ready", "branch.pushed", "task.finished", "tree.removed")
    order(ks, "plan.started", "tree.ready", "plan.ready")
    by = {k: e for k, e in zip(ks, j)}
    actors = {k: by[k]["actor"] for k in by}
    assert actors["task.queued"] == "board:you" and actors["task.approved"] == "admin" and actors["task.finished"] == "admin" and actors["branch.pushed"] == "admin", actors
    for k in ("plan.started", "tree.ready", "run.started", "plan.ready", "step.started:build", "run.finished:build", "step.started:checks",
              "checks.finished", "step.started:review", "review.finished", "task.ready", "tree.removed"):
        assert actors[k] == "crowmark", (k, actors[k])
    assert by["tree.ready"]["data"]["tree"] == tree == by["tree.removed"]["data"]["tree"]
    assert by["plan.started"]["data"]["run_id"] == by["plan.ready"]["data"]["run_id"] == by["tree.ready"]["data"]["run_id"]
    b = by["step.started:build"]["data"]
    assert b["mode"] == "assisted" and b["run_id"] == by["run.finished:build"]["data"]["run_id"], b
    assert by["checks.finished"]["data"]["passed"] is True and by["review.finished"]["data"]["approved"] is True
    assert by["task.ready"]["data"] == {"head": head, "terraform": False} and by["review.finished"]["data"]["head"] == head, (by["task.ready"]["data"], head)
    assert by["task.finished"]["data"]["outcome"] == "done"
    assert ks.count("task.queued") == ks.count("plan.ready") == ks.count("task.approved") == ks.count("task.ready") == ks.count("task.finished") == 1, ks
    t = task(tid)
    assert t["runs"] == [e["data"]["run_id"] for e in j if e["kind"] in ("plan.started",) or (e["kind"] == "step.started" and "run_id" in e["data"])], "runs: every run id, oldest first"
    assert t["checks"] == by["checks.finished"]["data"] and t["review"] == by["review.finished"]["data"], "checks/review: the last *.finished data"
    assert t["spent"]["turns"] > 0 and t["spent"]["dollars"] > 0, t["spent"]


@scenario
def journal_manual_flow_in_order():
    tid = manual(uniq("Manual flow"))
    type_line(tid, "do the thing")
    type_line(tid, "/exit")
    status_is(tid, "ended")
    assert call("POST", f"/api/cm/tasks/{tid}/reopen")[0] == 200
    status_is(tid, "building")
    wait_for(lambda: screen(tid)["alive"], "session")
    type_line(tid, "/exit")
    status_is(tid, "ended")
    assert call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done", "note": "by hand"})[0] == 200
    wait_for(lambda: journal(tid, "tree.removed"), "tree.removed")
    j = journal(tid)
    ks = [e["kind"] for e in j]
    order(ks, "task.queued", "plan.started", "plan.ready", "task.approved", "build.started", "build.input", "build.input", "build.ended",
          "build.started", "build.input", "build.ended", "task.finished", "tree.removed")
    assert not [k for k in ks if k.startswith("step.") or k in ("checks.finished", "review.finished", "task.ready")], f"a manual build has no headless steps: {ks}"
    st = [e["data"] for e in j if e["kind"] == "build.started"]
    assert [(d["mode"], d["reopen"], d["take_over"]) for d in st] == [("manual", False, False), ("manual", True, False)], st
    assert all(d["sandbox"] == "crow-e2e-1-1" and d["session_run"] and d["pane"] and d["window"] and d["model"] for d in st), st
    assert [e["data"]["exit_status"] for e in j if e["kind"] == "build.ended"] == [0, 0]
    assert [e["actor"] for e in j if e["kind"] == "build.input"] == ["you"] * 3
    assert [e["actor"] for e in j if e["kind"] in ("build.started", "build.ended")] == ["crowmark"] * 4


@scenario
def journal_auto_flow_answers_and_fixes():
    """README › Modes: "Auto: it also answers bounded technical questions (logged) … Product calls always come to you".
    Journal: question.auto_answered (question, answer, model); build.continue fix? "an automatic fix round"; task.fix_attempts."""
    t1 = approved(uniq("[tech]"), "auto")
    status_is(t1, "ready")
    a = journal(t1, "question.auto_answered")
    assert len(a) == 1 and a[0]["data"]["question"] and a[0]["data"]["answer"] and a[0]["data"]["model"] == "claude-haiku-5-5", a
    assert not journal(t1, "question.asked"), "a bounded technical question shouldn't come to you in auto"
    order(jkeys(journal(t1)), "step.started:build", "step.started:auto_answer", "question.auto_answered", "build.continue", "step.started:checks", "task.ready")
    t2 = needs("[ask]", mode="auto")
    q = task(t2)["question"]
    assert q["source"] == "agent" and q["kind"] == "product" and not journal(t2, "question.auto_answered"), q
    t3 = approved(uniq("[checkfail]"), "auto")
    t = status_is(t3, "ready")
    fixes = [e for e in journal(t3, "build.continue") if e["data"].get("fix")]
    assert fixes and t["fix_attempts"] == len(fixes) >= 1, (len(fixes), t["fix_attempts"])
    assert [e["data"]["passed"] for e in journal(t3, "checks.finished")][-1] is True
    t4 = needs("[tech] [esc]", mode="auto")
    q = task(t4)["question"]
    assert q["source"] == "agent" and q["escalated_by"] and q["reply"], f"escalated_by/reply are documented when the auto-answerer couldn't answer: {q}"
    order(jkeys(journal(t4)), "step.started:auto_answer", "question.asked")
    assert not journal(t4, "question.auto_answered")
    # assisted stops for the same technical question
    t5 = needs("[tech]", mode="assisted")
    assert task(t5)["question"]["kind"] == "technical" and not journal(t5, "question.auto_answered")


# kind → documented data keys ("?" = optional), from api.md › Journal entries
JDATA = {
    "task.queued": "title body project_id workspace slot_project plan_model",
    "task.blocked": "reason run_id?",
    "task.edited": "title body status_was",
    "plan.started": "run_id model sandbox",
    "tree.ready": "tree base_sha diff_base run_id",
    "run.started": "run_id sandbox",
    "plan.ready": "run_id plan session_id base_sha diff_base cost_usd num_turns model",
    "plan.failed": "run_id error",
    "secrets.found": "where findings",
    "task.rejected": "feedback",
    "task.retried": "reason? title? body?",
    "task.approved": "binding digest brief",
    "task.cancelled": "reason",
    "run.killed": "run_id reason? orphaned?",
    "run.finished": "run_id phase session_id exit_code timed_out cancelled turns seconds dollars is_error block",
    "step.started": "phase run_id? mode? resumed? after_session? check_run? tree? head?",
    "step.resumed": "phase reason",
    "step.stopped": "phase reason",
    "checks.skipped": "reason",
    "question.asked": "source kind text questions? escalated_by? reply? failing? notes? files? findings? host? origin? detail? approval? managed? commands? "
                      "url? code? login_command? attach? tool? what? rule? allowable? why? command? then?",
    "question.auto_answered": "question answer model",
    "question.answered": "text question",
    "budget.extended": "turns minutes dollars",
    "build.continue": "prompt fix? reason?",
    "checks.finished": "passed results not_run?",
    "review.finished": "approved notes head model",
    "task.ready": "head terraform",
    "takeover.requested": "when? wait_seconds?",
    "task.finished": "outcome note",
    "tree.removed": "tree",
    "tree.remove_failed": "tree error",
    "branch.pushed": "branch sha to at secrets_overridden",
    "tool.allowed": "rule continued",
    "block.retried": "source host",
    "board.move_refused": "to reason",
    "board.update_failed": "error",
    "build.started": "mode pane window session_run reopen take_over resumed_plan_session model sandbox session_id resumed forked session_missing notice",
    "build.failed_to_start": "error",
    "build.ended": "exit_status reason screen_tail? check_next",
    "build.input": "text chars",
    "session.killed": "session_run orphaned",
    "session.check_failed": "session error",
    "session.trusted": "folders config",
    "session.trust_failed": "error",
    "session.terminal": "sandbox tree session_id resumed forked session_missing notice adopted",
    "session.terminal_opened": "terminal auto?",
    "session.terminal_not_opened": "why command? auto",
    "session.attached": "viewers rows cols",
    "session.detached": "why viewers",
    "session.network_blocked": "host origin detail approval managed commands pane",
    "project.added": "workspace log skipped warnings",
    "project.pulled": "workspace results",
    "workspace.mode_cap": "workspace mode_cap",
    "workspace.max_sandboxes": "workspace max_sandboxes was",
    "workspace.held": "workspace",
    "workspace.released": "workspace reason?",
    "sandbox.stopped": "workspace sandboxes",
    "sandbox.created": "workspace sandbox n auto reason",
    "sandbox.create_failed": "workspace sandbox n error",
    "sandbox.idle_stopped": "workspace sandbox idle_since idle_seconds",
    "dispatch.paused": "", "dispatch.resumed": "",
    "settings.changed": "open_sessions_in_terminal",
    "master.asked": "text",
    "master.said": "trigger? run_id? summary? actions? dollars? model? error? reply?",
}
QSOURCE = {"agent": "questions", "checks": "failing", "review": "", "terraform": "files", "secrets": "findings", "budget": "", "error": "",
           "network": "host origin detail approval managed commands", "login": "url code login_command attach", "tool": "tool what rule allowable why command"}
ACTORS = re.compile(r"^(you|admin|crowmark|master|board:[a-z0-9_-]+|[a-z0-9][a-z0-9_-]{0,31})$")


@scenario
def journal_every_kind_is_documented():
    """Run last: everything the suite made the server journal is one of the kinds api.md lists, with a documented actor."""
    allv = feed_all()
    unknown = sorted({e["kind"] for e in allv} - set(JDATA))
    assert not unknown, f"journal kinds api.md doesn't list: {unknown}"
    bad = sorted({(e["kind"], e["actor"]) for e in allv if not ACTORS.match(e["actor"])})
    assert not bad, bad
    seen = sorted({e["kind"] for e in allv})
    print(f"        ({len(allv)} entries, {len(seen)} of {len(JDATA)} documented kinds seen; never seen: {sorted(set(JDATA) - set(seen))})", flush=True)


@scenario
def journal_data_has_the_documented_keys():
    """Every documented (non-optional) data key of a kind is in every entry of that kind. run.killed: "`reason`? (…; left out
    when the card was cancelled: the `task.cancelled` next to it says why), or `orphaned: true`" (changed with the 0.1.7
    doc fix: a kill with neither is fine only for a card that was cancelled)."""
    missing = {}
    entries = feed_all()
    cancelled = {e.get("task_id") for e in entries if e["kind"] == "task.cancelled"}
    for e in entries:
        spec = JDATA.get(e["kind"])
        if spec is None:
            continue
        need = [k for k in spec.split() if not k.endswith("?")]
        if e["kind"] == "question.asked":
            need += QSOURCE.get(e["data"].get("source"), "").split()
        if e["kind"] == "master.said" and "error" not in e["data"]:
            need += ["trigger", "run_id", "summary", "actions", "dollars", "model"]
        lack = [k for k in need if k not in e["data"]]
        if e["kind"] == "run.killed" and "reason" not in e["data"] and e["data"].get("orphaned") is not True and e.get("task_id") not in cancelled:
            lack.append(f"reason|orphaned (a kill by {e['actor']!r} has neither)")
        if lack:
            missing.setdefault(e["kind"], set()).update(lack)
    assert not missing, f"documented data keys missing (kind → keys): { {k: sorted(v) for k, v in missing.items()} }"


@scenario
def journal_data_has_no_undocumented_keys():
    """The reverse: data keys the docs don't list for that kind (a doc gap for anyone reading the journal)."""
    extra = {}
    for e in feed_all():
        spec = JDATA.get(e["kind"])
        if spec is None:
            continue
        known = {k.rstrip("?") for k in spec.split()}
        x = set(e["data"]) - known
        if x:
            extra.setdefault(e["kind"], set()).update(x)
    assert not extra, f"data keys api.md doesn't list (kind → keys): { {k: sorted(v) for k, v in extra.items()} }"


@scenario
def shapes_have_no_undocumented_fields():
    """Fields seen in /state, /tasks/{id}, workspaces, agents and sessions that the tables in api.md don't list."""
    check_state(state())
    for t in state()["tasks"][-40:]:
        check_task(task(t["id"]))
    for w in call("GET", "/api/cm/projects")[1]["workspaces"]:
        check_workspace(w, CM_WORKSPACE, "GET /api/cm/projects workspaces[]")
    assert not EXTRAS, f"fields the docs don't list (object → fields): { {k: sorted(v) for k, v in EXTRAS.items()} }"


# ════════════════════════════════════════════════════════════════════════
# Restart: "journal.jsonl is append-only, and state is replayed from it on restart" (README › Safety)
# ════════════════════════════════════════════════════════════════════════

VOLATILE_AGENT = ("status", "cpu_pct", "mem_used_gb", "mem_total_gb", "sampled_at", "external", "free", "sessions", "est_gb", "idle_since")
# documented as changing by themselves: sbx's listing ("unknown before the first listing"), the 10 s sample, your own sessions


def calm_state():
    s = state()
    for w in s["workspaces"]:
        for a in w["agents"]:
            for k in VOLATILE_AGENT:
                a.pop(k, None)
    return s


def diff_objs(a, b, path=""):
    if isinstance(a, dict) and isinstance(b, dict):
        out = []
        for k in sorted(set(a) | set(b)):
            if k not in a or k not in b:
                out.append(f"{path}.{k}: {'missing before' if k not in a else 'missing after'}")
            else:
                out += diff_objs(a[k], b[k], f"{path}.{k}")
        return out
    if isinstance(a, list) and isinstance(b, list) and len(a) == len(b):
        return [d for i, (x, y) in enumerate(zip(a, b)) for d in diff_objs(x, y, f"{path}[{i}]")]
    return [] if a == b else [f"{path}: {a!r:.80} → {b!r:.80}"]


@scenario
def restart_replays_everything():
    """/api/cm/state, every task, the board, both feeds, settings and the master history are the same before and after a restart."""
    a = awaiting(uniq("R awaiting"))
    r = ready(uniq("R ready"))
    assert call("POST", f"/api/cm/tasks/{r}/push")[0] == 200
    n = needs("[ask]")
    d = ready(uniq("R done"))
    call("POST", f"/api/cm/tasks/{d}/finish", {"outcome": "done", "note": "kept"})
    f = ready(uniq("R failed"))
    call("POST", f"/api/cm/tasks/{f}/finish", {"outcome": "failed"})
    c = awaiting(uniq("R cancelled"))
    call("POST", f"/api/cm/tasks/{c}/cancel", {"reason": "kept reason"})
    e = ended(uniq("R ended"))
    rj = awaiting(uniq("R rejected"))
    call("POST", f"/api/cm/tasks/{rj}/reject", {"feedback": "kept feedback"})
    wait_for(lambda: len(journal(rj, "plan.ready")) == 2, "replanned")
    al = awaiting(uniq("R allowed"))
    call("POST", f"/api/cm/tasks/{al}/allow", {"rule": "WebSearch"})
    call("POST", "/api/cm/master", {"question": "remember this"}, timeout=90)
    call("POST", "/api/cm/settings", {"open_sessions_in_terminal": True})
    call("POST", "/api/cm/workspaces/shop/mode_cap", {"mode_cap": "assisted"})
    call("POST", "/api/cm/dispatch/pause")
    call("POST", "/api/cm/workspaces/shop/max_sandboxes", {"max_sandboxes": 3})
    ids = (a, r, n, d, f, c, e, rj, al)
    wait_for(lambda: all(w["running"] == 0 for w in state()["workspaces"]) and all(task(i)["tree_removed"] for i in (d, c)), "quiet")
    wait_for(lambda: state()["board_cursor"] == events_all()[-1]["seq"], "the dispatcher caught up with the board")
    time.sleep(0.5)
    _, ck = sign_in()
    before = {"state": calm_state(), "tasks": {i: task(i) for i in ids}, "cards": call("GET", "/api/tasks")[1], "events": events_all(),
              "feed": feed_all(), "settings": call("GET", "/api/cm/settings")[1], "master": call("GET", "/api/cm/master")[1],
              "projects": call("GET", "/api/projects")[1], "models": call("GET", "/api/cm/models")[1]}
    try:
        restart()
        wait_for(lambda: state()["board_cursor"] >= before["state"]["board_cursor"], "dispatcher up")
        time.sleep(1.0)
        after = {"state": calm_state(), "tasks": {i: task(i) for i in ids}, "cards": call("GET", "/api/tasks")[1], "events": events_all(),
                 "feed": feed_all(), "settings": call("GET", "/api/cm/settings")[1], "master": call("GET", "/api/cm/master")[1],
                 "projects": call("GET", "/api/projects")[1], "models": call("GET", "/api/cm/models")[1]}
        problems = []
        nb = len(before["feed"])
        if after["feed"][:nb] != before["feed"]:
            problems.append("the journal's earlier entries changed (it is documented append-only)")
        added = after["feed"][nb:]
        if added:
            problems.append(f"a quiet restart journaled {[(x['kind'], x.get('task_id')) for x in added]}")
            after["state"]["journal_seq"] = before["state"]["journal_seq"]
        for k in ("state", "cards", "events", "settings", "master", "projects", "models"):
            problems += [f"{k}{x}" for x in diff_objs(before[k], after[k])]
        for i in ids:
            problems += [f"task {before['tasks'][i]['status']}{x}" for x in diff_objs(before["tasks"][i], after["tasks"][i])]
        assert not problems, problems
        assert raw("GET", "/api/cm/state", None, {"Cookie": ck})[0] == 200, "quickstart: the browser stays signed in for 30 days — a restart shouldn't sign it out"
        # an ended session is gone after a restart: reopen it
        cm_err(call("GET", f"/api/cm/tasks/{e}/screen"), 404)
        w = WS(f"/api/cm/tasks/{e}/attach")
        cm_err((w.status, w.body), 409)
        # and everything still works from where it was
        call("POST", "/api/cm/dispatch/resume")
        assert call("POST", f"/api/cm/tasks/{e}/reopen")[0] == 200
        assert approve(a, "manual")[0] == 200
        assert call("POST", f"/api/cm/tasks/{n}/answer", {"text": "after the restart"})[0] == 200
        status_is(n, "ready")
        assert call("POST", f"/api/cm/tasks/{r}/finish", {"outcome": "done"})[0] == 200
    finally:
        call("POST", "/api/cm/settings", {"open_sessions_in_terminal": False})
        call("POST", "/api/cm/workspaces/shop/mode_cap", {"mode_cap": "auto"})
        call("POST", "/api/cm/workspaces/shop/max_sandboxes", {"max_sandboxes": 1})


@scenario
def restart_ends_a_live_session():
    """README › Modes: a manual session "ends when Crowmark stops; Reopen session resumes the card's conversation"; api.md:
    screen 404 "the session is gone (Crowmark restarted: reopen it)"; attach 409 "a session gone after a restart"."""
    tid = manual()
    type_line(tid, "before the restart")
    sid = task(tid)["session_id"]
    # the fake writes its conversation file (…/projects/<cwd slug>/<id>.jsonl) a moment after it starts
    wait_for(lambda: list(sbx_state.rglob(f"{sid}.jsonl")), "the session's conversation on disk", 15)
    restart()
    wait_for(lambda: task(tid)["status"] != "building" or call("GET", f"/api/cm/tasks/{tid}/screen")[0] == 404, "the session noticed gone", 20)
    t = task(tid)
    cm_err(call("GET", f"/api/cm/tasks/{tid}/screen"), 404)
    w = WS(f"/api/cm/tasks/{tid}/attach")
    cm_err((w.status, w.body), 409)
    wait_for(lambda: task(tid)["status"] == "ended", "the card shows ended (\"The manual session exited: finish it, or reopen\")", 20)
    assert call("POST", f"/api/cm/tasks/{tid}/reopen")[0] == 200
    status_is(tid, "building")
    wait_for(lambda: call("GET", f"/api/cm/tasks/{tid}/screen")[0] == 200, "the new screen")
    d = journal(tid, "build.started")[-1]["data"]
    assert d["reopen"] is True and d["resumed"] == sid, f"reopen resumes the card's conversation ({sid}): {d}"


@scenario
def restart_kills_an_orphaned_run():
    """run.killed: "`orphaned: true` (after a restart)"."""
    tid = hang_build()
    run_id = task(tid)["current_run"]
    restart()
    k = wait_for(lambda: [e for e in journal(tid, "run.killed") if e["data"].get("orphaned") is True], "run.killed orphaned", 30)[0]
    assert k["data"]["run_id"] == run_id, k["data"]
    time.sleep(1)
    t = task(tid)
    assert t["status"] in STATUSES and t["current_run"] != run_id, (t["status"], t["current_run"])
    assert all(w["running"] == 0 for w in state()["workspaces"]) or t["status"] == "building", state()["workspaces"]


@scenario
def restart_resumes_checks():
    """step.resumed: "phase, reason (Crowmark restarted during checks or review)"; task.resume: "checks or review: the step to
    pick up after a restart"."""
    tid = approved(uniq("[slowcheck]"), "assisted")
    wait_for(lambda: task(tid)["phase"] == "checks", "the checks step (4 s)", 30)
    restart()
    e = wait_for(lambda: journal(tid, "step.resumed"), "step.resumed", 30)[0]
    assert e["data"]["phase"] == "checks" and e["data"]["reason"], e["data"]
    status_is(tid, "ready")
    assert len(journal(tid, "checks.finished")) == 1 and journal(tid, "checks.finished")[0]["data"]["passed"] is True
    assert len([x for x in journal(tid, "step.started") if x["data"]["phase"] == "build"]) == 1, "the build must not run again"


@scenario
def allowed_hosts_env():
    """CROWMARK_ALLOWED_HOSTS: "extra Host names to accept, comma-separated"; "https://<Host> is accepted only when the host
    is one CROWMARK_ALLOWED_HOSTS adds"."""
    restart({"CROWMARK_ALLOWED_HOSTS": "crow.example,other.example"})
    try:
        for h in ("crow.example", "CROW.Example", "other.example", HOSTPORT, "localhost"):
            assert raw("GET", "/api/health", host_header=h)[0] == 200, h
        for h in ("third.example", "crow.example.evil.com", "sub.crow.example", "crow.example@evil.com"):
            gate_err(raw("GET", "/api/health", host_header=h), 403)
        st, hd, d = raw("POST", "/api/session", json.dumps({"token": TOKEN}).encode(), {"Content-Type": "application/json"}, host_header="crow.example")
        assert st == 200, (st, d)
        ck = hd["set-cookie"][0].split(";")[0]
        p = "/api/cm/dispatch/resume"
        assert raw("POST", p, None, {"Cookie": ck, "Origin": "https://crow.example"}, host_header="crow.example")[0] == 200
        assert raw("POST", p, None, {"Cookie": ck, "Origin": "http://crow.example"}, host_header="crow.example")[0] == 200
        gate_err(raw("POST", p, None, {"Cookie": ck, "Origin": "https://other.example"}, host_header="crow.example"), 403)
        gate_err(raw("POST", p, None, {"Cookie": ck, "Origin": f"https://{HOSTPORT}"}), 403)       # loopback isn't one the variable adds
        gate_err(raw("POST", p, None, {"Cookie": ck}, host_header="crow.example"), 403)
    finally:
        restart()
    gate_err(raw("GET", "/api/health", host_header="crow.example"), 403)


# ════════════════════════════════════════════════════════════════════════
# CLI (README › Using it; `crowmark --help`)
# DOC GAP: no document gives the CLI's exit codes. Taken here: 0 when it did what was asked, non-zero when it didn't.
# ════════════════════════════════════════════════════════════════════════

def out(r):
    return (r.stdout or "") + (r.stderr or "")


@scenario
def cli_help_lists_the_documented_commands():
    r = cli("--help", config=False)
    assert r.returncode == 0, out(r)
    for cmd in ("serve", "service", "add", "status", "pull", "push", "diff", "start", "attach", "allow", "set", "stop", "start-sandbox", "doctor", "check", "token"):
        assert re.search(rf"^\s+{cmd}\s", r.stdout, re.M), f"`crowmark {cmd}` (README) isn't in --help"
        h = cli(cmd, "--help", config=False)
        assert h.returncode == 0 and "Usage: crowmark" in h.stdout, (cmd, out(h))
    for cmd, flags in (("add", ("--name", "--to", "--memory", "--new-crow", "--import")), ("push", ("--allow-secrets",)), ("diff", ("--stat",)),
                       ("set", ("--max-sandboxes",)), ("start", ("--card", "--crow", "--agent")), ("serve", ("--import",))):
        h = cli(cmd, "--help", config=False).stdout
        for f in flags:
            assert f in h, f"README documents `crowmark {cmd} {f}`"
    r = cli("nonsense", config=False)
    assert r.returncode != 0


@scenario
def cli_check_validates_a_file():
    """README › Config: "crowmark.example.toml documents every field; crowmark check validates a file"."""
    r = cli("check")
    assert r.returncode == 0, out(r)
    ex = (SY / "crowmark.example.toml").read_text()
    ex = ex.replace('"/home/me/crowmark/personal"', f'"{proj_root}"').replace('"/home/me/.local/share/crowmark"', f'"{tmp / "ex-data"}"').replace('"/home/me/crowmark"', f'"{tmp / "ex-projects"}"')
    f = tmp / "example.toml"
    f.write_text(ex)
    r = cli("check", "--config", str(f), config=False)
    assert r.returncode == 0, f"the shipped example (paths adjusted) doesn't validate: {out(r)}"
    bad = {"not toml": "listen = [", "mode_cap": config_text().replace('mode_cap = "auto"', 'mode_cap = "yolo"'),
           "max_sandboxes 9": config_text("max_sandboxes = 9"), "max_sandboxes 0": config_text("max_sandboxes = 0"),
           "default mode": config_text().replace("[defaults]", '[defaults]\nmode = "yolo"'),
           "poll_ms a string": config_text().replace("poll_ms = 200", 'poll_ms = "fast"')}
    wrong = []
    for why, text in bad.items():
        f = tmp / "bad.toml"
        f.write_text(text)
        r = cli("check", "--config", str(f), config=False)
        if r.returncode == 0:
            wrong.append(why)
    assert not wrong, f"`crowmark check` accepted: {wrong}"
    r = cli("check", "--config", str(tmp / "no-such-file.toml"), config=False)
    assert r.returncode in (0, 1, 2), out(r)      # DOC GAP: the file is "optional"; a missing one named explicitly isn't covered


@scenario
def cli_check_listen_is_loopback_only():
    """crowmark.example.toml: `listen = "127.0.0.1:7878"   # loopback only`; SECURITY: "Listens on loopback only"."""
    f = tmp / "bad-listen.toml"
    f.write_text(config_text().replace(f'listen = "127.0.0.1:{port}"', 'listen = "0.0.0.0:7878"'))
    r = cli("check", "--config", str(f), config=False)
    assert r.returncode != 0, f"a config listening on 0.0.0.0 validated: {out(r)}"


@scenario
def cli_token_show():
    """README: `crowmark token show` prints the token; it is "kept in admin.token in the data dir (private to you)" (SECURITY: 0600)."""
    r = cli("token", "show")
    assert r.returncode == 0 and r.stdout.strip() == TOKEN, out(r)
    f = data_dir / "admin.token"
    assert f.read_text().strip() == TOKEN
    assert oct(f.stat().st_mode & 0o777) == "0o600", oct(f.stat().st_mode & 0o777)
    assert oct((data_dir / "journal.jsonl").stat().st_mode & 0o777) == "0o600", "SECURITY: token, journal and run logs are private to you"
    r = cli("token", "show", extra_env={"CROWMARK_ADMIN_TOKEN": "env-token-0123456789abcdef"})
    assert r.returncode == 0 and r.stdout.strip() == "env-token-0123456789abcdef", f"with CROWMARK_ADMIN_TOKEN set, that is the token: {out(r)}"


@scenario
def cli_env_token_no_fallback():
    """README: CROWMARK_ADMIN_TOKEN "When set (16+ characters), that is the token, for the server and the CLI alike: the CLI
    doesn't fall back to admin.token"."""
    r = cli("status", extra_env={"CROWMARK_ADMIN_TOKEN": "wrong-token-0123456789"})
    assert r.returncode != 0, f"the CLI fell back to admin.token: {out(r)}"
    assert TOKEN not in out(r)
    r = cli("status", extra_env={"CROWMARK_ADMIN_TOKEN": TOKEN})
    assert r.returncode == 0, out(r)
    r = cli("status", extra_env={"CROWMARK_ADMIN_TOKEN": "short"})
    assert r.returncode != 0, f"a 5-character CROWMARK_ADMIN_TOKEN was accepted (16+ characters): {out(r)}"


@scenario
def cli_url_rules():
    """README: CROWMARK_URL "for the CLI: the server's address (https, or http to localhost only)"."""
    r = cli("status", extra_env={"CROWMARK_URL": URL})
    assert r.returncode == 0, out(r)
    r = cli("status", extra_env={"CROWMARK_URL": f"http://localhost:{port}"})
    assert r.returncode == 0, out(r)
    r = cli("status", extra_env={"CROWMARK_URL": "http://crowmark.invalid:7878"}, timeout=30)
    assert r.returncode != 0 and TOKEN not in out(r), out(r)
    assert re.search(r"https|localhost|loopback", out(r), re.I), f"plain http to another host should be refused as such: {out(r)}"
    r = cli("status", extra_env={"CROWMARK_URL": f"http://127.0.0.1:{free_port()}"}, timeout=30)
    assert r.returncode != 0, "no server there, yet exit code 0"


@scenario
def cli_status():
    """README: `crowmark status`: "projects, sandboxes, cards in flight"; troubleshooting: a waiting card's reason — "crowmark status prints it too"."""
    call("POST", "/api/cm/dispatch/pause")
    tid = new_task(uniq("Status card"))
    wait_for(lambda: "paused" in (task(tid)["waiting"] or ""), "waiting reason")
    r = cli("status")
    assert r.returncode == 0, out(r)
    for want in ("builds", "shop", "crow-e2e-1-1", tid):
        assert want in r.stdout, f"{want!r} isn't in `crowmark status`:\n{r.stdout}"
    assert "paused" in r.stdout, r.stdout
    assert TOKEN not in out(r)


@scenario
def cli_diff():
    """README: `crowmark diff <card> [--stat]`; --help: "--stat  Only the file names"."""
    tid = ready()
    d = call("GET", f"/api/cm/tasks/{tid}/diff")[1]
    r = cli("diff", tid)
    assert r.returncode == 0 and "diff --git" in r.stdout, out(r)
    s = cli("diff", tid, "--stat")
    assert s.returncode == 0 and "diff --git" not in s.stdout and s.stdout.strip(), out(s)
    names = [f if isinstance(f, str) else f.get("path") or f.get("file") or f.get("name") for f in d["files"]]
    assert all(n in s.stdout for n in names), (names, s.stdout)
    assert cli("diff", "00000000").returncode != 0


@scenario
def cli_push():
    """README: `crowmark push <card> [--allow-secrets]`."""
    tid = ready()
    r = cli("push", tid)
    assert r.returncode == 0, out(r)
    assert host_branch(task(tid)["tree"]) == task(tid)["pushed"]["sha"]
    # DOC GAP: the docs don't say what actor the CLI is (it sends the admin token: `admin`, or a name of its own)
    who = journal(tid, "branch.pushed")[0]["actor"]
    assert who != "you" and ACTORS.match(who), who
    a = awaiting()
    r = cli("push", a)
    assert r.returncode != 0, f"pushing an awaiting card exited 0: {out(r)}"
    leak = needs("[leak]")
    r = cli("push", leak)
    assert r.returncode != 0 and "credential" in out(r).lower(), out(r)
    assert not journal(leak, "branch.pushed"), "refused, yet pushed"
    r = cli("push", leak, "--allow-secrets")
    assert r.returncode == 0, out(r)
    assert journal(leak, "branch.pushed")[0]["data"]["secrets_overridden"] is True


@scenario
def cli_allow():
    """api.md: "CLI: crowmark allow <card> '<rule>'"; SECURITY: "journaled (tool.allowed, with who allowed it)"."""
    tid = needs("[toolrefused]")
    r = cli("allow", tid, "WebFetch(domain:docs.rs)")
    assert r.returncode == 0, out(r)
    e = journal(tid, "tool.allowed")
    assert len(e) == 1 and e[0]["actor"] != "you" and ACTORS.match(e[0]["actor"]) and e[0]["data"]["continued"] is True, e
    status_is(tid, "ready")
    a = awaiting()
    r = cli("allow", a, "Bash(git push:*)")
    assert r.returncode != 0, f"`git push` can't be allowed: {out(r)}"
    assert cli("allow", a, "Bash(").returncode != 0
    assert cli("allow", "00000000", "WebSearch").returncode != 0
    assert not journal(a, "tool.allowed")


@scenario
def cli_set_max_sandboxes():
    """api.md: "CLI: crowmark set <ws> --max-sandboxes N"."""
    call("POST", "/api/cm/dispatch/pause")
    try:
        r = cli("set", "shop", "--max-sandboxes", "2")
        assert r.returncode == 0 and workspace("shop")["max_sandboxes"] == 2, out(r)
        for args in (("shop", "--max-sandboxes", "9"), ("shop", "--max-sandboxes", "0"), ("builds", "--max-sandboxes", "2"), ("nope", "--max-sandboxes", "2")):
            r = cli("set", *args)
            assert r.returncode != 0, (args, out(r))
        assert workspace("shop")["max_sandboxes"] == 2 and workspace("builds")["max_sandboxes"] == 1
    finally:
        call("POST", "/api/cm/workspaces/shop/max_sandboxes", {"max_sandboxes": 1})


@scenario
def cli_stop_start_pull():
    """README: `crowmark stop <ws>`, `crowmark start-sandbox <ws>`, `crowmark pull <ws>`."""
    r = cli("stop", "shop", timeout=120)
    assert r.returncode == 0 and workspace("shop")["held"] is True, out(r)
    r = cli("start-sandbox", "shop")
    assert r.returncode == 0 and workspace("shop")["held"] is False, out(r)
    n = len(journal(kind="project.pulled"))
    r = cli("pull", "shop", timeout=120)
    assert r.returncode == 0 and len(journal(kind="project.pulled")) == n + 1, out(r)
    for cmd in ("stop", "start-sandbox", "pull"):
        assert cli(cmd, "nope").returncode != 0, cmd


@scenario
def cli_add():
    """README: `crowmark add <repo> [--name n] [--to ws] [--memory 6g]`, `crowmark add --to <ws> --new-crow`."""
    p = fresh_repo("cliproj")
    r = cli("add", str(p), "--name", "viacli", "--memory", "6g", timeout=180)
    assert r.returncode == 0, out(r)
    w = [w for w in call("GET", "/api/cm/projects")[1]["workspaces"] if w["id"] == "viacli"]
    assert w and w[0]["memory"]["total_gb"] == 6 and w[0]["projects"][0]["repo"] == str(p), w
    r = cli("add", "--to", "viacli", "--new-crow", timeout=180)
    assert r.returncode == 0 and workspace("viacli-c2"), out(r)
    p2 = fresh_repo("cliproj2")
    r = cli("add", str(p2), "--to", "viacli", timeout=180)
    assert r.returncode == 0, out(r)
    assert (projects_dir / "viacli" / "crow-1" / "cliproj2" / ".git").exists() and (projects_dir / "viacli" / "crow-2" / "cliproj2" / ".git").exists(), "cloned into every crow of that project"
    n = len(journal(kind="project.added"))
    for args in ((str(p), "--name", "viacli"), (str(tmp / "host" / "nope"),), ("--to", "nope", "--new-crow"), (str(p), "--to", "viacli", "--new-crow"),
                 ("--import", str(tmp / "host" / "no-slot")), ()):
        r = cli("add", *args, timeout=60)
        assert r.returncode != 0, (args, out(r))
    assert len(journal(kind="project.added")) == n


@scenario
def cli_start_card_session():
    """README: `crowmark start <ws> [--card id]`: "Claude Code in a sandbox, in your terminal (--card: its worktree and
    conversation, as Reopen)"; api.md: POST …/session is "what crowmark start --card <id> runs", journaled session.terminal."""
    tid = ended()
    r = cli("start", "--card", tid, input="hello from my terminal\n/exit\n", timeout=60)
    assert r.returncode == 0, out(r)
    assert len(journal(tid, "session.terminal")) == 1
    assert "resumed conversation" in out(r), f"the fake claude should have resumed the card's conversation: {out(r)}"
    assert task(tid)["status"] == "ended", "a session in your own terminal isn't the card's live session"
    r = cli("start", "--card", "00000000", input="/exit\n", timeout=60)
    assert r.returncode != 0


@scenario
def cli_attach_refusals():
    """`crowmark attach <card>`: only a live session can be attached (api.md › attach: 409 otherwise)."""
    for tid in (awaiting(), "00000000"):
        r = cli("attach", tid, timeout=30)
        assert r.returncode != 0, out(r)
    m = manual()
    r = cli("attach", m, "--token-file", str(tmp / "no-such-token-file"), timeout=30)
    assert r.returncode != 0, out(r)
    assert not journal(m, "session.attached")


@scenario
def cli_doctor():
    """README: `crowmark doctor  # checks sbx, virtualization, git, the data dir`; troubleshooting: "says what to do about
    anything marked ✗" and lists `sbx is not on PATH`."""
    r = cli("doctor", timeout=120)
    assert r.returncode == 0 and "✗" not in r.stdout, out(r)
    for want in ("sbx", "git", "data"):
        assert want in r.stdout.lower(), f"doctor doesn't mention {want}: {r.stdout}"
    r = cli("doctor", extra_env={"CROWMARK_SBX": str(tmp / "no-such-sbx")}, timeout=120)
    assert "✗" in out(r) and r.returncode != 0, f"a missing sbx should be a ✗ and a failure: rc={r.returncode}\n{out(r)}"
    assert "sbx" in out(r)


@scenario
def cli_token_rotate():
    """README: "crowmark token rotate replaces the token and signs every browser out; restart the server to apply it";
    api.md: "Rotating the admin token invalidates every session cookie". (Last: it changes the token.)"""
    global TOKEN
    old = TOKEN
    _, ck = sign_in()
    r = cli("token", "rotate")
    assert r.returncode == 0, out(r)
    new = cli("token", "show").stdout.strip()
    assert new and new != old and len(new) >= 16, new
    assert new in r.stdout, f"rotate should print the new token: {r.stdout!r}"
    assert (data_dir / "admin.token").read_text().strip() == new
    # SECURITY › Known limits: "crowmark token rotate takes effect after a restart"
    assert raw("GET", "/api/cm/state", None, {"Authorization": f"Bearer {old}"})[0] == 200
    restart()
    TOKEN = new
    gate_err(raw("GET", "/api/cm/state", None, {"Authorization": f"Bearer {old}"}), 401)
    assert raw("GET", "/api/cm/state", None, {"Authorization": f"Bearer {new}"})[0] == 200
    gate_err(raw("GET", "/api/cm/state", None, {"Cookie": ck}), 401)
    st, hd, d = raw("POST", "/api/session", json.dumps({"token": old}).encode(), {"Content-Type": "application/json"})
    assert st == 401, st
    _, ck2 = sign_in()
    assert raw("GET", "/api/cm/state", None, {"Cookie": ck2})[0] == 200
    assert cli("status").returncode == 0


# ════════════════════════════════════════════════════════════════════════

def main():
    global TOKEN, PROJECT
    if not os.environ.get("NO_BUILD"):
        subprocess.run(["cargo", "build", "-q"], cwd=SY, check=True)
    (tmp / "home").mkdir()
    setup_repo()
    write_config()
    scene_file.write_text(json.dumps(SCENE))
    TOKEN = subprocess.run([str(BIN), "token", "show", "--config", str(tmp / "crowmark.toml")], env=env(),
                           capture_output=True, text=True, check=True).stdout.strip()
    start()
    _, projects = call("GET", "/api/projects")
    PROJECT = [p for p in projects if p["name"] == "webapp"][0]["id"]
    # a second workspace, added over the API (so its mode cap and max_sandboxes can be changed)
    st, b = call("POST", "/api/cm/projects", {"repo": str(host2), "name": "shop"}, timeout=120)
    assert st == 200, (st, b)
    SHOP.update(id=b["workspace"], name="shop", added=b)
    SHOP["project"] = [p for p in call("GET", "/api/projects")[1] if p["name"] == "shop"][0]["id"]
    print(f"crowmark contract tests (logs in {tmp})", flush=True)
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
