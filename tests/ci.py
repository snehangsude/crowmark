#!/usr/bin/env python3
"""Run a test command in CI; if it fails, show what failed on the run's page.

    python3 tests/ci.py <command> [args...]

GitHub shows a step's log only to people who are signed in, but a run's
annotations to everyone. The output passes through unchanged, and so does
the exit code.
"""

import re
import subprocess
import sys

# How our suites, cargo test and a crashing Python script start a failure.
FAILURE = re.compile(r"^\s*FAIL\b|^thread '.*panicked at|^error(\[|:)|^Traceback \(most recent")
NEXT = re.compile(r"^\s*(PASS|ok)\b|^---- |^test ")
AFTER = 12        # lines kept after the first line of a failure
MOST = 9          # GitHub shows ten per step
LONGEST = 3000


def failures(lines):
    """Each failure's first line and the lines after it, up to the next result."""
    found, left = [], 0
    for line in lines:
        if FAILURE.search(line):
            found.append([line])
            left = AFTER
        elif left and NEXT.search(line):
            left = 0
        elif left:
            found[-1].append(line)
            left -= 1
    return ["\n".join(f).strip()[:LONGEST] for f in found]


def annotation(text):
    return "::error::" + text.replace("%", "%25").replace("\r", "%0D").replace("\n", "%0A")


def main():
    p = subprocess.Popen(sys.argv[1:], stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    lines = []
    for raw in p.stdout:
        sys.stdout.buffer.write(raw)
        sys.stdout.buffer.flush()
        lines.append(raw.decode("utf-8", "replace").rstrip("\r\n"))
    code = p.wait()
    if code:
        found = failures(lines) or ["\n".join(lines[-20:])[-LONGEST:]]
        out = [annotation(f) for f in found[:MOST]]
        if len(found) > MOST:
            out.append(annotation(f"and {len(found) - MOST} more: see the log"))
        sys.stdout.buffer.write(("\n" + "\n".join(out) + "\n").encode())
        sys.stdout.buffer.flush()
    return 1 if code < 0 else code


if __name__ == "__main__":
    sys.exit(main())
