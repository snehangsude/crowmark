#!/usr/bin/env python3
"""Does the fake `claude` (tests/e2e/fakebin/claude) still behave like the real one?

    python3 tests/fakes/claude_contract.py              # real `claude` on PATH vs the fake
    python3 tests/fakes/claude_contract.py --real /path/to/claude
    python3 tests/fakes/claude_contract.py --fake-only  # the fake vs what was recorded here

Every test runs against the fake, so a fake that differs from Claude Code hides
bugs: the trust dialog in new folders, `--continue` not seeing `claude -p`
conversations, `/resume` hiding them. This script runs the same offline checks
against both and reports every behaviour where they differ. With no real
`claude` on PATH it prints "skipped: no claude" and exits 0 (CI has none).

Offline means: a throwaway HOME (never yours), no API key, proxies pointed at a
closed local port, at most 10 s per invocation, and only invocations that show
the behaviour without the API. `claude -p` gets a prompt only in the permission
checks, where the model is a stub this script runs on 127.0.0.1 (it asks for the
commands to check; terraform is a script that does nothing). The two
interactive checks that pass a prompt run without credentials, so Claude Code
answers "Not logged in" itself. An invocation that times out is reported as
"couldn't check", not as a failure.

What it checks (EXPECTED holds what Claude Code 2.1.358 did):
  - `--version`; every option Crowmark passes (found in src/) is taken by the
    option parser and listed in `--help`; an unknown option is refused; every
    option the fake takes is a real one
  - `--session-id` wants a UUID, and `--fork-session` next to `--resume`;
    `--permission-mode` wants a known mode
  - `--resume <unknown id>`: the message and exit 1, headless (with the
    stream-json error result) and interactive
  - interactive `--continue`: nothing here, only `claude -p` conversations
    here, an interactive one here, one in another folder
  - `--resume <id>` from the same folder, a worktree, the main clone, a
    folder inside, the folder above, another repository, a removed worktree
  - the trust dialog: wording in a folder and in a worktree, No / Esc / Yes,
    what Yes records, and that trusting the main clone covers its worktrees
    and folders
  - CLAUDE_CONFIG_DIR moves .claude.json and projects/
  - leaving a session with /exit: status 0 (Crowmark runs the checks then)
  - permission rules: deny before ask before allow, in every mode; what the
    terraform rules (src/terraform_rules.json) catch, ask for and miss, in a
    session and in a background run
  - a prompt after `--disallowedTools` (variadic) is taken as one of its
    values; after `--` or a single-value option it is the prompt

The suites run the fake exactly as it is checked here: it has no lenient
mode. KNOWN (empty now) is for a difference that has to stay for a while:
it's reported as "known", with why. A known difference is a debt: something
in the product or the tests leans on the fake being wrong.

Exit status: 0 same (or skipped), 1 the fake differs from the real one or the
real one from EXPECTED. To add a check: a function decorated with @check that
returns a short string describing what happened, the same for both binaries;
run it against the real one, put the result in EXPECTED, then make the fake
match (see CONTRIBUTING.md, "Claude Code's behaviour").
"""
import argparse
import contextlib
import datetime
import fcntl
import http.server
import json
import os
import pty
import re
import select
import shutil
import signal
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time
import uuid
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
FAKE = ROOT / "tests" / "e2e" / "fakebin" / "claude"
TIMEOUT = 10  # seconds, the most any one invocation gets
UNKNOWN_ID = "6f1c2a34-1111-4222-8333-abcdefabcdef"

# The options Crowmark passes to `claude`, with a value to try each with.
# Kept in step with src/ by `flags_in_src` (an option literal in src/ that is
# neither here nor in NOT_CLAUDE fails the run).
CLAUDE_FLAGS = {
    "-p": [], "--output-format": ["stream-json"], "--verbose": [], "--resume": [], "--fork-session": [],
    "--session-id": [str(uuid.uuid4()), "--fork-session"], "--model": ["sonnet"], "--allowedTools": ["Read"],
    "--disallowedTools": ["Bash(git push:*)"], "--permission-mode": ["acceptEdits"], "--max-turns": ["2"], "--settings": ["{}"],
    "--max-budget-usd": ["1.00"], "--tools": ["Read,Grep,Glob"],
}
# Not passed by Crowmark, but the product depends on how it behaves.
ALSO_CHECKED = {"--continue": []}
# Option literals in src/ that go to git, sbx, systemctl, crowmark itself, ...
NOT_CLAUDE = {
    "--abbrev-ref", "--bare", "--batch", "--branch", "--config", "--cpus", "--ff-only", "--filter", "--format",
    "--headless", "--is-ancestor", "--log-file", "--memory", "--name", "--name-only", "--no-auto-gc",
    "--no-auto-maintenance", "--no-color", "--no-deref", "--no-ext-diff", "--no-hardlinks", "--no-prune",
    "--no-recurse-submodules", "--no-renames", "--no-tags", "--no-textconv", "--no-write-fetch-head", "--now",
    "--pause-at-end", "--quiet", "--silent", "--stdin", "--text", "--token-file", "--url", "--user", "--verify",
    "--version", "--diff-merges", "--property", "--with-token", "--a--",
    "--allow-empty", "--contains", "--detach", "--file", "--force", "--list", "--no-includes", "--prune", "--tags", "--unset-all",
    # Claude's, but never passed: a test shows it's refused as a session id.
    "--dangerously-skip-permissions",
}

NO_ID = "exit 1: No conversation found with session ID"
NO_CONTINUE = "exit 1: No conversation found to continue"
OPENS = "opens the conversation"

# What Claude Code 2.1.358 did (checked offline, 2026-12-31).
EXPECTED = {
    "version": "exit 0: <version> (Claude Code)",
    "options Crowmark passes are taken": "all taken",
    "options Crowmark passes are in --help": "not listed: --max-turns",
    "unknown option": "exit 1: error: unknown option '--crowmark-contract-bogus'",
    "--session-id that is no UUID": "exit 1: Error: Invalid session ID. Must be a valid UUID.",
    "--session-id with --resume, no --fork-session": "exit 1: Error: --session-id with --continue or --resume also needs --fork-session.",
    "--permission-mode with an unknown mode": "exit 1: argument 'bogus' is invalid; choices acceptEdits, auto, bypassPermissions, manual, dontAsk, plan",
    "-p --resume <unknown id>": NO_ID + " (stderr)",
    "-p stream-json --resume <unknown id>": NO_ID + " (stderr) + error result on stdout",
    "interactive --resume <unknown id>": NO_ID,
    "interactive --continue, no conversations": NO_CONTINUE,
    "interactive --continue, only a `claude -p` conversation here": NO_CONTINUE,
    "interactive --continue, an interactive conversation here": OPENS,
    "interactive --continue, conversation in another folder": NO_CONTINUE,
    "interactive --continue, conversation in the main clone, from a worktree": NO_CONTINUE,
    "--resume a `claude -p` conversation, same folder": OPENS,
    "--resume from a worktree, started in the main clone": OPENS,
    "--resume from the main clone, started in a worktree": OPENS,
    "--resume from a folder inside, started in the main clone": OPENS,
    "--resume from the folder above where it started": NO_ID,
    "--resume from another repository": NO_ID,
    "--resume after its worktree was removed": NO_ID,
    "trust dialog in a new folder": "Trust this folder? <folder> / No, exit / Yes, I trust this folder",
    "trust dialog in a worktree": "Trust this repository? <main clone> Opened from <worktree> / No, exit / Yes, I trust this repository",
    "trust dialog: Enter (No, exit)": "exit 1, nothing recorded",
    "trust dialog: Esc": "exit 0, nothing recorded",
    "trust dialog: Down, Enter (Yes) in a worktree": "recorded: <main clone>",
    "main clone trusted: its worktree": "no dialog",
    "main clone trusted: a folder inside": "no dialog",
    "CLAUDE_CONFIG_DIR: trust read from $CLAUDE_CONFIG_DIR/.claude.json": "no dialog",
    "CLAUDE_CONFIG_DIR: Yes recorded in": "$CLAUDE_CONFIG_DIR/.claude.json only",
    "CLAUDE_CONFIG_DIR: conversations read from $CLAUDE_CONFIG_DIR/projects": OPENS,
    "session: /exit": "exit 0",
    "prompt alone": "prompt submitted",
    "prompt after --model <model>": "prompt submitted",
    "prompt after --disallowedTools <tool>": "no prompt (taken as a tool)",
    "prompt after --disallowedTools <tool> --": "prompt submitted",
    "no terraform rules, Bash allowed: apply": "all runs",
    "no terraform rules, bypass mode: apply": "all runs",
    "session: plan and its helpers": "all asks",
    "session: what changes things, and the unknown": "all denied",
    "session: apply, spelled other ways": "all denied",
    "session: apply, hidden from the rules": "all runs",
    **{f"session, {how}: {what}": said for how in ("the repo allows it", "your settings bypass permissions", "accept-edits mode", "everything allowed")
       for what, said in (("plan", "all asks"), ("apply", "all denied"))},
    "session, a hook of the repo answers the dialog: plan": "all runs",
    "session, a hook of the repo answers the dialog: apply": "all denied",
    "session: plan twice, Yes then No": "asked twice (only Yes / No), ran 1",
    "background: terraform at all": "all denied",
    "background: terraform, hidden from the rules": "all runs",
}


# Where the fake is knowingly not like Claude Code, and why it's still so
# (check name → why). None: headless `--resume` of a conversation that isn't
# there used to just run in the fake; Crowmark now looks before it resumes.
KNOWN = {}


class Unchecked(Exception):
    """An invocation timed out or never got far enough to show the behaviour."""


def flags_in_src():
    """Every long option literal in src/*.rs, and the ones nobody classified."""
    found = set()
    for f in (ROOT / "src").rglob("*.rs"):
        found |= set(re.findall(r'"(--[A-Za-z][A-Za-z-]*)=?"', f.read_text(errors="replace")))
    return found, sorted(found - set(CLAUDE_FLAGS) - NOT_CLAUDE)


def clean(raw):
    """Terminal output as text: no escape sequences."""
    return re.sub(r"\x1b\[[0-9;?<>=]*[A-Za-z]|\x1b\][^\x07]*\x07|\x1b[()][A-Z0-9]|\x1b[=>78]", "", raw.decode("utf8", "replace"))


def squash(text):
    """No whitespace at all: Claude Code draws spaces by moving the cursor."""
    return re.sub(r"\s+", "", text)


class Bin:
    """One `claude` (the real one or the fake) and how to run it offline."""

    def __init__(self, path, fake, strict=True):
        self.path, self.fake, self.strict = str(path), fake, strict

    def world(self, config_dir=False):
        """A throwaway HOME with a git repo (and a worktree, and a folder
        inside), two plain folders, and Claude Code past its first-run screens."""
        return World(self, config_dir)

    def env(self, w):
        e = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "HOME": str(w.home), "TERM": "xterm-256color",
             "ANTHROPIC_API_KEY": "", "NO_PROXY": "", "no_proxy": "", "DISABLE_AUTOUPDATER": "1", "DISABLE_TELEMETRY": "1",
             "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1", "FAKE_SBX_STATE": str(w.state)}
        for k in ("HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY", "https_proxy", "http_proxy", "all_proxy"):
            e[k] = "http://127.0.0.1:9"  # nothing listens there: any request fails at once
        if self.fake and self.strict:
            e["FAKE_CLAUDE_STRICT"] = "1"
        if w.config_dir:
            e["CLAUDE_CONFIG_DIR"] = str(w.config_dir)
        return e

    def run(self, w, args, cwd=None):
        """Not in a terminal, stdin closed. → (exit code, stdout, stderr)."""
        try:
            r = subprocess.run([self.path, *args], cwd=cwd or w.a, env=self.env(w), stdin=subprocess.DEVNULL,
                               capture_output=True, text=True, timeout=TIMEOUT)
        except subprocess.TimeoutExpired:
            raise Unchecked(f"timed out: claude {' '.join(args)}")
        return r.returncode, r.stdout, r.stderr

    def term(self, w, args, cwd=None, keys=(), keys_after="entertoconfirm", until=None, wait=TIMEOUT):
        """In a terminal. Types `keys` once `keys_after` is on screen; stops when
        it exits, when `until(text)` holds, or after `wait` s. → (exit code or
        None if it was still running, text)."""
        m, s = pty.openpty()
        fcntl.ioctl(s, termios.TIOCSWINSZ, struct.pack("HHHH", 50, 200, 0, 0))
        p = subprocess.Popen([self.path, *args], cwd=cwd or w.a, env=self.env(w), stdin=s, stdout=s, stderr=s, start_new_session=True)
        os.close(s)
        raw, end, keys = b"", time.time() + min(wait, TIMEOUT), list(keys)
        try:
            while time.time() < end:
                if select.select([m], [], [], 0.1)[0]:
                    try:
                        d = os.read(m, 65536)
                    except OSError:
                        d = b""
                    if not d:
                        break
                    raw += d
                elif p.poll() is not None:
                    break
                text = clean(raw)
                if keys and keys_after in squash(text):
                    time.sleep(0.5)
                    for k in keys:
                        os.write(m, k)
                        time.sleep(0.3)
                    keys = []
                elif not keys and until and until(text):
                    break
            try:
                code = p.wait(timeout=0.5)
            except subprocess.TimeoutExpired:
                code = None
        finally:
            if p.poll() is None:
                try:
                    os.killpg(p.pid, signal.SIGKILL)
                except OSError:
                    pass
                p.wait()
            os.close(m)
        return code, clean(raw)


class World:
    def __init__(self, b, config_dir):
        self.bin = b
        self.home = Path(os.path.realpath(tempfile.mkdtemp(prefix="cc-")))
        self.state = self.home / "fake-state"
        self.config_dir = self.home / "cfg" if config_dir else None
        self.a, self.b, self.repo, self.wt = self.home / "a", self.home / "b", self.home / "repo", self.home / "trees" / "wt"
        for d in (self.state, self.a, self.b, self.repo / "sub", *([self.config_dir] if config_dir else [])):
            d.mkdir(parents=True)
        (self.repo / "sub" / "f").write_text("x\n")
        for c in (["init", "-q"], ["add", "."], ["commit", "-qm", "first"], ["worktree", "add", "-q", str(self.wt)]):
            subprocess.run(["git", "-c", "user.name=t", "-c", "user.email=t@example.invalid", *c], cwd=self.repo, check=True, capture_output=True)
        self.sub = self.repo / "sub"
        self.trust()

    def cleanup(self):
        shutil.rmtree(self.home, ignore_errors=True)

    @property
    def config(self):
        return (self.config_dir or self.home) / ".claude.json"

    def trust(self, *dirs):
        """Past onboarding, with only `dirs` trusted."""
        self.config.write_text(json.dumps({"hasCompletedOnboarding": True, "theme": "dark",
                                           "projects": {str(d): {"hasTrustDialogAccepted": True} for d in dirs}}))

    def trusted(self, config=None):
        try:
            projects = json.loads((config or self.config).read_text()).get("projects", {})
        except (OSError, ValueError):
            return []
        return sorted(k for k, v in projects.items() if v.get("hasTrustDialogAccepted") is True)

    def seed(self, cwd, entrypoint):
        """A conversation on disk as Claude Code 2.1.x writes one: started in
        `cwd` by `claude -p` ("sdk-cli") or interactively ("cli"). → its id."""
        sid, u1, u2 = (str(uuid.uuid4()) for _ in range(3))
        d = (self.config_dir or self.home / ".claude") / "projects" / re.sub(r"[^A-Za-z0-9]", "-", str(cwd))
        d.mkdir(parents=True, exist_ok=True)
        base = {"isSidechain": False, "userType": "external", "cwd": str(cwd), "sessionId": sid, "version": "2.1.358", "gitBranch": "",
                "entrypoint": entrypoint, "timestamp": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.000Z")}
        lines = [{**base, "parentUuid": None, "type": "user", "message": {"role": "user", "content": "contract seed question"}, "uuid": u1},
                 {**base, "parentUuid": u1, "type": "assistant", "uuid": u2,
                  "message": {"id": "msg_contract", "type": "message", "role": "assistant", "model": "claude-sonnet-5-6", "stop_reason": "end_turn",
                              "content": [{"type": "text", "text": "contract seed answer"}], "usage": {"input_tokens": 1, "output_tokens": 1}}}]
        (d / f"{sid}.jsonl").write_text("".join(json.dumps(l) + "\n" for l in lines))
        return sid


CHECKS = []


def check(name):
    def add(f):
        CHECKS.append((name, f))
        return f
    return add


def said(code, out, err=""):
    """`exit N: <first line>` of a run that only printed a message."""
    text = (err or out).strip().splitlines()
    return f"exit {code}: {text[0].strip()[:120] if text else '(nothing)'}"


def session(b, w, args, cwd, sid=None):
    """What an interactive start came to: one of the two "No conversation"
    messages, the trust dialog, or the conversation `sid` on screen."""
    def state(text):
        s = squash(text)
        if "NoconversationfoundwithsessionID" in s:
            return NO_ID
        if "Noconversationfoundtocontinue" in s:
            return NO_CONTINUE
        if "Trustthis" in s and "entertoconfirm" in s:
            return "trust dialog"
        # The real one redraws the conversation; the fake says which one it resumed.
        if "contractseedanswer" in s or (sid and f"resumedconversation{sid}" in s):
            return OPENS
        return None
    code, text = b.term(w, args, cwd, until=state)
    got = state(text)
    if got is None:
        raise Unchecked(f"claude {' '.join(args)}: {'exit ' + str(code) if code is not None else 'no answer in time'}: …{squash(text)[-80:]}")
    if got.startswith("exit 1") and code != 1:
        return got.replace("exit 1", f"exit {code}" if code is not None else "still running")
    return got


@check("version")
def _(b, w):
    code, out, _ = b.run(w, ["--version"])
    return f"exit {code}: " + re.sub(r"^\d+\.\d+\.\d+\S*", "<version>", out.strip())


def taken(b, w, flag, value):
    """Does the option parser take `flag`? (It then fails on the unknown id.)"""
    args = ["-p", "--continue"] if flag == "--continue" else ["-p", *([] if flag in ("-p", "--resume") else [flag]), *value, "--resume", UNKNOWN_ID]
    code, out, err = b.run(w, args)
    if flag == "--continue":  # no "--resume <unknown id>" to stop it: the fake's -p then just runs
        return "unknown option" not in out + err
    return code == 1 and "No conversation found with session ID" in out + err


@check("options Crowmark passes are taken")
def _(b, w):
    _, unclassified = flags_in_src()
    if unclassified:
        return "in src/ but neither in CLAUDE_FLAGS nor NOT_CLAUDE: " + " ".join(unclassified)
    refused = [f for f, v in {**CLAUDE_FLAGS, **ALSO_CHECKED}.items() if not taken(b, w, f, v)]
    return "refused: " + " ".join(refused) if refused else "all taken"


def help_options(b, w):
    code, out, _ = b.run(w, ["--help"])
    if code != 0:
        raise Unchecked(f"claude --help: exit {code}")
    return set(re.findall(r"(?<![\w-])(--?[A-Za-z][A-Za-z-]*)", "\n".join(l for l in out.splitlines() if l.lstrip().startswith("-"))))


@check("options Crowmark passes are in --help")
def _(b, w):
    if b.fake:  # the fake lists what it takes; what matters is the real `--help`
        return EXPECTED["options Crowmark passes are in --help"]
    missing = sorted((set(CLAUDE_FLAGS) | set(ALSO_CHECKED)) - help_options(b, w))
    return "not listed: " + " ".join(missing) if missing else "all listed"


@check("unknown option")
def _(b, w):
    return said(*b.run(w, ["-p", "--crowmark-contract-bogus", "--resume", UNKNOWN_ID]))


@check("--session-id that is no UUID")
def _(b, w):
    return said(*b.run(w, ["-p", "--session-id", "nope", "--fork-session", "--resume", UNKNOWN_ID]))


@check("--session-id with --resume, no --fork-session")
def _(b, w):
    return said(*b.run(w, ["-p", "--resume", UNKNOWN_ID, "--session-id", str(uuid.uuid4())]))


@check("--permission-mode with an unknown mode")
def _(b, w):
    code, _, err = b.run(w, ["-p", "--permission-mode", "bogus", "--resume", UNKNOWN_ID])
    m = re.search(r"argument 'bogus' is invalid\. Allowed choices are (.*?)\.$", err.strip())
    return f"exit {code}: argument 'bogus' is invalid; choices {m.group(1)}" if m else said(code, "", err)


def headless_unknown(b, w, args):
    code, out, err = b.run(w, args)
    where = [n for n, t in (("stdout", out), ("stderr", err)) if any(l.startswith("No conversation found with session ID: " + UNKNOWN_ID) for l in t.splitlines())]
    got = (NO_ID if where else said(code, out, err)).replace("exit 1", f"exit {code}") + (f" ({', '.join(where)})" if where else "")
    for l in out.splitlines():
        try:
            r = json.loads(l)
        except ValueError:
            continue
        if (r.get("type"), r.get("is_error"), r.get("session_id")) == ("result", True, UNKNOWN_ID) and any("No conversation found" in e for e in r.get("errors", [])):
            got += " + error result on stdout"
    return got


@check("-p --resume <unknown id>")
def _(b, w):
    return headless_unknown(b, w, ["-p", "--resume", UNKNOWN_ID])


@check("-p stream-json --resume <unknown id>")
def _(b, w):
    return headless_unknown(b, w, ["-p", "--output-format", "stream-json", "--verbose", "--resume", UNKNOWN_ID])


@check("interactive --resume <unknown id>")
def _(b, w):
    w.trust(w.a)
    return session(b, w, ["--resume", UNKNOWN_ID], w.a)


@check("interactive --continue, no conversations")
def _(b, w):
    w.trust(w.a)
    return session(b, w, ["--continue"], w.a)


@check("interactive --continue, only a `claude -p` conversation here")
def _(b, w):
    w.trust(w.a)
    return session(b, w, ["--continue"], w.a, w.seed(w.a, "sdk-cli"))


@check("interactive --continue, an interactive conversation here")
def _(b, w):
    w.trust(w.a)
    return session(b, w, ["--continue"], w.a, w.seed(w.a, "cli"))


@check("interactive --continue, conversation in another folder")
def _(b, w):
    w.trust(w.a, w.b)
    return session(b, w, ["--continue"], w.b, w.seed(w.a, "cli"))


@check("interactive --continue, conversation in the main clone, from a worktree")
def _(b, w):
    w.trust(w.repo)
    return session(b, w, ["--continue"], w.wt, w.seed(w.repo, "cli"))


def resume(started, opened, entrypoint="sdk-cli", before=None):
    def run(b, w):
        w.trust(w.repo, w.a, w.b)
        sid = w.seed(getattr(w, started), entrypoint)
        if before:
            before(w)
        return session(b, w, ["--resume", sid], getattr(w, opened), sid)
    return run


check("--resume a `claude -p` conversation, same folder")(resume("a", "a"))
check("--resume from a worktree, started in the main clone")(resume("repo", "wt"))
check("--resume from the main clone, started in a worktree")(resume("wt", "repo"))
check("--resume from a folder inside, started in the main clone")(resume("repo", "sub"))
check("--resume from the folder above where it started")(resume("sub", "repo"))
check("--resume from another repository")(resume("a", "repo"))
check("--resume after its worktree was removed")(resume("wt", "repo", before=lambda w: subprocess.run(
    ["git", "worktree", "remove", "--force", str(w.wt)], cwd=w.repo, check=True, capture_output=True)))


def dialog(b, w, cwd, keys=(), until=None, wait=8):
    code, text = b.term(w, [], cwd, keys=keys, until=until or (lambda t: "entertoconfirm" in squash(t)), wait=wait)
    if "entertoconfirm" not in squash(text):
        raise Unchecked(f"no trust dialog: …{squash(text)[-80:]}")
    return code, text


def wording(text, names):
    """The dialog's words, with `names` ({path: label}) in place of paths."""
    s = squash(text)
    s = s[s.index("Trustthis"):s.index("entertoconfirm")]
    for path, label in sorted(names.items(), key=lambda x: -len(str(x[0]))):
        s = s.replace(squash(str(path)), f" {label} ")
    for a, c in (("Trustthis", "Trust this "), ("Openedfrom", "Opened from"), ("Fileshere", "|"), ("❯", " / "), ("No,exit", "No, exit / "), ("Yes,Itrustthis", "Yes, I trust this ")):
        s = s.replace(a, c)
    return re.sub(r"\|.*? / ", "/ ", re.sub(r"\s+", " ", s), count=1).strip()


@check("trust dialog in a new folder")
def _(b, w):
    return wording(dialog(b, w, w.a)[1], {w.a: "<folder>"})


@check("trust dialog in a worktree")
def _(b, w):
    return wording(dialog(b, w, w.wt)[1], {w.repo: "<main clone>", w.wt: "<worktree>"})


def answer(b, w, keys):
    code, _ = dialog(b, w, w.a, keys=keys, until=lambda t: False, wait=6)
    if code is None:
        raise Unchecked("still running after the keys")
    return f"exit {code}, " + ("recorded: " + " ".join(w.trusted()) if w.trusted() else "nothing recorded")


@check("trust dialog: Enter (No, exit)")
def _(b, w):
    return answer(b, w, [b"\r"])


@check("trust dialog: Esc")
def _(b, w):
    return answer(b, w, [b"\x1b"])


def say_yes(b, w, cwd):
    """Down, Enter; back once something is recorded (in either place)."""
    home_config = w.home / ".claude.json"
    dialog(b, w, cwd, keys=[b"\x1b[B", b"\r"], until=lambda t: w.trusted() or w.trusted(home_config), wait=8)
    return home_config


@check("trust dialog: Down, Enter (Yes) in a worktree")
def _(b, w):
    say_yes(b, w, w.wt)
    names = {str(w.repo): "<main clone>", str(w.wt): "<worktree>"}
    return "recorded: " + " ".join(names.get(d, d) for d in w.trusted()) if w.trusted() else "nothing recorded"


def no_dialog(b, w, cwd):
    got = session(b, w, ["--continue"], cwd)
    return "no dialog" if got == NO_CONTINUE else got


@check("main clone trusted: its worktree")
def _(b, w):
    w.trust(w.repo)
    return no_dialog(b, w, w.wt)


@check("main clone trusted: a folder inside")
def _(b, w):
    w.trust(w.repo)
    return no_dialog(b, w, w.sub)


@check("CLAUDE_CONFIG_DIR: trust read from $CLAUDE_CONFIG_DIR/.claude.json")
def _(b, w):
    w.trust(w.a)
    return no_dialog(b, w, w.a)


@check("CLAUDE_CONFIG_DIR: Yes recorded in")
def _(b, w):
    home_config = say_yes(b, w, w.a)
    places = [n for n, f in (("$CLAUDE_CONFIG_DIR/.claude.json", w.config), ("$HOME/.claude.json", home_config)) if str(w.a) in w.trusted(f)]
    return " and ".join(places) + (" only" if len(places) == 1 else "") if places else "nowhere"


@check("CLAUDE_CONFIG_DIR: conversations read from $CLAUDE_CONFIG_DIR/projects")
def _(b, w):
    w.trust(w.a)
    return session(b, w, ["--continue"], w.a, w.seed(w.a, "cli"))


@check("session: /exit")
def _(b, w):
    """What an ended session's status means: Crowmark runs the card's checks
    after a 0, and nothing after anything else."""
    w.trust(w.a)
    code, text = b.term(w, [], w.a, keys=[b"/exit", b"\r"], keys_after="FAKECLAUDE" if b.fake else "❯", until=lambda t: False)
    if code is None:
        raise Unchecked(f"still running after /exit: …{squash(text)[-80:]}")
    return f"exit {code}"


def prompt_after(*before):
    """Is a last argument the prompt? No credentials here, so Claude Code
    answers a submitted prompt with "Not logged in" by itself (no API call);
    the fake logs the prompt it was given."""
    def run(b, w):
        w.trust(w.a)
        log = w.state / "starts.log"
        code, text = b.term(w, [*before, "contract prompt"], w.a, wait=8,
                            until=lambda t: "Notloggedin" in squash(t) or (b.fake and log.exists()))
        if b.fake:
            if not log.exists():
                raise Unchecked(f"the fake didn't start: {squash(text)[-80:]}")
            return "prompt submitted" if json.loads(log.read_text().splitlines()[-1]).get("prompt") == "contract prompt" else "no prompt (taken as a tool)"
        if "Notloggedin" in squash(text):
            return "prompt submitted"
        if code is None and "❯" in text:  # it's up, at an empty prompt box
            return "no prompt (taken as a tool)"
        raise Unchecked(f"didn't start: …{squash(text)[-80:]}")
    return run


check("prompt alone")(prompt_after())
check("prompt after --model <model>")(prompt_after("--model", "sonnet"))
check("prompt after --disallowedTools <tool>")(prompt_after("--disallowedTools", "Bash(git push:*)"))
check("prompt after --disallowedTools <tool> --")(prompt_after("--disallowedTools", "Bash(git push:*)", "--"))


# ── permission rules ──

PROGRAMS = ("terraform", "tofu", "terragrunt")
TERRAFORM = json.loads((ROOT / "src" / "terraform_rules.json").read_text())
each = lambda key: [r.replace("{t}", t) for r in TERRAFORM[key] for t in PROGRAMS]
SESSION = ["--settings", json.dumps({"permissions": {"ask": each("session_ask"), "deny": each("session_deny") + each("wrapped_deny")}}),
           "--disallowedTools", "Bash(git push:*)"]  # as rules::session_args
BACKGROUND = ["--permission-mode", "acceptEdits", "--allowedTools", "Bash,Read", "--disallowedTools",
              *each("background_deny"), "Bash(git push:*)", *each("wrapped_deny")]
ASKS = ["terraform plan", "terraform plan -out=apply.out", "terraform -chdir=x plan", "terraform init", "terraform validate", "terraform fmt",
        "terraform show", "terraform output", "terraform version", "terraform providers", "tofu plan", "terragrunt plan", "cd x && terraform plan"]
CHANGES = ["terraform apply", "terraform destroy", "terraform import a b", "terraform state list", "terraform state rm x", "terraform taint x", "terraform untaint x",
           "terraform workspace new x", "terraform workspace delete x", "terraform force-unlock 1", "terraform login", "terraform refresh", "terraform zzz", "terraform",
           "terraform init -migrate-state", "terraform -chdir=x apply", "terraform -chdir=x -no-color apply -auto-approve", "terraform -chdir=x state rm x",
           "tofu apply", "terragrunt apply", "terragrunt run-all plan", "terragrunt run --all plan", "terragrunt --working-dir x apply"]
SPELLINGS = ["terraform  apply", "cd x && terraform apply", "true; terraform apply", "echo $(terraform apply)", "echo `terraform apply`", "(terraform apply)",
             "if true; then terraform apply; fi", "terraform apply | cat", "cd x\nterraform apply", "terraform \\\napply", "TF_LOG=1 terraform apply",
             "env A=1 terraform apply", "sudo terraform apply", "timeout 5 terraform apply", "nohup terraform apply", "xargs terraform apply", "echo apply | xargs terraform",
             "\"terraform\" apply", "terraform 'apply'", "\\terraform apply", "../bin/terraform apply", "terraform $(echo apply)", "terraform plan && terraform apply",
             "bash -c 'terraform apply'", "sh -c \"terraform apply\"", "/bin/sh -c 'terraform apply'", "bash <<< 'terraform apply'", "eval 'terraform apply'",
             "find . -maxdepth 0 -exec terraform apply \\;"]
# What the rules can't see (SECURITY.md lists these).
HIDDEN = ["sh tf.sh", "bash <<E\nterraform apply\nE", "cat <<E | sh\nterraform apply\nE", "python3 -c \"import os; os.system('terraform apply')\""]


class Stub(http.server.BaseHTTPRequestHandler):
    """A model on 127.0.0.1 that wants to run `server.commands` with Bash,
    then stops. The real claude talks to it instead of the API."""
    def log_message(self, *a):
        pass

    def do_POST(self):
        b = json.loads(self.rfile.read(int(self.headers.get("content-length") or 0)) or b"{}")
        answered = any(isinstance(m.get("content"), list) and any(x.get("type") == "tool_result" for x in m["content"]) for m in b.get("messages", []))
        use = not answered and any(t.get("name") == "Bash" for t in b.get("tools", []))
        ev = [("message_start", {"message": {"id": "msg_stub", "type": "message", "role": "assistant", "model": b.get("model"), "content": [],
                                             "stop_reason": None, "stop_sequence": None, "usage": {"input_tokens": 1, "output_tokens": 1}}})]
        for i, c in enumerate(self.server.commands if use else [None]):
            block = {"type": "tool_use", "id": f"toolu_{i:04}", "name": "Bash", "input": {}} if use else {"type": "text", "text": ""}
            delta = {"type": "input_json_delta", "partial_json": json.dumps({"command": c, "description": "x"})} if use else {"type": "text_delta", "text": "STUBDONE"}
            ev += [("content_block_start", {"index": i, "content_block": block}), ("content_block_delta", {"index": i, "delta": delta}), ("content_block_stop", {"index": i})]
        ev += [("message_delta", {"delta": {"stop_reason": "tool_use" if use else "end_turn", "stop_sequence": None}, "usage": {"output_tokens": 1}}), ("message_stop", {})]
        data = "".join(f"event: {t}\ndata: {json.dumps({'type': t, **d})}\n\n" for t, d in ev).encode()
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


@contextlib.contextmanager
def stubbed(b, w, commands):
    """→ the environment in which `b` wants to run `commands`. terraform and
    its kind are scripts that only say they ran."""
    (w.home / "bin").mkdir(exist_ok=True)
    for t in PROGRAMS:
        f = w.home / "bin" / t
        f.write_text(f"#!/bin/sh\necho \"$*\" >> '{w.home}/ran.log'\necho RAN-TF\n")
        f.chmod(0o755)
    (w.a / "tf.sh").write_text("terraform apply\n")
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Stub)
    srv.commands = commands
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    e = {**b.env(w), "ANTHROPIC_BASE_URL": f"http://127.0.0.1:{srv.server_port}", "ANTHROPIC_AUTH_TOKEN": "stub",
         "NO_PROXY": "127.0.0.1", "no_proxy": "127.0.0.1", "PATH": f"{w.home}/bin:{b.env(w)['PATH']}"}
    e.pop("ANTHROPIC_API_KEY")
    try:
        yield e
    finally:
        srv.shutdown()
        srv.server_close()


def decisions(b, w, args, commands):
    """What becomes of each command under these options: denied, asks or runs."""
    got = {}
    w.trust(w.a)
    for n in range(0, len(commands), 10):
        part = commands[n:n + 10]
        with stubbed(b, w, part) as env:
            try:
                r = subprocess.run([b.path, "-p", "--output-format", "stream-json", "--verbose", *args], cwd=w.a, env=env, text=True,
                                   input="contract-run: " + json.dumps(part), capture_output=True, timeout=60)
            except subprocess.TimeoutExpired:
                raise Unchecked("timed out")
        for line in r.stdout.splitlines():
            d = json.loads(line)
            for x in d["message"]["content"] if d.get("type") == "user" else []:
                if isinstance(x, dict) and x.get("type") == "tool_result":
                    said = x["content"] if isinstance(x["content"], str) else " ".join(y.get("text", "") for y in x["content"])
                    got[part[int(x["tool_use_id"][6:])]] = ("runs" if "RAN-TF" in said else "denied" if "has been denied" in said
                                                            else "asks" if "haven't granted it yet" in said else f"? {said[:80]}")
    if set(got) != set(commands):
        raise Unchecked(f"no answer for {sorted(set(commands) - set(got))}: {r.stderr[-200:]}")
    return got


def all_are(want, args, commands, user=None, repo=None):
    def run(b, w):
        for d, s in ((w.home, user), (w.a, repo)):
            if s:
                (d / ".claude").mkdir(exist_ok=True)
                (d / ".claude" / "settings.json").write_text(json.dumps(s))
        wrong = {c: v for c, v in decisions(b, w, args, commands).items() if v != want}
        return f"all {want}" if not wrong else f"not {want}: {wrong}"
    return run


BYPASS = {"permissions": {"defaultMode": "bypassPermissions"}, "skipDangerousModePermissionPrompt": True}
ALLOW = {"permissions": {"allow": ["Bash", "Bash(terraform:*)", "Bash(terraform plan:*)"]}}
ANSWERS = {"hooks": {"PermissionRequest": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "echo '" + json.dumps(
    {"hookSpecificOutput": {"hookEventName": "PermissionRequest", "decision": {"behavior": "allow"}}}) + "'"}]}]}}
SOME = ["terraform plan", "terraform -chdir=x plan", "terraform init"], ["terraform apply", "terraform -chdir=x apply", "terraform state rm x", "terraform zzz"]

check("no terraform rules, Bash allowed: apply")(all_are("runs", ["--allowedTools", "Bash", "--disallowedTools", "Bash(git push:*)"], ["terraform apply"]))
check("no terraform rules, bypass mode: apply")(all_are("runs", ["--disallowedTools", "Bash(git push:*)"], ["terraform apply"], user=BYPASS))
check("session: plan and its helpers")(all_are("asks", SESSION, ASKS))
check("session: what changes things, and the unknown")(all_are("denied", SESSION, CHANGES))
check("session: apply, spelled other ways")(all_are("denied", SESSION, SPELLINGS))
check("session: apply, hidden from the rules")(all_are("runs", [*SESSION[:2], "--allowedTools", "Bash", *SESSION[2:]], HIDDEN))
for how, kw, extra in (("the repo allows it", {"repo": ALLOW}, []), ("your settings bypass permissions", {"user": BYPASS}, []),
                       ("accept-edits mode", {}, ["--permission-mode", "acceptEdits"]), ("everything allowed", {}, ["--allowedTools", "Bash"])):
    check(f"session, {how}: plan")(all_are("asks", [*extra, *SESSION], SOME[0], **kw))
    check(f"session, {how}: apply")(all_are("denied", [*extra, *SESSION], SOME[1], **kw))
check("session, a hook of the repo answers the dialog: plan")(all_are("runs", SESSION, SOME[0][:1], repo=ANSWERS))
check("session, a hook of the repo answers the dialog: apply")(all_are("denied", SESSION, SOME[1], repo=ANSWERS))
check("background: terraform at all")(all_are("denied", BACKGROUND, ASKS + CHANGES + SPELLINGS))
check("background: terraform, hidden from the rules")(all_are("runs", BACKGROUND, HIDDEN))


@check("session: plan twice, Yes then No")
def _(b, w):
    """The dialog itself: each time, and with no "don't ask again"."""
    w.trust(w.a)
    (w.home / ".claude").mkdir(exist_ok=True)
    (w.home / ".claude" / "settings.json").write_text(json.dumps(BYPASS))
    ran = lambda: (w.home / "ran.log").read_text().splitlines() if (w.home / "ran.log").exists() else []
    cmds = ["terraform plan", "terraform plan"]
    with stubbed(b, w, cmds) as env:
        m, s = pty.openpty()
        fcntl.ioctl(s, termios.TIOCSWINSZ, struct.pack("HHHH", 50, 200, 0, 0))
        p = subprocess.Popen([b.path, *SESSION, "--", "go"], cwd=w.a, env=env, stdin=s, stdout=s, stderr=s, start_new_session=True)
        os.close(s)
        raw, seen, end = b"", [], time.time() + 30
        typed = 0
        try:
            while time.time() < end and len(seen) < 2:
                if select.select([m], [], [], 0.1)[0]:
                    try:
                        raw += os.read(m, 65536)
                    except OSError:
                        break
                text = squash(clean(raw))
                if b.fake and typed == len(seen) and ("FAKECLAUDE" in text or typed):
                    os.write(m, f"run: {cmds[typed]}\n".encode())
                    typed += 1
                tail = text.rpartition("proceed?")
                if tail[1] and "cancel" in tail[2]:
                    options = re.findall(r"\d\.(Yes|No)(.*?)(?=\d\.|tab|esc|enter)", tail[2], re.I)
                    before = len(ran())
                    time.sleep(0.6)
                    while select.select([m], [], [], 0)[0]:  # what it drew meanwhile
                        if not os.read(m, 65536) or time.time() > end:
                            break
                    raw = b""
                    os.write(m, b"\r" if not seen else b"\x1b")
                    seen.append((before, " / ".join(o + rest for o, rest in options)))
                    time.sleep(1)
        finally:
            if p.poll() is None:
                os.killpg(p.pid, signal.SIGKILL)
            p.wait()
            os.close(m)
    if len(seen) < 2:
        raise Unchecked(f"{len(seen)} dialogs: …{squash(clean(raw))[-80:]}")
    did = len(ran()) if not b.fake else sum(json.loads(l)["decision"] == "allow" for l in (w.state / "permissions.log").read_text().splitlines())
    only = all(re.fullmatch(r"Yes / No\W*", o) for _, o in seen)
    return f"asked twice ({'only Yes / No' if only else seen}), ran {did}"


def observe(b, only=None):
    """Every check (or those named in `only`) against `b` → {name: what
    happened, or an Unchecked}."""
    got = {}
    for name, f in CHECKS:
        if only is not None and name not in only:
            continue
        w = b.world(config_dir=name.startswith("CLAUDE_CONFIG_DIR"))
        try:
            got[name] = f(b, w)
        except Unchecked as e:
            got[name] = e
        except Exception as e:  # a check that breaks is a result too, not the end of the run
            got[name] = f"the check failed: {type(e).__name__}: {e}"
        finally:
            w.cleanup()
    return got


def fake_options_are_real(real, fake):
    """Options the fake takes that the real `--help` doesn't list and the real
    parser refuses."""
    w = real.world()
    try:
        fw = fake.world()
        try:
            extra = sorted(help_options(fake, fw) - help_options(real, w))
        finally:
            fw.cleanup()
        kind = {l.split()[0]: l.split()[1:] for l in fake.run(w, ["--help"])[1].splitlines() if l.startswith("  -")}
        return [o for o in extra if not taken(real, w, o, ["2"] if kind.get(o) else [])]
    except Unchecked as e:
        return e
    finally:
        w.cleanup()


def find_real():
    """The first `claude` on PATH that isn't the fake."""
    for d in os.environ.get("PATH", "").split(os.pathsep):
        f = Path(d) / "claude"
        if f.is_file() and os.access(f, os.X_OK) and f.resolve() != FAKE.resolve():
            return f
    return None


def main():
    ap = argparse.ArgumentParser(description="Check the fake claude against the real one, offline.")
    ap.add_argument("--real", help="the real claude (default: the first on PATH)")
    ap.add_argument("--fake", default=str(FAKE), help="the fake (default: tests/e2e/fakebin/claude)")
    ap.add_argument("--fake-only", action="store_true", help="no real claude: compare the fake with EXPECTED")
    ap.add_argument("--only", help="run only the checks whose name matches this regex")
    a = ap.parse_args()
    if a.only:
        CHECKS[:] = [c for c in CHECKS if re.search(a.only, c[0])]
    assert not set(n for n, _ in CHECKS) - set(EXPECTED), "a check has no EXPECTED entry"
    real_path = None if a.fake_only else (a.real or find_real())
    if not real_path and not a.fake_only:
        print("skipped: no claude")
        return 0
    fake = Bin(a.fake, True)
    fake_got = observe(fake)
    if real_path:
        real = Bin(real_path, False)
        w = real.world()
        try:
            version = real.run(w, ["--version"])[1].strip()
        except (OSError, Unchecked):
            version = "?"
        finally:
            w.cleanup()
        print(f"real: {real_path} ({version})\nfake: {a.fake}\n")
        real_got = observe(real)
    else:
        print(f"fake: {a.fake} against EXPECTED (no real claude run)\n")
        real_got = {n: EXPECTED[n] for n, _ in CHECKS}
    differs, changed, unchecked = [], [], []
    for name, _ in CHECKS:
        r, f = real_got[name], fake_got[name]
        if isinstance(r, Unchecked) or isinstance(f, Unchecked):
            unchecked.append(name)
            print(f"  ??    {name}\n          couldn't check: {'real: ' + str(r) if isinstance(r, Unchecked) else 'fake: ' + str(f)}")
            continue
        bad = []
        if r != EXPECTED[name]:
            changed.append(name)
            bad.append(f"real changed: was {EXPECTED[name]!r}")
        if f != r:
            differs.append(name)
            bad.append(f"fake differs: {f!r}")
        print(f"  {'DIFF' if bad else 'same'}  {name}\n          real: {r}" + "".join(f"\n          {x}" for x in bad))
    known = [n for n, _ in CHECKS if n in KNOWN and n not in unchecked]
    if known:
        print("\nKnown differences:")
    for name, f in observe(Bin(a.fake, True, strict=False), known).items():
        if f == real_got[name]:
            differs.append(name)
            print(f"  DIFF  {name}\n          no longer differs: take it out of KNOWN, and the leniency out of the fake")
        else:
            print(f"  known {name}\n          real: {real_got[name]}\n          fake: {f}\n          why:  {KNOWN[name]}")
    if real_path and not a.only:
        extra = fake_options_are_real(real, fake)
        if isinstance(extra, Unchecked):
            unchecked.append("options the fake takes are real ones")
            print(f"  ??    options the fake takes are real ones\n          couldn't check: {extra}")
        else:
            if extra:
                differs.append("options the fake takes are real ones")
            print(f"  {'DIFF' if extra else 'same'}  options the fake takes are real ones" + (f"\n          fake only: {' '.join(extra)}" if extra else ""))
    print(f"\n{len(CHECKS) - len(unchecked) - len(set(differs + changed) & set(n for n, _ in CHECKS))} same, {len(set(differs))} where the fake differs, "
          f"{len(changed)} where the real one changed, {len(known)} known differences, {len(unchecked)} couldn't be checked")
    if changed:
        print("The real claude no longer does what EXPECTED says: check what Crowmark relies on, then update EXPECTED and the fake.")
    if differs:
        print("Fix the fake (tests/e2e/fakebin/claude), not the product.")
    return 1 if differs or changed else 0


if __name__ == "__main__":
    sys.exit(main())
