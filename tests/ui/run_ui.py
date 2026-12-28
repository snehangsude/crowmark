#!/usr/bin/env python3
"""Browser test of the one-tab UI (board left, card or master agent right) in Chromium.

Sets up a real server with the fake sbx/claude (as modes_e2e.py does), puts
tasks into every state the panel shows, then runs ui.test.mjs with Playwright.

    PW_DIR=/path/to/dir-with-node_modules python3 tests/ui/run_ui.py

PW_DIR defaults to ../crowmark-tests (next to this repo). Exit 0 = all passed.
"""
import json
import os
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent / "e2e"))
import modes_e2e as M  # noqa: E402  (sets up a temp dir; main() isn't run)

PW_DIR = Path(os.environ.get("PW_DIR", HERE.parents[2] / "crowmark-tests"))


def main():
    subprocess.run(["cargo", "build", "-q"], cwd=M.SY, check=True)
    M.setup_repo()
    M.write_config()
    M.TOKEN = subprocess.run([str(M.BIN), "token", "show", "--config", str(M.tmp / "crowmark.toml")],
                             capture_output=True, text=True, check=True).stdout.strip()
    sy = M.start()
    _, projects = M.call("GET", "/api/projects")
    M.PROJECT = [p for p in projects if p["name"] == "webapp"][0]["id"]
    ids = {"project": M.PROJECT}
    ids["approve"] = M.card("[m] UI approve me")
    ids["nochecks"] = M.card("[m][nochecks] UI no checks")
    ids["question"] = M.planned_and_approved("[m][ask] UI question", "assisted")
    ids["ready"] = M.planned_and_approved("[m] UI ready one", "auto")
    ids["tf"] = M.planned_and_approved("[m][tfbuild] UI infra", "auto")
    ids["budget"] = M.planned_and_approved("[m][budget] UI budget", "assisted", budget={"turns": 12, "minutes": 25, "dollars": 2})
    ids["manual"] = M.planned_and_approved("[m] UI manual", "manual")
    ids["xss"] = M.planned_and_approved("[m][ask] <img src=x onerror=window.__xss=1>", "assisted")
    ids["cancel"] = M.card("[m] UI cancel me")
    ids["reject"] = M.card("[m] UI replan me")
    ids["leak"] = M.planned_and_approved("[m][leak] UI leaky", "assisted")
    # A repo for "Add project".
    newrepo = M.tmp / "host" / "uishop"
    newrepo.mkdir(parents=True)
    M.git("init", "-q", "-b", "main", cwd=newrepo)
    (newrepo / "a.txt").write_text("a\n")
    M.git("add", ".", cwd=newrepo)
    M.git("-c", "user.email=e@x.invalid", "-c", "user.name=e", "commit", "-qm", "init", cwd=newrepo)
    ids["newrepo"] = str(newrepo)
    # A slot folder for "Import from slot": one repo that clones, one that's gone.
    uislot = M.tmp / "uislot"
    uislot.mkdir()
    (uislot / "sandbox.toml").write_text(f'prefix = "uislot"\n\n[[project]]\npath = "{newrepo}"\nname = "kept"\n\n'
                                         f'[[project]]\npath = "{M.tmp / "host" / "moved-away"}"\nname = "gone"\n')
    ids["slot"] = str(uislot)
    for k in ("approve", "nochecks", "cancel", "reject"):
        M.status_is(ids[k], "awaiting_approval")
    for k in ("question", "tf", "budget", "xss", "leak"):
        M.status_is(ids[k], "needs_you")
    M.status_is(ids["ready"], "ready")
    M.status_is(ids["manual"], "building")
    shots = Path(os.environ.get("UI_SHOTS", M.tmp / "shots"))
    shots.mkdir(parents=True, exist_ok=True)
    r = subprocess.run(["node", str(HERE / "ui.test.mjs")], cwd=PW_DIR, capture_output=True, text=True, timeout=600,
                       env={**os.environ, "SY_URL": M.URL, "SY_TOKEN": M.TOKEN, "SY_IDS": json.dumps(ids),
                            "SY_SHOTS": str(shots), "PW_DIR": str(PW_DIR),
                            "SY_STATE": str(M.sbx_state)})
    print(r.stdout)
    if r.returncode:
        print(r.stderr[-3000:])
    # Cross-check what the UI did against the API.
    _, t = M.call("GET", f"/api/cm/tasks/{ids['approve']}")
    b = t["approval"]
    assert (b["mode"], b["models"]["build"], b["budget"]) == ("auto", "claude-haiku-5-5", {"turns": 30, "minutes": None, "dollars": None}), b
    _, t = M.call("GET", f"/api/cm/tasks/{ids['leak']}")
    assert t["pushed"] and t["pushed"]["secrets_overridden"] is True, t["pushed"]
    M.stop(sy)
    print("screenshots in", shots)
    return r.returncode


if __name__ == "__main__":
    code = 1
    try:
        code = main()
    except Exception as e:  # noqa: BLE001
        import traceback
        traceback.print_exc()
        print("logs kept in", M.tmp)
    finally:
        for p in M.procs:
            if p.poll() is None:
                p.kill()
    sys.exit(code)
