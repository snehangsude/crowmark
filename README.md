# Crowmark

A board of cards per project, and Claude Code agents in Docker `sbx`
sandboxes that plan and build them. One Rust binary, one browser tab.

```
card → To do → worktree + read-only plan → you approve → build (manual | assisted | auto)
     → checks → reviewer → Ready → Push branch → Done (worktree removed)
```

Runs on macOS, Windows and Linux, wherever Docker's `sbx` runs (see
[Platforms](#platforms)). New here? Read the [quickstart](docs/quickstart.md).
MIT licensed.

## Start

You need [`sbx`](https://docs.docker.com/sandboxes-cli/install/) (signed in
with `sbx login`), git, and a Claude account for Claude Code in the sandboxes.

Install Crowmark. No Rust, Docker or admin rights needed:

```bash
# macOS (Apple silicon), Linux (x64, arm64)
curl -fsSL https://raw.githubusercontent.com/snehangsude/crowmark/main/install.sh | sh
```

```powershell
# Windows (x64), in PowerShell
irm https://raw.githubusercontent.com/snehangsude/crowmark/main/install.ps1 | iex
```

It downloads the latest [release](https://github.com/snehangsude/crowmark/releases),
checks it against the release's `SHA256SUMS`, and puts `crowmark` in
`~/.local/bin` (Windows: `%LOCALAPPDATA%\Programs\crowmark`, added to your
PATH). `CROWMARK_VERSION=v0.1.0` picks a version. Or download the archive
for your OS from the releases page yourself.

Then:

```bash
crowmark doctor                # checks sbx, virtualization, git
crowmark service install       # runs it now and at every login
crowmark token show            # open http://127.0.0.1:7878 and paste this
```

`crowmark service` registers Crowmark for you only: a systemd user unit on
Linux, a LaunchAgent on macOS, a Task Scheduler task on Windows.
`crowmark service status` shows whether it runs and where it logs;
`crowmark service uninstall` removes it. To run it in a terminal instead:
`crowmark serve`.

**From source** (Rust stable): `cargo build --release`, then use
`target/release/crowmark` the same way.

Then **Add project** (top right) with a path to a git repo. Crowmark makes a
project folder `~/crowmark/<name>/` with a `crow.toml` and crow 1: a clone of
your repo and its own sandbox.

### Projects and crows

A **crow** is one sandbox's worth of working copies: a clone of each of the
project's repos, the cards' worktrees, and the sandboxes that work in them.
A project starts with crow 1; add more for more room (`crowmark add --to
<workspace> --new-crow`, numbered 2, 3, …). Each crow is a workspace: crow 1's
is named after the project, crow N's `<name>-c<N>`, and its repos get their
own board projects (`<name>-c<N>/<repo>`).

```text
~/crowmark/<name>/        (CROWMARK_PROJECTS)
  crow.toml               prefix, memory, [[project]] repos, branches, skills, secrets
  hooks/<phase>/          post-clone, post-setup: scripts run when a crow is made
  runs/                   transcripts of headless runs (outside the sandboxes)
  crow-1/                 crow 1: mounted into its sandboxes
    <repo>/               the clone
    trees/cm-<id>/        one worktree per card
    tasks/
  crow-2/ …
```

Crow N's sandboxes are `crow-<prefix>-<N>-<agent>`. Crowmark creates agent 1;
any `crow-<prefix>-<N>-<n>` you create yourself (`sbx create`) is used too.
Hooks get `CROW_ROOT`, `CROW_NUM`, `CROW_DIR`, `CROW_PREFIX`, `CROW_MODE`,
`CROW_PHASE` and, after the sandbox exists, `CROW_SANDBOX`; each also as
`SLOT_*` with the same value (`SLOT_ROOT`, `SLOT_NUM`, …), for hooks written
for the slot tool. Values in the project folder's `.env.agents` are set too
(the variables above win).

Secret files go into each crow's clones (private to you, 0600) when the crow
is made:

```toml
[[project.secrets]]
host = ".env.agents"   # on your machine: relative to the project folder, or absolute
clone = ".env"         # where it goes in the clone (relative)
```

`slot = ".env"` (the slot tool's name for `clone`) is read the same way;
Crowmark writes `clone`. By convention the host file is a redacted copy
(`*.agents`): agents can read everything in their clone.

### Coming from the slot tool

Crowmark grew out of a CLI called `slot`, and keeps to its own folders and
sandbox names, so the two don't clash. To bring a slot folder over, import
it: **Add project → Import from slot**, or

```bash
crowmark add --import ~/my-slot            # the folder, or its sandbox.toml
crowmark serve --import ~/my-slot          # the same, on the way up (skipped once imported)
```

Crowmark only **reads** the slot folder: it never writes, creates, renames or
deletes anything in it. It makes `~/crowmark/<prefix>/` with a `crow.toml`
from the sandbox.toml (repo and secret paths made absolute, so they still
point where they did; `slot =` becomes `clone =`), a copy of its `hooks/`
and of its root `.env.agents` (the redacted values, private to you), then
crow 1 like a new project (clones, secrets, hooks, sandbox). Imported hooks
still get the `SLOT_*` variables they were written for. The slot folder's clones, worktrees
and sandboxes stay as they are and aren't used. Crowmark remembers the import
(`workspaces.json` in the data dir); importing the same folder again is
refused.

## Using it

| You want to | UI | CLI |
|---|---|---|
| Add a project (a new repo, or a repo into a workspace: every crow of its project) | Add project | `crowmark add <repo> [--to ws] [--memory 6g]` |
| Give a project another crow (its own clones and sandbox) | — | `crowmark add --to <ws> --new-crow` |
| Import a folder of the slot tool | Add project → Import from slot | `crowmark add --import <dir>` |
| See projects, sandboxes, cards in flight | top bar | `crowmark status` |
| Bring clones up to date with your repos | Update | `crowmark pull <ws>` (also runs before each plan) |
| Plan a card | move it to To do | — |
| See a card's changes | Changes tab | `crowmark diff <card> [--stat]` |
| Send a card's branch to your repo | Push branch (Ready cards) | `crowmark push <card>` |
| Work in a sandbox yourself | Take over / Open session (in the browser) | `crowmark start <ws> [--card id] [--crow n] [--agent n]` (in your terminal) |
| Drive a card's live session from your own terminal | Open in terminal (Session box) | `crowmark attach <card>` (Ctrl+] detaches) |
| Stop a project's sandboxes (its cards wait) | Stop sandbox | `crowmark stop <ws>` |
| Let its cards run again | Start sandbox | `crowmark start-sandbox <ws>` |
| Check the machine | — | `crowmark doctor` |
| Run it in the background from login | — | `crowmark service install`, `status`, `uninstall` |

The CLI talks to the running server (`CROWMARK_URL`, default the `listen`
address) with your admin token.

**Modes.** Manual: you drive an interactive Claude Code session, in the
card's pane. It runs in a terminal inside Crowmark (no tmux needed), and ends
when Crowmark stops; Reopen continues it. Assisted (default):
it builds alone and stops for every question. Auto: it also answers bounded
technical questions (logged), and needs at least one real check in the
plan. Product calls always come to you. Any terraform → manual. In auto,
the checks and the review run code the build can change, so read the
changes before you push.

**Your terminal.** `crowmark attach <card>` puts your terminal on a manual
card's live session (or a build you took over): the same session the
browser shows, a second window onto it. Typing in either goes to the same
Claude; colours, keys and Ctrl+C work as in any terminal. Several terminals
can attach at once. The session takes the size of the terminal that
attached or typed last, and goes back to its own when the last one
detaches (the browser view follows). **Ctrl+]** detaches and leaves the
session running; when the session ends, `attach` says so and exits.
Attaching and detaching are journaled; what you type isn't.

**Open in terminal** (on a live session) does that for you: Crowmark opens
your terminal app running `crowmark attach <card>` (with the server's URL
and the path of the admin token's file; never the token itself). Linux:
`$TERMINAL`, else the first of x-terminal-emulator, gnome-terminal,
konsole, kitty, alacritty, wezterm, xterm, on your desktop (DISPLAY or
WAYLAND_DISPLAY). macOS: Terminal (or the app named in `$TERMINAL`, e.g.
iTerm). Windows: Windows Terminal, else a console window. In the Docker
image, or with no desktop, it shows the command to paste instead (`docker
compose exec crowmark crowmark attach …` for the image). Tick **Open manual
sessions in my terminal** (Session box, or the approval card) and every
manual session, take-over and reopen opens one by itself. It's off by
default (`[defaults] open_sessions_in_terminal` in crowmark.toml); the
switch overrides that and is kept across restarts (in the journal).

As a service, Crowmark opens windows on your desktop too: a LaunchAgent
(macOS) and a logon task (Windows) run in your session. A systemd user
unit (Linux) may start before your desktop does, so Crowmark reads DISPLAY
and the rest from the user manager when it opens a window; if your desktop
doesn't put them there, `crowmark service install` says so and gives the
`systemctl --user import-environment …` line to run.

**Approval** binds `(task, plan_hash, base_sha, mode, criteria_hash, budget,
models)`. The server recomputes it, and any change is refused. The budget
(turns, minutes, dollars for the whole build) is optional and off by default;
set any part on the approval card. With no time limit, one run still stops
after 12 hours. Pick a model per step (balloons explain each step).
The ± figure is a rough estimate against the defaults.

**Agents** of a crow: every `crow-<prefix>-<crow>-<n>` sandbox is used. A card
goes to the one with room and stays there. Sessions you open by hand count
against the memory limit.

**Master agent** (right-hand tab): watches running cards every
`[master] watch_minutes`, or when you ask. It can only pause dispatch or stop
a stuck headless run. It can't approve, answer, type into sessions or push.

## Safety

What holds, and what doesn't, in more detail: [SECURITY.md](SECURITY.md).

- Your repo is only changed when you click **Push branch**. Crowmark notes
  your repo's branch and tag tips, then your repo fetches the branch's
  commit from the clone into a holding ref (the clone doesn't push, so its
  config can't send it elsewhere). No tags come with it; if any other ref
  of your repo changes meanwhile, the push is refused. Everything your repo
  didn't have is scanned: each commit's changes (binary and UTF-16 files as
  text, merges against their first parent), file names, messages, authors
  and committers. Then your branch is created or fast-forwarded, never
  rewritten.
- A build that changed terraform stops in Needs you. Terraform files
  anywhere in the pushed history go out only after a session you drove
  (manual, or taken over).
- Agents can't run `git push` (denied in Claude Code), and get no Crowmark
  token or URL.
- Git on your machine never reads a worktree the agents can write. Checkouts
  and worktree diffs run inside the sandbox; your machine reads only commits,
  with git's hooks, fsmonitor and diff drivers off and replace refs ignored
  (`GIT_NO_REPLACE_OBJECTS`). Clones don't share object files with your repo.
- **Credential scan** (pattern-based: AWS, GCP, GitHub, Anthropic, OpenAI,
  Slack, Stripe, private keys, `.env`, tfstate…): plans are masked; a build
  that adds one (in a file or a file name) stops in Needs you; a push whose
  history holds one is refused unless you confirm (journaled as
  `secrets_overridden`).
- The Changes tab shows the branch's changes since it forked from your base
  branch, uncommitted work included.
- Checks run with `pipefail`. Auto needs a check that can fail: `true`,
  `x || true`, `x; true`, `x &` and the like don't count.
- One worktree and branch per card (`cm-<id>`). The reviewer gets its own
  worktree at the build's commit.
- The server listens on loopback only. Every `/api` route needs the admin
  token or its browser session (HttpOnly, SameSite=Strict, Origin-checked).
- `journal.jsonl` is append-only. State is replayed from it on restart.
- Ctrl+C stops Crowmark promptly; it doesn't wait for headless runs. The
  next start stops any runs left over inside the sandboxes.

The `git push`/terraform denials and the read-only planner are Claude Code
settings inside the sandbox: guardrails, not walls. The walls are the
sandbox itself and the push step above.

## Docker

For **Linux hosts** only. Docker on macOS and Windows runs containers in a
VM, which can't reach the host's `sbx`; there, install the binary (see
[Start](#start)).

```bash
docker build -t crowmark .
docker compose up -d
docker compose exec crowmark crowmark token show
```

The image holds the binary and git. Sandboxes still run on the
**host** through the host's `sbx`:

- Mount the projects folder (and any slot folder you import, read-only if
  you like) at the **same path** inside the container. sbx mounts crow
  folders by path.
- Mount the host's `sbx` binary and its socket (`SBX_BIN`, `SBX_SOCK` in
  `compose.yaml`).
- The port is published on the host's 127.0.0.1 only.
- Requests must name `localhost` or a loopback address as their Host, as
  outside Docker. To reach it by another name (a reverse proxy, a LAN name),
  set `CROWMARK_ALLOWED_HOSTS` (see `compose.yaml`).

Data (board, journal, token) lives in the `crowmark-data` volume.

Driving the host's sbx from inside a container is **not yet verified** with a
real sbx (no KVM where this was built). Until it is, run the binary directly
on the host.

## Config

Optional. `crowmark.example.toml` documents every field.
`crowmark check` validates a file.

| Variable | Default |
|---|---|
| `CROWMARK_CONFIG` | `crowmark.toml` |
| `CROWMARK_DATA` | Linux `~/.local/share/crowmark`, macOS `~/Library/Application Support/crowmark`, Windows `%APPDATA%\crowmark` (Docker: `/data`) |
| `CROWMARK_LISTEN` | `127.0.0.1:7878` |
| `CROWMARK_PROJECTS` | `~/crowmark` (where Add project and imports put project folders) |
| `CROWMARK_ADMIN_TOKEN` | `admin.token` in the data dir (private to you) |
| `CROWMARK_URL` | for the CLI: the server's address (https, or http to localhost only) |
| `CROWMARK_ALLOWED_HOSTS` | none: extra `Host` names to accept, comma-separated (for a reverse proxy) |
| `CROWMARK_SBX` | `sbx` (tests point it at a fake) |
| `CROWMARK_SKIP_KVM_CHECK` | tests only, never in real use |
| `CROWMARK_TEST_HOLD` | tests only: a folder of files that pause an approval mid-way |

`crowmark token rotate` replaces the token. Restart the server to apply it.

## Tests

```bash
cargo test                       # unit tests
python3 tests/e2e/e2e.py         # dispatcher, sessions, admission, restarts (fake sbx/claude)
python3 tests/e2e/modes_e2e.py   # modes, checks, reviewer, push/pull/diff, secrets, agents, master, add project, CLI, live stream
python3 tests/ui/run_ui.py       # the UI in Chromium (PW_DIR = folder with playwright)
python3 tests/docker/smoke.py    # the Docker image end to end
python3 tests/install/install_sh.py  # install.sh against a local copy of the releases
```

`ONLY=name1,name2` runs a subset of `modes_e2e.py` scenarios. CI runs all of
these on Linux, and the unit tests and a start-up check on macOS and Windows.
See [CONTRIBUTING.md](CONTRIBUTING.md).

## Platforms

Crowmark runs wherever `sbx` does:

| | sbx needs | Crowmark status |
|---|---|---|
| macOS 14+, Apple silicon | Hypervisor.framework | builds and type-checks; not yet run against a real sbx |
| Windows 11, x64 | Windows Hypervisor Platform | builds and type-checks; not yet run against a real sbx |
| Linux x64/arm64 (e.g. Ubuntu 24.04) | KVM (`/dev/kvm`, your user in the `kvm` group) | full test suite against a fake sbx; not yet run against a real sbx |

Docker Desktop isn't needed on any of them. Everything Crowmark itself does
(the server, git, sessions) is the same code on all three. What's left to
prove is the real `sbx` on each: see "Not verified yet" in
[SECURITY.md](SECURITY.md#not-verified-yet).

## Licence

MIT, see [LICENSE](LICENSE). Bundled third-party files: [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
