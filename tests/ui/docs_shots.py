#!/usr/bin/env python3
"""Screenshots for docs/quickstart.md (fake sbx and claude): a small web app
repo, ordinary card titles, and plans, builds and a session that read like
real ones (the fake agent follows $FAKE_SCENE, see fakebin/claude).

    PW_DIR=/path/to/dir-with-playwright python3 tests/ui/docs_shots.py
"""
import json
import os
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent / "e2e"))
import modes_e2e as M  # noqa: E402

PW_DIR = Path(os.environ.get("PW_DIR", HERE.parents[2] / "crowmark-tests"))
OUT = HERE.parents[1] / "docs" / "images"
CHECK = "python3 -m unittest discover -s tests -t ."

# The repo the cards work on.
SERVER = '''"""HTTP routes of the web app."""
from http import HTTPStatus

ROUTES = {}


def route(path):
    def register(fn):
        ROUTES[path] = fn
        return fn
    return register


@route("/")
def index(request):
    return HTTPStatus.OK, {"app": "webapp"}
'''
REPO = {
    ".gitignore": "__pycache__/\n",
    "README.md": "# webapp\n\nA small web app.\n\n    python3 -m unittest discover -s tests -t .\n",
    "app/__init__.py": "",
    "app/server.py": SERVER,
    "tests/__init__.py": "",
    "tests/test_server.py": '''import unittest

from app.server import ROUTES


class IndexTest(unittest.TestCase):
    def test_index(self):
        status, body = ROUTES["/"](None)
        self.assertEqual(status, 200)
        self.assertEqual(body["app"], "webapp")
''',
}


def plan(title, risk, touches, steps, questions="none"):
    t = "".join(f"  - {x}\n" for x in touches)
    return f"---\ntitle: {title}\nrisk: {risk}\ntouches:\n{t}checks:\n  - {CHECK}\n---\n## Steps\n{steps}\n## Questions\n{questions}\n"


SCENE = {
    "Add a health check endpoint": {
        "plan": plan("Add a health check endpoint", "low", ["app/health.py", "app/server.py", "tests/test_health.py"],
                     "1. Add `GET /healthz` in `app/health.py`: status and uptime, no auth.\n"
                     "2. Register it from `app/server.py`.\n3. Test that it answers 200 with `status: ok`."),
        "files": {
            "app/health.py": '''"""GET /healthz: is the app up? For the load balancer; no auth."""
import time
from http import HTTPStatus

from app.server import route

STARTED = time.monotonic()


@route("/healthz")
def healthz(request):
    return HTTPStatus.OK, {"status": "ok", "uptime_s": round(time.monotonic() - STARTED)}
''',
            "app/server.py": SERVER + '\n\nfrom app import health  # noqa: E402,F401  (registers /healthz)\n',
            "tests/test_health.py": '''import unittest

from app.server import ROUTES


class HealthTest(unittest.TestCase):
    def test_healthz_says_ok(self):
        status, body = ROUTES["/healthz"](None)
        self.assertEqual(status, 200)
        self.assertEqual(body["status"], "ok")
        self.assertGreaterEqual(body["uptime_s"], 0)
''',
        },
        "commit": "Add GET /healthz for the load balancer",
    },
    "Fix the date picker on Safari": {
        "plan": plan("Fix the date picker on Safari", "low", ["static/js/datepicker.js"],
                     "1. Use the native date input where the browser has one.\n2. Keep the polyfill for the rest."),
        "intro": "Claude Code  ·  trees/{tree}\r\n\r\nResuming the approved plan: fix the date picker on Safari.\r\n\r\n> ",
        "reply": "\r\n● Read static/js/datepicker.js (84 lines)\r\n"
                 "● Safari has <input type=\"date\"> since 14.1. I'll use it when\r\n"
                 "  it's supported and load the polyfill only otherwise.\r\n\r\n"
                 "● Update static/js/datepicker.js\r\n  └ +9 −3\r\n\r\n> ",
    },
    "Rate-limit the login form": {
        "plan": plan("Rate-limit the login form", "medium", ["app/ratelimit.py", "app/server.py", "tests/test_login.py"],
                     "1. Add `app/ratelimit.py`: a sliding window per client IP and per username, 5 tries a minute each, kept in memory.\n"
                     "2. Check it in the `/login` route before the password; over the limit, answer 429 with a `Retry-After` header.\n"
                     "3. Reset the username's count after a successful sign-in.\n"
                     "4. Tests: the sixth try within a minute gets 429; another IP still gets through; a success resets the count.",
                     "- Should the limit survive a restart (kept in the database)? The plan keeps it in memory."),
    },
    "Show unread counts in the sidebar": {
        "plan": plan("Show unread counts in the sidebar", "low", ["app/server.py", "static/js/sidebar.js"],
                     "1. Add the unread count to `/api/inbox`.\n2. Show it as a badge next to each folder."),
    },
}


def seed_repo():
    """The fake web app, and a realistic sandbox prefix."""
    for f, text in REPO.items():
        (M.host / f).parent.mkdir(parents=True, exist_ok=True)
        (M.host / f).write_text(text)
    M.git("add", "-A", cwd=M.host)
    M.git("commit", "-qm", "A small web app", cwd=M.host)
    M.git("pull", "-q", "--ff-only", cwd=M.repo)
    toml = M.proj_root / "crow.toml"
    toml.write_text(toml.read_text().replace('prefix = "e2e"', 'prefix = "webapp"'))
    (M.sbx_state / "sandboxes.json").write_text(json.dumps({"crow-webapp-1-1": {"status": "running", "workspace": str(M.crow_dir)}}))


def main():
    subprocess.run(["cargo", "build", "-q"], cwd=M.SY, check=True)
    M.setup_repo()
    seed_repo()
    M.write_config()
    M.TOKEN = subprocess.run([str(M.BIN), "token", "show", "--config", str(M.tmp / "crowmark.toml")],
                             capture_output=True, text=True, check=True).stdout.strip()
    scene = M.tmp / "scene.json"
    scene.write_text(json.dumps(SCENE))
    M.start(extra_env={"FAKE_SCENE": str(scene)})
    _, projects = M.call("GET", "/api/projects")
    M.PROJECT = [p for p in projects if p["name"] == "webapp"][0]["id"]
    ids = {"project": M.PROJECT}
    ids["ready"] = M.planned_and_approved("Add a health check endpoint", "auto")
    ids["manual"] = M.planned_and_approved("Fix the date picker on Safari", "manual")
    ids["approve"] = M.card("Rate-limit the login form")
    M.card("Show unread counts in the sidebar")
    M.call("POST", "/api/tasks", {"project_id": M.PROJECT, "title": "Dark mode"})
    M.call("POST", "/api/tasks", {"project_id": M.PROJECT, "title": "CSV export for reports"})
    M.status_is(ids["approve"], "awaiting_approval")
    M.status_is(ids["ready"], "ready")
    M.status_is(ids["manual"], "building")
    OUT.mkdir(parents=True, exist_ok=True)
    r = subprocess.run(["node", str(HERE / "docs_shots.mjs")], cwd=PW_DIR, capture_output=True, text=True, timeout=300,
                       env={**os.environ, "SY_URL": M.URL, "SY_TOKEN": M.TOKEN, "SY_IDS": json.dumps(ids), "OUT": str(OUT), "PW_DIR": str(PW_DIR)})
    print(r.stdout, r.stderr)
    return r.returncode


if __name__ == "__main__":
    try:
        code = main()
    finally:
        for p in M.procs:
            if p.poll() is None:
                p.terminate()
    sys.exit(code)
