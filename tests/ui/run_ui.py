#!/usr/bin/env python3
"""Browser tests of the UI (fleet, board, sessions) in Chromium.

Sets up a real server with the fake sbx/claude (as modes_e2e.py does), puts
cards into every state the UI shows, then runs, with Playwright:

  visual.test.mjs   screenshots of every state at 1440×900, 1280×800 and
                    390×844, light and dark; layout, overflow, contrast and
                    tooltip checks (changes nothing on the server)
  ui.test.mjs       what you can do: sign in, cards, approvals, sessions,
                    push, the master agent, projects, pause, stop and start

    PW_DIR=/path/to/dir-with-node_modules python3 tests/ui/run_ui.py [visual|functional]

PW_DIR defaults to ../crowmark-tests (next to this repo). Screenshots go to
$UI_SHOTS (default: a temp folder, printed at the end). Exit 0 = all passed.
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


def new_repo(name, f="a.txt"):
    h = M.tmp / "host" / name
    h.mkdir(parents=True)
    M.git("init", "-q", "-b", "main", cwd=h)
    (h / f).write_text(f"{name}\n")
    M.git("add", ".", cwd=h)
    M.git("-c", "user.email=e@x.invalid", "-c", "user.name=e", "commit", "-qm", "init", cwd=h)
    return h


def session_done(tid, files):
    """Play the user: write `files` in the card's live session, commit, /exit."""
    t = M.wait_for(lambda: (x := M.task(tid))["status"] == "building" and x["pane"] and x, f"{tid}: a live session")
    M.wait_for(lambda: "FAKE CLAUDE" in M.call("GET", f"/api/cm/tasks/{tid}/screen")[1].get("text", ""), "the session is up")
    wt = M.crow_dir / "trees" / t["tree"]
    if not wt.exists():  # another project's folder
        wt = next(M.tmp.rglob(f"trees/{t['tree']}"))
    for name, text in files.items():
        (wt / name).write_text(text)
    M.git("add", "-A", cwd=wt)
    M.git("-c", "user.email=e@x.invalid", "-c", "user.name=e", "commit", "-qm", "by hand", cwd=wt)
    code, body = M.call("POST", f"/api/cm/tasks/{tid}/send", {"text": "/exit"})
    assert code == 200, body


def functional_fixture(ids):
    """Cards on the 'webapp' board (crowmark.toml workspace 'builds')."""
    ids["project"] = M.PROJECT
    ids["approve"] = M.card("[m] UI approve me")
    ids["nochecks"] = M.card("[m][nochecks] UI no checks")
    ids["question"] = M.planned_and_approved("[m][ask] UI question", "assisted")
    ids["ready"] = M.planned_and_approved("[m] UI ready one", "auto")
    ids["tf"] = M.planned_and_approved("[m][tfbuild] UI infra", "auto")
    ids["tfplan"] = M.card("[m][tf] UI infra plan")
    ids["budget"] = M.planned_and_approved("[m][budget] UI budget", "assisted", budget={"turns": 12, "minutes": 25, "dollars": 2})
    ids["manual"] = M.planned_and_approved("[m] UI manual", "manual")
    # A session you drove, whose checks fail until the test creates 'after-ok'.
    ids["after"] = M.planned_and_approved("[m] UI after my session", "manual")
    session_done(ids["after"], {"check.sh": f"sleep 2\ntest -e {M.sbx_state}/after-ok || {{ echo 'FAILED test_after'; exit 1; }}\n"})
    M.status_is(ids["after"], "needs_you")
    ids["xss"] = M.planned_and_approved("[m][ask] <img src=x onerror=window.__xss=1>", "assisted")
    ids["inject"] = M.card("[m][inject] UI hostile plan")
    ids["cancel"] = M.card("[m] UI cancel me")
    ids["reject"] = M.card("[m] UI replan me")
    ids["leak"] = M.planned_and_approved("[m][leak] UI leaky", "assisted")
    # Block stops, one at a time (each holds a session until its run is stopped).
    for k, title in (("netblock", "[m][netblock] UI pip install"), ("corp", "[m][netblock-corp] UI partner call"), ("login", "[m][login] UI deploy"),
                     ("toolrefused", "[m][toolrefused] UI docs lookup"), ("pushrefused", "[m][pushrefused] UI pusher")):
        ids[k] = M.planned_and_approved(title, "assisted")
        M.status_is(ids[k], "needs_you")
    # A repo for "Add project".
    newrepo = new_repo("uishop")
    ids["newrepo"] = str(newrepo)
    # A slot folder for "Import from slot": one repo that clones, one that's gone.
    uislot = M.tmp / "uislot"
    uislot.mkdir()
    (uislot / "sandbox.toml").write_text(f'prefix = "uislot"\n\n[[project]]\npath = "{newrepo}"\nname = "kept"\n\n'
                                         f'[[project]]\npath = "{M.tmp / "host" / "moved-away"}"\nname = "gone"\n')
    ids["slot"] = str(uislot)
    for k in ("approve", "nochecks", "cancel", "reject", "inject"):
        M.status_is(ids[k], "awaiting_approval")
    for k in ("question", "budget", "xss", "leak", "netblock", "corp", "login", "toolrefused", "pushrefused"):
        M.status_is(ids[k], "needs_you")
    M.status_is(ids["ready"], "ready")
    M.status_is(ids["tf"], "ready")
    M.status_is(ids["tfplan"], "awaiting_approval")
    M.status_is(ids["manual"], "building")


def visual_fixture(ids):
    """A project with two repos and two crows ('shop'), cards in every state."""
    shop, docs = new_repo("shop"), new_repo("docs", "d.md")
    code, body = M.call("POST", "/api/cm/projects", {"repo": str(shop), "memory": "4g"}, timeout=60)
    assert code == 200, body
    assert M.call("POST", "/api/cm/projects", {"repo": str(docs), "workspace": "shop"}, timeout=60)[0] == 200
    code, body = M.call("POST", "/api/cm/projects", {"new_crow": True, "workspace": "shop"}, timeout=60)
    assert code == 200, body
    for ws in ("shop", "shop-c2"):
        assert M.call("POST", f"/api/cm/workspaces/{ws}/mode_cap", {"mode_cap": "auto"})[0] == 200
    _, projects = M.call("GET", "/api/projects")
    pid = {p["name"]: p["id"] for p in projects}
    keep, M.PROJECT = M.PROJECT, pid["shop"]
    ids["v_project"] = pid["shop"]
    ids["v_approve"] = M.card("[m] Rate-limit the login form")
    ids["v_question"] = M.planned_and_approved("[m][ask] Show unread counts in the sidebar", "assisted")
    ids["v_ready"] = M.planned_and_approved("[m] Add a health check endpoint", "auto")
    ids["v_tf"] = M.planned_and_approved("[m][tfbuild] Move the bucket to the new region", "auto")
    ids["v_pushed"] = M.planned_and_approved("[m] Fix the date picker on Safari", "auto")
    ids["v_done"] = M.planned_and_approved("[m] Bump the logger to 0.9", "auto")
    ids["v_leak"] = M.planned_and_approved("[m][leak] Wire up the payments sandbox", "assisted")
    ids["v_manual"] = M.planned_and_approved("[m] Retire the standalone board page", "manual")
    ids["v_after"] = M.planned_and_approved("[m] Sort the sessions by start time", "manual")
    session_done(ids["v_after"], {"check.sh": "echo 'FAILED test_sort: 3 != 2'\nexit 1\n"})
    ids["v_after_ready"] = M.planned_and_approved("[m] Keep the scroll position on redraw", "manual")
    session_done(ids["v_after_ready"], {"check.sh": "echo 4 passed\n"})
    ids["v_build"] = M.planned_and_approved("[m][hangbuild] Cap the async handler queue", "assisted")
    ids["v_plan"] = M.card("[slow] Retry flaky webhook deliveries")
    ids["v_failed"] = M.card("[fail] Drop Python 3.9 support")
    _, c = M.call("POST", "/api/tasks", {"project_id": pid["shop"], "title": "Quote Windows paths in the hook scripts, including the ones under tools/ and the installer", "body": "Paths with spaces break the **post-clone** hook."})
    ids["v_backlog"] = c["id"]
    M.call("POST", "/api/tasks", {"project_id": pid["docs"], "title": "Docs: rewrite the install page", "body": "Shorter."})
    M.PROJECT = keep
    for k in ("v_ready", "v_tf", "v_pushed", "v_done"):
        M.status_is(ids[k], "ready")
    assert M.call("POST", f"/api/cm/tasks/{ids['v_pushed']}/push", {})[0] == 200
    code, body = M.call("POST", f"/api/cm/tasks/{ids['v_done']}/push", {})
    assert code == 200, body
    assert M.call("POST", f"/api/cm/tasks/{ids['v_done']}/finish", {"outcome": "done"})[0] == 200
    M.status_is(ids["v_approve"], "awaiting_approval")
    M.status_is(ids["v_question"], "needs_you")
    M.status_is(ids["v_leak"], "needs_you")
    M.status_is(ids["v_manual"], "building")
    M.status_is(ids["v_after"], "needs_you")
    M.status_is(ids["v_after_ready"], "ready")
    M.status_is(ids["v_build"], "building")
    M.status_is(ids["v_plan"], "planning")
    M.status_is(ids["v_failed"], "failed", "blocked")


def run_node(test, ids, shots):
    r = subprocess.run(["node", str(HERE / test)], cwd=PW_DIR, capture_output=True, text=True, timeout=1800,
                       env={**os.environ, "SY_URL": M.URL, "SY_TOKEN": M.TOKEN, "SY_IDS": json.dumps(ids),
                            "SY_SHOTS": str(shots), "PW_DIR": str(PW_DIR), "SY_STATE": str(M.sbx_state)})
    print(r.stdout)
    if r.returncode:
        print(r.stderr[-3000:])
    return r.returncode


def main():
    which = sys.argv[1] if len(sys.argv) > 1 else "all"
    subprocess.run(["cargo", "build", "-q"], cwd=M.SY, check=True)
    M.setup_repo()
    M.write_config()
    M.TOKEN = subprocess.run([str(M.BIN), "token", "show", "--config", str(M.tmp / "crowmark.toml")],
                             capture_output=True, text=True, check=True).stdout.strip()
    # Headless runs that hang stay up for the whole visual run.
    sy = M.start(extra_env={"FAKE_HANG_S": "1800"})
    _, projects = M.call("GET", "/api/projects")
    M.PROJECT = [p for p in projects if p["name"] == "webapp"][0]["id"]
    ids = {}
    shots = Path(os.environ.get("UI_SHOTS", M.tmp / "shots"))
    shots.mkdir(parents=True, exist_ok=True)
    code = 0
    if which in ("all", "functional"):
        # (First: it restarts the server, which ends live sessions.)
        ids["oldtf"] = M.planned_and_approved("[m][tfbuild] UI old terraform stop", "auto")
        M.status_is(ids["oldtf"], "ready")
        sy = M.stopped_for_terraform(sy, ids["oldtf"], extra_env={"FAKE_HANG_S": "1800"})
    if which in ("all", "visual"):
        visual_fixture(ids)
    if which in ("all", "functional"):
        functional_fixture(ids)
    if which in ("all", "visual"):
        code |= run_node("visual.test.mjs", ids, shots / "visual")
    if which in ("all", "functional"):
        c = run_node("ui.test.mjs", ids, shots)
        code |= c
        # Cross-check what the UI did against the API.
        _, t = M.call("GET", f"/api/cm/tasks/{ids['approve']}")
        b = t["approval"]
        assert (b["mode"], b["models"]["build"], b["budget"]) == ("auto", "claude-haiku-5-5", {"turns": 30, "minutes": None, "dollars": None}), b
        _, t = M.call("GET", f"/api/cm/tasks/{ids['leak']}")
        assert t["pushed"] and t["pushed"]["secrets_overridden"] is True, t["pushed"]
    M.stop(sy)
    print("screenshots in", shots)
    return code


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
