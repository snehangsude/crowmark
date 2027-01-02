# Contributing

Thanks for helping. Small, focused pull requests are easiest to review.

## Build and test

You need Rust (stable), git, Python 3.10+, and for the UI tests Node 20+.
No real `sbx` or Claude account is needed: the tests use fakes in
`tests/e2e/fakebin`.

```bash
cargo test                        # unit tests (all platforms)
cargo build
python3 tests/e2e/e2e.py          # dispatcher, sessions, admission, restarts
python3 tests/e2e/modes_e2e.py    # modes, checks, review, push/pull, secrets, master, CLI
python3 tests/e2e/edge_e2e.py     # edge cases from the docs only: auth, API errors, races, CLI
python3 tests/e2e/contract_e2e.py # docs/api.md as a contract: every route, error, journal kind, limit
# UI in Chromium: a folder with playwright installed
mkdir -p ../pw && (cd ../pw && npm init -y && npm i playwright@1 && npx playwright install chromium)
PW_DIR=../pw python3 tests/ui/run_ui.py   # both UI suites; add `visual` or `functional` for one
python3 tests/docker/smoke.py     # the Docker image (needs Docker)
python3 tests/install/install_sh.py  # install.sh (macOS or Linux; shellcheck it too)
```

CI runs all of these on Linux, and `cargo test` plus a start-up check on
Windows, on every push to `main` and every pull request. The macOS checks
(`cargo test`, a start-up check, `install.sh`) are a separate workflow,
`CI · macOS`, that runs weekly (Sundays 03:00 UTC) and on demand (Actions →
CI · macOS → **Run workflow**), not on every push: GitHub's macOS runners are
often short, and waiting for one left a cancelled run on most pushes. Run it
by hand before a release or after macOS-specific changes. There,
**cancelled** means no runner was free (re-run it), **failed** is a real
failure. Release tags also build the macOS binary (see Releases).

The visual suite (`tests/ui/visual.test.mjs`) shoots every UI state at
1440, 1280 and 390 px wide in light and dark into `$UI_SHOTS/visual` and
checks overflow, clipping, contrast, tooltips and the three columns; look
at the shots when you change the UI. `SY_WEB_DIR=web` makes it serve the
working tree's `web/` without a rebuild, `ONLY=<regex>` picks states.

The screenshots in `docs/images` come from the UI with the fakes (a small
web app repo and realistic cards): `PW_DIR=../pw python3 tests/ui/docs_shots.py`.
Look at each one before committing it.

## Claude Code's behaviour

The tests never run the real `claude`: they run the fake in
`tests/e2e/fakebin/claude`. Where the fake is wrong about Claude Code, the
tests pass and the product breaks (the trust dialog in a new folder,
`--continue` not seeing `claude -p` conversations, `/resume` hiding them all
shipped that way). So any change that depends on what Claude Code does (an
option, a prompt or dialog, where conversations and settings are stored, an
exit code, a message):

1. **Starts by checking the real binary, offline.** A throwaway `HOME`, no
   API key, nothing that needs the API. Don't go by the docs, or by memory.
   What only shows once the model wants a tool (permission rules) is checked
   with a stub model on 127.0.0.1, as the contract script does.
2. **Records the evidence in the commit message**: the command, what it
   printed, its exit code, and the Claude Code version.
3. **Extends `tests/fakes/claude_contract.py` and the fake together**: a
   check in the script (with what the real one did in `EXPECTED`), and the
   same behaviour in the fake.

```bash
python3 tests/fakes/claude_contract.py   # the real `claude` on PATH against the fake; about a minute
```

It runs the same offline checks against both and lists every behaviour where
they differ; `skipped: no claude` means there is no real `claude` on PATH.
It isn't part of CI (there's no `claude` there): run it by hand for such a
change, and after a new Claude Code release. If the real one changed, see
what Crowmark relies on before you update `EXPECTED` and the fake. The fake
has no lenient mode: the suites run it as the script checks it. A difference
it reports as "known" (there are none now) is a debt: don't add one.

## Releases

1. Bump `version` in `Cargo.toml` (e.g. `"0.1.2"`; `crowmark --version`
   comes from it), run `cargo build` so `Cargo.lock` follows, and commit
   both.
2. Push a tag for that commit: `v` + the same version, like `v0.1.2`.

The Release workflow stops before building anything if the tag (without
the `v`) isn't the `Cargo.toml` version. It publishes the GitHub release
as soon as the Linux and Windows archives are built; the macOS archive is
added to it (and `SHA256SUMS` rewritten) when its build finishes. If that
build was cancelled or timed out for want of a macOS runner, open the run
and **Re-run failed jobs**. Re-running the whole workflow for a tag updates
its release in place.

## Ground rules

- **Your repo is only changed by Send to my repo (push).** Don't add code that writes to
  the user's repositories any other way.
- **Host git never reads a worktree.** Anything that checks out files or
  reads uncommitted changes in a crow runs inside the sandbox
  (`slot::ops::Shell`; the module keeps the name of the tool Crowmark grew
  out of). On the host, use `slot::git` (hardened) for commits
  and refs only.
- Agent output is untrusted: escape it in the UI (`E()`/`A()`, or `MD()` for
  markdown), quote it for shells (`sbx::shell_quote`), validate names before
  passing them to git (`git::valid_branch`).
- **Never wake a stopped sandbox for housekeeping.** Any `sbx exec` starts a
  stopped sandbox: sampling, kills and cleanup check that it's running (and
  that its workspace isn't held) first.
- The JSON the UI reads about workspaces and their sandboxes is documented
  in [docs/api.md](docs/api.md): keep it in step, and don't remove fields.
- **Never write in a slot folder.** Import from slot only reads it (see
  `import.rs` and its test).
- New behaviour comes with a test: a unit test, or a scenario in
  `tests/e2e/modes_e2e.py` (the fake `claude` is steered by tags in card
  titles, see its docstring).
- Anything that depends on Claude Code's behaviour is checked against the
  real binary first (see Claude Code's behaviour).
- Keep the UI text short and plain.

## Commits

One change per commit, message in the imperative ("Add …", "Fix …"), body
saying why. By contributing you agree your work is released under the MIT
licence.
