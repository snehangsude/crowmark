#!/usr/bin/env python3
"""Screenshots for docs/quickstart.md, with ordinary card titles (fake sbx and claude).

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


def main():
    subprocess.run(["cargo", "build", "-q"], cwd=M.SY, check=True)
    M.setup_repo()
    M.write_config()
    M.TOKEN = subprocess.run([str(M.BIN), "token", "show", "--config", str(M.tmp / "crowmark.toml")],
                             capture_output=True, text=True, check=True).stdout.strip()
    M.start(extra_env={"FAKE_CHECKS": "bash check.sh"})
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
