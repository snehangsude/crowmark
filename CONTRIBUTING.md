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
# UI in Chromium: a folder with playwright installed
mkdir -p ../pw && (cd ../pw && npm init -y && npm i playwright@1 && npx playwright install chromium)
PW_DIR=../pw python3 tests/ui/run_ui.py
python3 tests/docker/smoke.py     # the Docker image (needs Docker)
python3 tests/install/install_sh.py  # install.sh (macOS or Linux; shellcheck it too)
```

CI runs all of these on Linux, and `cargo test` plus a start-up check on
macOS and Windows.

The screenshots in `docs/images` come from the UI with the fakes (a small
web app repo and realistic cards): `PW_DIR=../pw python3 tests/ui/docs_shots.py`.
Look at each one before committing it.

## Ground rules

- **Your repo is only changed by Push branch.** Don't add code that writes to
  the user's repositories any other way.
- **Host git never reads a worktree.** Anything that checks out files or
  reads uncommitted changes in a crow runs inside the sandbox
  (`slot::ops::Shell`; the module keeps the name of the tool Crowmark grew
  out of). On the host, use `slot::git` (hardened) for commits
  and refs only.
- Agent output is untrusted: escape it in the UI (`E()`/`A()`, or `MD()` for
  markdown), quote it for shells (`sbx::shell_quote`), validate names before
  passing them to git (`git::valid_branch`).
- **Never write in a slot folder.** Import from slot only reads it (see
  `import.rs` and its test).
- New behaviour comes with a test: a unit test, or a scenario in
  `tests/e2e/modes_e2e.py` (the fake `claude` is steered by tags in card
  titles, see its docstring).
- Keep the UI text short and plain.

## Commits

One change per commit, message in the imperative ("Add …", "Fix …"), body
saying why. By contributing you agree your work is released under the MIT
licence.
