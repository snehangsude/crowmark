#!/usr/bin/env python3
"""Smoke test of the Docker image: the real container, with the fake sbx/claude.

Builds the `test` stage (runtime image + fakes), runs it against a temp project
folder mounted at the same path, and drives a card end to end: plan, approve
(auto), build, checks, review, diff, push, a manual session, done, and
adding a project. Also checks the plain runtime image starts and reports a
missing sbx.

    python3 tests/docker/smoke.py          (exit 0 = passed)

Behind a proxy, http(s)_proxy from the environment are passed to the build.
"""
import json
import os
import shutil
import subprocess
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent / "e2e"))
import modes_e2e as M  # noqa: E402  (temp dir and helpers; main() isn't run)

NAME = f"sy-smoke-{M.port}"
results = []


def sh(*a, **k):
    return subprocess.run(list(a), capture_output=True, text=True, **k)


def check(name, ok, detail=""):
    results.append(ok)
    print(f"  {'PASS' if ok else 'FAIL'}  {name}{'' if ok else ' — ' + str(detail)[:400]}", flush=True)


def host_status(base, host):
    """Status of GET /api/health sent with this Host header."""
    import http.client
    from urllib.parse import urlsplit
    u = urlsplit(base)
    c = http.client.HTTPConnection(u.hostname, u.port, timeout=5)
    try:
        c.putrequest("GET", "/api/health", skip_host=True)
        c.putheader("Host", host)
        c.endheaders()
        return c.getresponse().status
    finally:
        c.close()


def build():
    args = []
    for k in ("http_proxy", "https_proxy", "HTTP_PROXY", "HTTPS_PROXY"):
        if os.environ.get(k):
            args += ["--build-arg", f"{k}={os.environ[k]}"]
    for tag, target in (("crowmark", "runtime"), ("crowmark:test", "test")):
        r = sh("docker", "build", "-q", *args, "--target", target, "-t", tag, str(M.SY), timeout=3000)
        if r.returncode:
            raise SystemExit(f"docker build {target} failed:\n{r.stderr[-2000:]}")


def run_container():
    uid = f"{os.getuid()}:{os.getgid()}"
    r = sh("docker", "run", "-d", "--name", NAME, "--network", "host", "--user", uid,
           "-v", f"{M.tmp}:{M.tmp}", "-e", f"FAKE_SBX_STATE={M.sbx_state}", "-e", f"HOME={M.tmp / 'home'}",
           "crowmark:test", "serve", "--config", str(M.tmp / "crowmark.toml"))
    if r.returncode:
        raise SystemExit(r.stderr)
    M.wait_for(lambda: M.up() or (sh("docker", "inspect", "-f", "{{.State.Running}}", NAME).stdout.strip() == "false" and "exited"), "container up", 30)
    if not M.up():
        raise SystemExit("container exited:\n" + sh("docker", "logs", NAME).stdout[-2000:])


def main():
    build()
    (M.tmp / "home").mkdir()
    M.setup_repo()
    M.write_config()
    # The config's projects_dir is used by "Add project".
    run_container()
    M.TOKEN = sh("docker", "exec", NAME, "crowmark", "token", "show", "--config", str(M.tmp / "crowmark.toml")).stdout.strip()
    check("token from `docker exec … token show`", len(M.TOKEN) >= 32)
    code, h = M.call("GET", "/api/health")
    check("health", code == 200, h)
    check("auth required", M.call("GET", "/api/cm/state", token="nope")[0] == 401)
    check("Host check on in the container", host_status(M.URL, "evil.example") == 403 and host_status(M.URL, f"localhost:{M.port}") == 200)
    v = sh("docker", "exec", NAME, "sh", "-c", "git --version && ! command -v tmux")
    check("git in the image (and no tmux: sessions run in Crowmark's own terminal)", v.returncode == 0 and "git version" in v.stdout, v.stdout + v.stderr)

    _, projects = M.call("GET", "/api/projects")
    M.PROJECT = [p for p in projects if p["name"] == "webapp"][0]["id"]
    check("crow.toml project mapped to the board", bool(M.PROJECT))

    tid = M.planned_and_approved("[m] Smoke feature", "auto")
    t = M.status_is(tid, "ready", timeout=60)
    check("plan → approve (auto) → build → checks → review → Ready", t["checks"]["passed"] and t["review"]["approved"], t)
    d = M.call("GET", f"/api/cm/tasks/{tid}/diff")[1]
    check("changes", "src/feature.txt" in d["files"], d.get("files"))
    code, p = M.call("POST", f"/api/cm/tasks/{tid}/push", {})
    check("push to your repo", code == 200 and M.git("rev-parse", t["tree"], cwd=M.host) == p["sha"], p)
    M.call("POST", f"/api/cm/tasks/{tid}/finish", {"outcome": "done"})
    M.status_is(tid, "done")
    check("done removes the worktree", not (M.crow_dir / "trees" / t["tree"]).exists())

    man = M.planned_and_approved("[m] Smoke manual", "manual")
    t = M.status_is(man, "building", timeout=30)
    screen = M.wait_for(lambda: (s := M.call("GET", f"/api/cm/tasks/{man}/screen")[1]).get("text", "").find("FAKE CLAUDE") >= 0 and s, "session screen", 20)
    check("manual session runs in Crowmark's terminal inside the container", bool(screen))
    code, r = M.call("POST", f"/api/cm/tasks/{man}/terminal")
    cmd = r.get("command", "") if code == 200 else ""
    check("Open in terminal in the container: the command to paste, through docker compose exec",
          r.get("opened") is False and cmd.startswith(f"docker compose exec crowmark crowmark attach {man} ") and M.TOKEN not in cmd, r)
    # That command, run in the container from a terminal here (docker exec -it, as compose exec does).
    import shlex
    p = M.Pty([shutil.which("docker"), "exec", "-it", NAME, *shlex.split(cmd)[4:]], dict(os.environ))
    try:
        p.expect("FAKE CLAUDE")
        p.type("from the host terminal\r")
        p.expect("you said: from the host terminal")
        p.type("\x1d")
        ok = p.wait() == 0 and b"detached from card" in p.out
    except AssertionError as e:
        ok, p.out = False, str(e).encode()
    finally:
        p.kill()
    check("crowmark attach inside the container: live session, typing, Ctrl+] detaches", ok, p.out[-600:])
    M.call("POST", f"/api/cm/tasks/{man}/send", {"text": "/exit"})
    M.status_is(man, "ended", timeout=20)
    M.call("POST", f"/api/cm/tasks/{man}/finish", {"outcome": "failed"})

    host2 = M.tmp / "host" / "shop"
    host2.mkdir(parents=True)
    M.git("init", "-q", "-b", "main", cwd=host2)
    (host2 / "a.txt").write_text("a\n")
    M.git("add", ".", cwd=host2)
    M.git("-c", "user.email=e@x.invalid", "-c", "user.name=e", "commit", "-qm", "init", cwd=host2)
    code, body = M.call("POST", "/api/cm/projects", {"repo": str(host2)}, timeout=60)
    check("add a project (creates its sandbox)", code == 200 and (M.tmp / "projects" / "shop" / "crow.toml").exists() and (M.tmp / "projects" / "shop" / "crow-1" / "shop" / ".git").exists(), body)

    st = sh("docker", "exec", NAME, "crowmark", "status", "--config", str(M.tmp / "crowmark.toml"))
    check("CLI inside the container", st.returncode == 0 and "shop" in st.stdout, st.stdout + st.stderr)

    # Restart keeps state (data dir on the mount).
    sh("docker", "restart", NAME, timeout=60)
    M.wait_for(M.up, "back up", 30)
    ws = [w["id"] for w in M.call("GET", "/api/cm/state")[1]["workspaces"]]
    check("restart keeps workspaces and cards", ws == ["builds", "shop"] and M.task(tid)["status"] == "done", ws)

    # The plain image: starts, and doctor says sbx is missing (it comes from the host).
    r = sh("docker", "run", "--rm", "crowmark", "doctor", timeout=60)
    check("runtime image: doctor reports missing sbx", "sbx" in r.stdout and "✗" in r.stdout, r.stdout + r.stderr)
    check("runtime image: doctor doesn't ask for KVM (that's the host's)", "✓" in "".join(l for l in r.stdout.splitlines() if "for sandboxes" in l), r.stdout)
    # As people run it: plain image, no config, port published on loopback only.
    p2 = M.free_port()
    r = sh("docker", "run", "-d", "--name", NAME + "-plain", "-p", f"127.0.0.1:{p2}:7878", "crowmark")
    try:
        import urllib.request
        def get(path):
            with urllib.request.urlopen(f"http://127.0.0.1:{p2}{path}", timeout=5) as resp:
                return resp.status, resp.read().decode()
        def ready():
            try:
                return get("/api/health")
            except Exception:  # noqa: BLE001
                return None
        M.wait_for(ready, "plain image up", 30)
        code, html = get("/")
        js = get("/static/app.js")[1]
        check("plain image serves the UI on the published port", code == 200 and "sign in" in html and "EventSource" in js)
        check("plain image refuses another Host", host_status(f"http://127.0.0.1:{p2}", "evil.example") == 403)
        logs = sh("docker", "logs", NAME + "-plain").stdout + sh("docker", "logs", NAME + "-plain").stderr
        check("starts with no projects (add them in the UI)", "listening" in logs.lower() or "http://" in logs, logs[-500:])
    finally:
        sh("docker", "rm", "-f", NAME + "-plain")
    r = sh("docker", "run", "--rm", "crowmark", "--version", timeout=60)
    check("runtime image runs", r.returncode == 0 and "crowmark" in r.stdout, r.stdout + r.stderr)


if __name__ == "__main__":
    try:
        main()
    except BaseException as e:  # noqa: BLE001
        check("smoke run", False, e)
        print(sh("docker", "logs", NAME).stdout[-1500:])
    finally:
        sh("docker", "rm", "-f", NAME)
    failed = results.count(False)
    print(f"\n{len(results) - failed}/{len(results)} docker checks passed")
    sys.exit(1 if failed else 0)
