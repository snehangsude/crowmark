# Security

## Reporting a problem

Please report vulnerabilities privately, through GitHub's **Report a
vulnerability** button on this repository (Security tab), not in a public
issue. Expect a first reply within a week.

## What Crowmark protects

Crowmark runs AI coding agents on your code. The agents run inside Docker
`sbx` microVM sandboxes; Crowmark runs on your machine and is the only thing
that touches your real repositories. The aim: **an agent that goes wrong (bad
instructions, a malicious repo, a prompt injection) can damage its sandbox,
not your machine or your repos.**

What enforces that:

| Boundary | How |
|---|---|
| Sandbox ↔ your machine | `sbx` microVMs. The crow's folder (`<project>/crow-N/`: clones, worktrees) is shared with its sandboxes; nothing else of yours is. |
| Sandbox → your repos | Only **Send to my repo**, which you click. Crowmark notes your repo's branch and tag tips, then your repo fetches the branch's commit from the clone into a holding ref (`refs/crowmark/incoming/…`): the clone never pushes, so its config (URL rewrites, remotes) isn't used. No tags are sent; if any other ref changes meanwhile, the push is refused. Everything new to your repo is scanned for credentials: each commit's changes (binary and UTF-16 files as text, merges against their first parent), file names, messages, authors and committers. Terraform files anywhere in it need a session you drove. Then your branch is created or fast-forwarded (never rewritten). |
| Shared folder → host git | Agents can write the clones' `.git` (config, hooks, attributes). Crowmark never runs git on your machine in a way that reads those: checkouts, status and worktree diffs run inside the sandbox; on your machine git only reads commits and refs, with hooks, fsmonitor, external diff, textconv, pagers, submodules, replace refs (`GIT_NO_REPLACE_OBJECTS`) and non-file transports switched off. On the clone's side of a push only `git upload-pack` runs. Clones are made without hard links, so a sandbox can't edit your repo's object files. |
| Browser/network → Crowmark | Listens on loopback only (inside the Docker image: published on the host's 127.0.0.1). Every `/api` route needs the admin token or a browser session (HMAC-signed, HttpOnly, SameSite=Strict, Origin-checked; cross-site requests refused). WebSocket handshakes (`crowmark attach`, the Session box's terminal) count as state-changing: a browser session needs this host's Origin, so another site can't open one. Agent text is escaped or sanitised (DOMPurify; no forms, images or styles). |
| Import from slot | The slot tool's folder is only read (its sandbox.toml, hooks, `.env.agents` and the secret files it lists), never written; its clones and sandboxes aren't used. A test hashes the folder before and after an import. |
| Secrets you give agents | `[[project.secrets]]` files are copied into the clone private to you (0600), and never through a symlink the repo planted. |
| Crowmark's own files | Token, journal and run logs are private to you (0600/0700 on macOS and Linux; your user profile's ACLs on Windows). |

## Guardrails, not walls

These are Claude Code settings inside the sandbox. They stop mistakes; an
agent determined to get round them (or one that rewrites the sandbox's own
Claude Code) can:

- `git push` and terraform/tofu/terragrunt are denied by prefix rules
  (`Bash(git push:*)`).
- A background build that Claude Code refuses a tool stops for you. **Allow
  for this card** (or `crowmark allow <card> '<rule>'`) adds that rule to
  the card's `--allowedTools` for its later headless runs only, and is
  journaled (`tool.allowed`, with who allowed it). The hard denies stay:
  a rule that would cover `git push` or terraform/tofu/terragrunt
  (including `Bash`, `Bash(git:*)` and the like) is refused, and the
  `--disallowedTools` denies are passed on every run regardless.
- When the sbx firewall blocks a host, Crowmark shows the `sbx policy allow
  network <host>` command for you to run on your machine; it never runs
  `sbx policy` itself. Blocks reported as corporate or system policy get no
  command (ask your IT team).
- The planner and reviewer get read-only tools.
- Budgets (turns, dollars) are read from what Claude Code reports. The time
  limit is enforced by Crowmark.

Crowmark also answers one Claude Code question for you: before an
interactive session starts in a card's worktree (a manual build, Continue myself,
Reopen, `crowmark start --card`), it marks that worktree and its project's
clone as trusted in Claude Code's config inside the sandbox
(`projects["<path>"].hasTrustDialogAccepted` in `~/.claude.json` there), so
the session doesn't open on "Trust this repository?". That dialog is there
so a repo you just downloaded can't run its settings and hooks unasked.
Here Crowmark made these folders itself, from your own repos, and anything
they run runs inside the sandbox. Only those folders are marked, and only in
the sandbox's config (everything else in it is kept); your machine's Claude
Code config isn't touched. Headless runs (`claude -p`) never ask.

So: keep credentials that could push or deploy **out of the sandbox** (use
the sbx network policy to block what agents shouldn't reach), and treat every
pushed branch as code to review.

## Known limits

- The credential scan is pattern-based. It catches common key formats, not
  everything. UTF-16 is read by dropping NUL bytes, so other encodings (or a
  key split across lines) get through. The check when a build finishes
  covers its net change and file names; earlier commits, messages and
  authors are checked at push.
- Transcripts are stored as the agent wrote them (a line over 4 MB is
  dropped). If an agent prints a secret it can read, it's in the run log
  (private to you) and the UI.
- A build's first prompt is passed to `sbx` on the command line, so other
  users of your machine could see it in the process list.
- The master agent reads agent-written text; a prompt injection there can
  make it pause dispatch or stop headless cards. That's the worst it can do.
- Auto mode's "needs a real check" test is a heuristic: checks that always
  pass (`true`, `x || true`, `x &`…) are rejected, and checks run with
  `pipefail`, but checks and the review run code the builder can edit, in
  the same sandbox, so a builder can make them pass. Auto mode relies on
  the push gate, not on them.
- Cancel (and stopping a session) finds the agent's process inside the
  sandbox by a pidfile, which the agent could rewrite. It can then miss the
  process or stop another one in that sandbox.
- The Changes tab shows the branch's changes since it forked from your base
  branch. The push scan covers every commit your repo doesn't have yet;
  the two can differ.
- `crowmark token rotate` takes effect after a restart.
- Block stops are read from agent output, which the agent controls: it
  can print a fake "Blocked by network policy" for a host it wants you to
  allow, or a sign-in link of its choosing. Hosts are limited to letters,
  digits, dots and dashes (nothing a shell would run), links to http(s),
  opened in a new tab without access to Crowmark's page; still, read the
  host or link before you act on it.
- `crowmark attach` and the Session box's terminal send your keystrokes
  to the session as they are (control keys included): the checks on the
  text view's message box (length, no control characters) don't apply to
  them. They take the admin token or your browser session (this host's
  Origin), like every other route, over plain `ws://` to this machine only.
- Open in terminal starts your terminal app with the server's URL and the
  path of the admin token's file on its command line, not the token. If
  the token is set with CROWMARK_ADMIN_TOKEN instead, the terminal gets it
  in its environment (as children of the server do anyway). On macOS the
  command goes through a `.command` file (private to you, in the data
  dir) that deletes itself when Terminal runs it.

## Not verified yet

Crowmark is tested end to end against a fake `sbx` and a fake Claude Code.
Not yet run for real:

- a real `sbx` (`exec`/`create`) on macOS, Windows and Linux, and how each
  mounts the crow folder (Crowmark expects the same relative layout inside);
- Claude Code's `--tools ""`, `--disallowedTools` and
  `CLAUDE_CODE_SUBAGENT_MODEL` as used here;
- the exact texts of block stops: sbx's block and approval messages as a
  command inside the sandbox sees them, Claude Code's permission-refusal
  wording and `permission_denials`, and real login prompts. The detectors
  (`src/blocks.rs`) are written from documented formats and tested with
  samples;
- the trust record in other Claude Code versions: checked against 2.1.358
  on Linux (outside a sandbox), where answering Yes from a worktree records
  its main clone, and an entry for either the worktree or the clone stops
  the dialog. Crowmark writes both;
- the Docker image driving the host's `sbx` (socket, login, mounts);
- Open in terminal with real terminal apps and desktops (tested with a fake
  terminal on Linux): the Linux terminals and Wayland/X11, macOS Terminal
  and iTerm, Windows Terminal and the console;
- `crowmark service` on macOS (LaunchAgent) and Windows (logon task): the
  files it writes are tested on every OS, but launchctl and schtasks haven't
  been run. The Linux unit is tested against a fake systemctl.
- `install.ps1` beyond a parse check (`install.sh` is run against a local
  copy of the releases on Linux and macOS), and both against the real
  releases page, which has no release yet.
