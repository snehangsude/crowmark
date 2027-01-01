#!/usr/bin/env python3
"""install.sh against a local copy of the GitHub releases (no network).

A small HTTP server plays github.com/<repo>/releases: `latest` redirects to
`tag/<tag>`, `download/<tag>/<file>` serves the files. The release holds a
stand-in `crowmark` script for this machine's target. Runs the installer under
sh and, if present, dash.

    python3 tests/install/install_sh.py      # from the crowmark folder (macOS or Linux)

Exit code 0 = all passed.
"""
from __future__ import annotations

import hashlib
import http.server
import io
import os
import platform
import shutil
import subprocess
import sys
import tarfile
import tempfile
import threading
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent.parent
SCRIPT = ROOT / "install.sh"
tmp = Path(tempfile.mkdtemp(prefix="cm-install-"))


def target() -> str:
    m = platform.machine().lower()
    if sys.platform == "darwin":
        return "aarch64-apple-darwin"
    return {"x86_64": "x86_64-unknown-linux-gnu", "amd64": "x86_64-unknown-linux-gnu",
            "aarch64": "aarch64-unknown-linux-gnu", "arm64": "aarch64-unknown-linux-gnu"}[m]


def archive(tag: str) -> bytes:
    name = f"crowmark-{tag}-{target()}"
    exe = f"#!/bin/sh\necho 'crowmark {tag[1:]}'\n".encode()
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w:gz") as t:
        for path, data, mode in [(f"{name}/crowmark", exe, 0o755), (f"{name}/README.md", b"readme\n", 0o644)]:
            info = tarfile.TarInfo(path)
            info.size, info.mode = len(data), mode
            t.addfile(info, io.BytesIO(data))
    return buf.getvalue()


# What the server holds: tag the `latest` redirect points at (None: no release), files per tag.
release: dict = {}


def publish(tag: str, tamper: bool = False, list_it: bool = True, attach: bool = True):
    """attach=False: a release that doesn't have this platform's archive yet
    (as when the macOS build is still to come): neither attached nor listed."""
    asset = f"crowmark-{tag}-{target()}.tar.gz"
    data = archive(tag)
    sums = f"{hashlib.sha256(b'other' if tamper else data).hexdigest()}  {asset}\n" if list_it and attach else ""
    sums += f"{'0' * 64}  crowmark-{tag}-x86_64-pc-windows-msvc.zip\n"
    release["latest"] = tag
    release[tag] = {"SHA256SUMS": sums.encode(), **({asset: data} if attach else {})}


class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def do_GET(self):
        parts = self.path.strip("/").split("/")
        if parts == ["r", "releases", "latest"]:
            to = f"/r/releases/tag/{release['latest']}" if release.get("latest") else "/r/releases"
            self.send_response(302)
            self.send_header("Location", to)
            self.end_headers()
            return
        if parts[:2] == ["r", "releases"] and len(parts) in (2, 4) and (len(parts) == 2 or parts[2] == "tag"):
            body = b"releases page"
        elif parts[:3] == ["r", "releases", "download"] and len(parts) == 5 and parts[4] in release.get(parts[3], {}):
            body = release[parts[3]][parts[4]]
        else:
            self.send_response(404)
            self.end_headers()
            return
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
threading.Thread(target=server.serve_forever, daemon=True).start()
BASE = f"http://127.0.0.1:{server.server_address[1]}/r/releases"


def platform_name() -> str:
    return {"aarch64-apple-darwin": "macOS", "x86_64-unknown-linux-gnu": "Linux x64",
            "aarch64-unknown-linux-gnu": "Linux arm64"}[target()]


def run(shell: str, home: Path, **env):
    e = {"PATH": os.environ["PATH"], "HOME": str(home), "CROWMARK_RELEASES_URL": BASE, "SHELL": "/bin/zsh", **env}
    return subprocess.run([shell, str(SCRIPT)], env=e, capture_output=True, text=True, timeout=60)


def check(shell: str):
    home = tmp / f"home-{Path(shell).name}"
    home.mkdir()
    exe = home / ".local" / "bin" / "crowmark"

    release.clear()
    r = run(shell, home)
    assert r.returncode != 0 and "none published yet" in r.stderr, r.stderr
    assert not exe.exists()

    publish("v0.2.0")
    r = run(shell, home)
    assert r.returncode == 0, r.stdout + r.stderr
    assert "Checksum OK" in r.stdout and "Installed crowmark 0.2.0" in r.stdout, r.stdout
    assert subprocess.run([str(exe), "--version"], capture_output=True, text=True).stdout.strip() == "crowmark 0.2.0"
    assert "isn't on your PATH" in r.stdout and ".zshrc" in r.stdout, r.stdout
    assert "crowmark service install" in r.stdout and "crowmark doctor" in r.stdout, r.stdout
    assert oct(exe.stat().st_mode & 0o777) == "0o755"

    # A pinned version, without the v; into a folder already on PATH.
    publish("v0.1.0")
    release["latest"] = "v0.2.0"
    other = home / "bin with space"
    r = run(shell, home, CROWMARK_VERSION="0.1.0", CROWMARK_INSTALL_DIR=str(other), PATH=f"{other}:{os.environ['PATH']}")
    assert r.returncode == 0, r.stdout + r.stderr
    assert (other / "crowmark").exists() and "isn't on your PATH" not in r.stdout, r.stdout
    assert "Installed crowmark 0.1.0" in r.stdout, r.stdout

    # Re-install over an existing one.
    r = run(shell, home)
    assert r.returncode == 0 and "Installed crowmark 0.2.0" in r.stdout, r.stdout + r.stderr

    # Tampered archive, or one missing from SHA256SUMS: refused, the old one stays.
    publish("v0.3.0", tamper=True)
    r = run(shell, home)
    assert r.returncode != 0 and "checksum mismatch" in r.stderr, r.stdout + r.stderr
    assert subprocess.run([str(exe), "--version"], capture_output=True, text=True).stdout.strip() == "crowmark 0.2.0"
    publish("v0.3.0", list_it=False)
    r = run(shell, home)
    assert r.returncode != 0 and "isn't listed in SHA256SUMS" in r.stderr, r.stdout + r.stderr

    # The release is out but this platform's archive isn't attached yet: said
    # so, not "no release" or a bare download failure; the old one stays.
    publish("v0.4.0", attach=False)
    for env in ({}, {"CROWMARK_VERSION": "v0.4.0"}):
        r = run(shell, home, **env)
        assert r.returncode != 0, r.stdout + r.stderr
        assert f"the {platform_name()} build for v0.4.0 isn't attached to the release yet" in r.stderr, r.stderr
        assert "try again later, or build from source" in r.stderr and "none published yet" not in r.stderr, r.stderr
    assert subprocess.run([str(exe), "--version"], capture_output=True, text=True).stdout.strip() == "crowmark 0.2.0"
    # Listed in SHA256SUMS but the download fails: a plain download failure.
    publish("v0.4.1")
    del release["v0.4.1"][f"crowmark-v0.4.1-{target()}.tar.gz"]
    r = run(shell, home)
    assert r.returncode != 0 and "download failed" in r.stderr and "isn't attached" not in r.stderr, r.stderr

    # No such release at all.
    r = run(shell, home, CROWMARK_VERSION="v9.9.9")
    assert r.returncode != 0 and "download failed" in r.stderr and "is there a release v9.9.9" in r.stderr, r.stderr
    r = run(shell, home, CROWMARK_VERSION="latest")
    assert r.returncode != 0 and "should look like v0.1.0" in r.stderr, r.stderr
    r = run(shell, home, CROWMARK_VERSION="v1/../x")
    assert r.returncode != 0 and "odd release tag" in r.stderr, r.stderr
    # Only https (or http on this machine): another http URL is refused before anything is fetched.
    for url in ("http://example.invalid/releases", "ftp://example.invalid/r", "file:///tmp/r", "http://127.0.0.1.example.invalid/r"):
        r = run(shell, home, CROWMARK_RELEASES_URL=url, CROWMARK_VERSION="v0.1.0")
        assert r.returncode != 0 and "must be https://" in r.stderr, (url, r.stderr)
    assert not [p for p in (exe.parent.iterdir() if exe.parent.exists() else []) if p.name.startswith(".crowmark")], "no leftovers (the copy has a name of its own, removed or renamed)"


def main() -> int:
    shells = ["sh"] + (["dash"] if shutil.which("dash") else [])
    failed = 0
    for sh in shells:
        try:
            check(sh)
            print(f"✓ install.sh under {sh}")
        except AssertionError as e:
            failed += 1
            print(f"✗ install.sh under {sh}: {e}")
    server.shutdown()
    shutil.rmtree(tmp, ignore_errors=True)
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
