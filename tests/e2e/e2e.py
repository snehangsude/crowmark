#!/usr/bin/env python3
"""End-to-end, dispatcher: the real crowmark binary (board and sandbox code
built in, sessions in its own terminal) + a fake `sbx` and fake `claude` (tests/e2e/fakebin).

    python3 tests/e2e/e2e.py            # from the crowmark folder (builds first)

Starts the server on a free loopback port with throwaway data, runs every
scenario, and stops it. Exit code 0 = all passed.
"""
from __future__ import annotations

import json
import os
import secrets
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

tmp = Path(tempfile.mkdtemp(prefix="sy-e2e-"))
procs: list[subprocess.Popen] = []


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def call(base, method, path, token=None, body=None, actor=None):
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(base + path, data=data, method=method)
    if data is not None:
        req.add_header("Content-Type", "application/json")
    if token:
        req.add_header("Authorization", f"Bearer {token}")
    if actor:
        req.add_header("X-Crowmark-Actor", actor)
    try:
        with urllib.request.urlopen(req, timeout=10) as r:
            raw = r.read()
            return r.status, (json.loads(raw) if raw else None)
    except urllib.error.HTTPError as e:
        raw = e.read()
        try:
            return e.code, json.loads(raw)
        except ValueError:
            return e.code, raw.decode()


def wait_for(pred, what, timeout=20.0):
    end = time.time() + timeout
    last = None
    while time.time() < end:
        last = pred()
        if last:
            return last
        time.sleep(0.1)
    raise AssertionError(f"timed out waiting for {what} (last: {last!r})")


# ── setup ───────────────────────────────────────────────────────────────

sy_port = free_port()
SY_URL = f"http://127.0.0.1:{sy_port}"

proj_root = tmp / "proj-root"            # a Crowmark project folder
host = tmp / "host" / "webapp"           # the real repo
repo = proj_root / "crow-1" / "webapp"   # crow 1's clone of it
sbx_state = tmp / "sbx-state"
host.mkdir(parents=True)
git = lambda *a, cwd=repo: subprocess.run(["git", *a], cwd=cwd, check=True, capture_output=True, text=True).stdout.strip()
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
# Crow 1's sandbox, as `crowmark add` would have left it.
sbx_state.mkdir()
(sbx_state / "sandboxes.json").write_text(json.dumps({"crow-e2e-1-1": {"status": "running", "workspace": str(repo.parent)}}))


# A second project folder whose clone was never made: planning there is blocked.
broken_root = tmp / "broken-root"
(broken_root / "crow-1").mkdir(parents=True)
(broken_root / "crow.toml").write_text(f'prefix = "broken"\n\n[[project]]\npath = "{host}"\nname = "elsewhere"\n')


def write_config(max_sessions: int):
    (tmp / "crowmark.toml").write_text(f"""
listen = "127.0.0.1:{sy_port}"
data_dir = "{tmp / 'sy-data'}"
poll_ms = 200
[master]
watch_minutes = 0
[[workspace]]
id = "personal-builds"
root = "{proj_root}"
crow = 1
mode_cap = "assisted"
memory = {{ max_sessions = {max_sessions} }}
[[workspace]]
id = "broken"
root = "{broken_root}"
""")


def _up(port):
    with socket.socket() as s:
        return s.connect_ex(("127.0.0.1", port)) == 0


def start_sy():
    # No desktop: nothing may open real terminal windows here.
    env = {k: v for k, v in os.environ.items() if not k.startswith("CROWMARK_") and k not in ("DISPLAY", "WAYLAND_DISPLAY", "TERMINAL", "DBUS_SESSION_BUS_ADDRESS")}
    env.update(FAKE_SBX_STATE=str(sbx_state), CROWMARK_SKIP_KVM_CHECK="1", NO_COLOR="1",
               PATH=f"{HERE / 'fakebin'}:{os.environ['PATH']}")
    p = subprocess.Popen([str(BIN), "serve", "--config", str(tmp / "crowmark.toml")],
                         env=env, stdout=open(tmp / "sy.log", "a"), stderr=subprocess.STDOUT)
    procs.append(p)
    wait_for(lambda: _up(sy_port), "crowmark")
    return p


def stop(p):
    p.send_signal(signal.SIGINT)
    try:
        p.wait(10)
    except subprocess.TimeoutExpired:
        p.kill()


# ── helpers ─────────────────────────────────────────────────────────────

def P(method, path, body=None, token=None, actor=None):
    """The board API (same server)."""
    return call(SY_URL, method, path, token or SY_ADMIN, body, actor)


def S(method, path, body=None, token=None):
    return call(SY_URL, method, path, token or SY_ADMIN, body)


def new_card(title, project):
    code, t = P("POST", "/api/tasks", {"title": title, "body": "details for " + title, "project_id": project})
    assert code in (200, 201), (code, t)
    return t["id"]


def to_todo(tid):
    code, body = P("PUT", f"/api/tasks/{tid}", {"column": "todo"})
    assert code == 200, (code, body)


def task(tid):
    code, t = S("GET", f"/api/cm/tasks/{tid}")
    assert code == 200, (code, t)
    return t


def status_is(tid, *want):
    def check():
        code, t = S("GET", f"/api/cm/tasks/{tid}")
        return t if code == 200 and t["status"] in want else None
    return wait_for(check, f"{tid} → {want}")


def approve_body(t, **over):
    b = dict(t["proposal"]["binding"])
    for k in ("task_id",):
        b.pop(k)
    b.update(over)
    return b


def journal(tid):
    _, f = S("GET", "/api/cm/feed?since=0&limit=1000")
    return [e for e in f["entries"] if e.get("task_id") == tid]


def claude_config():
    """Claude Code's user config in crow 1's sandbox (the fake sbx's HOME for it)."""
    f = sbx_state / "home-crow-e2e-1-1" / ".claude.json"
    return json.loads(f.read_text()) if f.exists() else {}


def trust_dialogs():
    f = sbx_state / "trust_dialogs.log"
    return f.read_text().splitlines() if f.exists() else []


def assert_trusted(tree):
    """The card's worktree and its clone are trusted, as Claude Code records it."""
    projects = claude_config().get("projects", {})
    for d in (repo.parent / "trees" / tree, repo):
        assert projects.get(os.path.realpath(d), {}).get("hasTrustDialogAccepted") is True, (d, projects)


def journal_kinds(tid):
    _, f = S("GET", "/api/cm/feed?since=0&limit=1000")
    return [e["kind"] for e in f["entries"] if e.get("task_id") == tid]


# ── scenarios ───────────────────────────────────────────────────────────

results = []


def scenario(fn):
    try:
        fn()
        results.append((fn.__name__, None))
        print(f"  PASS  {fn.__name__}")
    except Exception as e:  # noqa: BLE001
        results.append((fn.__name__, e))
        print(f"  FAIL  {fn.__name__}: {e}")
        traceback.print_exc()


def main():
    global SY_ADMIN, PROJECT
    # Always test the current code: `cargo test` doesn't rebuild the binary.
    subprocess.run(["cargo", "build", "-q"], cwd=SY, check=True)
    write_config(max_sessions=5)
    env_cfg = ["--config", str(tmp / "crowmark.toml")]
    SY_ADMIN = subprocess.run([str(BIN), "token", "show", *env_cfg], capture_output=True, text=True, check=True).stdout.strip()
    assert len(SY_ADMIN) == 64
    assert oct((tmp / "sy-data" / "admin.token").stat().st_mode & 0o777) == "0o600"
    # Every crow.toml project gets a board project of the same name.
    sy = start_sy()
    _, projects = P("GET", "/api/projects")
    by_name = {p["name"]: p["id"] for p in projects}
    assert set(by_name) == {"webapp", "elsewhere"}, by_name
    PROJECT, OTHER = by_name["webapp"], by_name["elsewhere"]
    ids = {}

    @scenario
    def auth_is_admin_only():
        assert call(SY_URL, "GET", "/api/health")[0] == 200
        assert call(SY_URL, "GET", "/api/cm/state")[0] == 401
        assert call(SY_URL, "GET", "/api/cm/state", "nope")[0] == 401
        assert call(SY_URL, "GET", "/api/cm/state", SY_ADMIN[:-1] + ("0" if SY_ADMIN[-1] != "0" else "1"))[0] == 401
        assert call(SY_URL, "GET", "/api/tasks")[0] == 401
        assert S("GET", "/api/cm/state")[0] == 200
        # There are no agent or master tokens any more.
        r = subprocess.run([str(BIN), "token", "show", "master", "--config", str(tmp / "crowmark.toml")], capture_output=True, text=True)
        assert r.returncode != 0
        assert S("GET", "/api/cm/runs/x/self")[0] == 404 and S("POST", "/api/cm/runs/x/report", {"text": "x"})[0] in (404, 405)

    @scenario
    def fake_claude_asks_to_trust_new_folders():
        """The check below (no trust dialog in sessions) means something: the fake
        claude asks, as Claude Code does, in a worktree nobody trusted."""
        base = tmp / "trust-check"
        clone, wt, home, st = base / "crow" / "slot", base / "crow" / "trees" / "cm-x", base / "home", base / "state"
        for d in (home, st):
            d.mkdir(parents=True)
        git("clone", "-q", str(host), str(clone), cwd=tmp)
        git("worktree", "add", "-q", "-b", "cm-x", str(wt), cwd=clone)

        def run(keys):
            import pty, select
            pid, fd = pty.fork()
            if pid == 0:
                os.chdir(wt)
                os.execve(sys.executable, [sys.executable, str(HERE / "fakebin" / "claude")],
                          {"HOME": str(home), "FAKE_SBX_STATE": str(st), "PATH": os.environ["PATH"]})
            out, sent, end = b"", False, time.time() + 15
            while time.time() < end:
                if not sent and b"esc to cancel" in out:
                    os.write(fd, keys); sent = True
                if select.select([fd], [], [], 0.1)[0]:
                    try:
                        d = os.read(fd, 4096)
                    except OSError:
                        break
                    if not d:
                        break
                    out += d
                    if b"FAKE CLAUDE" in out:
                        break
            for _ in range(20 if b"FAKE CLAUDE" not in out else 0):
                done, status = os.waitpid(pid, os.WNOHANG)
                if done:
                    break
                time.sleep(0.1)
            else:
                done = 0
            if not done:  # still running: it went on (FAKE CLAUDE), or it's stuck
                os.kill(pid, signal.SIGKILL)
                status = os.waitpid(pid, 0)[1]
            os.close(fd)
            return out.decode(errors="replace"), status
        out, status = run(b"i trust it\r")
        assert "Trust this repository?" in out and f"Opened from {os.path.realpath(wt)}" in out, out
        assert os.waitstatus_to_exitcode(status) == 1, "text + Enter picks the default, No, exit"
        out, _ = run(b"\x1b[B\r")
        assert "FAKE CLAUDE" in out, out
        projects = json.loads((home / ".claude.json").read_text())["projects"]
        assert projects == {os.path.realpath(clone): {"hasTrustDialogAccepted": True}}, projects
        assert len((st / "trust_dialogs.log").read_text().splitlines()) == 2

    @scenario
    def todo_card_is_planned_then_approved():
        tid = ids["main"] = new_card("Fix login redirect", PROJECT)
        time.sleep(0.6)
        assert task_absent(tid), "a card in backlog must not be picked up"
        to_todo(tid)
        t = status_is(tid, "awaiting_approval")
        assert t["plan"]["title"] == "Fix login redirect"
        assert t["plan"]["checks"] == ["pytest -q"]
        assert t["tree"].startswith("cm-") and t["base_sha"] == git("rev-parse", "main")
        run = t["runs"][-1]
        init = json.loads((proj_root / "runs" / run / "transcript.jsonl").read_text().splitlines()[0])
        args = init["args"]
        assert init["cwd"] == str(proj_root / "crow-1" / "trees" / t["tree"]), "runs inside the task's worktree"
        assert args[:4] == ["-p", "--output-format", "stream-json", "--verbose"], args
        assert args[args.index("--tools") + 1] == "Read,Grep,Glob", "planning is read-only"
        assert args[args.index("--model") + 1] == "claude-opus-5-5"
        prompt = (proj_root / "runs" / run / "prompt.md").read_text()
        assert "Fix login redirect" in prompt and "details for Fix login redirect" in prompt
        code, tr = S("GET", f"/api/cm/runs/{run}/transcript")
        assert code == 200 and [l["type"] for l in tr["lines"]] == ["system", "result"], tr
        assert P("GET", f"/api/tasks/{tid}")[1]["column"] == "todo", "card stays in todo until approved"

        prop = t["proposal"]
        assert prop["binding"]["mode"] == "assisted", "the default mode is offered"
        assert prop["mode_cap"] == "assisted"
        auto = [m for m in prop["modes"] if m["requested"] == "auto"][0]
        assert auto["effective"] == "assisted" and "allows up to assisted" in auto["why"][0]
        assert auto["available"] is False
        assert [m["available"] for m in prop["modes"]] == [True, True, False]
        code, body = S("POST", f"/api/cm/tasks/{tid}/approve", approve_body(t, mode="yolo"))
        assert code in (409, 422), body

        code, body = S("POST", f"/api/cm/tasks/{tid}/approve", approve_body(t, plan_hash="0" * 64))
        assert code == 409 and body["info"]["mismatched"] == ["plan_hash"], body
        code, body = S("POST", f"/api/cm/tasks/{tid}/approve", approve_body(t, mode="auto"))
        assert code == 409 and body["info"]["effective"] == "assisted", body
        code, body = S("POST", f"/api/cm/tasks/{tid}/approve", approve_body(t, budget={"turns": 0, "minutes": 1, "dollars": 1}))
        assert code == 422, body
        code, body = S("POST", f"/api/cm/tasks/{tid}/approve", approve_body(t, models={**prop["binding"]["models"], "build": "gpt-5"}))
        assert code == 422 and "models.build" in body["detail"], body
        assert task(tid)["status"] == "awaiting_approval", "failed approvals change nothing"

        code, body = S("POST", f"/api/cm/tasks/{tid}/approve", approve_body(t, mode="manual"))
        assert code == 200, body
        assert len(body["digest"]) == 64 and body["binding"]["base_sha"] == t["base_sha"]
        t = task(tid)
        assert t["status"] in ("approved", "building") and t["approval_digest"] == body["digest"]
        card = wait_for(lambda: (c := P("GET", f"/api/tasks/{tid}")[1])["column"] == "in_progress" and c, "card → in_progress")
        _, ev = P("GET", "/api/events?since=0")
        last = [e for e in ev["events"] if e["task_id"] == tid][-1]
        assert last["kind"] == "moved" and last["to"] == "in_progress" and last["actor"] == "crowmark", last
        time.sleep(0.6)
        assert task(tid)["status"] == "building", "our own move must not re-trigger anything"
        assert S("POST", f"/api/cm/tasks/{tid}/approve", approve_body(t, mode="manual"))[0] == 409, "can't approve twice"

    @scenario
    def manual_session_end_to_end():
        tid = ids["main"]
        t = status_is(tid, "building")
        assert "attach" not in t, "no tmux to attach to: the session lives in Crowmark"
        assert session_procs(t["tree"]), "the session's process runs"
        wait_for(lambda: "FAKE CLAUDE" in screen(tid)["text"], "session up")
        # Crowmark trusted its worktree first: no "Trust this …?" dialog.
        assert trust_dialogs() == [] and "Trust this " not in screen(tid)["text"], trust_dialogs()
        assert_trusted(t["tree"])
        trusted = [e for e in journal(tid) if e["kind"] == "session.trusted"]
        assert len(trusted) == 1 and len(trusted[0]["data"]["folders"]) == 2, trusted
        start = json.loads((sbx_state / "starts.log").read_text().splitlines()[-1])
        claude = start["claude"]
        assert start["tree"] == t["tree"]
        # The planning conversation, by id, forked into an interactive one the card now holds.
        t = task(tid)
        assert claude[:8] == ["--resume", f"sess-{t['runs'][-1]}", "--fork-session", "--session-id", t["session_id"], "--model", "claude-sonnet-5-5", "--settings"], claude
        settings = claude[8]
        rules = json.loads(settings)["permissions"]
        assert claude[9:11] == ["--disallowedTools", "Bash(git push:*)"] and "Bash(terraform:*)" in rules["ask"] and "Bash(terraform a*)" in rules["deny"], claude
        held = t["session_id"]
        assert claude[-1].startswith("Your plan was approved") and "pytest -q" in claude[-1], claude[-1]
        code, st = S("GET", "/api/cm/state")
        assert st["workspaces"][0]["running"] >= 1, "a live session counts against admission"

        assert S("POST", f"/api/cm/tasks/{tid}/send", {"text": "hello there"})[0] == 200
        wait_for(lambda: "you said: hello there" in screen(tid)["text"], "echo")
        assert S("POST", f"/api/cm/tasks/{tid}/send", {"text": "line one\nline two"})[0] == 200
        wait_for(lambda: "you said: line two" in screen(tid)["text"], "multi-line paste")
        assert "you said: line one" in screen(tid)["text"]
        assert S("POST", f"/api/cm/tasks/{tid}/send", {"text": "bad\u001b[2J"})[0] == 422
        assert S("POST", f"/api/cm/tasks/{tid}/send", {"text": "   "})[0] == 422
        assert S("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done"})[0] == 409, "still running"
        assert S("POST", f"/api/cm/tasks/{tid}/reopen")[0] == 409
        inputs = [e for e in S("GET", "/api/cm/feed?since=0&limit=1000")[1]["entries"] if e["kind"] == "build.input" and e["task_id"] == tid]
        assert [e["data"]["text"] for e in inputs] == ["hello there", "line one\nline two"] and inputs[0]["actor"] == "you"

        assert S("POST", f"/api/cm/tasks/{tid}/send", {"text": "/exit"})[0] == 200
        t = status_is(tid, "ended")
        assert t["exit_status"] == 0 and t["note"] == "the session exited"
        sc = screen(tid)
        assert sc["alive"] is False and "you said: hello there" in sc["text"], "last screen kept after exit"
        assert S("POST", f"/api/cm/tasks/{tid}/send", {"text": "x"})[0] == 409

        # As if the sandbox's Claude Code config had been reset since: its other
        # settings are kept, the trust is put back, no dialog on Reopen.
        cfg_file = sbx_state / "home-crow-e2e-1-1" / ".claude.json"
        cfg_file.write_text(json.dumps({"numStartups": 42, "projects": {"/elsewhere": {"allowedTools": ["Read"]}}}))
        assert S("POST", f"/api/cm/tasks/{tid}/reopen")[0] == 200
        t = status_is(tid, "building")
        assert t["build_sessions"] == 2
        wait_for(lambda: "FAKE CLAUDE" in screen(tid)["text"], "reopened")
        assert trust_dialogs() == [], trust_dialogs()
        assert_trusted(t["tree"])
        cfg = claude_config()
        assert cfg["numStartups"] == 42 and cfg["projects"]["/elsewhere"] == {"allowedTools": ["Read"]}, cfg
        claude = json.loads((sbx_state / "starts.log").read_text().splitlines()[-1])["claude"]
        assert claude == ["--resume", held, "--model", "claude-sonnet-5-5", "--settings", settings, "--disallowedTools", "Bash(git push:*)"], claude
        wait_for(lambda: "resumed conversation " + held in screen(tid)["text"], "reopen resumed the card's conversation")
        # The session's process dying is noticed too.
        subprocess.run(["pkill", "-KILL", "-f", f"trees/{t['tree']}"], capture_output=True)
        t = status_is(tid, "ended")
        # (Within seconds of starting, so the card shows its last line.)
        assert t["note"].startswith(("the session exited", "Claude exited: ")) and t["exit_status"] != 0, t["note"]
        assert S("POST", f"/api/cm/tasks/{tid}/reopen")[0] == 200
        status_is(tid, "building")
        wait_for(lambda: "FAKE CLAUDE" in screen(tid)["text"], "reopened again")
        assert S("POST", f"/api/cm/tasks/{tid}/send", {"text": "/fail"})[0] == 200
        t = status_is(tid, "ended")
        assert t["exit_status"] == 3 and "status 3" in t["note"]
        assert S("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "maybe"})[0] == 422
        assert S("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done", "note": "shipped"})[0] == 200
        t = task(tid)
        assert t["status"] == "done" and t["note"] == "shipped"
        assert wait_for(lambda: P("GET", f"/api/tasks/{tid}")[1]["column"] == "done", "card → done")
        wait_for(lambda: not session_procs(t["tree"]), "session process gone")
        # Done: the worktree goes, the branch stays.
        assert not (proj_root / "crow-1" / "trees" / t["tree"]).exists()
        assert git("branch", "--list", t["tree"]) != ""
        assert "tree.removed" in journal_kinds(tid)

    @scenario
    def reject_replans_with_feedback():
        tid = new_card("Add dark mode", PROJECT)
        to_todo(tid)
        t = status_is(tid, "awaiting_approval")
        first_hash, first_tree = t["plan"]["hash"], t["tree"]
        assert S("POST", f"/api/cm/tasks/{tid}/reject", {"feedback": "  "})[0] == 422
        assert S("POST", f"/api/cm/tasks/{tid}/reject", {"feedback": "only the settings page"})[0] == 200
        t = wait_for(lambda: (x := task(tid))["status"] == "awaiting_approval" and len(x["runs"]) == 2 and x, "replan")
        assert t["plan"]["hash"] != first_hash and t["tree"] == first_tree, "same worktree, new plan"
        prompt = (proj_root / "runs" / t["runs"][-1] / "prompt.md").read_text()
        assert "only the settings page" in prompt
        ids["rejected"] = tid

    @scenario
    def missing_clone_is_blocked():
        tid = new_card("Something elsewhere", OTHER)
        to_todo(tid)
        t = status_is(tid, "blocked")
        assert "no clone" in t["note"], t["note"]
        assert "run.started" not in journal_kinds(tid), "nothing ran"
        assert S("POST", f"/api/cm/tasks/{tid}/retry")[0] == 200
        status_is(tid, "blocked")

    @scenario
    def terraform_forces_manual():
        tid = new_card("[tf] Resize the bucket", PROJECT)
        to_todo(tid)
        t = status_is(tid, "awaiting_approval")
        assert t["proposal"]["terraform"] is True
        assert all(m["effective"] == "manual" for m in t["proposal"]["modes"])
        assert t["proposal"]["binding"]["mode"] == "manual"
        code, body = S("POST", f"/api/cm/tasks/{tid}/approve", approve_body(t, mode="assisted"))
        assert code == 409 and "terraform" in " ".join(body["info"]["why"]), body
        assert S("POST", f"/api/cm/tasks/{tid}/approve", approve_body(t, mode="manual"))[0] == 200
        t = status_is(tid, "building")
        wait_for(lambda: session_procs(t["tree"]), "session running")
        # Cancelling a live build stops the session and returns the card.
        assert S("POST", f"/api/cm/tasks/{tid}/cancel")[0] == 200
        assert task(tid)["status"] == "cancelled"
        wait_for(lambda: not session_procs(t["tree"]), "session stopped")
        assert P("GET", f"/api/tasks/{tid}")[1]["column"] == "backlog"

    @scenario
    def stopping_a_session_stops_claude_in_the_sandbox():
        # Claude ignores Ctrl+C and outlives the local `sbx exec`: only the
        # pid it recorded inside the sandbox can stop it.
        tid = new_card("[stubborn] Tidy the docs", PROJECT)
        to_todo(tid)
        t = status_is(tid, "awaiting_approval")
        assert S("POST", f"/api/cm/tasks/{tid}/approve", approve_body(t, mode="manual"))[0] == 200
        t = status_is(tid, "building")
        pidfile = sbx_state / f"stubborn-{t['tree']}.pid"
        wait_for(lambda: pidfile.exists() and pidfile.read_text().strip(), "stubborn claude up")
        pid = int(pidfile.read_text())
        start = [e for e in journal(tid) if e["kind"] == "build.started"][-1]
        run = start["data"]["session_run"]
        assert run.startswith("session-") and f"echo $$ > /tmp/crowmark-run-{run}.pid" in " ".join(json.loads(l)[-1] for l in (sbx_state / "calls.jsonl").read_text().splitlines() if json.loads(l)[:2] == ["exec", "-it"]), "the session records its pid"
        assert S("POST", f"/api/cm/tasks/{tid}/cancel")[0] == 200
        wait_for(lambda: not session_procs(t["tree"]), "local sbx exec stopped")
        wait_for(lambda: not pid_alive(pid), "claude stopped inside the sandbox")

    @scenario
    def bad_plan_fails_and_retry_works():
        tid = new_card("[bad] Vague request", PROJECT)
        to_todo(tid)
        t = status_is(tid, "failed")
        assert "isn't a valid plan" in t["note"], t["note"]
        tid2 = new_card("[fail] Overloaded", PROJECT)
        to_todo(tid2)
        t2 = status_is(tid2, "failed")
        assert "exited 1" in t2["note"] and "overloaded" in t2["note"], t2["note"]
        assert S("POST", f"/api/cm/tasks/{tid}/retry")[0] == 200
        t = wait_for(lambda: (x := task(tid))["status"] == "failed" and len(x["runs"]) == 2 and x, "retried run")

    @scenario
    def moving_card_out_of_todo_cancels_and_interrupts():
        tid = new_card("[slow] Big refactor", PROJECT)
        to_todo(tid)
        t = status_is(tid, "planning")
        run = wait_for(lambda: task(tid)["current_run"], "run id")
        wait_for(lambda: (sbx_state / f"hanging-{run}").exists(), "run going in the sandbox", 60)
        P("PUT", f"/api/tasks/{tid}", {"column": "backlog"})
        t = status_is(tid, "cancelled")
        assert t["note"] == "card moved out of todo on the board"
        wait_for(lambda: (sbx_state / f"interrupted-{run}").exists(), "claude stopped inside the sandbox")
        assert "run.killed" in journal_kinds(tid)
        time.sleep(0.5)
        assert task(tid)["status"] == "cancelled", "the interrupted run's result is ignored"

    @scenario
    def pause_holds_the_queue():
        assert S("POST", "/api/cm/dispatch/pause")[0] == 200
        tid = new_card("Queued while paused", PROJECT)
        to_todo(tid)
        status_is(tid, "queued")
        time.sleep(0.6)
        t = task(tid)
        assert t["status"] == "queued" and t["waiting"] == "paused: no new cards start", t
        assert S("POST", f"/api/cm/tasks/{tid}/cancel", {"reason": "not now"})[0] == 200
        t = task(tid)
        assert t["status"] == "cancelled" and t["note"] == "not now"
        assert wait_for(lambda: P("GET", f"/api/tasks/{tid}")[1]["column"] == "backlog", "card → backlog")
        assert S("POST", "/api/cm/dispatch/resume")[0] == 200

    @scenario
    def worktree_drift_voids_approval():
        tid = new_card("Drifting", PROJECT)
        to_todo(tid)
        t = status_is(tid, "awaiting_approval")
        wt = proj_root / "crow-1" / "trees" / t["tree"]
        (wt / "x.txt").write_text("x")
        git("add", "x.txt", cwd=wt)
        git("commit", "-qm", "drift", cwd=wt)
        code, body = S("POST", f"/api/cm/tasks/{tid}/approve", approve_body(t))
        assert code == 409 and "moved" in body["detail"], body

    @scenario
    def admission_limits_sessions():
        nonlocal sy
        stop(sy)
        write_config(max_sessions=1)
        sy = start_sy()
        a, b = new_card("[slow] First", PROJECT), new_card("Second", PROJECT)
        to_todo(a)
        status_is(a, "planning")
        to_todo(b)
        tb = status_is(b, "queued")
        time.sleep(0.6)
        tb = task(b)
        assert tb["status"] == "queued" and "1 of 1 sessions" in tb["waiting"], tb
        _, st = S("GET", "/api/cm/state")
        ws = st["workspaces"][0]
        assert ws["running"] == 1 and ws["max_sessions"] == 1 and ws["agents"][0]["sandbox"] == "crow-e2e-1-1"
        S("POST", f"/api/cm/tasks/{a}/cancel")
        status_is(b, "awaiting_approval")
        ids["b"] = b

    @scenario
    def restart_keeps_state_and_does_not_requeue():
        nonlocal sy
        b = ids["b"]
        assert S("POST", f"/api/cm/tasks/{b}/approve", approve_body(task(b), mode="manual"))[0] == 200
        status_is(b, "building")
        wait_for(lambda: "FAKE CLAUDE" in S("GET", f"/api/cm/tasks/{b}/screen")[1]["text"], "session up")
        assert S("POST", f"/api/cm/tasks/{b}/send", {"text": "before restart"})[0] == 200
        wait_for(lambda: "you said: before restart" in S("GET", f"/api/cm/tasks/{b}/screen")[1]["text"], "echo")
        before = S("GET", "/api/cm/feed?since=0&limit=1000")[1]["entries"]
        stop(sy)
        sy = start_sy()
        time.sleep(1.0)
        after = S("GET", "/api/cm/feed?since=0&limit=1000")[1]["entries"]
        # The session ended with Crowmark (Claude Code was told to quit, so it saved
        # its session); the card says so, and nothing else changed.
        t = status_is(b, "ended")
        assert "Crowmark restarted" in t["note"], t["note"]
        after = S("GET", "/api/cm/feed?since=0&limit=1000")[1]["entries"]
        assert after[:len(before)] == before and [e["kind"] for e in after[len(before):]] == ["build.ended"], after[len(before):]
        assert task(ids["main"])["status"] == "done"
        assert not session_procs(t["tree"]), "no session left running"
        lines = (tmp / "sy-data" / "journal.jsonl").read_text().splitlines()
        assert all(json.loads(l)["seq"] == i + 1 for i, l in enumerate(lines))
        # Reopen continues it; exiting it, then dragging the card to done on the board, finishes it.
        assert S("POST", f"/api/cm/tasks/{b}/reopen")[0] == 200
        status_is(b, "building")
        wait_for(lambda: "FAKE CLAUDE" in S("GET", f"/api/cm/tasks/{b}/screen")[1]["text"], "reopened after restart")
        assert json.loads((sbx_state / "starts.log").read_text().splitlines()[-1])["claude"][:2] == ["--resume", task(b)["session_id"]]
        assert S("POST", f"/api/cm/tasks/{b}/send", {"text": "/exit"})[0] == 200
        status_is(b, "ended")
        P("PUT", f"/api/tasks/{b}", {"column": "done"})
        t = status_is(b, "done")
        assert t["note"] == "moved to done on the board"

    @scenario
    def restart_mid_planning_requeues():
        nonlocal sy
        tid = new_card("[slow] Interrupted by restart", PROJECT)
        to_todo(tid)
        status_is(tid, "planning")
        first = wait_for(lambda: task(tid)["current_run"], "run id")
        wait_for(lambda: "run.started" in journal_kinds(tid), "run journaled")
        # Wait until the run is really going inside the sandbox (its stop
        # handling is set up), not just until Crowmark has made its log file.
        wait_for(lambda: (sbx_state / f"hanging-{first}").exists(), "run going in the sandbox", 60)
        sy.kill()  # hard stop: no chance to clean up; the run is orphaned
        sy.wait()
        assert not (sbx_state / f"interrupted-{first}").exists()
        sy = start_sy()
        wait_for(lambda: (sbx_state / f"interrupted-{first}").exists(), "orphaned run stopped inside the sandbox on restart")
        # It's re-queued, and with max_sessions=1 it plans again.
        t = wait_for(lambda: (x := task(tid))["status"] == "planning" and len(x["runs"]) == 2 and x, "re-planned")
        assert "task.retried" in journal_kinds(tid)
        S("POST", f"/api/cm/tasks/{tid}/cancel")

    for p in procs:
        stop(p)


def session_procs(tree):
    """Pids of a card's interactive session (the fake sbx exec in its worktree)."""
    r = subprocess.run(["pgrep", "-f", f"sbx exec -it .* trees/{tree} "], capture_output=True, text=True)
    return r.stdout.split()


def pid_alive(pid):
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    # A zombie (exited, not yet reaped) counts as gone.
    try:
        return Path(f"/proc/{pid}/stat").read_text().split(")")[-1].split()[0] != "Z"
    except OSError:
        return True


def screen(tid):
    code, body = S("GET", f"/api/cm/tasks/{tid}/screen")
    assert code == 200, (code, body)
    return body


def task_absent(tid):
    return S("GET", f"/api/cm/tasks/{tid}")[0] == 404


if __name__ == "__main__":
    try:
        main()
    finally:
        for p in procs:
            if p.poll() is None:
                p.kill()
        # Orphaned fake runs ([slow]) from killed daemons.
        subprocess.run(["pkill", "-INT", "-f", "[f]ake_slot.py run 1"], capture_output=True)
    failed = [n for n, e in results if e]
    print(f"\n{len(results) - len(failed)}/{len(results)} scenarios passed")
    if failed:
        print("logs kept in", tmp)
        sys.exit(1)
    shutil.rmtree(tmp, ignore_errors=True)
