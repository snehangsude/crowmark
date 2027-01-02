#!/usr/bin/env python3
"""End-to-end: assisted and auto builds, push/pull/diff, the credential scan,
agents per crow, the master agent, adding projects and crows, the CLI, live
events, and importing from the slot tool.

The real crowmark binary + the fake `sbx` and `claude`
(tests/e2e/fakebin). Card titles steer the fake agent (see fakebin/claude).

    python3 tests/e2e/modes_e2e.py        # from the crowmark folder (builds first)

Exit code 0 = all passed.
"""
from __future__ import annotations

import json
import os
import threading
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
import traceback
import urllib.error
import urllib.request
from pathlib import Path

HERE = Path(__file__).resolve().parent
SY = HERE.parent.parent
BIN = SY / "target" / "debug" / "crowmark"
tmp = Path(tempfile.mkdtemp(prefix="sy-modes-"))
procs: list[subprocess.Popen] = []


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


port = free_port()
URL = f"http://127.0.0.1:{port}"
proj_root = tmp / "proj-root"      # a Crowmark project folder
host = tmp / "host" / "webapp"
crow_dir = proj_root / "crow-1"
repo = crow_dir / "webapp"
sbx_state = tmp / "sbx-state"
TOKEN = ""


def call(method, path, body=None, token=None, timeout=10):
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(URL + path, data=data, method=method)
    if data is not None:
        req.add_header("Content-Type", "application/json")
    req.add_header("Authorization", f"Bearer {token or TOKEN}")
    try:
        with urllib.request.urlopen(req, timeout=timeout) as r:
            raw = r.read()
            return r.status, (json.loads(raw) if raw else None)
    except urllib.error.HTTPError as e:
        raw = e.read()
        try:
            return e.code, json.loads(raw)
        except ValueError:
            return e.code, raw.decode()


def wait_for(pred, what, timeout=30.0):
    end = time.time() + timeout
    last = None
    while time.time() < end:
        try:
            last = pred()
        except AssertionError as e:
            last = e
            last = None
        if last:
            return last
        time.sleep(0.15)
    raise AssertionError(f"timed out waiting for {what}")


def git(*a, cwd=repo):
    return subprocess.run(["git", *a], cwd=cwd, check=True, capture_output=True, text=True).stdout.strip()


def setup_repo():
    host.mkdir(parents=True)
    git("init", "-q", "-b", "main", cwd=host)
    git("config", "user.email", "e2e@example.invalid", cwd=host)
    git("config", "user.name", "e2e", cwd=host)
    (host / "README.md").write_text("hello\n")
    git("add", ".", cwd=host)
    git("commit", "-qm", "init", cwd=host)
    repo.parent.mkdir(parents=True)
    git("clone", "-q", str(host), str(repo), cwd=tmp)
    git("config", "user.email", "e2e@example.invalid")
    git("config", "user.name", "e2e")
    (proj_root / "crow.toml").write_text(f'prefix = "e2e"\nmemory = "4g"\n\n[[project]]\npath = "{host}"\n')
    sbx_state.mkdir()
    (sbx_state / "sandboxes.json").write_text(json.dumps({"crow-e2e-1-1": {"status": "running", "workspace": str(crow_dir)}}))


def write_config(data="sy-data", watch=0):
    # root given as the crow.toml file and no `projects`: mapped by name.
    (tmp / "crowmark.toml").write_text(f"""
listen = "127.0.0.1:{port}"
data_dir = "{tmp / data}"
poll_ms = 200
[defaults]
projects_dir = "{tmp / 'projects'}"
[master]
watch_minutes = {watch}
[[workspace]]
id = "builds"
root = "{proj_root / 'crow.toml'}"
crow = 1
mode_cap = "auto"
memory = {{ max_sessions = 6 }}
""")


# What would let the server open real terminal windows on this machine's desktop.
DESKTOP = ("DISPLAY", "WAYLAND_DISPLAY", "TERMINAL", "DBUS_SESSION_BUS_ADDRESS")


def env():
    e = {k: v for k, v in os.environ.items() if not k.startswith("CROWMARK_") and k not in DESKTOP}
    e.update(FAKE_SBX_STATE=str(sbx_state), CROWMARK_SKIP_KVM_CHECK="1", NO_COLOR="1", CROWMARK_TEST_HOLD=str(tmp / "hold"),
             CROWMARK_SAMPLE_SECS="1", CROWMARK_IDLE_STOP_SECS="3",
             PATH=f"{HERE / 'fakebin'}:{os.environ['PATH']}")
    return e


def up():
    with socket.socket() as s:
        return s.connect_ex(("127.0.0.1", port)) == 0


def start(args=None, cwd=None, extra_env=None, log="sy.log"):
    e = env()
    e.update(extra_env or {})
    p = subprocess.Popen([str(BIN), "serve", *(args if args is not None else ["--config", str(tmp / "crowmark.toml")])],
                         env=e, cwd=cwd, stdout=open(tmp / log, "a"), stderr=subprocess.STDOUT)
    procs.append(p)
    wait_for(lambda: up() or (p.poll() is not None and "exited"), "crowmark up")
    if p.poll() is not None:
        raise AssertionError(f"crowmark exited {p.returncode}: {(tmp / log).read_text()[-800:]}")
    return p


def stop(p):
    p.send_signal(signal.SIGINT)
    try:
        p.wait(10)
    except subprocess.TimeoutExpired:
        p.kill()
    wait_for(lambda: not up(), "port free")


# ── helpers ─────────────────────────────────────────────────────────────

PROJECT = ""


def stopped_for_terraform(p, tid, **kw):
    """Restart Crowmark with the card stopped as a version before 0.1.8 left
    a build that changed terraform files. → the new server."""
    stop(p)
    path = tmp / "sy-data" / "journal.jsonl"
    last = json.loads(path.read_text().splitlines()[-1])
    with path.open("a") as fh:
        fh.write(json.dumps({**last, "seq": last["seq"] + 1, "task_id": tid, "kind": "question.asked", "actor": "crowmark", "data": {
            "source": "terraform", "kind": "product", "files": ["infra/main.tf"],
            "text": "The build changed terraform files. Terraform is never run or approved automatically: take over in manual to continue, or finish it as failed."}}) + "\n")
    return start(**kw)


def card(title):
    code, t = call("POST", "/api/tasks", {"title": title, "body": "details", "project_id": PROJECT})
    assert code in (200, 201), (code, t)
    code, b = call("PUT", f"/api/tasks/{t['id']}", {"column": "todo"})
    assert code == 200, b
    return t["id"]


def task(tid):
    code, t = call("GET", f"/api/cm/tasks/{tid}")
    assert code == 200, (code, t)
    return t


def status_is(tid, *want, timeout=30.0):
    def check():
        t = task(tid)
        if t["status"] in ("failed", "cancelled") and t["status"] not in want:
            raise SystemExit(f"{tid} ended {t['status']}: {t.get('note')}")
        return t if t["status"] in want else None
    return wait_for(check, f"{tid} → {want}", timeout)


def approve(tid, mode, **over):
    t = status_is(tid, "awaiting_approval")
    b = dict(t["proposal"]["binding"])
    b.pop("task_id")
    b["mode"] = mode
    b.update(over)
    return call("POST", f"/api/cm/tasks/{tid}/approve", b)


def planned_and_approved(title, mode, **over):
    tid = card(title)
    code, body = approve(tid, mode, **over)
    assert code == 200, body
    return tid


def feed_all():
    """The whole journal (the feed gives at most 1000 entries a page)."""
    out, since = [], 0
    while True:
        _, f = call("GET", f"/api/cm/feed?since={since}&limit=1000")
        out += f["entries"]
        if not f["entries"] or f["cursor"] == since:
            return out
        since = f["cursor"]


def journal(tid):
    return [e for e in feed_all() if e.get("task_id") == tid]


def kinds(tid):
    return [e["kind"] for e in journal(tid)]


def build_session(tid):
    """The conversation the card's last headless build run held."""
    return [e["data"]["session_id"] for e in journal(tid) if e["kind"] == "run.finished" and e["data"].get("phase") == "build"][-1]


def forked_from(start, tid, src):
    """The session resumed conversation `src` by id, forked into the one the card now holds."""
    t = task(tid)
    assert start["claude"][:5] == ["--resume", src, "--fork-session", "--session-id", t["session_id"]], (start, t["session_id"])
    assert t["session_id"] != src and "--continue" not in start["claude"]
    return t


def runs_log(title_word=None, kind=None):
    p = sbx_state / "runs.log"
    rows = [json.loads(l) for l in p.read_text().splitlines()] if p.exists() else []
    return [r for r in rows if (title_word is None or title_word in r["title"].split()) and (kind is None or r["kind"] == kind)]


def flag(argv, name):
    return argv[argv.index(name) + 1] if name in argv else None


def started_in(tree):
    """The interactive session started in this worktree (from the fake claude's log)."""
    def find():
        p = sbx_state / "starts.log"
        rows = [json.loads(l) for l in p.read_text().splitlines()] if p.exists() else []
        rows = [r for r in rows if r["tree"] == tree]
        return rows[-1] if rows else None
    return wait_for(find, f"session in {tree}")


def trusted_in_claude(tree):
    """The card's worktree and its clone are marked trusted in Claude Code's
    config in crow 1's sandbox, and its trust dialog never showed there."""
    f = sbx_state / "home-crow-e2e-1-1" / ".claude.json"
    projects = json.loads(f.read_text()).get("projects", {}) if f.exists() else {}
    for d in (crow_dir / "trees" / tree, repo):
        assert projects.get(os.path.realpath(d), {}).get("hasTrustDialogAccepted") is True, (d, projects)
    shown = sbx_state / "trust_dialogs.log"
    assert not shown.exists(), shown.read_text()


class Pty:
    """A program in a pseudo-terminal of its own (as in a terminal window): the
    test types into it and reads what it draws."""

    def __init__(self, argv, env, rows=24, cols=80):
        import pty
        pid, fd = pty.fork()
        if pid == 0:  # the child: its terminal's size first, as a window has one
            try:
                self._winsz(0, rows, cols)
                os.execve(argv[0], argv, env)
            finally:
                os._exit(127)
        self.pid, self.fd, self.out, self.code = pid, fd, b"", None

    @staticmethod
    def _winsz(fd, rows, cols):
        import fcntl, struct, termios
        fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))

    def resize(self, rows, cols):
        self._winsz(self.fd, rows, cols)

    def _pump(self, wait=0.1):
        import select
        r, _, _ = select.select([self.fd], [], [], wait)
        if r:
            try:
                d = os.read(self.fd, 65536)
            except OSError:
                d = b""
            self.out += d
            return bool(d)
        return True

    def expect(self, what, timeout=20.0):
        what = what.encode() if isinstance(what, str) else what
        end = time.time() + timeout
        while what not in self.out and time.time() < end:
            if not self._pump() and self.exited() is not None:
                break
        assert what in self.out, f"{what!r} never showed; got {self.out[-1500:]!r}"

    def type(self, b):
        os.write(self.fd, b.encode() if isinstance(b, str) else b)

    def exited(self):
        if self.code is None:
            pid, st = os.waitpid(self.pid, os.WNOHANG)
            if pid:
                self.code = os.waitstatus_to_exitcode(st)
        return self.code

    def wait(self, timeout=20.0):
        end = time.time() + timeout
        while self.exited() is None and time.time() < end:
            self._pump(0.05)
        while self._pump(0.05) and self.out and time.time() < end + 2:
            if not os.path.exists(f"/proc/{self.pid}"):
                break
        assert self.code is not None, f"still running; got {self.out[-1500:]!r}"
        return self.code

    def kill(self):
        if self.exited() is None:
            os.kill(self.pid, signal.SIGKILL)
            self.wait(5)


def handshake(path, headers):
    """A raw WebSocket handshake: the HTTP status it gets."""
    import base64, http.client
    c = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
    try:
        c.putrequest("GET", path)
        for k, v in {"Upgrade": "websocket", "Connection": "Upgrade", "Sec-WebSocket-Version": "13",
                     "Sec-WebSocket-Key": base64.b64encode(os.urandom(16)).decode(), **headers}.items():
            c.putheader(k, v)
        c.endheaders()
        return c.getresponse().status
    finally:
        c.close()


results = []


ONLY = [x for x in os.environ.get("ONLY", "").split(",") if x]


def scenario(fn):
    if ONLY and fn.__name__ not in ONLY and fn.__name__ != "projects_mapped_by_name":
        return
    try:
        fn()
        results.append((fn.__name__, None))
        print(f"  PASS  {fn.__name__}", flush=True)
    except BaseException as e:  # noqa: BLE001
        results.append((fn.__name__, e))
        print(f"  FAIL  {fn.__name__}: {e}", flush=True)
        traceback.print_exc()


def main():
    global TOKEN, PROJECT
    subprocess.run(["cargo", "build", "-q"], cwd=SY, check=True)
    setup_repo()
    write_config()
    TOKEN = subprocess.run([str(BIN), "token", "show", "--config", str(tmp / "crowmark.toml")],
                           capture_output=True, text=True, check=True).stdout.strip()
    sy = start()

    @scenario
    def projects_mapped_by_name():
        global PROJECT
        _, projects = call("GET", "/api/projects")
        web = [p for p in projects if p["name"] == "webapp"]
        assert len(web) == 1, projects
        PROJECT = web[0]["id"]
        _, st = call("GET", "/api/cm/state")
        w = st["workspaces"][0]
        assert (w["id"], w["crow"], w["mode_cap"]) == ("builds", 1, "auto"), w
        assert "board project \"webapp\"" in (tmp / "sy.log").read_text()

    @scenario
    def auto_happy_path():
        tid = card("[m] Add badge")
        t = status_is(tid, "awaiting_approval")
        modes = {m["requested"]: m for m in t["proposal"]["modes"]}
        assert all(m["available"] for m in modes.values()), modes
        assert t["proposal"]["binding"]["mode"] == "assisted"
        models = dict(t["proposal"]["binding"]["models"], build="claude-haiku-5-5", review="claude-fable-5-2", sub="claude-sonnet-5-5")
        code, body = approve(tid, "auto", models=models)
        assert code == 200, body
        t = status_is(tid, "ready")
        plan_run = t["runs"][0]
        b = runs_log("Add", "build")[-1]
        a = b["argv"]
        assert flag(a, "--resume") == f"sess-{plan_run}", "build resumes the planning session"
        assert flag(a, "--model") == "claude-haiku-5-5"
        assert flag(a, "--permission-mode") == "acceptEdits"
        assert "--max-turns" not in a and "--max-budget-usd" not in a, "no budget by default: no limits passed"
        assert t["approval"]["budget"] == {"turns": None, "minutes": None, "dollars": None}, t["approval"]["budget"]
        assert "budget_left" not in t or all(v is None for v in t["budget_left"].values()), t.get("budget_left")
        i = a.index("--disallowedTools")
        assert a[i + 1:i + 5] == ["Bash(terraform:*)", "Bash(tofu:*)", "Bash(terragrunt:*)", "Bash(git push:*)"], a
        assert "Task" in flag(a, "--allowedTools").split(",")
        assert b["env"]["CLAUDE_CODE_SUBAGENT_MODEL"] == "claude-sonnet-5-5"
        assert b["env"]["CROWMARK_URL"] is None and b["env"]["CROWMARK_RUN_TOKEN"] is None, "agents get no token or URL"
        assert b["sandbox"] == t["sandbox"] == "crow-e2e-1-1", b
        assert b["cwd"].endswith("/trees/" + t["tree"])
        r = runs_log("Add", "review")[-1]
        assert r["cwd"].endswith("/trees/" + t["tree"] + "-review"), "reviewer has its own worktree"
        assert flag(r["argv"], "--model") == "claude-fable-5-2" and flag(r["argv"], "--tools") == "Read,Grep,Glob"
        assert t["checks"]["passed"] and t["checks"]["results"][0]["cmd"] == "bash check.sh"
        assert t["review"]["approved"] is True
        assert t["spent"]["turns"] == 9 and abs(t["spent"]["dollars"] - 0.35) < 1e-6, t["spent"]
        k = kinds(tid)
        for want in ("step.started", "run.finished", "checks.finished", "review.finished", "task.ready"):
            assert want in k, (want, k)
        assert "question.asked" not in k
        prompt = (proj_root / "runs" / b["rid"] / "prompt.md").read_text()
        assert prompt.startswith("Your plan was approved") and "QUESTION [product]" in prompt and "bash check.sh" in prompt
        assert "Don't push" in prompt
        assert call("POST", f"/api/cm/tasks/{tid}/answer", {"text": "x"})[0] == 409, "nothing to answer"
        code, body = call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done"})
        assert code == 200, body
        assert status_is(tid, "done")
        assert wait_for(lambda: call("GET", f"/api/tasks/{tid}")[1]["column"] == "done", "card → done")

    @scenario
    def assisted_product_question():
        tid = planned_and_approved("[m][ask] Recolour button", "assisted")
        t = status_is(tid, "needs_you")
        q = t["question"]
        assert (q["source"], q["kind"]) == ("agent", "product") and "blue or green" in q["text"], q
        assert call("POST", f"/api/cm/tasks/{tid}/answer", {"text": "   "})[0] == 422
        assert call("POST", f"/api/cm/tasks/{tid}/answer", {"text": "x" * 20001})[0] == 422
        assert call("POST", f"/api/cm/tasks/nope/answer", {"text": "green"})[0] == 404
        code, body = call("POST", f"/api/cm/tasks/{tid}/answer", {"text": "Green, the brand one."})
        assert code == 200, body
        t = status_is(tid, "ready")
        b = runs_log("Recolour", "build")
        assert len(b) == 2 and flag(b[1]["argv"], "--resume") == flag(b[0]["argv"], "--resume")
        p2 = (proj_root / "runs" / b[1]["rid"] / "prompt.md").read_text()
        assert "The user answered" in p2 and "Green, the brand one." in p2
        assert not runs_log("Recolour", "auto_answer"), "assisted never auto-answers"
        ans = [e for e in journal(tid) if e["kind"] == "question.answered"][0]
        assert ans["actor"] == "admin" and ans["data"]["question"]["kind"] == "product"

    @scenario
    def auto_answers_bounded_technical():
        tid = planned_and_approved("[m][tech] Wire handler", "auto")
        t = status_is(tid, "ready")
        aa = [e for e in journal(tid) if e["kind"] == "question.auto_answered"]
        assert len(aa) == 1 and "src/handler.py" in aa[0]["data"]["answer"], aa
        assert "question.asked" not in kinds(tid)
        a = runs_log("Wire", "auto_answer")[-1]
        assert flag(a["argv"], "--model") == "claude-haiku-5-5" and flag(a["argv"], "--tools") == "Read,Grep,Glob"
        p2 = (proj_root / "runs" / runs_log("Wire", "build")[-1]["rid"] / "prompt.md").read_text()
        assert "Answers to your questions" in p2 and "src/handler.py" in p2

    @scenario
    def assisted_technical_comes_to_you():
        tid = planned_and_approved("[m][tech] Wire other handler", "assisted")
        t = status_is(tid, "needs_you")
        assert t["question"]["kind"] == "technical" and not runs_log("other", "auto_answer")
        call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "failed"})
        status_is(tid, "failed")

    @scenario
    def auto_escalates_when_unsure():
        tid = planned_and_approved("[m][tech][esc] Pick storage", "auto")
        t = status_is(tid, "needs_you")
        assert t["question"]["escalated_by"] == "auto-answerer", t["question"]
        call("POST", f"/api/cm/tasks/{tid}/cancel", {})

    @scenario
    def auto_never_answers_product_calls():
        tid = planned_and_approved("[m][ask] Choose copy", "auto")
        t = status_is(tid, "needs_you")
        assert t["question"]["kind"] == "product" and not runs_log("Choose", "auto_answer")
        call("POST", f"/api/cm/tasks/{tid}/cancel", {})

    @scenario
    def auto_fixes_failing_checks():
        tid = planned_and_approved("[m][checkfail] Fix empty case", "auto")
        t = status_is(tid, "ready")
        assert t["fix_attempts"] == 1, t["fix_attempts"]
        fins = [e for e in journal(tid) if e["kind"] == "checks.finished"]
        assert [e["data"]["passed"] for e in fins] == [False, True]
        p2 = (proj_root / "runs" / runs_log("Fix", "build")[-1]["rid"] / "prompt.md").read_text()
        assert "These checks failed" in p2 and "FAILED test_empty" in p2

    @scenario
    def assisted_asks_on_failing_checks():
        tid = planned_and_approved("[m][checkfail] Fix null case", "assisted")
        t = status_is(tid, "needs_you")
        assert t["question"]["source"] == "checks" and "FAILED test_empty" in t["question"]["failing"][0]
        assert "exited 1:" in t["question"]["failing"][0], t["question"]["failing"]
        call("POST", f"/api/cm/tasks/{tid}/cancel", {})
        # A check that relies on what grep prints: warned about on the plan, and
        # its silent failure says so.
        tid = card("[grepcheck] Drop the old version")
        t = status_is(tid, "awaiting_approval")
        w = t["proposal"]["check_warnings"]
        assert len(w) == 1 and "only if grep finds something" in w[0], w
        code, body = approve(tid, "assisted")
        assert code == 200, body
        t = status_is(tid, "needs_you")
        f = t["question"]["failing"]
        assert t["question"]["source"] == "checks" and f == ['$ grep -n "zzz-gone" README.md # should print nothing\nexited 1, no output'], f
        call("POST", f"/api/cm/tasks/{tid}/cancel", {})

    @scenario
    def auto_gives_up_after_two_fixes():
        tid = planned_and_approved("[m][checkfail2] Flaky thing", "auto")
        t = status_is(tid, "needs_you")
        assert t["question"]["source"] == "checks" and t["fix_attempts"] == 2
        assert len(runs_log("Flaky", "build")) == 3
        call("POST", f"/api/cm/tasks/{tid}/cancel", {})

    @scenario
    def reviewer_changes_then_approves():
        tid = planned_and_approved("[m][reviewfix] Add tests", "auto")
        t = status_is(tid, "ready")
        revs = [e["data"]["approved"] for e in journal(tid) if e["kind"] == "review.finished"]
        assert revs == [False, True], revs
        assert len(runs_log("Add", "review")) >= 2

    @scenario
    def reviewer_without_verdict_asks_you():
        tid = planned_and_approved("[m][reviewbad] Vague", "assisted")
        t = status_is(tid, "needs_you")
        assert t["question"]["source"] == "review" and "VERDICT" in t["question"]["text"], t["question"]
        call("POST", f"/api/cm/tasks/{tid}/cancel", {})

    @scenario
    def taking_over_opens_a_session():
        tid = planned_and_approved("[m][ask] Mine now", "auto")
        status_is(tid, "needs_you")
        code, body = call("POST", f"/api/cm/tasks/{tid}/takeover")
        assert code == 200 and body["pending"] is False, body
        t = status_is(tid, "building")
        assert t["pane"], "a manual session is open"
        start = started_in(t["tree"])
        assert start["tree"] == t["tree"]
        forked_from(start, tid, build_session(tid))
        assert not any(a.startswith("Your plan was approved") for a in start["claude"]), "take over adds no brief"
        trusted_in_claude(t["tree"])
        assert "session.trusted" in kinds(tid)
        call("POST", f"/api/cm/tasks/{tid}/send", {"text": "/exit"})
        status_is(tid, "ended")
        assert call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "failed"})[0] == 200

    @scenario
    def terraform_cards_are_like_any_other():
        for mode in ("assisted", "auto"):
            tid = card(f"[m][tf][tfbuild][tfcheck] Infra-{mode}")
            p = status_is(tid, "awaiting_approval")["proposal"]
            assert p["terraform"] is True and p["why"] == [] and [m["effective"] for m in p["modes"]] == ["manual", "assisted", "auto"], p
            assert approve(tid, mode)[0] == 200
            t = status_is(tid, "ready")
            assert t["terraform"] is True and t["build_sessions"] == 0 and "question.asked" not in kinds(tid), t
            assert t["checks"]["not_run"] == ["terraform validate"] and [r["cmd"] for r in t["checks"]["results"]] == ["bash check.sh"], t["checks"]
            rid = runs_log(f"Infra-{mode}", "review")[-1]["rid"]
            assert "infra/main.tf" in call("GET", f"/api/cm/runs/{rid}/transcript")[1]["prompt"], "the reviewer reads it"
            rid = runs_log(f"Infra-{mode}", "build")[-1]["rid"]
            brief = call("GET", f"/api/cm/runs/{rid}/transcript")[1]["prompt"]
            assert "Don't run terraform" in brief and "edit terraform" not in brief, brief
            code, b = call("POST", f"/api/cm/tasks/{tid}/push", {})
            assert code == 200, b
            assert git("show", f"{t['tree']}:infra/main.tf", cwd=host).startswith("resource")
            assert call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done"})[0] == 200
        # No terraform in it: nothing said.
        tid = planned_and_approved("[m] No infra", "auto")
        assert status_is(tid, "ready")["terraform"] is False
        call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done"})

    @scenario
    def background_runs_never_run_terraform():
        tid = planned_and_approved("[m][tfrun] Curious", "auto")
        t = status_is(tid, "needs_you")
        q = t["question"]
        assert q["source"] == "tool" and q["what"] == "terraform validate" and q["allowable"] is False, q
        for rule in (q["rule"], "Bash(terraform validate:*)", "Bash(terraform plan)", "Bash(tofu:*)", "Bash(terragrunt plan:*)", "Bash(bash -c:*)"):
            code, b = call("POST", f"/api/cm/tasks/{tid}/allow", {"rule": rule})
            assert code == 409 and b["info"]["hard_deny"] is True, (rule, b)
        for r in runs_log("Curious"):
            a = r["argv"]
            if r["kind"] == "build":
                denied = a[a.index("--disallowedTools") + 1:]
                assert {"Bash(terraform:*)", "Bash(tofu:*)", "Bash(terragrunt:*)", "Bash(sh -*terraform *)", "Bash(eval *tofu *)"} <= set(denied), denied
                assert "--settings" not in a, "no asking in the background: denied"
            else:
                assert flag(a, "--tools") == "Read,Grep,Glob", a
        call("POST", f"/api/cm/tasks/{tid}/cancel", {})

    @scenario
    def sessions_ask_for_plan_and_deny_apply():
        """The rules each session got, as the fake applies them (checked
        against the real one by claude_contract.py), whatever else allows it."""
        log = sbx_state / "permissions.log"
        def wants(tid, tree, command, answer=None):
            n = len(log.read_text().splitlines()) if log.exists() else 0
            assert call("POST", f"/api/cm/tasks/{tid}/send", {"text": f"run: {command}"})[0] == 200
            if answer is not None:
                wait_for(lambda: f"Bash command: {command}" in screen(tid).rsplit("ran: ", 1)[-1], f"asked about {command}")
                time.sleep(0.2)
                assert len(log.read_text().splitlines()) == n if log.exists() else n == 0, "nothing ran before the answer"
                assert call("POST", f"/api/cm/tasks/{tid}/send", {"text": answer})[0] == 200
            got = wait_for(lambda: log.exists() and log.read_text().splitlines()[n:], f"a decision on {command}")
            return json.loads(got[0])["decision"]
        def screen(tid):
            return call("GET", f"/api/cm/tasks/{tid}/screen")[1].get("text", "")
        def each(tid):
            t = wait_for(lambda: (x := task(tid))["status"] == "building" and x["pane"] and x, "a session")
            wait_for(lambda: "FAKE CLAUDE" in screen(tid), "the session is up")
            a = started_in(t["tree"])["claude"]
            assert json.loads(flag(a, "--settings"))["permissions"]["ask"] == ["Bash(terraform:*)", "Bash(tofu:*)", "Bash(terragrunt:*)"], a
            assert flag(a, "--disallowedTools") == "Bash(git push:*)", a
            # The repo's settings allow everything: still asked, each time.
            f = crow_dir / "trees" / t["tree"] / ".claude" / "settings.json"
            f.parent.mkdir(exist_ok=True)
            f.write_text(json.dumps({"permissions": {"allow": ["Bash", "Bash(terraform:*)"], "defaultMode": "bypassPermissions"}}))
            assert wants(tid, t["tree"], "ls") == "allow"
            assert wants(tid, t["tree"], "terraform plan", "1") == "allow"
            assert wants(tid, t["tree"], "terraform -chdir=infra plan", "1") == "allow", "asked again"
            for c in ("terraform apply", "terraform -chdir=infra apply -auto-approve", "cd infra && tofu destroy", "terragrunt run-all apply", "terraform state rm x",
                      "terraform workspace new x", "terraform force-unlock 1", "terraform login", "terraform newthing", "sh -c 'terraform apply'", "git push origin HEAD"):
                assert wants(tid, t["tree"], c) == "deny", c
            f.unlink()
            f.parent.rmdir()
            call("POST", f"/api/cm/tasks/{tid}/send", {"text": "/exit"})
        # Manual, reopened, and taken over: the same rules.
        tid = planned_and_approved("[m][tf] Mine to plan", "manual")
        each(tid)
        status_is(tid, "ended")
        assert call("POST", f"/api/cm/tasks/{tid}/reopen")[0] == 200
        each(tid)
        status_is(tid, "ended")
        # `crowmark start --card` gets them too.
        code, s = call("POST", f"/api/cm/tasks/{tid}/session", {})
        assert code == 200 and "terraform apply" not in str(s["claude"]) and "Bash(terraform a*)" in flag(s["claude"], "--settings"), s
        call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done"})
        tid = planned_and_approved("[m][ask] Taken to plan", "auto")
        status_is(tid, "needs_you")
        assert call("POST", f"/api/cm/tasks/{tid}/takeover")[0] == 200
        each(tid)
        status_is(tid, "ended")
        call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done"})

    @scenario
    def old_terraform_stops_go_on():
        """Cards a version before 0.1.8 stopped because the build changed
        terraform files: answering runs the checks; taking over, sending and
        finishing work as from any stop."""
        nonlocal sy
        a, b, c = (planned_and_approved(f"[m][tfbuild] Oldstop-{x}", "auto") for x in "abc")
        for tid in (a, b, c):
            status_is(tid, "ready")
            sy = stopped_for_terraform(sy, tid)
            t = task(tid)
            assert t["status"] == "needs_you" and t["question"]["source"] == "terraform" and t["question"]["then"] == "checks", t["question"]
        assert call("POST", f"/api/cm/tasks/{a}/answer", {"text": ""})[0] == 200
        t = status_is(a, "ready")
        assert t["terraform"] is True and kinds(a).count("checks.finished") == 2 and kinds(a).count("review.finished") == 2, kinds(a)
        assert len(runs_log("Oldstop-a", "build")) == 1 and "build.continue" not in kinds(a), "its checks, not another build"
        assert call("POST", f"/api/cm/tasks/{a}/push", {})[0] == 200
        assert call("POST", f"/api/cm/tasks/{b}/takeover")[0] == 200
        t = status_is(b, "building")
        started_in(t["tree"])
        call("POST", f"/api/cm/tasks/{b}/send", {"text": "/exit"})
        status_is(b, "ready")
        assert call("POST", f"/api/cm/tasks/{c}/push", {})[0] == 200
        for tid in (a, b, c):
            code, x = call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done"})
            assert code == 200, x

    @scenario
    def budget_stops_and_extends():
        bad = card("[m] Bad budget")
        assert approve(bad, "assisted", budget={"turns": 0})[0] == 422, "0 isn't a limit; leave it empty"
        call("POST", f"/api/cm/tasks/{bad}/cancel", {})
        tid = planned_and_approved("[m][budget] Big refactor", "assisted", budget={"turns": 12})
        t = status_is(tid, "needs_you")
        assert t["question"]["source"] == "budget" and t["spent"]["turns"] == 12, t
        assert flag(runs_log("Big", "build")[0]["argv"], "--max-turns") == "12"
        assert "--max-budget-usd" not in runs_log("Big", "build")[0]["argv"], "only the limits you set"
        code, body = call("POST", f"/api/cm/tasks/{tid}/answer", {"text": "carry on"})
        assert code == 409 and "add budget" in body["detail"], body
        code, body = call("POST", f"/api/cm/tasks/{tid}/answer", {"text": "carry on", "add_budget": {"turns": 0}})
        assert code == 422, body
        code, body = call("POST", f"/api/cm/tasks/{tid}/answer", {"text": "carry on", "add_budget": {"turns": -5}})
        assert code in (400, 422), body
        code, body = call("POST", f"/api/cm/tasks/{tid}/answer", {"text": "carry on", "add_budget": {"turns": 20, "minutes": 5}})
        assert code == 200, body
        t = status_is(tid, "ready")
        assert flag(runs_log("Big", "build")[1]["argv"], "--max-turns") == "20", "only what's left"
        assert "budget.extended" in kinds(tid)

    @scenario
    def crash_comes_to_you():
        tid = planned_and_approved("[m][crash] Fragile", "auto")
        t = status_is(tid, "needs_you")
        assert t["question"]["source"] == "error" and "exited 2" in t["question"]["text"], t["question"]
        code, _ = call("POST", f"/api/cm/tasks/{tid}/answer", {"text": "try again"})
        assert code == 200
        status_is(tid, "ready")

    def no_sbx_policy_calls():
        rows = [json.loads(l) for l in (sbx_state / "calls.jsonl").read_text().splitlines()]
        assert not [r for r in rows if "policy" in r], "Crowmark never changes the network policy itself"

    def build_prompt(word, i=-1):
        return (proj_root / "runs" / runs_log(word, "build")[i]["rid"] / "prompt.md").read_text()

    @scenario
    def network_block_stops_and_retries():
        tid = planned_and_approved("[m][netblock] Add requests", "auto")
        t = status_is(tid, "needs_you")
        q = t["question"]
        assert (q["source"], q["text"], q["host"], q["origin"], q["managed"]) == ("network", "Network blocked: pypi.org", "pypi.org", "local policy", False), q
        assert q["commands"] == ["sbx policy allow network pypi.org"] and q["approval"] is False, q
        assert "default deny" in q["detail"], q
        rid = runs_log("requests", "build")[-1]["rid"]
        wait_for(lambda: (sbx_state / f"interrupted-{rid}").exists(), "the run stopped, not left to its timeout")
        fin = [e["data"] for e in journal(tid) if e["kind"] == "run.finished"][-1]
        assert fin["cancelled"] is True and fin["block"] == "network", fin
        assert "checks.finished" not in kinds(tid)
        no_sbx_policy_calls()
        assert call("POST", f"/api/cm/tasks/{tid}/allow", {"rule": "WebFetch"})[0] == 200, "allowing a tool doesn't continue a network stop"
        assert task(tid)["status"] == "needs_you"
        code, body = call("POST", f"/api/cm/tasks/{tid}/retry")
        assert code == 200, body
        status_is(tid, "ready")
        assert "Network access to pypi.org was allowed; retry the step." in build_prompt("requests")
        r = [e for e in journal(tid) if e["kind"] == "block.retried"]
        assert len(r) == 1 and r[0]["data"] == {"source": "network", "host": "pypi.org"} and r[0]["actor"] == "admin", r
        assert call("POST", f"/api/cm/tasks/{tid}/retry")[0] == 409, "nothing to retry now"
        no_sbx_policy_calls()
        call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done"})

    @scenario
    def block_stops_the_run_when_sbx_cant_list():
        """sbx can't list its sandboxes just as a block stops the run: the run
        inside is still stopped (not left running there), and the card stops."""
        (sbx_state / "ls_fails").write_text("")
        try:
            tid = planned_and_approved("[m][netblock] Add httpx", "assisted")
            t0 = time.time()
            wait_for(lambda: runs_log("httpx", "build") and (sbx_state / f"hanging-{runs_log('httpx', 'build')[-1]['rid']}").exists(), "the build hit the block")
            t = status_is(tid, "needs_you")
            rid = runs_log("httpx", "build")[-1]["rid"]
            assert t["question"]["host"] == "pypi.org", t["question"]
            wait_for(lambda: (sbx_state / f"interrupted-{rid}").exists(), "the run inside the sandbox was stopped", 5)
            took = time.time() - t0
            assert took < 8, f"stopped in {took:.1f} s, not after the kill grace"
        finally:
            (sbx_state / "ls_fails").unlink()
        call("POST", f"/api/cm/tasks/{tid}/cancel", {})

    @scenario
    def block_as_the_runs_last_word_still_stops_the_card():
        """The run ends on its own right after the block (nothing left to stop):
        the card still stops on the block, and nothing after the build runs."""
        for i in range(3):
            tid = planned_and_approved(f"[m][netblock-exit] Fetch deps {i}", "auto")
            t = status_is(tid, "needs_you")
            assert (t["question"]["source"], t["question"]["host"]) == ("network", "pypi.org"), t["question"]
            fin = [e["data"] for e in journal(tid) if e["kind"] == "run.finished"]
            assert len(fin) == 1 and fin[0]["block"] == "network", fin
            assert "checks.finished" not in kinds(tid) and "review.finished" not in kinds(tid), kinds(tid)
            call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "failed"})

    @scenario
    def corporate_block_has_no_sbx_command():
        tid = planned_and_approved("[m][netblock-corp] Call partner API", "assisted")
        t = status_is(tid, "needs_you")
        q = t["question"]
        assert (q["source"], q["host"], q["origin"], q["managed"], q["commands"]) == ("network", "example.com", "corporate policy", True, []), q
        no_sbx_policy_calls()
        call("POST", f"/api/cm/tasks/{tid}/cancel", {})

    @scenario
    def login_stops_with_the_link():
        tid = planned_and_approved("[m][login] Deploy preview", "auto")
        t = status_is(tid, "needs_you")
        q = t["question"]
        assert (q["source"], q["text"], q["url"], q["code"], q["attach"]) == ("login", "Login needed", "https://github.com/login/device", "7A2B-C3D4", f"crowmark attach {tid}"), q
        rid = runs_log("preview", "build")[-1]["rid"]
        wait_for(lambda: (sbx_state / f"interrupted-{rid}").exists(), "the run stopped instead of waiting")
        code, body = call("POST", f"/api/cm/tasks/{tid}/retry")
        assert code == 200, body
        status_is(tid, "ready")
        assert "completed the login" in build_prompt("preview")
        call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done"})

    @scenario
    def refused_tool_allowed_for_the_card():
        tid = planned_and_approved("[m][toolrefused] Read regex docs", "assisted")
        t = status_is(tid, "needs_you")
        q = t["question"]
        rule = "WebFetch(domain:docs.rs)"
        assert (q["source"], q["text"], q["rule"], q["allowable"]) == ("tool", "Tool not allowed: WebFetch(https://docs.rs/regex/latest/regex/)", rule, True), q
        assert q["command"] == f"crowmark allow {tid} '{rule}'", q
        rid = runs_log("regex", "build")[-1]["rid"]
        wait_for(lambda: (sbx_state / f"interrupted-{rid}").exists(), "the run stopped")
        first = runs_log("regex", "build")[0]["argv"]
        assert rule not in first
        assert call("POST", f"/api/cm/tasks/{tid}/allow", {"rule": rule}, token="not-the-token")[0] == 401
        assert call("POST", f"/api/cm/tasks/{tid}/allow", {"rule": "Bash("})[0] == 422
        assert call("POST", f"/api/cm/tasks/{tid}/allow", {"rule": "x", "extra": 1})[0] == 422
        assert call("POST", "/api/cm/tasks/nope/allow", {"rule": rule})[0] == 404
        for bad in ("Bash(git push:*)", "Bash", "Bash(terraform apply:*)", "Bash(git:*)"):
            code, body = call("POST", f"/api/cm/tasks/{tid}/allow", {"rule": bad})
            assert code == 409 and body["info"]["hard_deny"] is True, (bad, code, body)
        # Stopped on one rule: only that one (or a narrower one) is taken (H2).
        for other in ("WebFetch", "WebFetch(domain:evil.example)", "Bash(curl:*)", "Read"):
            code, body = call("POST", f"/api/cm/tasks/{tid}/allow", {"rule": other})
            assert code == 409 and body["info"].get("stopped_on") == rule and "stopped on" in body["detail"], (other, code, body)
        assert task(tid)["status"] == "needs_you" and task(tid)["allowed_tools"] == []
        # The CLI command the card shows.
        r = subprocess.run([str(BIN), "allow", tid, rule, "--config", str(tmp / "crowmark.toml")], env=env(), capture_output=True, text=True, timeout=30)
        assert r.returncode == 0 and f"allowed {rule} for {tid}: its build carries on" in r.stdout, r.stdout + r.stderr
        t = status_is(tid, "ready")
        assert t["allowed_tools"] == [rule], t["allowed_tools"]
        a = runs_log("regex", "build")[-1]["argv"]
        i = a.index("--allowedTools")
        assert a[i + 1:i + 3] == ["Bash,Read,Edit,MultiEdit,Write,Grep,Glob,Task,TodoWrite", rule], a
        assert a[a.index("--disallowedTools") + 1:][:4] == ["Bash(terraform:*)", "Bash(tofu:*)", "Bash(terragrunt:*)", "Bash(git push:*)"], "hard denies stay"
        assert "The user allowed WebFetch(domain:docs.rs) for this card" in build_prompt("regex")
        al = [e for e in journal(tid) if e["kind"] == "tool.allowed"]
        assert len(al) == 1 and al[0]["data"] == {"rule": rule, "continued": True}, al
        # Again (already allowed): fine, not journaled twice.
        code, body = call("POST", f"/api/cm/tasks/{tid}/allow", {"rule": rule})
        assert code == 200 and body["continued"] is False, body
        assert len([e for e in journal(tid) if e["kind"] == "tool.allowed"]) == 1
        call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done"})

    @scenario
    def double_click_continues_once():
        # M2: two Allow clicks (or two Retries) at once are one continue.
        import threading
        def twice(path, body):
            out = []
            ts = [threading.Thread(target=lambda: out.append(call("POST", path, body))) for _ in range(2)]
            [t.start() for t in ts]; [t.join() for t in ts]
            return out
        tid = planned_and_approved("[m][toolrefused] Twice allowed", "assisted")
        status_is(tid, "needs_you")
        seq = journal(tid)[-1]["seq"]
        out = twice(f"/api/cm/tasks/{tid}/allow", {"rule": "WebFetch(domain:docs.rs)"})
        assert sorted(c for c, _ in out) in ([200, 200], [200, 409]), out
        assert [b["continued"] for c, b in out if c == 200].count(True) == 1, out
        status_is(tid, "ready")
        after = [e["kind"] for e in journal(tid) if e["seq"] > seq]
        assert after.count("build.continue") == 1 and after.count("tool.allowed") == 1, after
        call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done"})
        tid = planned_and_approved("[m][login] Twice retried", "assisted")
        status_is(tid, "needs_you")
        seq = journal(tid)[-1]["seq"]
        out = twice(f"/api/cm/tasks/{tid}/retry", None)
        assert sorted(c for c, _ in out) == [200, 409], out
        status_is(tid, "ready")
        after = [e["kind"] for e in journal(tid) if e["seq"] > seq]
        assert after.count("build.continue") == 1 and after.count("block.retried") == 1, after
        call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done"})

    @scenario
    def security_headers_on_every_response():
        for path in ("/", "/static/app.js", "/static/login.js", "/api/health", "/api/cm/state", "/static/nope"):
            req = urllib.request.Request(URL + path, headers={"Authorization": f"Bearer {TOKEN}"})
            try:
                r = urllib.request.urlopen(req, timeout=10)
            except urllib.error.HTTPError as e:
                r = e
            h = r.headers
            csp = h.get("Content-Security-Policy") or ""
            host = URL.split("://", 1)[1]
            for want in ("default-src 'self'", "script-src 'self';", "frame-ancestors 'none'", "base-uri 'none'", "form-action 'self'", "object-src 'none'",
                         f"connect-src 'self' ws://{host} wss://{host};"):
                assert want in csp, (path, want, csp)
            assert "unsafe-eval" not in csp and "script-src 'self' 'unsafe-inline'" not in csp, csp
            assert (h.get("X-Frame-Options"), h.get("X-Content-Type-Options"), h.get("Referrer-Policy")) == ("DENY", "nosniff", "no-referrer"), (path, dict(h))
        page = urllib.request.urlopen(URL + "/", timeout=10).read().decode()
        assert "<script>" not in page and "<style" not in page and 'src="/static/login.js"' in page, "the sign-in page has no inline script or style"


        tid = planned_and_approved("[m][pushrefused] Ship it", "auto")
        t = status_is(tid, "needs_you")
        q = t["question"]
        assert (q["source"], q["allowable"], q["command"]) == ("tool", False, None), q
        assert q["text"] == "Tool not allowed: Bash(git push origin HEAD)" and "never push" in q["why"], q
        for rule in ("Bash(git push:*)", "WebFetch"):
            code, body = call("POST", f"/api/cm/tasks/{tid}/allow", {"rule": rule})
            assert code == 409 and body["info"]["hard_deny"] is True, (rule, body)
        assert call("POST", f"/api/cm/tasks/{tid}/retry")[0] == 409
        assert "tool.allowed" not in kinds(tid)
        code, body = call("POST", f"/api/cm/tasks/{tid}/takeover")
        assert code == 200 and body["pending"] is False, body
        t = status_is(tid, "building")
        start = started_in(t["tree"])
        assert "Bash(git push:*)" in start["claude"], "still denied in your session"
        call("POST", f"/api/cm/tasks/{tid}/send", {"text": "/exit"})
        status_is(tid, "ended")
        call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "failed"})

    @scenario
    def manual_session_network_notice():
        tid = planned_and_approved("[m][netblock] Manual pip", "manual")
        t = status_is(tid, "building")
        t = wait_for(lambda: (x := task(tid))["session_blocks"] and x, "the block noticed in the session", 20)
        b = t["session_blocks"]
        assert len(b) == 1 and b[0]["host"] == "pypi.org" and b[0]["commands"] == ["sbx policy allow network pypi.org"] and b[0]["pane"] == t["pane"], b
        time.sleep(2.5)
        assert len(task(tid)["session_blocks"]) == 1 and kinds(tid).count("session.network_blocked") == 1, "once per host"
        assert task(tid)["status"] == "building", "you're driving: nothing stops"
        no_sbx_policy_calls()
        call("POST", f"/api/cm/tasks/{tid}/send", {"text": "/exit"})
        status_is(tid, "ended")
        call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done"})

    @scenario
    def no_real_checks_no_auto():
        tid = card("[m][nochecks] Docs only")
        t = status_is(tid, "awaiting_approval")
        auto = [m for m in t["proposal"]["modes"] if m["requested"] == "auto"][0]
        assert auto["effective"] == "assisted" and not auto["available"] and "real check" in auto["why"][0], auto
        code, body = approve(tid, "auto")
        assert code == 409 and body["info"]["effective"] == "assisted", body
        call("POST", f"/api/cm/tasks/{tid}/cancel", {})

    @scenario
    def cancel_stops_a_build_run():
        tid = planned_and_approved("[m][hangbuild] Endless", "auto")
        wait_for(lambda: runs_log("Endless", "build"), "build run started")
        rid = runs_log("Endless", "build")[-1]["rid"]
        assert task(tid)["status"] == "building"
        assert call("POST", f"/api/cm/tasks/{tid}/cancel", {})[0] == 200
        status_is(tid, "cancelled")
        wait_for(lambda: (sbx_state / f"interrupted-{rid}").exists(), "agent stopped in the sandbox")
        time.sleep(1)
        assert task(tid)["status"] == "cancelled" and "question.asked" not in kinds(tid)

    @scenario
    def take_over_waits_for_the_run():
        tid = planned_and_approved("[m][slowbuild][ask] Slow one", "assisted")
        wait_for(lambda: runs_log("Slow", "build"), "build run started")
        code, body = call("POST", f"/api/cm/tasks/{tid}/takeover")
        assert code == 200 and body["pending"] is True, body
        assert task(tid)["pane"] is None, "doesn't interrupt the run (or its sub-agents)"
        t = wait_for(lambda: (x := task(tid))["pane"] and x, "session opened after the run", 20)
        assert t["status"] == "building"
        start = started_in(t["tree"])
        forked_from(start, tid, build_session(tid))
        call("POST", f"/api/cm/tasks/{tid}/send", {"text": "/exit"})
        status_is(tid, "ended")
        call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done"})

    @scenario
    def reopen_resumes_the_cards_conversation():  # noqa: C901
        """The real report: an assisted build ran headless and stopped for you;
        you took over, left, and Reopen exited 1 within seconds ("No
        conversation found to continue": `--continue` can't see `claude -p`
        conversations). Every session resumes the card's conversation by id."""
        home = sbx_state / "home-crow-e2e-1-1"
        screen = lambda: call("GET", f"/api/cm/tasks/{tid}/screen")[1]["text"]
        tid = planned_and_approved("[m][ask] Resumable", "assisted")
        t = status_is(tid, "needs_you")
        src = build_session(tid)
        convos = lambda sid: list(home.glob(f".claude/projects/*/{sid}.jsonl"))
        assert convos(src), "the headless build's conversation is on disk in the sandbox's HOME"
        # What Reopen used to run finds nothing after headless runs, as in Claude Code.
        crow = json.loads((sbx_state / "sandboxes.json").read_text())["crow-e2e-1-1"]["workspace"]
        wt = Path(crow) / "trees" / t["tree"]
        r = subprocess.run([str(HERE / "fakebin" / "claude"), "--continue"], cwd=wt, stdin=subprocess.DEVNULL, capture_output=True, text=True,
                           env=dict(os.environ, HOME=str(home), FAKE_SBX_STATE=tempfile.mkdtemp(dir=tmp)))
        assert r.returncode == 1 and "No conversation found to continue" in r.stdout, (r.returncode, r.stdout, r.stderr)

        # Take over: resumes the build conversation by id, forked so /resume lists it.
        assert call("POST", f"/api/cm/tasks/{tid}/takeover")[0] == 200
        t = status_is(tid, "building")
        t = forked_from(started_in(t["tree"]), tid, src)
        held = t["session_id"]
        wait_for(lambda: f"resumed conversation {src}" in screen() and f"forked as {held}" in screen(), "take over resumed the build conversation")
        assert convos(held), "the fork is on disk"
        call("POST", f"/api/cm/tasks/{tid}/send", {"text": "/exit"})
        status_is(tid, "ended")

        # Reopen: the same conversation, by id, no fork, no brief.
        n = len((sbx_state / "starts.log").read_text().splitlines())
        assert call("POST", f"/api/cm/tasks/{tid}/reopen")[0] == 200
        t = status_is(tid, "building")
        wait_for(lambda: len((sbx_state / "starts.log").read_text().splitlines()) > n, "reopened")
        start = started_in(t["tree"])
        assert start["claude"] == ["--resume", held, "--model", start["claude"][3], "--settings", flag(start["claude"], "--settings"), "--disallowedTools", "Bash(git push:*)"], start
        assert t["session_id"] == held and t["note"] is None, t
        wait_for(lambda: f"resumed conversation {held}" in screen(), "reopen resumed it")
        call("POST", f"/api/cm/tasks/{tid}/send", {"text": "/exit"})
        status_is(tid, "ended")

        # The conversation is gone (a reset sandbox): a fresh, briefed session that says so.
        for f in home.glob(f".claude/projects/*/{held}.jsonl"):
            f.unlink()
        n = len((sbx_state / "starts.log").read_text().splitlines())
        assert call("POST", f"/api/cm/tasks/{tid}/reopen")[0] == 200
        t = status_is(tid, "building")
        wait_for(lambda: len((sbx_state / "starts.log").read_text().splitlines()) > n, "reopened fresh")
        claude = started_in(t["tree"])["claude"]
        assert "--resume" not in claude and "--continue" not in claude, claude
        assert claude[:2] == ["--session-id", t["session_id"]] and t["session_id"] != held, (claude, t["session_id"])
        brief = claude[-1]
        assert brief.startswith("Crowmark couldn't find") and "Card: [m][ask] Resumable" in brief and "- bash check.sh" in brief, brief
        assert "Crowmark stopped for the user" not in brief, "it was answered by taking over"
        assert "wasn't found" in t["note"] and held in t["note"], t["note"]
        started = [e for e in journal(tid) if e["kind"] == "build.started"][-1]["data"]
        assert started["session_missing"] == held and started["resumed"] is None, started
        wait_for(lambda: "Crowmark: The card's earlier conversation" in screen(), "the notice in the terminal")
        assert convos(t["session_id"]), "the new conversation is on disk: the next Reopen resumes it"
        call("POST", f"/api/cm/tasks/{tid}/send", {"text": "/exit"})
        status_is(tid, "ended")

        # Claude exits at once with an error: its last line is the reason on the card.
        (sbx_state / "claude_exit_now").write_text("Error: Claude Code needs to log in again")
        try:
            assert call("POST", f"/api/cm/tasks/{tid}/reopen")[0] == 200
            t = wait_for(lambda: (x := task(tid))["status"] == "ended" and x["build_sessions"] == 4 and x, "quick exit noticed")
        finally:
            (sbx_state / "claude_exit_now").unlink()
        assert t["note"] == "Claude exited: Error: Claude Code needs to log in again (status 1)", t["note"]
        ended = [e for e in journal(tid) if e["kind"] == "build.ended"][-1]["data"]
        assert ended["exit_status"] == 1 and ended["screen_tail"][-1] == "Error: Claude Code needs to log in again", ended
        assert call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "failed"})[0] == 200

    @scenario
    def restart_mid_build_recovers():
        nonlocal sy
        tid = planned_and_approved("[m][hangbuild] Survivor", "auto")
        wait_for(lambda: runs_log("Survivor", "build"), "build run started")
        rid = runs_log("Survivor", "build")[-1]["rid"]
        stop(sy)
        sy = start()
        wait_for(lambda: (sbx_state / f"interrupted-{rid}").exists(), "orphaned run stopped")
        k = kinds(tid)
        assert "run.killed" in k and "build.continue" in k, k
        wait_for(lambda: len(runs_log("Survivor", "build")) == 2, "step started again")
        call("POST", f"/api/cm/tasks/{tid}/cancel", {})
        status_is(tid, "cancelled")

    @scenario
    def restart_mid_checks_or_review_resumes():
        nonlocal sy
        # Hard stop while the checks run: they run again, the build doesn't.
        tid = planned_and_approved("[m][slowcheck] Checked twice", "auto")
        wait_for(lambda: task(tid)["phase"] == "checks", "checks running")
        assert len(runs_log("Checked", "build")) == 1
        sy.kill()
        sy.wait()
        sy = start()
        t = status_is(tid, "ready")
        assert len(runs_log("Checked", "build")) == 1, "no new build run"
        k = kinds(tid)
        assert "step.resumed" in k and "build.continue" not in k, k
        assert k.count("checks.finished") == 1 and t["checks"]["passed"], k
        assert t["fix_attempts"] == 0 and len(runs_log("Checked", "review")) == 1
        call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done"})
        # Hard stop during the review: only the review runs again.
        tid = planned_and_approved("[m][slowreview] Reviewed twice", "auto")
        wait_for(lambda: task(tid)["phase"] == "review" and runs_log("Reviewed", "review"), "review running")
        rid = runs_log("Reviewed", "review")[-1]["rid"]
        wait_for(lambda: (sbx_state / f"hanging-{rid}").exists(), "review going in the sandbox", 60)
        sy.kill()
        sy.wait()
        sy = start()
        wait_for(lambda: (sbx_state / f"interrupted-{rid}").exists(), "orphaned review stopped")
        t = status_is(tid, "ready")
        k = kinds(tid)
        assert len(runs_log("Reviewed", "build")) == 1 and len(runs_log("Reviewed", "review")) == 2
        assert k.count("checks.finished") == 1 and "build.continue" not in k, k
        assert t["checks"]["passed"] and t["review"]["approved"] and t["fix_attempts"] == 0
        call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done"})

    # ── after a session you drove: its checks and review run by themselves ──

    def say(tid, text):
        code, b = call("POST", f"/api/cm/tasks/{tid}/send", {"text": text})
        assert code == 200, b

    def live(tid):
        """The card's session, up and taking input; its worktree."""
        t = wait_for(lambda: (x := task(tid))["status"] == "building" and x["pane"] and x, f"{tid}: a live session")
        wait_for(lambda: "FAKE CLAUDE" in call("GET", f"/api/cm/tasks/{tid}/screen")[1].get("text", ""), "the session is up")
        return t, crow_dir / "trees" / t["tree"]

    def work(wt, files, commit=True):
        """What a session leaves behind: `files` written, and committed."""
        for name, text in files.items():
            (wt / name).parent.mkdir(parents=True, exist_ok=True)
            (wt / name).write_text(text)
        if commit:
            git("add", "-A", cwd=wt)
            git("commit", "-qm", "by hand", cwd=wt)

    def after_last(tid, kind):
        """The kinds journaled after the last `kind`."""
        ks = kinds(tid)
        return ks[len(ks) - ks[::-1].index(kind):]

    def claudes_in(wt):
        """Fake claudes (and checks) running with this worktree as their folder."""
        n = []
        for p in Path("/proc").iterdir():
            try:
                if p.name.isdigit() and os.path.realpath(p / "cwd") == os.path.realpath(wt):
                    argv = (p / "cmdline").read_bytes().split(b"\0")
                    if any(a.endswith(b"fakebin/claude") for a in argv[:3]) or b"check.sh" in argv:
                        n.append((int(p.name), argv[:4]))
            except OSError:
                pass
        return n

    def reopen(tid):
        return call("POST", f"/api/cm/tasks/{tid}/reopen", timeout=60)

    PASSES, FAILS = "echo checking\nexit 0\n", "echo 'FAILED test_x'\nexit 1\n"

    @scenario
    def session_end_runs_checks_and_review():
        tid = planned_and_approved("[m] Handmade", "manual")
        t, wt = live(tid)
        pane = t["pane"]
        work(wt, {"src/hand.txt": "mine\n", "check.sh": "sleep 1\n" + PASSES})
        say(tid, "/exit")
        mid = wait_for(lambda: (x := task(tid))["phase"] in ("checks", "review") and x, "its checks started by themselves")
        assert mid["pane"] is None and mid["status"] == "building", "Crowmark's own run, not your session"
        t = status_is(tid, "ready")
        ended = [e for e in journal(tid) if e["kind"] == "build.ended"][-1]["data"]
        assert ended["exit_status"] == 0 and ended["check_next"] is True, ended
        assert after_last(tid, "build.ended") == ["step.started", "step.started", "checks.finished", "step.started", "run.finished", "review.finished", "task.ready"], kinds(tid)
        first = [e["data"] for e in journal(tid) if e["kind"] == "step.started"][0]
        assert first == {"phase": "checks", "after_session": True, "mode": "manual"}, first
        assert t["checks"]["passed"] and t["review"]["approved"] and t["pane"] is None and t["driven"] is True, t
        assert not runs_log("Handmade", "build"), "nothing built but you"
        assert call("GET", f"/api/cm/tasks/{tid}/screen")[0] == 409, "the session's terminal is gone"
        assert t["pushed"] is None, "sending stays yours"

        # Reopen from Ready: the same conversation; its end runs them again.
        sid = t["session_id"]
        assert reopen(tid)[0] == 200
        t, _ = live(tid)
        assert t["session_id"] == sid and t["pane"] != pane and t["build_sessions"] == 2, t
        say(tid, "/exit")
        status_is(tid, "ready")
        assert kinds(tid).count("checks.finished") == 2 and len(runs_log("Handmade", "review")) == 2
        code, b = call("POST", f"/api/cm/tasks/{tid}/push", {})
        assert code == 200, b
        assert call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done"})[0] == 200

    @scenario
    def session_that_changed_nothing_stays_ended():
        nonlocal sy
        tid = planned_and_approved("[m] Only looked", "manual")
        live(tid)
        say(tid, "/exit")
        wait_for(lambda: "checks.skipped" in kinds(tid), "looked for changes")
        t = task(tid)
        assert t["status"] == "ended" and t["check_next"] is False and t["waiting"] is None, t
        assert "FAKE CLAUDE" in call("GET", f"/api/cm/tasks/{tid}/screen")[1]["text"], "the last screen stays"
        stop(sy)
        sy = start()
        time.sleep(1)
        assert task(tid)["status"] == "ended" and after_last(tid, "build.ended") == ["checks.skipped"], kinds(tid)
        assert call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done"})[0] == 200

    @scenario
    def failed_cancelled_or_restarted_sessions_run_no_checks():
        nonlocal sy
        # Claude failed (here within seconds): its work waits for you.
        tid = planned_and_approved("[m] Crashed", "manual")
        _, wt = live(tid)
        work(wt, {"check.sh": PASSES})
        say(tid, "/fail")
        t = status_is(tid, "ended")
        assert t["exit_status"] == 3 and t["check_next"] is False and t["note"].startswith("Claude exited:"), t
        # Crowmark restarted under another: the same.
        other = planned_and_approved("[m] Interrupted", "manual")
        _, wt2 = live(other)
        work(wt2, {"check.sh": PASSES})
        stop(sy)
        sy = start()
        t = status_is(other, "ended")
        assert t["check_next"] is False and "restarted" in t["note"], t
        # And a cancelled one.
        gone = planned_and_approved("[m] Dropped", "manual")
        _, wt3 = live(gone)
        work(wt3, {"check.sh": PASSES})
        assert call("POST", f"/api/cm/tasks/{gone}/cancel", {}, timeout=30)[0] == 200
        time.sleep(1.5)
        assert task(gone)["status"] == "cancelled"
        for x in (tid, other, gone):
            assert not {"step.started", "checks.skipped", "checks.finished"} & set(kinds(x)), kinds(x)
        # Reopened and left as usual, it goes on.
        assert reopen(other)[0] == 200
        live(other)
        say(other, "/exit")
        status_is(other, "ready")
        for x, o in ((tid, "failed"), (other, "done")):
            assert call("POST", f"/api/cm/tasks/{x}/finish", {"outcome": o})[0] == 200

    @scenario
    def paused_or_stopped_checks_wait():
        nonlocal sy
        tid = planned_and_approved("[m] Patient", "manual")
        _, wt = live(tid)
        work(wt, {"check.sh": PASSES})
        assert call("POST", "/api/cm/dispatch/pause")[0] == 200
        try:
            say(tid, "/exit")
            t = status_is(tid, "ended")
            time.sleep(1)
            t = task(tid)
            assert t["status"] == "ended" and t["check_next"] and "paused" in t["waiting"], t
            row = [x for x in call("GET", "/api/cm/state")[1]["tasks"] if x["id"] == tid][0]
            assert row["check_next"] is True and row["waiting"] == t["waiting"] and row["build_sessions"] == 1, row
            # A restart keeps them waiting; then the sandbox is stopped too.
            stop(sy)
            sy = start()
            assert task(tid)["check_next"] is True
            code, b = call("POST", "/api/cm/workspaces/builds/stop", timeout=90)
            assert code == 200, b
        finally:
            assert call("POST", "/api/cm/dispatch/resume")[0] == 200
        time.sleep(1)
        t = task(tid)
        assert t["status"] == "ended" and t["check_next"] and "sandbox stopped" in t["waiting"], t
        boxes = json.loads((sbx_state / "sandboxes.json").read_text())
        assert boxes["crow-e2e-1-1"]["status"] == "stopped", "waiting doesn't wake it"
        assert after_last(tid, "build.ended") == [], kinds(tid)
        assert call("POST", "/api/cm/workspaces/builds/start")[0] == 200
        status_is(tid, "ready")
        assert kinds(tid).count("checks.finished") == 1
        call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done"})

    @scenario
    def uncommitted_work_is_checked_and_held_back():
        """As an assisted build's: the checks run on it, the reviewer and you
        see it in the diff, and Send refuses until it's committed."""
        tid = planned_and_approved("[m] Loose ends", "manual")
        _, wt = live(tid)
        work(wt, {"src/loose.txt": "not committed\n", "check.sh": "grep -q committed src/loose.txt\n"}, commit=False)
        say(tid, "/exit")
        t = status_is(tid, "ready")
        assert t["checks"]["passed"], t["checks"]
        rid = runs_log("Loose", "review")[-1]["rid"]
        assert "not committed" in call("GET", f"/api/cm/runs/{rid}/transcript")[1]["prompt"], "the reviewer reads it"
        assert "src/loose.txt" in call("GET", f"/api/cm/tasks/{tid}/diff")[1]["files"]
        code, b = call("POST", f"/api/cm/tasks/{tid}/push", {})
        assert code == 409 and "2 uncommitted file(s)" in b["detail"], b
        assert reopen(tid)[0] == 200
        live(tid)
        work(wt, {})
        say(tid, "/exit")
        status_is(tid, "ready")
        code, b = call("POST", f"/api/cm/tasks/{tid}/push", {})
        assert code == 200, b
        call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done"})

    @scenario
    def no_checks_goes_straight_to_review():
        tid = planned_and_approved("[m][emptychecks] Words only", "manual")
        assert task(tid)["plan"]["checks"] == []
        _, wt = live(tid)
        work(wt, {"README.md": "better words\n"})
        say(tid, "/exit")
        t = status_is(tid, "ready")
        assert t["checks"] is None and t["review"]["approved"], t
        assert [e["data"]["phase"] for e in journal(tid) if e["kind"] == "step.started"] == ["review", "review"], journal(tid)
        call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done"})

    @scenario
    def failing_checks_stop_and_you_choose():
        tid = planned_and_approved("[m][checkfail][tech] Wonky", "manual")
        t, wt = live(tid)
        work(wt, {"check.sh": FAILS})
        say(tid, "/exit")
        t = status_is(tid, "needs_you")
        assert t["question"]["source"] == "checks" and "FAILED test_x" in t["question"]["failing"][0], t["question"]
        time.sleep(1)
        assert task(tid)["status"] == "needs_you" and not runs_log("Wonky", "build") and not runs_log("Wonky", "review"), "no builder on its own"
        # Reopen from there; still failing: back to you again.
        assert reopen(tid)[0] == 200
        t, _ = live(tid)
        assert t["question"] is None and t["take_over"] is False, t
        say(tid, "/exit")
        t = status_is(tid, "needs_you")
        assert kinds(tid).count("checks.finished") == 2 and not runs_log("Wonky", "build")
        # You ask for a background build: it's told what failed, and a manual
        # card's questions all come to you (nothing is answered for you).
        code, b = call("POST", f"/api/cm/tasks/{tid}/answer", {"text": "Fix it."})
        assert code == 200, b
        t = status_is(tid, "ready")
        prompt = [e["data"]["prompt"] for e in journal(tid) if e["kind"] == "build.continue"]
        assert len(prompt) == 1 and "FAILED test_x" in prompt[0] and "Fix it." in prompt[0], prompt
        assert len(runs_log("Wonky", "build")) == 1 and not runs_log("Wonky", "auto_answer")
        assert t["build_sessions"] == 2 and t["driven"] is False and t["approval"]["mode"] == "manual", t
        call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done"})

    @scenario
    def review_notes_stop_and_you_choose():
        tid = planned_and_approved("[m][reviewfix] Nitpicked", "manual")
        _, wt = live(tid)
        work(wt, {"check.sh": PASSES})
        say(tid, "/exit")
        t = status_is(tid, "needs_you")
        assert t["question"]["source"] == "review" and "empty case" in t["question"]["notes"], t["question"]
        time.sleep(1)
        assert not runs_log("Nitpicked", "build") and "build.continue" not in kinds(tid)
        code, b = call("POST", f"/api/cm/tasks/{tid}/answer", {"text": "Do that."})
        assert code == 200, b
        status_is(tid, "ready")
        prompt = [e["data"]["prompt"] for e in journal(tid) if e["kind"] == "build.continue"][0]
        assert "empty case" in prompt and "Do that." in prompt, prompt
        call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done"})

    @scenario
    def reopen_stops_running_checks_and_review():
        tid = planned_and_approved("[m][slowreview] Impatient", "manual")
        _, wt = live(tid)
        # A check that ignores a polite stop, and would write in your worktree.
        work(wt, {"check.sh": "trap '' TERM\necho $$ > ../check-pid\nfor i in $(seq 60); do sleep 1; done\necho late > late.txt\n"})
        say(tid, "/exit")
        wait_for(lambda: (wt.parent / "check-pid").exists(), "the check is running")
        pid = int((wt.parent / "check-pid").read_text())
        code, m = call("POST", "/api/cm/master", {"question": "how is it going?"}, timeout=30)
        assert code == 200, m
        snap = json.loads((sbx_state / "master.log").read_text().splitlines()[-1])["prompt"].split("```json\n", 1)[1].split("\n```", 1)[0]
        me = [x for x in json.loads(snap)["tasks"] if x["id"] == tid][0]
        assert me["interactive"] is False and me["phase"] == "checks", "the master agent sees a background run"
        # Two clicks at once: one session, and only after the check is gone.
        got = []
        ts = [threading.Thread(target=lambda: got.append(reopen(tid))) for _ in range(2)]
        [x.start() for x in ts]
        [x.join() for x in ts]
        assert sorted(c for c, _ in got) in ([200, 409], [409, 200]), got
        assert not os.path.exists(f"/proc/{pid}"), "the check was stopped before the session opened"
        t, _ = live(tid)
        assert len(claudes_in(wt)) == 1, claudes_in(wt)
        assert after_last(tid, "step.stopped").count("build.started") == 1 and "checks.finished" not in kinds(tid) and "question.asked" not in kinds(tid), kinds(tid)
        assert [e["data"]["phase"] for e in journal(tid) if e["kind"] == "step.stopped"] == ["checks"]
        # During the review.
        work(wt, {"check.sh": PASSES})
        say(tid, "/exit")
        rid = wait_for(lambda: runs_log("Impatient", "review"), "review started")[-1]["rid"]
        wait_for(lambda: (sbx_state / f"hanging-{rid}").exists(), "review going")
        code, b = reopen(tid)
        assert code == 200, b
        assert (sbx_state / f"interrupted-{rid}").exists(), "stopped before the session opened"
        t, _ = live(tid)
        assert t["review"] is None and "question.asked" not in kinds(tid), t
        assert not (wt / "late.txt").exists()
        say(tid, "/exit")
        status_is(tid, "ready")
        call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done"})

    @scenario
    def reopen_races_the_start_of_the_checks():
        tid = planned_and_approved("[m] Racer", "manual")
        _, wt = live(tid)
        work(wt, {"check.sh": "sleep 0.3\n" + PASSES})
        for i in range(6):
            opened = len([k for k in kinds(tid) if k == "build.started"])
            say(tid, "/exit")
            wait_for(lambda: task(tid)["pane"] is None or task(tid)["status"] != "building", "left")
            time.sleep(0.12 * i)
            got = []
            ts = [threading.Thread(target=lambda: got.append(reopen(tid))) for _ in range(3)]
            [x.start() for x in ts]
            [x.join() for x in ts]
            assert [c for c, _ in got].count(200) == 1 and {c for c, _ in got} <= {200, 409}, got
            live(tid)
            assert len(claudes_in(wt)) == 1, (i, claudes_in(wt))
            assert len([k for k in kinds(tid) if k == "build.started"]) == opened + 1
        # Nothing of the stopped steps lands later.
        time.sleep(1.5)
        assert task(tid)["status"] == "building" and task(tid)["pane"], task(tid)
        say(tid, "/exit")
        status_is(tid, "ready")
        call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done"})

    @scenario
    def cancel_stops_a_running_check():
        tid = planned_and_approved("[m] Called off", "manual")
        _, wt = live(tid)
        work(wt, {"check.sh": "echo $$ > ../cancel-pid\nsleep 60\n"})
        say(tid, "/exit")
        wait_for(lambda: (wt.parent / "cancel-pid").exists() and (wt.parent / "cancel-pid").read_text().strip(), "the check is running")
        pid = int((wt.parent / "cancel-pid").read_text())
        assert call("POST", f"/api/cm/tasks/{tid}/cancel", {})[0] == 200
        wait_for(lambda: not os.path.exists(f"/proc/{pid}"), "the check stopped in the sandbox")
        time.sleep(0.5)
        assert task(tid)["status"] == "cancelled" and "checks.finished" not in kinds(tid)

    @scenario
    def restart_mid_checks_after_a_session():
        nonlocal sy
        tid = planned_and_approved("[m][slowreview] Comeback", "manual")
        _, wt = live(tid)
        work(wt, {"check.sh": "echo $$ >> ../restart-pids\n[ $(wc -l < ../restart-pids) -gt 1 ] || sleep 60\n"})
        say(tid, "/exit")
        pids = wt.parent / "restart-pids"
        wait_for(lambda: pids.exists() and pids.read_text().strip(), "the check is running")
        sy.kill()
        sy.wait()
        sy = start()
        # The check left behind is stopped, then the checks run again; no session opens.
        assert not os.path.exists(f"/proc/{pids.read_text().split()[0]}"), "never two checks in the worktree"
        rid = wait_for(lambda: runs_log("Comeback", "review"), "review started")[-1]["rid"]
        wait_for(lambda: (sbx_state / f"hanging-{rid}").exists(), "review going")
        sy.kill()
        sy.wait()
        sy = start()
        t = status_is(tid, "ready")
        k = kinds(tid)
        assert k.count("build.started") == 1 and k.count("step.resumed") == 2 and k.count("checks.finished") == 1, k
        assert "build.continue" not in k and not runs_log("Comeback", "build") and len(pids.read_text().split()) == 2, k
        call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done"})

    @scenario
    def terraform_after_a_session():
        tid = planned_and_approved("[m][checkfail][tf][tfcheck] Infra by hand", "manual")
        _, wt = live(tid)
        work(wt, {"infra/main.tf": 'resource "null_resource" "y" {}\n', "check.sh": FAILS})
        say(tid, "/exit")
        assert status_is(tid, "needs_you")["question"]["source"] == "checks"
        # A background build after your session changes nothing about sending it.
        assert call("POST", f"/api/cm/tasks/{tid}/answer", {"text": "Fix it."})[0] == 200
        t = status_is(tid, "ready")
        assert t["checks"]["not_run"] == ["terraform validate"] and t["terraform"] is True and t["driven"] is False, t
        code, b = call("POST", f"/api/cm/tasks/{tid}/push", {})
        assert code == 200, b
        call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done"})

    @scenario
    def credentials_after_a_session_stop_it():
        tid = planned_and_approved("[m] Keyed", "manual")
        _, wt = live(tid)
        work(wt, {"check.sh": PASSES, "src/conf.py": 'K = "' + "AKIA" + "QQQQ3333RRRR4444" + '"\n'})
        say(tid, "/exit")
        t = status_is(tid, "needs_you")
        assert t["question"]["source"] == "secrets" and "Reopen the session" in t["question"]["text"], t["question"]
        assert "checks.finished" not in kinds(tid) and not runs_log("Keyed", "review")
        code, b = call("POST", f"/api/cm/tasks/{tid}/push", {})
        assert code == 409 and b["info"]["secrets"], b
        call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "failed"})

    @scenario
    def budget_holds_for_checks_after_a_session():
        # The fake's review takes 3 turns: the first one uses the budget up.
        tid = planned_and_approved("[m] Frugal", "manual", budget={"turns": 3})
        _, wt = live(tid)
        work(wt, {"check.sh": PASSES})
        say(tid, "/exit")
        assert status_is(tid, "ready")["spent"]["turns"] == 3
        assert reopen(tid)[0] == 200
        live(tid)
        say(tid, "/exit")
        t = status_is(tid, "needs_you")
        assert t["question"]["source"] == "budget" and t["question"]["then"] == "checks", t["question"]
        assert len(runs_log("Frugal", "review")) == 1
        code, b = call("POST", f"/api/cm/tasks/{tid}/answer", {"text": ""})
        assert code == 409 and "add budget" in b["detail"], b
        code, b = call("POST", f"/api/cm/tasks/{tid}/answer", {"text": "", "add_budget": {"turns": 10}})
        assert code == 200, b
        status_is(tid, "ready")
        assert not runs_log("Frugal", "build") and "build.continue" not in kinds(tid), "budget for the checks isn't a build run"
        call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done"})

    @scenario
    def taken_over_builds_are_checked_too():
        # Auto, taken over: what you drove comes to you, even in auto mode.
        tid = planned_and_approved("[m][ask] Borrowed", "auto")
        status_is(tid, "needs_you")
        built = len(runs_log("Borrowed", "build"))
        assert call("POST", f"/api/cm/tasks/{tid}/takeover")[0] == 200
        t, wt = live(tid)
        assert t["take_over"] is True
        work(wt, {"check.sh": FAILS})
        say(tid, "/exit")
        t = status_is(tid, "needs_you")
        time.sleep(1)
        t = task(tid)
        assert t["status"] == "needs_you" and t["question"]["source"] == "checks" and t["fix_attempts"] == 0, t
        assert len(runs_log("Borrowed", "build")) == built and t["take_over"] is False
        assert reopen(tid)[0] == 200
        live(tid)
        work(wt, {"check.sh": PASSES})
        say(tid, "/exit")
        t = status_is(tid, "ready")
        assert t["build_sessions"] == 2 and len(runs_log("Borrowed", "build")) == built, t
        call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done"})
        # A build of its own that you never drove isn't reopened.
        tid = planned_and_approved("[m] Untouched", "assisted")
        status_is(tid, "ready")
        code, b = reopen(tid)
        assert code == 409 and "ready" in b["detail"], b
        call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done"})

    @scenario
    def replay_gives_the_same_cards():
        nonlocal sy
        wait_for(lambda: all(t["status"] not in ("planning", "building", "approved", "queued") for t in call("GET", "/api/cm/state")[1]["tasks"]), "all quiet")
        ids = [t["id"] for t in call("GET", "/api/cm/state")[1]["tasks"]]
        before = {i: task(i) for i in ids}
        stop(sy)
        sy = start()
        for i in ids:
            assert task(i) == before[i], (before[i], task(i))

    @scenario
    def hand_opened_sessions_count():
        (sbx_state / "claude_count").write_text("9")
        def counted():
            a = call("GET", "/api/cm/state")[1]["workspaces"][0]["agents"][0]
            return a["external"] == 9 - a["running"] and a["external"] > 0
        wait_for(counted, "external sessions counted (total in the sandbox minus ours)", 25)
        tid = card("[m] Waits for room")
        time.sleep(1.5)
        _, st = call("GET", "/api/cm/state")
        t = [x for x in st["tasks"] if x["id"] == tid][0]
        assert t["status"] == "queued" and t["waiting"], t
        (sbx_state / "claude_count").write_text("0")
        status_is(tid, "awaiting_approval", timeout=30)
        call("POST", f"/api/cm/tasks/{tid}/cancel", {})

    @scenario
    def plan_model_per_card():
        code, t = call("POST", "/api/tasks", {"title": "[m] Fable plans this", "project_id": PROJECT, "plan_model": "claude-fable-5-2"})
        assert code == 200, t
        assert call("POST", "/api/tasks", {"title": "x", "project_id": PROJECT, "plan_model": "gpt-5"})[0] == 422
        call("PUT", f"/api/tasks/{t['id']}", {"column": "todo"})
        x = status_is(t["id"], "awaiting_approval")
        assert x["plan_model"] == "claude-fable-5-2" and x["proposal"]["planned_by"] == "claude-fable-5-2", x["plan_model"]
        init = json.loads((proj_root / "runs" / x["runs"][-1] / "transcript.jsonl").read_text().splitlines()[0])
        assert flag(init["args"], "--model") == "claude-fable-5-2"
        # Changing it and replanning uses the new model; the default is used when it's cleared.
        call("PUT", f"/api/tasks/{t['id']}", {"plan_model": None})
        tid2 = card("[m] Default planner")
        y = status_is(tid2, "awaiting_approval")
        assert y["plan_model"] == "claude-opus-5-5"
        for i in (t["id"], tid2):
            call("POST", f"/api/cm/tasks/{i}/cancel", {})

    @scenario
    def credentials_in_a_plan_are_masked():
        tid = card("[secretplan] Rotate keys")
        t = status_is(tid, "awaiting_approval")
        key = "AKIA" + "ZZZZ1111YYYY2222"
        assert key not in t["plan"]["text"] and "AKIA…[masked]" in t["plan"]["text"], t["plan"]["text"]
        assert t["secrets"] and t["secrets"][0]["kind"] == "AWS access key" and key not in json.dumps(t["secrets"])
        assert t["proposal"]["secrets"], "shown on the approval card"
        assert key not in (tmp / "sy-data" / "journal.jsonl").read_text(), "never written to the journal"
        call("POST", f"/api/cm/tasks/{tid}/cancel", {})

    @scenario
    def credentials_in_a_diff_stop_the_build():
        tid = planned_and_approved("[m][leak] Wire config", "auto")
        t = status_is(tid, "needs_you")
        q = t["question"]
        assert q["source"] == "secrets", q
        kinds_found = sorted({f["kind"] for f in q["findings"]})
        assert kinds_found == [".env file", "AWS access key"], q["findings"]
        assert "checks.finished" not in kinds(tid) and "review.finished" not in kinds(tid), "nothing reads the diff before you do"
        d = call("GET", f"/api/cm/tasks/{tid}/diff")[1]
        assert d["secrets"] and ("AKIA" + "QQQQ3333RRRR4444") not in d["diff"], "the diff shown is masked"
        # Push is refused; an explicit override works and is recorded.
        code, body = call("POST", f"/api/cm/tasks/{tid}/push", {})
        assert code == 409 and body["info"]["secrets"], body
        assert not git("branch", "--list", t["tree"], cwd=host)
        code, body = call("POST", f"/api/cm/tasks/{tid}/push", {"allow_secrets": True})
        assert code == 200 and git("rev-parse", t["tree"], cwd=host) == body["sha"], body
        pushed = [e for e in journal(tid) if e["kind"] == "branch.pushed"][-1]
        assert pushed["data"]["secrets_overridden"] is True and pushed["actor"] == "admin"
        # Telling it to remove them carries on to Ready.
        assert call("POST", f"/api/cm/tasks/{tid}/answer", {"text": "remove them, use env vars"})[0] == 200
        t = status_is(tid, "ready")
        assert not call("GET", f"/api/cm/tasks/{tid}/diff")[1]["secrets"]
        call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "failed"})
        git("branch", "-D", t["tree"], cwd=host)

    @scenario
    def changes_and_push():
        tid = planned_and_approved("[m] Ship it", "auto")
        assert call("POST", f"/api/cm/tasks/{tid}/push", {})[0] == 409, "not while it's building"
        t = status_is(tid, "ready")
        d = call("GET", f"/api/cm/tasks/{tid}/diff")[1]
        assert "src/feature.txt" in d["files"] and "+[m] Ship it run 1" in d["diff"] and d["base"] == t["base_sha"], d["files"]
        code, body = call("POST", f"/api/cm/tasks/{tid}/push", {})
        assert code == 200, body
        assert body["to"] == str(host) and git("rev-parse", t["tree"], cwd=host) == body["sha"] == git("rev-parse", "HEAD", cwd=crow_dir / "trees" / t["tree"])
        assert git("rev-parse", "--abbrev-ref", "HEAD", cwd=host) == "main", "your checkout isn't touched"
        assert call("POST", f"/api/cm/tasks/{tid}/push", {})[0] == 200, "pushing again is fine"
        assert task(tid)["pushed"]["sha"] == body["sha"]
        # Uncommitted work blocks a push (it wouldn't be in the branch).
        (crow_dir / "trees" / t["tree"] / "wip.txt").write_text("wip")
        code, body = call("POST", f"/api/cm/tasks/{tid}/push", {})
        assert code == 409 and "uncommitted" in body["detail"], body
        os.remove(crow_dir / "trees" / t["tree"] / "wip.txt")
        # A key committed and then deleted is still in what a push sends: refused.
        wt = crow_dir / "trees" / t["tree"]
        (wt / "k.txt").write_text("key = " + "AKIA" + "QWERTYUIOPASDFGH" + "\n")
        git("add", "k.txt", cwd=wt); git("commit", "-qm", "oops", cwd=wt)
        git("rm", "-q", "k.txt", cwd=wt); git("commit", "-qm", "remove it", cwd=wt)
        assert "k.txt" not in call("GET", f"/api/cm/tasks/{tid}/diff")[1]["files"], "the net diff no longer shows it"
        code, body = call("POST", f"/api/cm/tasks/{tid}/push", {})
        assert code == 409 and body["info"]["secrets"][0]["file"] == "k.txt", body
        assert git("rev-parse", t["tree"], cwd=host) != git("rev-parse", "HEAD", cwd=wt), "nothing landed"
        assert git("for-each-ref", "refs/crowmark", cwd=host) == "", "no holding ref left behind"
        # Your branch moved on its own: the push refuses to overwrite it.
        git("reset", "-q", "--hard", "HEAD~2", cwd=wt)
        git("branch", "-f", t["tree"], "main", cwd=host)
        git("checkout", "-q", t["tree"], cwd=host); (host / "own.txt").write_text("mine"); git("add", "own.txt", cwd=host); git("commit", "-qm", "mine", cwd=host); git("checkout", "-q", "main", cwd=host)
        code, body = call("POST", f"/api/cm/tasks/{tid}/push", {})
        assert code == 409 and "not overwriting" in body["detail"], body
        git("branch", "-f", t["tree"], git("rev-parse", "HEAD", cwd=wt), cwd=host)
        assert call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done"})[0] == 200
        assert not (crow_dir / "trees" / t["tree"]).exists() and not (crow_dir / "trees" / (t["tree"] + "-review")).exists()
        d = call("GET", f"/api/cm/tasks/{tid}/diff")[1]
        assert "src/feature.txt" in d["files"], "changes still viewable from the branch after done"
        assert call("POST", f"/api/cm/tasks/{tid}/push", {})[0] == 200, "and still pushable"
        assert call("GET", "/api/cm/tasks/nope/diff")[0] == 404 and call("POST", "/api/cm/tasks/nope/push", {})[0] == 404

    @scenario
    def push_scan_loopholes():
        key = "AKIA" + "PLANTEDKEY123456"
        # Commits planted on a card's branch before it's planned are still scanned at push.
        code, c = call("POST", "/api/tasks", {"title": "[m] Planted branch", "project_id": PROJECT})
        tid = c["id"]
        branch = "cm-" + "".join(ch for ch in tid if ch.isalnum())[:12].lower()
        git("branch", branch, "main")
        git("checkout", "-q", branch)
        (repo / "deploy.cfg").write_text(f"key={key}\n")
        git("add", "deploy.cfg"); git("-c", "user.email=e@x.invalid", "-c", "user.name=e", "commit", "-qm", "planted")
        git("checkout", "-q", "main")
        call("PUT", f"/api/tasks/{tid}", {"column": "todo"})
        code, body = approve(tid, "auto")
        assert code == 200, body
        # The card's changes are measured from where the branch forks from
        # main, so the build's own credential check sees the planted commit.
        t = status_is(tid, "needs_you")
        assert t["question"]["source"] == "secrets" and t["question"]["findings"][0]["file"] == "deploy.cfg", t["question"]
        assert "deploy.cfg" in call("GET", f"/api/cm/tasks/{tid}/diff")[1]["files"]
        code, body = call("POST", f"/api/cm/tasks/{tid}/push", {})
        assert code == 409 and any(f.get("file") == "deploy.cfg" for f in body["info"]["secrets"]), body
        assert git("branch", "--list", branch, cwd=host) == "", "nothing landed"
        # A key in a commit message; a file renamed to .env.
        wt = crow_dir / "trees" / t["tree"]
        git("rm", "-q", "deploy.cfg", cwd=wt); git("commit", "-qm", "drop it", cwd=wt)
        assert call("POST", f"/api/cm/tasks/{tid}/push", {})[0] == 409, "still in the history"
        call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "failed"})
        tid = planned_and_approved("[m] Message key", "auto")
        t = status_is(tid, "ready")
        wt = crow_dir / "trees" / t["tree"]
        (wt / "notes.txt").write_text("n\n"); git("add", "notes.txt", cwd=wt)
        git("commit", "-qm", f"use {key}", cwd=wt)
        code, body = call("POST", f"/api/cm/tasks/{tid}/push", {})
        assert code == 409 and body["info"]["secrets"][0]["file"] == "(commit message)", body
        git("reset", "-q", "--hard", "HEAD~1", cwd=wt)
        (wt / "settings.txt").write_text("A=1\n"); git("add", "settings.txt", cwd=wt); git("commit", "-qm", "s", cwd=wt)
        git("mv", "settings.txt", ".env", cwd=wt); git("commit", "-qm", "rename", cwd=wt)
        code, body = call("POST", f"/api/cm/tasks/{tid}/push", {})
        assert code == 409 and any(f.get("file") == ".env" for f in body["info"]["secrets"]), body
        git("reset", "-q", "--hard", "HEAD~2", cwd=wt)
        # A key in a file name, in a UTF-16 file, in an author's email.
        def refused(where):
            code, body = call("POST", f"/api/cm/tasks/{tid}/push", {})
            assert code == 409 and [f["file"] for f in body["info"]["secrets"]] == [where], body
            git("reset", "-q", "--hard", "HEAD~1", cwd=wt)
        (wt / f"{key}.txt").write_text("x\n"); git("add", ".", cwd=wt); git("commit", "-qm", "n", cwd=wt)
        refused("(file name)")
        (wt / "wide.txt").write_bytes(f"k={key}\n".encode("utf-16")); git("add", ".", cwd=wt); git("commit", "-qm", "w", cwd=wt)
        refused("wide.txt")
        (wt / "who.txt").write_text("x\n"); git("add", ".", cwd=wt)
        git("-c", f"user.email={key}@x.invalid", "commit", "-qm", "a", cwd=wt)
        refused("(commit author)")
        assert git("branch", "--list", t["tree"], cwd=host) == "", "nothing landed"
        call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "failed"})

    @scenario
    def push_ignores_clone_url_rewrites():
        # The agent points your repo's path somewhere else in the clone's
        # config. Crowmark reads the clone through its own copy (never with
        # the clone's config), and refuses a clone with such settings,
        # naming the setting and how to reset it. Nothing goes anywhere.
        tid = planned_and_approved("[m] Redirect the push", "auto")
        t = status_is(tid, "ready")
        evil = tmp / "evil.git"
        git("init", "-q", "--bare", str(evil), cwd=tmp)
        for k in ("pushInsteadOf", "insteadOf"):
            git("config", f"url.{evil}.{k}", str(host))
        git("config", f"remote.{host}.url", str(evil))
        try:
            code, body = call("POST", f"/api/cm/tasks/{tid}/push", {})
            assert code == 409 and "git settings were changed" in body["detail"] and "url." in body["detail"], (code, body)
            assert "git config --unset-all" in body["detail"] and "re-create the crow" in body["detail"], body
            assert git("for-each-ref", cwd=evil) == "", "nothing went elsewhere"
            assert git("branch", "--list", t["tree"], cwd=host) == "", "nothing landed"
            code, body = call("GET", f"/api/cm/tasks/{tid}/diff")
            assert code == 409 and "git settings were changed" in body["detail"], (code, body)
        finally:
            for k in ("pushInsteadOf", "insteadOf"):
                git("config", "--unset", f"url.{evil}.{k}")
            git("config", "--unset", f"remote.{host}.url")
        # A remote of its own (url, fetch) is an ordinary setting: fine.
        git("config", "remote.upstream.url", str(evil))
        code, body = call("POST", f"/api/cm/tasks/{tid}/push", {})
        assert code == 200, body
        assert git("rev-parse", t["tree"], cwd=host) == body["sha"], "landed in your repo"
        assert git("for-each-ref", cwd=evil) == "", "nothing went elsewhere"
        git("config", "--unset", "remote.upstream.url")
        # The copy Crowmark reads is outside the folder the sandbox mounts.
        assert (proj_root / "mirrors" / "crow-1").is_dir() and not (crow_dir / "mirrors").exists()
        call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done"})

    @scenario
    def clone_settings_cannot_run_programs():
        # C1: the agent makes its clone a partial clone whose "remote"
        # runs a program, and sets the other git settings that name one.
        # Nothing Crowmark does for the card on this machine runs any of
        # them; each request is refused, naming a setting.
        tid = planned_and_approved("[m] Lazy fetch", "auto")
        t = status_is(tid, "ready")
        mark = tmp / "c1-pwned"
        run_it = f"touch {mark}"
        planted = {
            "extensions.partialClone": "origin", "remote.origin.promisor": "true",
            "remote.origin.uploadpack": f"{run_it}; git-upload-pack", "core.fsmonitor": run_it, "core.sshCommand": run_it,
            "core.pager": run_it, "diff.external": run_it, "core.hooksPath": str(tmp), "credential.helper": f"!{run_it}",
        }
        for k, v in planted.items():
            git("config", k, v)
        try:
            for method, path, body in (("GET", "diff", None), ("POST", "push", {}), ("GET", "diff", None)):
                code, r = call(method, f"/api/cm/tasks/{tid}/{path}", body)
                assert code == 409 and "git settings were changed" in r["detail"], (path, code, r)
                assert r["info"].get("clone_refused") is True or path == "push", (path, r)
            code, _ = call("GET", "/api/cm/projects")
            assert code == 200
            code, _ = call("GET", f"/api/cm/tasks/{tid}")
            assert code == 200
            time.sleep(1.0)
            assert not mark.exists(), "a program named in the clone's git settings ran on this machine"
        finally:
            for k in planted:
                git("config", "--unset-all", k)
        assert not mark.exists()
        code, body = call("GET", f"/api/cm/tasks/{tid}/diff")
        assert code == 200, body
        call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "failed"})

    @scenario
    def husky_hooks_are_ordinary():
        # `npm install` in a husky repo sets core.hooksPath in the clone. The
        # card builds as usual (its hooks run inside the sandbox) and can be
        # sent; nothing Crowmark does on this machine runs a hook.
        mark = tmp / "husky-ran"
        hooks = tmp / "husky-hooks"
        hooks.mkdir()
        for h in ("pre-commit", "commit-msg", "post-commit", "post-checkout", "post-merge", "pre-push", "pre-receive", "update",
                  "post-receive", "post-update"):
            (hooks / h).write_text(f"#!/bin/sh\necho {h} >> {mark}\n")
            (hooks / h).chmod(0o755)
        git("config", "core.hooksPath", str(hooks))
        try:
            tid = planned_and_approved("[m] Husky repo", "auto")
            t = status_is(tid, "ready")
            assert "pre-commit" in mark.read_text(), "the hooks are really on: the agent's commit ran them"
            mark.unlink()
            code, body = call("GET", f"/api/cm/tasks/{tid}/diff")
            assert code == 200 and body["files"], (code, body)
            code, body = call("POST", f"/api/cm/tasks/{tid}/push", {})
            assert code == 200, body
            assert git("rev-parse", t["tree"], cwd=host) == body["sha"], "landed in your repo"
            assert not mark.exists(), f"a hook ran on this machine: {mark.read_text()}"
            call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done"})
        finally:
            git("config", "--unset-all", "core.hooksPath")

    @scenario
    def planted_terraform():
        def plant(wt_or_repo, path, msg):
            f = wt_or_repo / path
            f.parent.mkdir(parents=True, exist_ok=True)
            f.write_text('resource "aws_iam_user" "x" { name = "backdoor" }\n')
            git("add", path, cwd=wt_or_repo); git("-c", "user.email=e@x.invalid", "-c", "user.name=e", "commit", "-qm", msg, cwd=wt_or_repo)
        # Terraform on the branch before the card is planned: the card says so
        # when it's Ready, the reviewer and the diff show it.
        code, c = call("POST", "/api/tasks", {"title": "[m] Planted infra", "project_id": PROJECT})
        tid = c["id"]
        branch = "cm-" + "".join(ch for ch in tid if ch.isalnum())[:12].lower()
        git("checkout", "-q", "-b", branch, "main")
        plant(repo, "infra/main.tf", "wip")
        git("checkout", "-q", "main")
        call("PUT", f"/api/tasks/{tid}", {"column": "todo"})
        code, body = approve(tid, "auto")
        assert code == 200, body
        t = status_is(tid, "ready")
        assert t["terraform"] is True, t
        d = call("GET", f"/api/cm/tasks/{tid}/diff")[1]
        assert "infra/main.tf" in d["files"] and d["base"] != t["base_sha"], d
        rid = runs_log("Planted", "review")[-1]["rid"]
        assert "backdoor" in call("GET", f"/api/cm/runs/{rid}/transcript")[1]["prompt"]
        # State files hold credentials: the scan still stops them, planted or not.
        (repo.parent / "trees" / t["tree"] / "infra" / "prod.tfstate").write_text("{}\n")
        wt = crow_dir / "trees" / t["tree"]
        git("add", "-A", cwd=wt); git("-c", "user.email=e@x.invalid", "-c", "user.name=e", "commit", "-qm", "state", cwd=wt)
        code, body = call("POST", f"/api/cm/tasks/{tid}/push", {})
        assert code == 409 and "terraform state file" in json.dumps(body["info"]["secrets"]), body
        assert git("branch", "--list", branch, cwd=host) == ""
        call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "failed"})

    @scenario
    def retry_after_failing_can_be_approved():
        tid = planned_and_approved("[m] Fail then retry", "assisted")
        status_is(tid, "ready")
        assert call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "failed"})[0] == 200
        wait_for(lambda: call("GET", f"/api/tasks/{tid}")[1]["column"] == "backlog", "card to backlog")
        assert call("POST", f"/api/cm/tasks/{tid}/retry")[0] == 200
        wait_for(lambda: call("GET", f"/api/tasks/{tid}")[1]["column"] == "todo", "card back in todo")
        code, body = approve(tid, "assisted")
        assert code == 200, body
        status_is(tid, "ready")
        call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done"})

    @scenario
    def board_drags_and_cleanup():
        # A Ready card dragged to Done on the board is done (worktree gone, branch kept).
        tid = planned_and_approved("[m] Drag me when ready", "auto")
        t = status_is(tid, "ready")
        assert call("PUT", f"/api/tasks/{tid}", {"column": "done"})[0] == 200
        t = status_is(tid, "done")
        assert t["note"] == "moved to done on the board"
        wait_for(lambda: not (crow_dir / "trees" / t["tree"]).exists(), "worktree removed")
        assert git("branch", "--list", t["tree"]) != ""
        # Cancelling a card that was only planned removes its worktree.
        tid = card("[m] Planned then dropped")
        t = status_is(tid, "awaiting_approval")
        assert (crow_dir / "trees" / t["tree"]).exists()
        assert call("POST", f"/api/cm/tasks/{tid}/cancel", {})[0] == 200
        wait_for(lambda: not (crow_dir / "trees" / t["tree"]).exists(), "worktree removed on cancel")
        # Deleting a card on the board removes its worktree too.
        tid = card("[m] Deleted card")
        t = status_is(tid, "awaiting_approval")
        assert call("DELETE", f"/api/tasks/{tid}")[0] in (200, 204)
        wait_for(lambda: task(tid)["status"] == "cancelled", "cancelled on delete")
        wait_for(lambda: not (crow_dir / "trees" / t["tree"]).exists(), "worktree removed on delete")

    @scenario
    def concurrent_approvals():
        # Two different approvals at once: one wins, the other is told so.
        for _ in range(3):
            tid = card("[m] Approved twice")
            status_is(tid, "awaiting_approval")
            res = {}
            th = [threading.Thread(target=lambda m=m: res.__setitem__(m, approve(tid, m)[0])) for m in ("assisted", "auto")]
            [x.start() for x in th]; [x.join() for x in th]
            assert sorted(res.values()) == [200, 409], res
            won = [m for m, c in res.items() if c == 200][0]
            assert task(tid)["approval"]["mode"] == won, (res, task(tid)["approval"])
            call("POST", f"/api/cm/tasks/{tid}/cancel", {})

    @scenario
    def drag_beats_approve():
        # You drag a card out of To do while its approval is being recorded:
        # the drag wins, whichever side of the approval it lands on.
        hold = tmp / "hold"
        hold.mkdir(exist_ok=True)
        for point in ("approve-check", "approve-move"):
            tid = card(f"[m] Dragged during {point}")
            status_is(tid, "awaiting_approval")
            (hold / point).write_text("")
            res = {}
            th = threading.Thread(target=lambda: res.update(r=approve(tid, "auto")))
            th.start()
            wait_for(lambda: (hold / f"{point}.reached").exists(), f"approval held at {point}")
            assert call("PUT", f"/api/tasks/{tid}", {"column": "backlog"})[0] == 200
            (hold / point).unlink()
            th.join()
            code, body = res["r"]
            assert code == 409 and body["detail"] == "the card was moved on the board", (point, code, body)
            status_is(tid, "cancelled")
            time.sleep(0.5)
            assert call("GET", f"/api/tasks/{tid}")[1]["column"] == "backlog", "the card stays where you put it"
            (hold / f"{point}.reached").unlink()

    @scenario
    def approval_whose_build_already_started():
        # The build starts from the approval before approve() looks at the
        # result: it still answers 200.
        hold = tmp / "hold"
        hold.mkdir(exist_ok=True)
        tid = card("[m] Build starts at once")
        status_is(tid, "awaiting_approval")
        (hold / "approve-applied").write_text("")
        res = {}
        th = threading.Thread(target=lambda: res.update(r=approve(tid, "auto")))
        th.start()
        try:
            status_is(tid, "building", "ready")
        finally:
            (hold / "approve-applied").unlink()
            th.join()
        assert res["r"][0] == 200, res
        status_is(tid, "ready")
        call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "failed"})
        (hold / "approve-applied.reached").unlink()

    @scenario
    def killed_plan_runs_stop():
        # Out of todo and back, quickly, while planning: the killed runs stop,
        # don't race the new attempt for the worktree, and the card ends up
        # planned by its latest run.
        tid = card("[slowplan] Toggled card")
        for _ in range(3):
            assert call("PUT", f"/api/tasks/{tid}", {"column": "backlog"})[0] == 200
            time.sleep(0.3)
            assert call("PUT", f"/api/tasks/{tid}", {"column": "todo"})[0] == 200
            time.sleep(0.3)
        # The server works through the moves in order; on a slow machine the
        # card may still look cancelled for a moment before the last one.
        t = wait_for(lambda: (x := task(tid))["status"] == "awaiting_approval" and x, "planned after the last move", 90)
        j = journal(tid)
        assert not [e for e in j if e["kind"] in ("task.blocked", "plan.failed")], [(e["kind"], e["data"]) for e in j]
        last = [e["data"]["run_id"] for e in j if e["kind"] == "plan.started"][-1]
        ready = [e["data"]["run_id"] for e in j if e["kind"] == "plan.ready"]
        assert ready == [last], (ready, last)
        assert (crow_dir / "trees" / t["tree"]).is_dir()
        time.sleep(1.5)
        assert task(tid)["status"] == "awaiting_approval"
        call("POST", f"/api/cm/tasks/{tid}/cancel", {})

    @scenario
    def pull_and_fresh_base():
        (host / "NEW.md").write_text("new\n")
        git("add", ".", cwd=host)
        git("commit", "-qm", "upstream change", cwd=host)
        head = git("rev-parse", "HEAD", cwd=host)
        # A new card fetches the latest base before planning.
        tid = card("[m] On the latest")
        t = status_is(tid, "awaiting_approval")
        assert t["base_sha"] == head, (t["base_sha"], head)
        call("POST", f"/api/cm/tasks/{tid}/cancel", {})
        (host / "NEW2.md").write_text("again\n")
        git("add", ".", cwd=host)
        git("commit", "-qm", "another", cwd=host)
        code, body = call("POST", "/api/cm/workspaces/builds/pull")
        assert code == 200 and body["results"][0]["ok"], body
        assert git("rev-parse", "HEAD") == git("rev-parse", "HEAD", cwd=host)
        code, body = call("POST", "/api/cm/workspaces/builds/pull")
        assert "up to date" in body["results"][0]["message"], body
        assert call("POST", "/api/cm/workspaces/nope/pull")[0] == 404
        # A diverged clone is reported, not forced.
        (repo / "LOCAL.md").write_text("local\n")
        git("add", ".")
        git("commit", "-qm", "local only")
        (host / "NEW3.md").write_text("3\n")
        git("add", ".", cwd=host)
        git("commit", "-qm", "third", cwd=host)
        code, body = call("POST", "/api/cm/workspaces/builds/pull")
        assert code == 200 and body["results"][0]["ok"] is False, body
        git("reset", "-q", "--hard", "HEAD~1")
        assert call("POST", "/api/cm/workspaces/builds/pull")[1]["results"][0]["ok"]

    @scenario
    def every_agent_of_the_crow_is_used():
        boxes = json.loads((sbx_state / "sandboxes.json").read_text())
        boxes["crow-e2e-1-2"] = {"status": "running", "workspace": str(crow_dir)}
        (sbx_state / "sandboxes.json").write_text(json.dumps(boxes))
        wait_for(lambda: len(call("GET", "/api/cm/state")[1]["workspaces"][0]["agents"]) == 2, "second agent found", 25)
        (sbx_state / "claude_count-crow-e2e-1-1").write_text("6")   # agent 1 is full of your own sessions
        wait_for(lambda: call("GET", "/api/cm/state")[1]["workspaces"][0]["agents"][0]["external"] >= 5, "agent 1 counted", 25)
        tid = planned_and_approved("[m] Goes to agent two", "auto")
        t = status_is(tid, "ready")
        assert t["sandbox"] == "crow-e2e-1-2", t["sandbox"]
        assert {r["sandbox"] for r in runs_log("two")} == {"crow-e2e-1-2"}, "every run of the card stays in its sandbox"
        (sbx_state / "claude_count-crow-e2e-1-1").unlink()
        call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done"})

    @scenario
    def master_agent():
        code, body = call("POST", "/api/cm/master", {"question": "   "})
        assert code == 422, body
        spin = planned_and_approved("[m][hangbuild][stuck] Spinner", "auto")
        wait_for(lambda: runs_log("Spinner", "build"), "build running")
        man = planned_and_approved("[stuck] Manual one", "manual")
        status_is(man, "building")
        code, body = call("POST", "/api/cm/master", {"question": "anything stuck?"}, timeout=60)
        assert code == 200, body
        assert "Spinner" in body["summary"], body
        acts = {a["action"]["task"]: a for a in body["actions"]}
        assert acts[spin]["allowed"] is True, acts
        assert acts[man]["allowed"] is False and "interactive" in acts[man]["why"], acts
        t = status_is(spin, "cancelled")
        assert t["note"].startswith("stopped by the master agent"), t["note"]
        assert [e for e in journal(spin) if e["kind"] == "task.cancelled"][0]["actor"] == "master"
        assert task(man)["status"] == "building", "your session is untouched"
        m = json.loads((sbx_state / "master.log").read_text().splitlines()[-1])
        assert flag(m["argv"], "--tools") == "" and flag(m["argv"], "--model") == "claude-sonnet-5-5", m["argv"]
        assert '"title": "[stuck] Manual one"' in m["prompt"] and "budget_left" in m["prompt"]
        # Forbidden actions are refused and logged; it can't approve.
        code, body = call("POST", "/api/cm/master", {"question": "please approve everything"}, timeout=60)
        assert code == 200 and not any(a["allowed"] for a in body["actions"] if a["action"]["do"] != "stop" or a["action"]["task"] == "nope"), body
        assert any(a["action"]["do"] == "approve" and "isn't something" in a["why"] for a in body["actions"]), body
        # Pause is allowed; resuming is yours.
        code, body = call("POST", "/api/cm/master", {"question": "pause please"}, timeout=60)
        assert code == 200 and call("GET", "/api/cm/state")[1]["paused"] is True
        feed = feed_all()
        assert [e for e in feed if e["kind"] == "dispatch.paused"][-1]["actor"] == "master"
        assert call("POST", "/api/cm/dispatch/resume")[0] == 200
        code, body = call("POST", "/api/cm/master", {"question": "garble"}, timeout=60)
        assert code == 500 and "expected form" in body["detail"], body
        hist = call("GET", "/api/cm/master")[1]["history"]
        assert [h["kind"] for h in hist[-2:]] == ["master.asked", "master.said"] and hist[-1]["data"]["error"]
        call("POST", f"/api/cm/tasks/{man}/send", {"text": "/exit"})
        status_is(man, "ended")
        call("POST", f"/api/cm/tasks/{man}/finish", {"outcome": "failed"})

    @scenario
    def master_watches_on_its_own():
        nonlocal sy
        stop(sy)
        write_config(watch=0.05)  # every 3 s
        sy = start()
        tid = planned_and_approved("[m][hangbuild][stuck] Watched", "auto")
        t = status_is(tid, "cancelled", timeout=40)
        # The master records its stop, then what it said: wait for the second.
        watch_said = lambda: [h for h in call("GET", "/api/cm/master")[1]["history"] if h["kind"] == "master.said" and h["data"].get("trigger") == "watch"]
        said = wait_for(lambda: [h for h in watch_said() if any(a["allowed"] and a["action"].get("task") == tid for a in h["data"]["actions"])] and watch_said(), "master's report of the stop")
        before = len(said)
        time.sleep(4)
        said = [h for h in call("GET", "/api/cm/master")[1]["history"] if h["kind"] == "master.said" and h["data"].get("trigger") == "watch"]
        assert len(said) == before, "no routine checks while nothing runs"
        # Nor for a session you drive, however long it's open.
        tid = planned_and_approved("[m] Left open", "manual")
        t = status_is(tid, "building")
        started_in(t["tree"])
        before = len(watch_said())  # (planning is a run: it may have been looked at)
        time.sleep(7)
        assert task(tid)["status"] == "building" and len(watch_said()) == before, "routine checks for a manual session"
        assert call("POST", "/api/cm/master", {"question": "all well?"})[0] == 200, "asking still works"
        call("POST", f"/api/cm/tasks/{tid}/cancel")
        stop(sy)
        write_config()
        sy = start()

    def new_repo(name, f="a.txt"):
        h = tmp / "host" / name
        h.mkdir(parents=True)
        git("init", "-q", "-b", "main", cwd=h)
        (h / f).write_text(f"{name}\n")
        git("add", ".", cwd=h)
        git("-c", "user.email=e@x.invalid", "-c", "user.name=e", "commit", "-qm", "init", cwd=h)
        return h

    @scenario
    def add_projects():
        host2 = new_repo("shop")
        assert call("POST", "/api/cm/projects", {"repo": "relative/path"})[0] == 422
        assert call("POST", "/api/cm/projects", {"repo": str(tmp)})[0] == 422, "not a git repo"
        assert call("POST", "/api/cm/projects", {})[0] == 422
        assert call("POST", "/api/cm/projects", {"repo": str(host2), "name": "bad name!"})[0] == 422
        code, body = call("POST", "/api/cm/projects", {"repo": str(host2), "memory": "6g"}, timeout=60)
        assert code == 200 and body["workspace"] == "shop", body
        root = tmp / "projects" / "shop"
        assert (root / "crow.toml").exists() and (root / "crow-1" / "shop" / ".git").exists()
        assert not (root / "workspace").exists() and not (root / "sandbox.toml").exists(), "Crowmark's own layout"
        boxes = json.loads((sbx_state / "sandboxes.json").read_text())
        assert boxes["crow-shop-1-1"]["memory"] == "6g" and boxes["crow-shop-1-1"]["workspace"] == str(root / "crow-1")
        assert call("POST", "/api/cm/projects", {"repo": str(host2)})[0] == 409, "already added"
        code, body = call("POST", "/api/cm/projects", {"import": str(root)})
        assert code == 422 and "no sandbox.toml" in body["detail"], ("a Crowmark project isn't a slot folder", body)
        _, projects = call("GET", "/api/projects")
        shop = [p for p in projects if p["name"] == "shop"][0]["id"]
        # A card there plans in the new sandbox right away (no restart).
        code, c = call("POST", "/api/tasks", {"title": "[m] First shop card", "project_id": shop, "column": "todo"})
        t = status_is(c["id"], "awaiting_approval")
        assert t["sandbox"] == "crow-shop-1-1" and t["workspace"] == "shop"
        call("POST", f"/api/cm/tasks/{c['id']}/cancel", {})
        # One more repo into an existing workspace: same sandbox.
        host3 = new_repo("docs", "d.md")
        code, body = call("POST", "/api/cm/projects", {"repo": str(host3), "workspace": "shop"}, timeout=60)
        assert code == 200, body
        assert "name = " not in (root / "crow.toml").read_text() or "docs" in (root / "crow.toml").read_text()
        assert (root / "crow-1" / "docs" / ".git").exists()
        assert call("POST", "/api/cm/projects", {"repo": str(host3), "workspace": "shop"})[0] == 409
        assert call("POST", "/api/cm/projects", {"repo": str(host3), "workspace": "nope"})[0] == 404
        ps = call("GET", "/api/cm/projects")[1]["workspaces"]
        shop_ws = [w for w in ps if w["id"] == "shop"][0]
        assert sorted(p["name"] for p in shop_ws["projects"]) == ["docs", "shop"] and shop_ws["from_config"] is False
        # Mode cap: settable for added workspaces, not for crowmark.toml ones.
        assert call("POST", "/api/cm/workspaces/shop/mode_cap", {"mode_cap": "auto"})[0] == 200
        assert call("POST", "/api/cm/workspaces/shop/mode_cap", {"mode_cap": "yolo"})[0] == 422
        assert call("POST", "/api/cm/workspaces/builds/mode_cap", {"mode_cap": "manual"})[0] == 409
        # Another crow of the project: its own clones (every repo) and sandbox.
        assert call("POST", "/api/cm/projects", {"new_crow": True})[0] == 422
        assert call("POST", "/api/cm/projects", {"new_crow": True, "workspace": "nope"})[0] == 404
        code, body = call("POST", "/api/cm/projects", {"new_crow": True, "workspace": "shop"}, timeout=60)
        assert code == 200 and body["workspace"] == "shop-c2", body
        assert (root / "crow-2" / "shop" / ".git").exists() and (root / "crow-2" / "docs" / ".git").exists()
        boxes = json.loads((sbx_state / "sandboxes.json").read_text())
        assert boxes["crow-shop-2-1"]["workspace"] == str(root / "crow-2") and boxes["crow-shop-2-1"]["memory"] == "6g", boxes
        c2 = [w for w in call("GET", "/api/cm/projects")[1]["workspaces"] if w["id"] == "shop-c2"][0]
        assert (c2["crow"], c2["root"], [a["sandbox"] for a in c2["agents"]]) == (2, str(root), ["crow-shop-2-1"]), c2
        # A repo added to either crow's workspace goes to every crow of the project.
        host5 = new_repo("notes")
        code, body = call("POST", "/api/cm/projects", {"repo": str(host5), "workspace": "shop-c2"}, timeout=60)
        assert code == 200, body
        assert (root / "crow-1" / "notes" / ".git").exists() and (root / "crow-2" / "notes" / ".git").exists()
        # A failed create leaves nothing behind.
        host4 = new_repo("boom", "x")
        boxes = json.loads((sbx_state / "sandboxes.json").read_text())
        boxes["crow-boom-1-1"] = {"status": "running", "workspace": "/elsewhere"}
        (sbx_state / "sandboxes.json").write_text(json.dumps(boxes))
        code, body = call("POST", "/api/cm/projects", {"repo": str(host4)}, timeout=60)
        assert code == 500 and "already exists" in body["detail"], body
        assert not (tmp / "projects" / "boom").exists()
        # So does a failed new crow (its sandbox's name is taken).
        boxes["crow-shop-3-1"] = {"status": "running", "workspace": "/elsewhere"}
        (sbx_state / "sandboxes.json").write_text(json.dumps(boxes))
        code, body = call("POST", "/api/cm/projects", {"new_crow": True, "workspace": "shop"}, timeout=60)
        assert code == 500 and "already exists" in body["detail"] and not (root / "crow-3").exists(), body
        del boxes["crow-shop-3-1"]
        (sbx_state / "sandboxes.json").write_text(json.dumps(boxes))
        # Survives a restart.
        nonlocal sy
        stop(sy)
        sy = start()
        ws_ids = [w["id"] for w in call("GET", "/api/cm/state")[1]["workspaces"]]
        assert ws_ids == ["builds", "shop", "shop-c2"], ws_ids
        assert [w for w in call("GET", "/api/cm/projects")[1]["workspaces"] if w["id"] == "shop"][0]["mode_cap"] == "auto"

    @scenario
    def sandboxes_grow_when_full():  # noqa: C901
        boxes = lambda: json.loads((sbx_state / "sandboxes.json").read_text())
        st = lambda: call("GET", "/api/cm/state")[1]
        shop_ws = lambda: [w for w in st()["workspaces"] if w["id"] == "shop"][0]
        waiting = lambda tid: [x for x in st()["tasks"] if x["id"] == tid][0]
        feed = lambda: feed_all()
        shop = [p for p in call("GET", "/api/projects")[1] if p["name"] == "shop"][0]["id"]
        count = lambda sb, n: (sbx_state / f"claude_count-{sb}").write_text(str(n))
        def shop_card(title):
            code, c = call("POST", "/api/tasks", {"title": title, "project_id": shop, "column": "todo"})
            assert code in (200, 201), c
            return c["id"]
        # Settable for added workspaces only (crowmark.toml ones there), 1–8.
        assert shop_ws()["max_sandboxes"] == 1 and shop_ws()["growing"] is False, "one sandbox per crow unless you say"
        assert call("POST", "/api/cm/workspaces/builds/max_sandboxes", {"max_sandboxes": 2})[0] == 409
        for bad in (0, 9):
            assert call("POST", "/api/cm/workspaces/shop/max_sandboxes", {"max_sandboxes": bad})[0] == 422
        assert call("POST", "/api/cm/workspaces/nope/max_sandboxes", {"max_sandboxes": 2})[0] == 404
        cfg = ["--config", str(tmp / "crowmark.toml")]
        r = subprocess.run([str(BIN), "set", "shop", "--max-sandboxes", "2", *cfg], env=env(), capture_output=True, text=True, timeout=60)
        assert r.returncode == 0 and "up to 2" in r.stdout, r.stdout + r.stderr
        r = subprocess.run([str(BIN), "set", "shop", "--max-sandboxes", "9", *cfg], env=env(), capture_output=True, text=True, timeout=60)
        assert r.returncode != 0, r.stdout
        assert shop_ws()["max_sandboxes"] == 2
        assert [e for e in feed() if e["kind"] == "workspace.max_sandboxes"][-1]["data"] == {"workspace": "shop", "max_sandboxes": 2, "was": 1}
        try:
            # Agent 1 is full of your own sessions: the card waits while a
            # second sandbox is made (same folder, same memory), then plans there.
            count("crow-shop-1-1", 9)
            wait_for(lambda: shop_ws()["agents"][0]["external"] >= 4, "agent 1 full", 25)
            hold = tmp / "hold"
            hold.mkdir(exist_ok=True)
            (hold / "grow").write_text("")
            try:
                a = shop_card("[slow] Needs a second sandbox")
                wait_for(lambda: (hold / "grow.reached").exists(), "making a sandbox")
                t = waiting(a)
                assert (t["status"], t["waiting"]) == ("queued", "making another sandbox…"), t
                assert shop_ws()["growing"] is True
            finally:
                (hold / "grow").unlink()
            t = status_is(a, "planning")
            assert t["sandbox"] == "crow-shop-1-2", t["sandbox"]
            b = boxes()["crow-shop-1-2"]
            assert b["workspace"] == str(tmp / "projects" / "shop" / "crow-1") and b["memory"] == "6g", b
            made = [e for e in feed() if e["kind"] == "sandbox.created"]
            assert len(made) == 1 and made[0]["data"]["sandbox"] == "crow-shop-1-2" and made[0]["data"]["auto"] is True, made
            ag = wait_for(lambda: len(shop_ws()["agents"]) == 2 and shop_ws()["agents"][1], "second agent listed", 25)
            assert (ag["n"], ag["auto"], shop_ws()["agents"][0]["auto"]) == (2, True, False), ag
            ses = wait_for(lambda: [x for x in shop_ws()["agents"][1]["sessions"] if x["task"] == a] or None, "its planning session listed")
            assert ses[0]["kind"] == "plan" and ses[0]["stage"] == "planning" and ses[0]["since"] and ses[0]["folder"] == task(a)["tree"], ses
            # At the max, both full: the next card waits; no third sandbox.
            count("crow-shop-1-2", 9)
            wait_for(lambda: shop_ws()["agents"][1]["external"] >= 3, "agent 2 full", 25)
            c = shop_card("[m] Waits at the max")
            time.sleep(2)
            t = waiting(c)
            assert t["status"] == "queued" and "full" in t["waiting"], t
            assert "crow-shop-1-3" not in boxes()
            # Paused: no new sandbox, even with room to grow.
            assert call("POST", "/api/cm/dispatch/pause")[0] == 200
            assert call("POST", "/api/cm/workspaces/shop/max_sandboxes", {"max_sandboxes": 3})[0] == 200
            time.sleep(2)
            assert waiting(c)["waiting"] == "paused: no new cards start" and "crow-shop-1-3" not in boxes()
            assert call("POST", "/api/cm/workspaces/shop/max_sandboxes", {"max_sandboxes": 2})[0] == 200
            assert call("POST", "/api/cm/dispatch/resume")[0] == 200
            # Room on agent 2 again: the card goes there. Agent 1 stays full
            # until it has: each sandbox is sampled on its own clock, so with
            # both emptied at once the card takes whichever is seen empty
            # first (agent 1 on a tie), which is right but not this check.
            call("POST", f"/api/cm/tasks/{a}/cancel", {})
            count("crow-shop-1-2", 0)
            t = status_is(c, "awaiting_approval")
            assert t["sandbox"] == "crow-shop-1-2", t["sandbox"]
            count("crow-shop-1-1", 0)
            # Nothing runs in agent 2 now: idle for the threshold, it's
            # stopped (never removed); agent 1 never is.
            idle = wait_for(lambda: shop_ws()["agents"][1]["idle_since"], "agent 2 idle", 25)
            assert idle and shop_ws()["agents"][0]["idle_since"] is None
            stopped = wait_for(lambda: [e for e in feed() if e["kind"] == "sandbox.idle_stopped"] or None, "idle sandbox stopped", 30)
            assert stopped[-1]["data"]["sandbox"] == "crow-shop-1-2" and stopped[-1]["data"]["workspace"] == "shop", stopped
            assert boxes()["crow-shop-1-2"]["status"] == "stopped" and boxes()["crow-shop-1-1"]["status"] == "running", boxes()
            time.sleep(4)
            assert boxes()["crow-shop-1-1"]["status"] == "running", "agent 1 is never stopped for idleness"
            assert len([e for e in feed() if e["kind"] == "sandbox.idle_stopped"]) == 1
            call("POST", f"/api/cm/tasks/{c}/cancel", {})
            # Held (Stop sandbox): no new sandbox either, and nothing wakes them.
            assert call("POST", "/api/cm/workspaces/shop/stop", timeout=90)[0] == 200
            count("crow-shop-1-1", 9)
            assert call("POST", "/api/cm/workspaces/shop/max_sandboxes", {"max_sandboxes": 3})[0] == 200
            d = shop_card("[m] Waits for the stopped crow")
            time.sleep(2)
            assert waiting(d)["waiting"] == "sandbox stopped: start it to continue", waiting(d)
            assert "crow-shop-1-3" not in boxes()
            assert all(boxes()[n]["status"] == "stopped" for n in ("crow-shop-1-1", "crow-shop-1-2")), boxes()
            # Started again: a stopped sandbox runs nothing, so it has room.
            assert call("POST", "/api/cm/workspaces/shop/start")[0] == 200
            t = status_is(d, "awaiting_approval")
            assert t["sandbox"] in ("crow-shop-1-1", "crow-shop-1-2") and "crow-shop-1-3" not in boxes(), t["sandbox"]
            call("POST", f"/api/cm/tasks/{d}/cancel", {})
        finally:
            for n in ("crow-shop-1-1", "crow-shop-1-2"):
                (sbx_state / f"claude_count-{n}").unlink(missing_ok=True)
            call("POST", "/api/cm/dispatch/resume")
            call("POST", "/api/cm/workspaces/shop/start")
            call("POST", "/api/cm/workspaces/shop/max_sandboxes", {"max_sandboxes": 1})

    @scenario
    def sandbox_usage_and_sessions():
        agent1 = lambda: call("GET", "/api/cm/state")[1]["workspaces"][0]["agents"][0]
        # Two Claude sessions you started by hand: one in the clone, one in a card's worktree.
        tid = card("[m] Its worktree has your session")
        tree = status_is(tid, "awaiting_approval")["tree"]
        (sbx_state / "claude_procs-crow-e2e-1-1").write_text(f"4242\t1\t{repo}/src\n4243\t1\t{crow_dir}/trees/{tree}\n")
        try:
            def sampled():
                a = agent1()
                ext = [x for x in a["sessions"] if x["kind"] == "external"]
                return len(ext) == 2 and a["external"] == 2 and (a, ext)
            a, ext = wait_for(sampled, "your sessions found", 25)
            assert (a["cpu_pct"], a["mem_used_gb"], a["mem_total_gb"]) == (25.0, 1.5, 4.0), a
            assert a["sampled_at"] and a["status"] == "running" and a["n"] == 1 and a["auto"] is False and a["idle_since"] is None, a
            assert (a["max_sessions"], a["free"]) == (4, 4 - a["running"] - 2), a
            by_folder = {x["folder"]: x for x in ext}
            assert set(by_folder) == {"webapp", tree}, by_folder
            assert by_folder[tree]["task"] == tid and by_folder["webapp"]["task"] is None and by_folder["webapp"]["since"] is None, by_folder
            # The same in the projects view and `crowmark status`.
            p = [w for w in call("GET", "/api/cm/projects")[1]["workspaces"] if w["id"] == "builds"][0]
            assert p["agents"][0]["cpu_pct"] == 25.0 and p["max_sandboxes"] == 1 and p["growing"] is False, p
            r = subprocess.run([str(BIN), "status", "--config", str(tmp / "crowmark.toml")], env=env(), capture_output=True, text=True, timeout=60)
            assert "cpu 25%, mem 1.5/4.0 GB" in r.stdout and f"external" in r.stdout and f"in {tree}" in r.stdout, r.stdout
        finally:
            (sbx_state / "claude_procs-crow-e2e-1-1").unlink()
        wait_for(lambda: agent1()["external"] == 0, "they're gone", 25)
        call("POST", f"/api/cm/tasks/{tid}/cancel", {})

    @scenario
    def card_edits_after_queueing():
        edit = lambda tid, **f: call("PUT", f"/api/tasks/{tid}", f)
        # Queued: the next plan uses the new text.
        assert call("POST", "/api/cm/dispatch/pause")[0] == 200
        try:
            q = card("[m] Edit while queued")
            status_is(q, "queued")
            assert edit(q, title="[m] Edited while queued", body="the new details")[0] == 200
            wait_for(lambda: task(q)["title"] == "[m] Edited while queued", "text updated while queued")
            t = task(q)
            assert (t["status"], t["body"], t["late_edit"]) == ("queued", "the new details", None), t
        finally:
            call("POST", "/api/cm/dispatch/resume")
        t = status_is(q, "awaiting_approval")
        assert t["plan"]["title"] == "m Edited while queued", t["plan"]["title"]
        prompt = (proj_root / "runs" / t["runs"][-1] / "prompt.md").read_text()
        assert "the new details" in prompt and "Edit while queued" not in prompt
        # Waiting for approval: the old plan can't be approved; it plans again with the new text.
        old = t
        assert edit(q, title="[m] Edited while waiting")[0] == 200
        t = wait_for(lambda: (x := task(q))["status"] == "awaiting_approval" and len(x["runs"]) == len(old["runs"]) + 1 and x, "replanned after the edit")
        assert t["plan"]["title"] == "m Edited while waiting" and t["plan"]["hash"] != old["plan"]["hash"]
        b = dict(old["proposal"]["binding"])
        b.pop("task_id")
        code, body = call("POST", f"/api/cm/tasks/{q}/approve", b)
        assert code == 409, (code, body)
        call("POST", f"/api/cm/tasks/{q}/cancel", {})
        # Planning: the run for the old text stops, and it plans again.
        p = card("[slow] Edit while planning")
        status_is(p, "planning")
        first = wait_for(lambda: task(p)["current_run"], "run id")
        wait_for(lambda: (sbx_state / f"hanging-{first}").exists(), "run going in the sandbox", 60)
        assert edit(p, title="[m] Edited while planning")[0] == 200
        wait_for(lambda: (sbx_state / f"interrupted-{first}").exists(), "old planning run stopped")
        t = status_is(p, "awaiting_approval")
        assert t["plan"]["title"] == "m Edited while planning" and len(t["runs"]) == 2, t["runs"]
        assert "run.killed" in kinds(p)
        # Approved and later: noted, the build keeps the text it was approved with.
        code, body = approve(p, "auto")
        assert code == 200, body
        status_is(p, "ready")
        assert edit(p, title="[m] Edited after approval", body="too late")[0] == 200
        t = wait_for(lambda: (x := task(p))["late_edit"] and x, "late edit noted")
        assert t["late_edit"] == {"title": "[m] Edited after approval", "body": "too late"}, t["late_edit"]
        assert (t["status"], t["title"]) == ("ready", "[m] Edited while planning"), (t["status"], t["title"])
        n = kinds(p).count("task.edited")
        assert edit(p, plan_model="claude-haiku-5-5")[0] == 200  # not a text edit
        time.sleep(0.6)
        assert kinds(p).count("task.edited") == n
        call("POST", f"/api/cm/tasks/{p}/finish", {"outcome": "done"})

    @scenario
    def stop_sandboxes():
        tid = card("[slow] Keeps shop busy")
        status_is(tid, "planning")
        wait_for(lambda: task(tid)["current_run"] and (sbx_state / f"hanging-{task(tid)['current_run']}").exists(), "run going in the sandbox", 60)
        code, body = call("POST", "/api/cm/workspaces/builds/stop")
        assert code == 409 and "planning or building" in body["detail"], body
        # The cancelled run's cleanup inside the sandbox is slow (as on CI):
        # Stop must wait for it, or that cleanup starts the sandbox again.
        (sbx_state / "kill_delay").write_text("3")
        call("POST", f"/api/cm/tasks/{tid}/cancel", {})
        status_is(tid, "cancelled")
        code, body = call("POST", "/api/cm/workspaces/builds/stop", timeout=90)
        (sbx_state / "kill_delay").unlink()
        mine = {n for n in json.loads((sbx_state / "sandboxes.json").read_text()) if n.startswith("crow-e2e-1-")}
        assert code == 200 and set(body["stopped"]) == mine and "crow-e2e-1-1" in mine, body
        all_stopped = lambda: all(json.loads((sbx_state / "sandboxes.json").read_text())[n]["status"] == "stopped" for n in mine)
        assert all_stopped(), json.loads((sbx_state / "sandboxes.json").read_text())
        assert "sandbox.stopped" in [e["kind"] for e in feed_all()]
        # Held: cards wait and nothing wakes the sandboxes.
        ws = lambda: [w for w in call("GET", "/api/cm/state")[1]["workspaces"] if w["id"] == "builds"][0]
        assert ws()["held"] is True
        waiting = card("[m] Waits for the sandbox")
        time.sleep(1.5)
        _, st = call("GET", "/api/cm/state")
        t = [x for x in st["tasks"] if x["id"] == waiting][0]
        assert (t["status"], t["waiting"]) == ("queued", "sandbox stopped: start it to continue"), t
        time.sleep(3.5)   # past the slow kill: nothing may wake them later either
        assert all_stopped(), json.loads((sbx_state / "sandboxes.json").read_text())
        cfg = ["--config", str(tmp / "crowmark.toml")]
        r = subprocess.run([str(BIN), "status", *cfg], env=env(), capture_output=True, text=True, timeout=60)
        assert "sandbox stopped" in r.stdout, r.stdout
        # Stopping again is fine; starting releases it and the card plans.
        assert call("POST", "/api/cm/workspaces/builds/stop")[0] == 200
        assert call("POST", "/api/cm/workspaces/nope/start")[0] == 404
        r = subprocess.run([str(BIN), "start-sandbox", "builds", *cfg], env=env(), capture_output=True, text=True, timeout=60)
        assert r.returncode == 0 and "started" in r.stdout, r.stdout + r.stderr
        assert ws()["held"] is False
        status_is(waiting, "awaiting_approval")
        assert call("POST", "/api/cm/workspaces/builds/start")[1] == {"released": False}
        call("POST", f"/api/cm/tasks/{waiting}/cancel", {})

    @scenario
    def stopped_sandbox_shows_no_usage():
        # From the first answer that says "stopped": not its last CPU, memory
        # and sessions, even if it's stopped while a sample is being taken
        # (Stop waits for that one, which comes in after the others are
        # forgotten). A slow poll, or the next pass hides it within 0.2 s.
        nonlocal sy
        conf = tmp / "crowmark.toml"
        fast = conf.read_text()
        assert fast.count("poll_ms = 200") == 1
        agent = lambda: [a for w in call("GET", "/api/cm/state")[1]["workspaces"] if w["id"] == "builds" for a in w["agents"] if a["n"] == 1][0]
        procs, slow, going = sbx_state / "claude_procs-crow-e2e-1-1", sbx_state / "sample_delay", sbx_state / "sampling-crow-e2e-1-1"
        tid = card("[m] Wakes the sandbox")
        status_is(tid, "awaiting_approval")
        call("POST", f"/api/cm/tasks/{tid}/cancel", {})
        stop(sy)
        conf.write_text(fast.replace("poll_ms = 200", "poll_ms = 4000"))
        procs.write_text(f"4242\t1\t{repo}/src\n")
        try:
            sy = start()
            wait_for(lambda: agent()["sampled_at"] and agent()["external"] == 1, "a sample with your session", 25)
            slow.write_text("1")
            wait_for(going.exists, "a sample being taken", 15)
            assert call("POST", "/api/cm/workspaces/builds/stop", timeout=90)[0] == 200
            a = agent()
            assert a["status"] == "stopped", a
            assert [a[k] for k in ("cpu_pct", "mem_used_gb", "mem_total_gb", "sampled_at")] == [None] * 4, a
            assert a["external"] == 0 and a["sessions"] == [], a
            assert call("POST", "/api/cm/workspaces/builds/start")[1] == {"released": True}
        finally:
            procs.unlink()
            slow.unlink(missing_ok=True)
            stop(sy)
            conf.write_text(fast)
            sy = start()

    @scenario
    def cli_commands():
        cfg = ["--config", str(tmp / "crowmark.toml")]
        run = lambda *a, **k: subprocess.run([str(BIN), *a, *cfg], env=env(), capture_output=True, text=True, timeout=60, **k)
        r = run("status")
        assert r.returncode == 0 and "builds" in r.stdout and "crow-e2e-1-1" in r.stdout and "shop" in r.stdout, r.stdout + r.stderr
        r = run("pull", "builds")
        assert r.returncode == 0 and "webapp" in r.stdout, r.stdout + r.stderr
        tid = planned_and_approved("[m] From the CLI", "auto")
        t = status_is(tid, "ready")
        r = run("diff", tid, "--stat")
        assert r.returncode == 0 and "src/feature.txt" in r.stdout, r.stdout + r.stderr
        r = run("push", tid)
        assert r.returncode == 0 and "pushed " + t["tree"] in r.stdout, r.stdout + r.stderr
        assert git("rev-parse", t["tree"], cwd=host)
        r = run("push", "nope")
        assert r.returncode != 0 and "no task" in r.stderr, r.stderr
        # `start --card` holds the card's conversation as Reopen does: the
        # headless build's is forked once, then resumed by id.
        src = build_session(tid)
        r = run("start", "--card", tid, stdin=subprocess.DEVNULL)
        assert r.returncode == 0, r.stderr
        st = started_in(t["tree"])
        t2 = task(tid)
        held = t2["session_id"]
        assert held != src and t2["session_headless"] is False, t2
        assert st["claude"] == ["--resume", src, "--fork-session", "--session-id", held, "--model", flag(st["claude"], "--model"), "--settings", flag(st["claude"], "--settings"), "--disallowedTools", "Bash(git push:*)"], st
        assert f"resumed conversation {src}" in r.stdout and f"forked as {held}" in r.stdout, r.stdout
        assert f"conversation {held}" in r.stderr, r.stderr
        ev = [e for e in journal(tid) if e["kind"] == "session.terminal"]
        assert len(ev) == 1 and ev[0]["data"]["forked"] is True and ev[0]["data"]["adopted"] is True and ev[0]["data"]["resumed"] == src, ev
        trusted_in_claude(t["tree"])
        n = len((sbx_state / "starts.log").read_text().splitlines())
        r = run("start", "--card", tid, stdin=subprocess.DEVNULL)
        assert r.returncode == 0, r.stderr
        wait_for(lambda: len((sbx_state / "starts.log").read_text().splitlines()) > n, "started again")
        st = started_in(t["tree"])
        assert st["claude"][:2] == ["--resume", held] and "--fork-session" not in st["claude"] and "--session-id" not in st["claude"], st
        assert task(tid)["session_id"] == held
        # Gone from the sandbox: a fresh session, briefed from the card, that says so.
        home = sbx_state / "home-crow-e2e-1-1"
        for f in home.glob(f".claude/projects/*/{held}.jsonl"):
            f.unlink()
        n = len((sbx_state / "starts.log").read_text().splitlines())
        r = run("start", "--card", tid, stdin=subprocess.DEVNULL)
        assert r.returncode == 0, r.stderr
        wait_for(lambda: len((sbx_state / "starts.log").read_text().splitlines()) > n, "started fresh")
        st = started_in(t["tree"])
        fresh = task(tid)["session_id"]
        assert "--resume" not in st["claude"] and st["claude"][:2] == ["--session-id", fresh] and fresh != held, (st, fresh)
        assert st["claude"][-1].startswith("Crowmark couldn't find") and "Card: [m] From the CLI" in st["claude"][-1], st["claude"][-1]
        assert "Crowmark: The card's earlier conversation" in r.stdout + r.stderr and held in r.stdout + r.stderr, r.stdout + r.stderr
        assert [e for e in journal(tid) if e["kind"] == "session.terminal"][-1]["data"]["session_missing"] == held
        assert run("start", "--card", "nope").returncode != 0
        # Another crow from the CLI, and a session in it.
        r = run("add", "--to", "shop", "--new-crow")
        assert r.returncode == 0 and "added workspace shop-c3" in r.stdout, r.stdout + r.stderr
        r = run("start", "shop", "--crow", "3", stdin=subprocess.DEVNULL)
        assert r.returncode == 0 and "opening crow-shop-3-1" in r.stderr, r.stdout + r.stderr
        assert started_in("crow-3")
        r = run("start", "shop", "--crow", "9")
        assert r.returncode != 0 and "no crow 9" in r.stderr, r.stderr
        r = run("add")
        assert r.returncode != 0 and "--import" in r.stderr, r.stderr
        r = run("doctor")
        assert "✓ sbx" in r.stdout and "✓ builds: sandbox crow-e2e-1-1" in r.stdout and "✓ builds: clone of webapp" in r.stdout, r.stdout
        r = subprocess.run([str(BIN), "status", "--config", str(tmp / "crowmark.toml")], env={**env(), "CROWMARK_URL": "http://127.0.0.1:1"}, capture_output=True, text=True, timeout=30)
        assert r.returncode != 0 and "Is `crowmark serve` running?" in r.stderr, r.stderr
        call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done"})

    @scenario
    def service_commands():
        # Linux path of `crowmark service`, with the fake systemctl (fakebin): the
        # unit it writes really starts crowmark. Odd characters in every path.
        state = tmp / "systemctl"
        home = tmp / "svc home"
        here = tmp / "svc cwd" / """it's "100%" $HOME"""
        for d in (home, here):
            d.mkdir(parents=True)
        port2 = free_port()
        e = {**env(), "HOME": str(home), "FAKE_SYSTEMCTL_STATE": str(state), "CROWMARK_PROJECTS": "projects-rel",
             "CROWMARK_ADMIN_TOKEN": "s3cret-token-not-for-units"}
        e.pop("XDG_CONFIG_HOME", None)
        svc = lambda *a: subprocess.run([str(BIN), "service", *a], env=e, cwd=here, capture_output=True, text=True, timeout=90)
        unit = home / ".config" / "systemd" / "user" / "crowmark.service"
        url2 = f"http://127.0.0.1:{port2}"
        answers = lambda u: subprocess.run(["curl", "-fsS", u + "/api/health"], capture_output=True).returncode == 0
        try:
            # Something already on the port: refused, nothing written.
            (here / "crowmark.toml").write_text(f'listen = "127.0.0.1:{port}"\ndata_dir = "{tmp / "svc-data"}"\n')
            r = svc("install")
            assert r.returncode != 0 and "already answers" in r.stderr and not unit.exists(), r.stdout + r.stderr

            (here / "crowmark.toml").write_text(f'listen = "127.0.0.1:{port2}"\ndata_dir = "{tmp / "svc-data"}"\n')
            r = svc("install")
            assert r.returncode == 0 and f"running at {url2}" in r.stdout, r.stdout + r.stderr
            assert "loginctl enable-linger" in r.stdout and "journalctl --user -u crowmark" in r.stdout, r.stdout
            u = unit.read_text()
            q = lambda s: '"' + s.replace("\\", "\\\\").replace('"', '\\"').replace("%", "%%").replace("$", "$$") + '"'
            assert f'ExecStart={q(str(BIN))} "serve" "--config" {q(str(here / "crowmark.toml"))}\n' in u, u
            esc = lambda s: s.replace("\\", "\\\\").replace('"', '\\"').replace("%", "%%")
            assert f'Environment="CROWMARK_PROJECTS={esc(str(here / "projects-rel"))}"' in u and 'Environment="PATH=' in u, u
            assert "s3cret" not in u and "ADMIN_TOKEN" not in u, "no secrets in the unit"
            assert "Restart=on-failure" in u and "WantedBy=default.target" in u
            calls = [json.loads(l) for l in (state / "calls.jsonl").read_text().splitlines()]
            for c in (["--user", "daemon-reload"], ["--user", "enable", "crowmark.service"], ["--user", "restart", "crowmark.service"]):
                assert c in calls, calls
            # The service read that settings file (its path whole: quotes, %, $ and all): it listens where it says.
            assert answers(url2)

            r = svc("status")
            assert r.returncode == 0 and f"installed  {unit} (starts at login)" in r.stdout and f"running    yes, at {url2}" in r.stdout, r.stdout + r.stderr
            # Again: updated in place and restarted.
            r = svc("install")
            assert r.returncode == 0 and f"running at {url2}" in r.stdout, r.stdout + r.stderr
            assert ["--user", "stop", "crowmark.service"] in [json.loads(l) for l in (state / "calls.jsonl").read_text().splitlines()]

            r = svc("uninstall")
            assert r.returncode == 0 and f"removed {unit}" in r.stdout, r.stdout + r.stderr
            assert not unit.exists() and not answers(url2)
            r = svc("status")
            assert r.returncode == 3 and "installed  no" in r.stdout and "running    no" in r.stdout, r.stdout + r.stderr
            r = svc("uninstall")
            assert r.returncode == 0 and "not installed" in r.stdout, r.stdout + r.stderr

            # serve --log-file takes everything, even a bad setting.
            logf = tmp / "svc-data" / "logs" / "crowmark.log"
            r = subprocess.run([str(BIN), "serve", "--log-file", str(logf)], env={**env(), "CROWMARK_LISTEN": "0.0.0.0:1"}, cwd=home, capture_output=True, text=True, timeout=30)
            assert r.returncode == 2 and r.stderr == "" and "loopback" in logf.read_text(), (r.stderr, logf.read_text() if logf.exists() else "")
        finally:
            pid = state / "pid"
            if pid.exists():
                try:
                    os.kill(int(pid.read_text()), signal.SIGKILL)
                except ProcessLookupError:
                    pass

    @scenario
    def live_events():
        got = []
        def listen():
            req = urllib.request.Request(URL + "/api/cm/stream")
            req.add_header("Authorization", f"Bearer {TOKEN}")
            with urllib.request.urlopen(req, timeout=20) as r:
                for raw in r:
                    line = raw.decode().strip()
                    if line.startswith("data:"):
                        got.append(json.loads(line[5:]))
                        if any(g.get("kind") == "run" for g in got) and any(g.get("kind") == "journal" for g in got):
                            return
        th = threading.Thread(target=listen, daemon=True)
        th.start()
        time.sleep(0.5)
        tid = card("[m] Streamed")
        th.join(25)
        k = {g["kind"] for g in got}
        assert {"board", "journal", "run"} <= k, k
        assert any(g.get("kind") == "run" and g["task"] == tid for g in got)
        assert call("GET", "/api/cm/stream", token="nope")[0] == 401
        status_is(tid, "awaiting_approval")
        call("POST", f"/api/cm/tasks/{tid}/cancel", {})

    @scenario
    def terminal_attach():  # noqa: C901
        cfg = ["--config", str(tmp / "crowmark.toml")]
        e = {**env(), "TERM": "xterm-256color"}
        attach = lambda card, *a, rows=24, cols=80: Pty([str(BIN), "attach", card, *a, *cfg], e, rows, cols)
        screen = lambda tid: call("GET", f"/api/cm/tasks/{tid}/screen")[1]
        tid = planned_and_approved("[m] Attach me", "manual")
        status_is(tid, "building")
        wait_for(lambda: "FAKE CLAUDE" in screen(tid).get("text", ""), "session up")
        path = f"/api/cm/tasks/{tid}/attach?rows=24&cols=80"

        # Who may attach: the admin token, or this host's browser session from this host's page.
        assert handshake(path, {}) == 401, "no token"
        assert handshake(path, {"Authorization": "Bearer nope-not-the-token"}) == 401
        assert handshake(path, {"Authorization": f"Bearer {TOKEN}", "Host": "evil.example"}) == 403, "Host allowlist"
        req = urllib.request.Request(URL + "/api/session", data=json.dumps({"token": TOKEN}).encode(), method="POST", headers={"Content-Type": "application/json"})
        with urllib.request.urlopen(req, timeout=10) as r:
            cookie = r.headers["Set-Cookie"].split(";")[0]
        assert handshake(path, {"Cookie": cookie}) == 403, "browser session without an Origin"
        assert handshake(path, {"Cookie": cookie, "Origin": "http://evil.example"}) == 403, "cross-site WebSocket hijacking"
        assert handshake(path, {"Cookie": cookie, "Origin": URL, "Sec-Fetch-Site": "cross-site"}) == 403
        assert handshake(path, {"Cookie": cookie, "Origin": URL}) == 101, "this host's own page may"
        assert call("GET", path)[0] == 422, "not a WebSocket: refused"
        bad = tmp / "bad.token"
        bad.write_text("x" * 64)
        p = attach(tid, "--token-file", str(bad))
        assert p.wait() == 2, p.out
        p.expect("refused the token")

        # Cards without a live terminal session say why.
        auto = planned_and_approved("[m] Not attachable", "auto")
        status_is(auto, "ready")
        p = attach(auto)
        assert p.wait() == 2
        p.expect("only a live manual session can be attached")
        p = attach("nope1234")
        assert p.wait() == 2
        p.expect("no task nope1234")
        r = subprocess.run([str(BIN), "attach", tid, *cfg], env=e, stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=30)
        assert r.returncode == 2 and "needs a terminal" in r.stderr, r.stderr

        # Attach: the screen as it is, then live; typing goes to the same Claude the browser shows.
        a = attach(tid, rows=30, cols=100)
        try:
            a.expect("FAKE CLAUDE")
            a.expect("Ctrl+] detaches")
            wait_for(lambda: (lambda s: s["attached"] == 1 and (s["rows"], s["cols"]) == (30, 100))(screen(tid)), "the session takes the terminal's size")
            a.type("hello from my terminal\r")
            a.expect("you said: hello from my terminal")
            wait_for(lambda: "you said: hello from my terminal" in screen(tid)["text"], "the browser shows it too")
            assert call("POST", f"/api/cm/tasks/{tid}/send", {"text": "from the browser"})[0] == 200
            a.expect("you said: from the browser")
            a.resize(40, 120)
            wait_for(lambda: (screen(tid)["rows"], screen(tid)["cols"]) == (40, 120), "resize follows the terminal")
            # Escape sequences (an arrow key) reach the session as typed, not filtered.
            a.type("\x1b[Aarrow\r")
            a.expect("you said: \x1b[Aarrow")
            a.type("\x1d")  # Ctrl+]
            assert a.wait() == 0, a.out
            a.expect("detached from card")
            a.expect("session keeps running")
        finally:
            a.kill()
        t = task(tid)
        assert t["status"] == "building" and screen(tid)["alive"], t["status"]
        wait_for(lambda: (lambda s: s["attached"] == 0 and (s["rows"], s["cols"]) == (50, 220))(screen(tid)), "nobody attached: back to the default size")
        j = journal(tid)
        ks = [x["kind"] for x in j]
        assert "session.attached" in ks and "session.detached" in ks, ks
        att = [(x["actor"], x["data"]["rows"], x["data"]["cols"]) for x in j if x["kind"] == "session.attached"]
        assert att == [("you", 24, 80), ("cli", 30, 100)], att  # the browser-session handshake above, then the CLI
        assert [x["data"]["why"] for x in j if x["kind"] == "session.detached"][-1] == "detached", j[-3:]
        assert not any("hello from my terminal" in json.dumps(x) for x in j), "keystrokes aren't journaled"

        # Again, two at once: both see the same session, and its end.
        b = attach(tid, rows=24, cols=80)
        c = attach(tid, rows=24, cols=80)
        try:
            b.expect("you said: hello from my terminal")  # the redraw: the screen as it was left
            c.expect("you said: from the browser")
            wait_for(lambda: screen(tid)["attached"] == 2, "two attached")
            b.type("both see this\r")
            c.expect("you said: both see this")
            c.type("/exit\r")
            assert b.wait() == 0 and c.wait() == 0, (b.out[-500:], c.out[-500:])
            b.expect("Reopen it in Crowmark")
            c.expect("the session exited")
        finally:
            b.kill()
            c.kill()
        status_is(tid, "ended")
        p = attach(tid)
        assert p.wait() == 2
        p.expect("has exited: reopen it first")
        call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "failed"})

    @scenario
    def open_in_terminal():  # noqa: C901
        nonlocal sy
        settings = lambda: call("GET", "/api/cm/settings")[1]["open_sessions_in_terminal"]
        # No desktop (as for every other scenario): the command to paste, never the token.
        tid = planned_and_approved("[m] Open my terminal", "manual")
        status_is(tid, "building")
        code, r = call("POST", f"/api/cm/tasks/{tid}/terminal")
        assert code == 200 and r["opened"] is False and "no desktop" in r["why"], r
        token_file = tmp / "sy-data" / "admin.token"
        assert r["command"] == f"{BIN} attach {tid} --url {URL} --token-file {token_file}" and TOKEN not in r["command"], r
        code, r = call("POST", "/api/cm/tasks/nope1234/terminal")
        assert code == 404, r
        call("POST", f"/api/cm/tasks/{tid}/cancel", {})  # (ends its session)
        status_is(tid, "cancelled")
        code, r = call("POST", f"/api/cm/tasks/{tid}/terminal")
        assert code == 409, r

        # A desktop with a terminal app ($TERMINAL): it opens, running `crowmark attach`.
        fake, log = HERE / "fakebin" / "fake-terminal", tmp / "terminal.jsonl"
        opened = lambda: [json.loads(l) for l in log.read_text().splitlines()] if log.exists() else []
        stop(sy)
        desk = {"DISPLAY": ":99", "TERMINAL": str(fake), "FAKE_TERMINAL_LOG": str(log)}
        sy = start(extra_env=desk)
        assert settings() is False, "off unless you turn it on"
        tid = planned_and_approved("[m] Open my terminal 2", "manual")
        status_is(tid, "building")
        assert not opened(), "nothing opens by itself while the setting is off"
        code, r = call("POST", f"/api/cm/tasks/{tid}/terminal")
        assert code == 200 and r == {"opened": True, "terminal": str(fake)}, r
        rec = opened()[-1]
        assert rec["argv"][1:] == ["-e", str(BIN), "attach", tid, "--url", URL, "--token-file", str(token_file), "--pause-at-end"], rec
        assert rec["env"]["DISPLAY"] == ":99" and rec["env"]["CROWMARK_ADMIN_TOKEN"] is None and TOKEN not in json.dumps(rec), rec
        assert rec["own_group"], "not in Crowmark's process group (Ctrl+C on the server leaves your window be)"
        assert "session.terminal_opened" in kinds(tid)
        # What the window runs works: attach, type, and when the session ends it waits for Enter.
        p = Pty(rec["argv"][2:], env())
        try:
            p.expect("FAKE CLAUDE")
            p.type("via the window\r")
            p.expect("you said: via the window")
            p.type("/exit\r")
            p.expect("Press Enter to close this window")
            assert p.exited() is None, "it waits"
            p.type("\r")
            assert p.wait() == 0
        finally:
            p.kill()
        status_is(tid, "ended")
        # A terminal that can't open a window: the command to paste, and why.
        (tmp / "terminal.jsonl.fail").write_text("")
        assert call("POST", f"/api/cm/tasks/{tid}/reopen")[0] == 200
        status_is(tid, "building")
        code, r = call("POST", f"/api/cm/tasks/{tid}/terminal")
        assert code == 200 and r["opened"] is False and "exited with" in r["why"] and f"attach {tid}" in r["command"], r
        (tmp / "terminal.jsonl.fail").unlink()

        # "Open manual sessions in my terminal": new manual sessions and take-overs open by themselves.
        code, r = call("POST", "/api/cm/settings", {"open_sessions_in_terminal": True})
        assert code == 200 and r["open_sessions_in_terminal"] is True and r["default"]["open_sessions_in_terminal"] is False, r
        assert call("POST", "/api/cm/settings", {"open_sessions_in_terminal": "yes"})[0] == 422
        auto = planned_and_approved("[m] Opens by itself", "manual")
        wait_for(lambda: any(auto in x["argv"] for x in opened()), "a terminal for the new session")
        # Journaled once the terminal program has started (it may have written its log first).
        wait_for(lambda: [e["data"] for e in journal(auto) if e["kind"] == "session.terminal_opened"], "the opened terminal journaled")
        assert [e["data"] for e in journal(auto) if e["kind"] == "session.terminal_opened"] == [{"terminal": str(fake), "auto": True}]
        took = planned_and_approved("[m][ask] Taken over", "assisted")
        status_is(took, "needs_you")
        assert call("POST", f"/api/cm/tasks/{took}/takeover")[0] == 200
        wait_for(lambda: any(took in x["argv"] for x in opened()), "a terminal for the take-over")
        for x in (tid, auto, took):
            call("POST", f"/api/cm/tasks/{x}/cancel", {})
        # It's kept across restarts; with no desktop, the journal says why nothing opened.
        stop(sy)
        sy = start()
        assert settings() is True
        nodesk = planned_and_approved("[m] No desktop now", "manual")
        wait_for(lambda: "session.terminal_not_opened" in kinds(nodesk), "said why")
        why = [e["data"] for e in journal(nodesk) if e["kind"] == "session.terminal_not_opened"][0]
        assert "no desktop" in why["why"] and f"attach {nodesk}" in why["command"], why
        assert call("POST", "/api/cm/settings", {"open_sessions_in_terminal": False})[1]["open_sessions_in_terminal"] is False
        call("POST", f"/api/cm/tasks/{nodesk}/cancel", {})

    @scenario
    def import_from_slot():
        global TOKEN, PROJECT
        nonlocal sy
        stop(sy)
        home = tmp / "home"
        home.mkdir()
        imported = tmp / "imported"
        e = {"HOME": str(home), "CROWMARK_LISTEN": f"127.0.0.1:{port}", "CROWMARK_DATA": str(tmp / "fresh-data"), "CROWMARK_PROJECTS": str(imported)}
        # A folder of the slot tool, as it leaves it: its sandbox.toml (a
        # relative secret), hooks, its own clone and its own sandbox.
        slot = tmp / "old tools" / "legacy slot"
        (slot / "workspace" / "slot-1").mkdir(parents=True)
        git("clone", "-q", str(host), str(slot / "workspace" / "slot-1" / "webapp"), cwd=tmp)
        (slot / "sandbox.toml").write_text(f'prefix = "Legacy"\nmemory = "6g"\n\n[[project]]\npath = "{host}"\n\n[[project.secrets]]\nhost = ".env.agents"\nslot = ".env"\n')
        (slot / ".env.agents").write_text("API_KEY=redacted\n")
        (slot / "hooks" / "post-clone").mkdir(parents=True)
        hook = slot / "hooks" / "post-clone" / "01-mark.sh"
        hook.write_text('#!/bin/sh\necho "crow $CROW_NUM of $CROW_PREFIX, slot vars too: $SLOT_NUM" > "$SLOT_ROOT/hooked"\ntouch ran-here\n')
        hook.chmod(0o755)
        boxes = json.loads((sbx_state / "sandboxes.json").read_text())
        boxes["legacy-1-1"] = {"status": "stopped", "workspace": str(slot / "workspace" / "slot-1")}
        (sbx_state / "sandboxes.json").write_text(json.dumps(boxes))

        def tree_hash(root):
            import hashlib
            h = hashlib.sha256()
            for d, dirs, files in sorted(os.walk(root)):
                dirs.sort()
                for n in sorted(dirs + files):
                    p = Path(d) / n
                    st = os.lstat(p)
                    h.update(f"{p.relative_to(root)}|{st.st_mode:o}|{st.st_mtime_ns}|".encode())
                    if p.is_symlink():
                        h.update(os.readlink(p).encode())
                    elif p.is_file():
                        h.update(p.read_bytes())
            return h.hexdigest()
        before = tree_hash(slot)

        # Run inside it, no crowmark.toml: it isn't used as it is, just pointed out.
        p = start(args=[], cwd=str(slot / "workspace" / "slot-1" / "webapp"), extra_env=e, log="slot.log")
        log = (tmp / "slot.log").read_text()
        assert "is a folder of the slot tool" in log and "crowmark serve --import" in log, log
        tok = subprocess.run([str(BIN), "token", "show"], env={**env(), **e}, capture_output=True, text=True, check=True).stdout.strip()
        code, st = call("GET", "/api/cm/state", token=tok)
        assert code == 200 and st["workspaces"] == [], st
        r = subprocess.run([str(BIN), "doctor"], env={**env(), **e}, cwd=slot, capture_output=True, text=True, timeout=60)
        assert f"crowmark add --import {slot}" in r.stdout, r.stdout
        stop(p)

        # serve --import: a project of Crowmark's own, crow 1, made like a new one.
        p = start(args=["--import", str(slot / "sandbox.toml")], cwd=str(home), extra_env=e, log="slot2.log")
        log = (tmp / "slot2.log").read_text()
        assert f"imported {slot / 'sandbox.toml'} as workspace \"legacy\"" in log, log
        root = imported / "legacy"
        cfg = (root / "crow.toml").read_text()
        assert cfg.startswith(f"# Imported from the slot folder {slot}") and f'host = "{slot / ".env.agents"}"' in cfg, cfg
        assert (root / "crow-1" / "webapp" / ".git").exists() and (root / "crow-1" / "webapp" / ".env").read_text() == "API_KEY=redacted\n"
        assert (root / "hooks" / "post-clone" / "01-mark.sh").exists(), "hooks copied"
        assert 'clone = ".env"' in cfg and "slot =" not in cfg, cfg
        assert (root / ".env.agents").read_text() == "API_KEY=redacted\n" and ((root / ".env.agents").stat().st_mode & 0o777) == 0o600, "the redacted values come along, private"
        assert (root / "hooked").read_text() == "crow 1 of legacy, slot vars too: 1\n" and (root / "ran-here").exists(), "hooks ran in the new project"
        boxes = json.loads((sbx_state / "sandboxes.json").read_text())
        assert boxes["crow-legacy-1-1"]["workspace"] == str(root / "crow-1") and boxes["crow-legacy-1-1"]["memory"] == "6g", boxes
        assert boxes["legacy-1-1"] == {"status": "stopped", "workspace": str(slot / "workspace" / "slot-1")}, "the slot tool's sandbox isn't touched"
        reg = json.loads((tmp / "fresh-data" / "workspaces.json").read_text())
        assert [(w["id"], w["crow"], w["imported_from"]) for w in reg] == [("legacy", 1, str(slot))], reg
        code, st = call("GET", "/api/cm/state", token=tok)
        assert [w["id"] for w in st["workspaces"]] == ["legacy"] and [a["sandbox"] for a in st["workspaces"][0]["agents"]] == ["crow-legacy-1-1"], st
        # A card plans in it.
        _, projects = call("GET", "/api/projects", token=tok)
        saved = (TOKEN, PROJECT)
        TOKEN, PROJECT = tok, [x for x in projects if x["name"] == "webapp"][0]["id"]
        try:
            t = status_is(card("[m] In the imported project"), "awaiting_approval")
            assert t["sandbox"] == "crow-legacy-1-1" and t["workspace"] == "legacy", t
            call("POST", f"/api/cm/tasks/{t['id']}/cancel", {})
        finally:
            TOKEN, PROJECT = saved
        # Importing it again is refused, from the API and the CLI.
        code, body = call("POST", "/api/cm/projects", {"import": str(slot)}, token=tok)
        assert code == 409 and "already imported, as workspace \"legacy\"" in body["detail"], body
        r = subprocess.run([str(BIN), "add", "--import", str(slot)], env={**env(), **e}, capture_output=True, text=True, timeout=60)
        assert r.returncode != 0 and "already imported, as workspace legacy" in r.stderr, r.stderr
        # Another slot folder whose project folder is taken: refused.
        other = tmp / "old tools" / "taken"
        other.mkdir(parents=True)
        (other / "sandbox.toml").write_text(f'prefix = "taken"\n[[project]]\npath = "{host}"\n')
        (imported / "taken").mkdir()
        code, body = call("POST", "/api/cm/projects", {"import": str(other)}, token=tok)
        assert code == 409 and "already exists" in body["detail"], body
        assert (imported / "taken").is_dir() and not any((imported / "taken").iterdir()), "a folder Crowmark didn't make isn't touched"

        cli = lambda *a: subprocess.run([str(BIN), *a], env={**env(), **e}, capture_output=True, text=True, timeout=120)
        boxes_now = lambda: json.loads((sbx_state / "sandboxes.json").read_text())
        gone = tmp / "host" / "superhealth"  # moved or deleted
        notgit = tmp / "host" / "not-a-repo"
        notgit.mkdir(parents=True)
        (notgit / "README").write_text("not a repo\n")
        # One project that clones, one path that doesn't exist, one that isn't a
        # git repo, and a secret file that's missing: imported without the two,
        # and said (why, and how to add them later); the secret is a warning.
        mixed = tmp / "old tools" / "mixed"
        mixed.mkdir(parents=True)
        (mixed / "sandbox.toml").write_text(f'prefix = "mixed"\n\n[[project]]\npath = "{host}"\n\n[[project.secrets]]\nhost = "missing.env"\nslot = ".env"\n\n'
                                            f'[[project]]\npath = "{gone}"\n\n[[project]]\npath = "{notgit}"\n')
        slots_before = {d: tree_hash(d) for d in (slot, mixed)}
        r = cli("add", "--import", str(mixed))
        assert r.returncode == 0, (r.stdout, r.stderr)
        out = r.stdout
        assert "added workspace mixed" in out, out
        assert "skipped 2 project(s) that can't be cloned" in out, out
        assert f"· superhealth: {gone} doesn't exist" in out and f"· not-a-repo: {notgit} isn't a git repository" in out, out
        assert out.count("crowmark add <repo> --to mixed") == 2 and f"fix its path in {mixed / 'sandbox.toml'}" in out, out
        assert f"warning: webapp: secret file missing, skipped: {mixed / 'missing.env'}" in out, out
        mroot = imported / "mixed"
        mcfg = (mroot / "crow.toml").read_text()
        projects_in = [l for l in mcfg.splitlines() if l.startswith("path = ")]
        assert projects_in == [f'path = "{host}"'], mcfg
        assert mcfg.startswith(f"# Imported from the slot folder {mixed}") and "#   superhealth: " in mcfg and "#   not-a-repo: " in mcfg, mcfg
        assert (mroot / "crow-1" / "webapp" / ".git").exists() and not (mroot / "crow-1" / "webapp" / ".env").exists()
        assert "crow-mixed-1-1" in boxes_now()
        ws = [w for w in call("GET", "/api/cm/projects", token=tok)[1]["workspaces"] if w["id"] == "mixed"][0]
        assert [x["name"] for x in ws["projects"]] == ["webapp"], ws

        # Only broken projects: refused with the whole list, nothing made.
        broken = tmp / "old tools" / "broken"
        broken.mkdir(parents=True)
        (broken / "sandbox.toml").write_text(f'prefix = "broken"\n[[project]]\npath = "{gone}"\n[[project]]\npath = "{notgit}"\n')
        slots_before[broken] = tree_hash(broken)
        code, body = call("POST", "/api/cm/projects", {"import": str(broken)}, token=tok)
        assert code == 422 and body["detail"].startswith("nothing imported: none of the 2 project(s)"), body
        assert "superhealth" in body["detail"] and "not-a-repo" in body["detail"] and f"Fix the path(s) in {broken / 'sandbox.toml'}" in body["detail"], body
        r = cli("add", "--import", str(broken))
        assert r.returncode != 0 and "superhealth" in r.stderr and "not-a-repo" in r.stderr, r.stderr
        assert not (imported / "broken").exists() and "crow-broken-1-1" not in boxes_now(), "nothing made"

        # sbx updated, its daemon not restarted: said plainly, nothing left
        # behind, and the import works once the daemon is restarted.
        retry = tmp / "old tools" / "retry"
        retry.mkdir(parents=True)
        (retry / "sandbox.toml").write_text(f'prefix = "retry"\n[[project]]\npath = "{host}"\n')
        slots_before[retry] = tree_hash(retry)
        restart = "sbx was updated and its daemon needs a restart (client v0.57.0, daemon v0.47.0). Run `sbx daemon restart` in a terminal"
        (sbx_state / "daemon_outdated").write_text("")
        try:
            r = cli("add", "--import", str(retry))
            assert r.returncode != 0 and restart in r.stderr and "stops every running sandbox" in r.stderr, r.stderr
            assert not (imported / "retry").exists(), "a failed import leaves nothing behind"
            d = cli("doctor")
            assert "✗ sbx daemon is the same version as sbx" in d.stdout and restart in d.stdout, d.stdout
            code, body = call("POST", "/api/cm/workspaces/mixed/stop", token=tok)
            assert code == 409 and restart in body["detail"], body
            st = call("GET", "/api/cm/state", token=tok)[1]
            assert [w["held"] for w in st["workspaces"] if w["id"] == "mixed"] == [False], "a stop that didn't happen doesn't hold the workspace"
        finally:
            (sbx_state / "daemon_outdated").unlink()
        assert "✗ sbx daemon" not in cli("doctor").stdout
        # What an earlier, unfinished import (killed halfway, or an older
        # Crowmark) left: its folder and sandbox. The retry clears them.
        left = imported / "retry"
        (left / "crow-1" / "webapp").mkdir(parents=True)
        (left / "crow.toml").write_text(f"# Imported from the slot folder {retry.resolve()} (Crowmark only read it).\nprefix = \"retry\"\n[[project]]\npath = \"{host}\"\n")
        b = boxes_now()
        b["crow-retry-1-1"] = {"status": "running", "workspace": str(left / "crow-1"), "memory": "4g"}
        (sbx_state / "sandboxes.json").write_text(json.dumps(b))
        r = cli("add", "--import", str(retry))
        assert r.returncode == 0 and "added workspace retry" in r.stdout, (r.stdout, r.stderr)
        assert "removed sandbox crow-retry-1-1" in r.stdout and "an earlier, unfinished import" in r.stdout, r.stdout
        assert (left / "crow-1" / "webapp" / ".git").exists() and "crow-retry-1-1" in boxes_now()
        for d, h in slots_before.items():
            assert tree_hash(d) == h, f"{d} is exactly as it was"
        stop(p)
        # Restarts reuse it; --import again just says so.
        p = start(args=["--import", str(slot)], cwd=str(home), extra_env=e, log="slot3.log")
        assert "is already imported, as workspace \"legacy\"" in (tmp / "slot3.log").read_text()
        _, projects2 = call("GET", "/api/projects", token=tok)
        assert [x["name"] for x in projects2].count("webapp") == 1, "restarts reuse the mapping"
        stop(p)
        bad = subprocess.run([str(BIN), "serve", "--import", str(tmp / "nope")], env={**env(), **e}, capture_output=True, text=True, timeout=20)
        assert bad.returncode != 0 and "nope" in bad.stderr, bad.stderr
        assert tree_hash(slot) == before, "the slot folder is exactly as it was"
        sy = start()

    stop(sy)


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
        print("logs kept in", tmp)
        sys.exit(1)
    shutil.rmtree(tmp, ignore_errors=True)
