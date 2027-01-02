<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/logo-dark.svg">
    <img src="docs/images/logo.svg" alt="Crowmark logo: a geometric crow in flight" width="120" height="120">
  </picture>
</p>

# Crowmark

A board of cards per project, and Claude Code agents in Docker `sbx`
sandboxes that plan and build them. One Rust binary, one browser tab.

```
card → To do → worktree + read-only plan → you approve → build (manual | assisted | auto)
     → checks → reviewer → Ready → Send to my repo → Done (worktree removed)
```

Runs on macOS, Windows and Linux, wherever Docker's `sbx` runs (see
[Platforms](#platforms)). New here? The [quickstart](docs/quickstart.md)
walks you through a first card. Stuck? [Troubleshooting](docs/troubleshooting.md).
MIT licensed.

![The board](docs/images/1-board.png)

## Install

You need [`sbx`](https://docs.docker.com/sandboxes-cli/install/) (signed in
with `sbx login`), git, and a Claude account for Claude Code in the
sandboxes. Crowmark itself needs no Rust, Docker or admin rights:

```bash
# macOS (Apple silicon), Linux (x64, arm64)
curl -fsSL https://raw.githubusercontent.com/snehangsude/crowmark/main/install.sh | sh
```

```powershell
# Windows (x64), in PowerShell
irm https://raw.githubusercontent.com/snehangsude/crowmark/main/install.ps1 | iex
```

The installers download the latest
[release](https://github.com/snehangsude/crowmark/releases), check it
against the release's `SHA256SUMS`, and put `crowmark` in `~/.local/bin`
(Windows: `%LOCALAPPDATA%\Programs\crowmark`, added to your PATH).
`SHA256SUMS` comes from the same release as the binary, over the same
https: it shows the download arrived whole, not who built it.
`CROWMARK_VERSION=<tag>` picks a release. **If the releases page is
empty**, no version has been published yet and the installers stop with
"couldn't find the latest release": build from source, or on Linux use
[Docker](#docker). **If the macOS archive is missing** from a release, the
installer says it "isn't attached to the release yet": the macOS build is
added after the Linux and Windows ones, sometimes hours later. Try again
later, or build from source.

**From source** (Rust stable): `cargo build --release`, then use
`target/release/crowmark`.

## Start

```bash
crowmark doctor                # checks sbx, virtualization, git, the data dir
crowmark service install       # runs it now and at every login
crowmark token show            # open http://127.0.0.1:7878 and paste this
```

`crowmark service` is for you only, no admin rights: a systemd user unit on
Linux, a LaunchAgent on macOS, a Task Scheduler task on Windows. `crowmark
service status` shows whether it runs and where it logs; `crowmark service
uninstall` removes it. To run it in a terminal instead: `crowmark serve`.

Then **Add project** (top right) with the path to a git repo on your
machine. Your repo isn't touched: Crowmark clones it.

## Projects and crows

Each project gets a folder `~/crowmark/<name>/` with a `crow.toml`. A
**crow** is one sandbox's worth of working copies: a clone of each of the
project's repos, the cards' worktrees, and the sandboxes that work in them.
A project starts with crow 1; `crowmark add --to <workspace> --new-crow`
adds crow 2, 3, … for more room. Each crow is a workspace on the board:
crow 1's is named after the project, crow N's `<name>-c<N>`. In the
folder and workspace names the project's name is lower-cased and `_`, `.`
and spaces become `-` (`My.App_2` → `my-app-2`). A folder of that name
that Crowmark didn't make is never written into: pick another name.

The UI only shows crows when a project has more than one: a project with
one crow (the usual case) shows as the project and its sandboxes, with
Update, Stop/Start, max sandboxes and (under Settings) the mode cap on it. With two or more,
each crow is a **Copy N · separate clones** with its own controls.

```text
~/crowmark/<name>/        (CROWMARK_PROJECTS)
  crow.toml               prefix, memory, [[project]] repos, branches, skills, secrets
  hooks/<phase>/          post-clone, post-setup: scripts run when a crow is made
  runs/                   transcripts of headless runs
  crow-1/                 crow 1: shared with its sandboxes
    <name>/               the clone: the project's name when you give one, else the repo's
    trees/cm-<id>/        one worktree per card
    tasks/
  crow-2/ …
```

### Sandboxes of a crow

Crow N's sandboxes (its *agents*) are `crow-<prefix>-<N>-<n>`, all working
in the same `crow-N/` folder. Crowmark creates agent 1; any
`crow-<prefix>-<N>-<n>` you create yourself (`sbx create`) is used too. A
card goes to the agent with room (memory first, then the session cap per
sandbox) and stays there. When every agent is full, cards wait in To do.

A crow can also **grow on its own**: set `max_sandboxes` (1–8, default 1 =
never) with `crowmark set <ws> --max-sandboxes N` (or the API, or
`max_sandboxes` in crowmark.toml for workspaces defined there). When a card
waits only because every agent is full, and the crow has fewer than that
many, Crowmark makes the next one: same folder, same memory as agent 1,
and the project's post-setup hooks run for it (post-clone doesn't: nothing
is cloned). One at a time per crow; the card shows *making another
sandbox…* meanwhile. Never while the workspace is stopped (Stop)
or new cards are paused (Pause). If making one fails, the card says why and it's
tried again after 5 minutes.

An extra agent (2 and up) that ran no Claude session, Crowmark's or yours,
for 10 minutes is **stopped** (`sbx stop`), never removed: the next card
sent there starts it again. That applies to crows with `max_sandboxes`
above 1 and to any sandbox Crowmark made itself; agent 1 is never stopped
this way. Every sandbox made or stopped is in the journal
(`sandbox.created`, `sandbox.idle_stopped`).

Each running agent is looked at every 10 s with one small command inside
it (never a stopped one: that would start it): CPU and memory use, and
the Claude sessions in it, Crowmark's (plan, build, review, …) and the
ones you started by hand (`crowmark start`, or `claude` in a shell), with
the folder each works in. The UI (Fleet, and the **Running** column) and
`crowmark status` show them. Sessions
you started count against the sandbox's room unless the workspace sets
`count_external_sessions = false`.

Hooks get `CROW_ROOT`, `CROW_NUM`, `CROW_DIR`, `CROW_PREFIX`, `CROW_MODE`,
`CROW_PHASE` and, once the sandbox exists, `CROW_SANDBOX` (each also as
`SLOT_*`, for hooks written for the slot tool), plus the values in the
project folder's `.env.agents`.

Secret files are copied into each crow's clones (private to you, 0600) when
the crow is made. By convention the host file is a redacted copy
(`*.agents`): agents can read everything in their clone.

```toml
[[project.secrets]]
host = ".env.agents"   # on your machine: relative to the project folder, or absolute
clone = ".env"         # where it goes in the clone
```

### Importing from the slot tool

Crowmark grew out of a CLI called `slot`. It keeps to its own folders and
sandbox names, so the two don't clash. To bring a slot folder over:
**Add project → Import from slot**, or

```bash
crowmark add --import ~/my-slot            # the folder, or its sandbox.toml
crowmark serve --import ~/my-slot          # the same, on the way up (skipped once imported)
```

Crowmark only **reads** the slot folder: it never writes, creates, renames
or deletes anything in it. It makes `~/crowmark/<prefix>/` with a
`crow.toml` from the sandbox.toml (paths made absolute; `slot =` becomes
`clone =`), copies of its `hooks/` and root `.env.agents`, then crow 1 like
a new project. The slot folder's clones, worktrees and sandboxes stay as
they are and aren't used. Importing the same folder twice is refused.

Every `[[project]]` is checked first. One whose repo is gone (or isn't a
git repo) is left out of the new project and listed, with how to add it
later (`crowmark add <repo> --to <workspace>`); if none can be cloned,
nothing is made. A secret file that's missing is a warning, as for any
crow. A failed import leaves nothing behind, so you can just run it again.

## Using it

| You want to | UI | CLI |
|---|---|---|
| Add a project (or a repo to every crow of a workspace's project) | Add project | `crowmark add <repo> [--name n] [--to ws] [--memory 6g]` |
| Give a project another crow (separate clones) | — | `crowmark add --to <ws> --new-crow` |
| Let a crow make more sandboxes when full | — | `crowmark set <ws> --max-sandboxes N` |
| Import a slot tool folder | Add project → Import from slot | `crowmark add --import <dir>` |
| See projects, sandboxes, cards in flight | Fleet column | `crowmark status` |
| Bring clones up to date with your repos | Update | `crowmark pull <ws>` (also runs before each plan) |
| Plan a card | move it to To do | — |
| See a card's changes | Changes tab | `crowmark diff <card> [--stat]` |
| Send a card's branch to your repo | Send to my repo | `crowmark push <card> [--allow-secrets]` |
| Drive a build yourself | Continue myself, Reopen session | — |
| Get past a network block, login or refused tool | the card's Copy box, then Retry / Allow for this card | `sbx policy allow network <host>` (on your machine), `crowmark allow <card> '<rule>'` |
| Drive a card's live session from your terminal | Open in terminal | `crowmark attach <card>` (Ctrl+] detaches) |
| Claude Code in a sandbox, in your terminal (`--card`: its worktree and conversation, as Reopen) | — | `crowmark start <ws> [--card id] [--crow n] [--agent n]` |
| Stop a workspace's sandboxes (its cards wait) | Stop (Fleet) | `crowmark stop <ws>` |
| Let its cards run again | Start (Fleet) | `crowmark start-sandbox <ws>` |
| Check the machine | — | `crowmark doctor` |
| Run it in the background from login | — | `crowmark service install` / `status` / `uninstall` |

The CLI talks to the running server (`CROWMARK_URL`, default the `listen`
address) with your admin token. `crowmark <command> --help` for the rest.

**Modes.** *Manual*: you drive an interactive Claude Code session in the
Running column, a terminal like your own (arrow keys, Esc, Tab, Ctrl+C, paste
and colours work; click it to type, click outside to leave). To copy, select
text and press Ctrl+C (⌘C); if a drag selects nothing, Claude Code has the
mouse: hold Shift (Option on a Mac) while you drag. It ends when
Crowmark stops; **Reopen session** resumes the card's conversation (by id, so
`/resume` inside Claude Code lists it too). Only the build is manual: when you
leave the session (`/exit`) with changes, the plan's checks and the review run by
themselves and the card becomes Ready, or stops with what's wrong. Then you
reopen the session, or let a background build fix it; nothing builds unless you
ask. Reopening while they run stops them. The same goes for a build you took
over.
*Assisted* (default): it builds alone and stops for every question.
*Auto*: it also answers bounded technical questions (logged), and needs at
least one real check in the plan. Product calls always come to you.
In auto, the checks and the review run code the build can change, so read the
changes before you push.

**Your terminal.** `crowmark attach <card>` puts your terminal on a manual
card's live session (or a build you took over): the same session the
browser shows. Typing in either goes to the same Claude; several terminals
can attach at once. **Ctrl+]** detaches and leaves the session running.
**Open in terminal** (on the card and the session's pane) opens your terminal app running that
command for you: Linux `$TERMINAL` or the first common terminal found on
your desktop, macOS Terminal (or `$TERMINAL`, e.g. iTerm), Windows Windows
Terminal or a console window. Where it can't (Docker, no desktop), it shows
the command to paste. Tick **Open manual sessions in my terminal** (on a
manual card, or when you approve in manual) to have every manual session, take-over and reopen
open one by itself; off by default (`[defaults] open_sessions_in_terminal`).

**Approval** binds `(task, plan_hash, base_sha, mode, criteria_hash, budget,
models)`; the server recomputes it and refuses any change. The budget
(turns, minutes, dollars for the whole build) is optional; with no time
limit one run still stops after 12 hours. Pick a model per step under **Models & budget** (the ⓘ
explains each); the ± figure is a rough estimate against the defaults.

**Master agent** (Fleet → Open): looks at running cards every
`[master] watch_minutes` while something runs in the background (not for a
manual session), or when you ask. It can only pause new cards or
stop a stuck run of Crowmark's own: it can't approve, answer, type into sessions or
push.

## Safety

The short version; what holds and what doesn't is in [SECURITY.md](SECURITY.md).

- Your repo is only changed when you click **Send to my repo**: your repo
  fetches the branch from the clone (the clone never pushes), everything
  new is scanned for credentials, and your branch is created or
  fast-forwarded, never rewritten.
- Terraform files are built and reviewed like any others, but only you apply
  them. Background runs can't run terraform, tofu or terragrunt at all, and
  plan checks that name them are left to you. In a session you drive, Claude
  asks before every `plan`; `apply`, `destroy` and the like are denied.
- Agents can't run `git push` (denied in Claude Code) and get no Crowmark
  token or URL. A tool you allow for one card (`crowmark allow`) is
  journaled; `git push` and terraform can't be allowed. Crowmark never
  changes the sbx network policy: it shows the command for you to run. Git on your machine never reads a worktree they can write.
- **Credential scan** (pattern-based: cloud and API keys, private keys,
  `.env`, tfstate…): plans are masked; a build that adds one stops in Needs
  you; a push whose history holds one is refused unless you confirm.
- Auto needs a check that can fail (`true`, `x || true`, `x &` don't
  count); checks run with `pipefail`.
- The server listens on loopback only; every `/api` route needs the admin
  token or its browser session, except `/api/health` (for health checks)
  and `/api/session` (signing in). `journal.jsonl` is append-only, and state
  is replayed from it on restart.

The `git push`/terraform denials and the read-only planner are Claude Code
settings inside the sandbox: guardrails, not walls. The walls are the
sandbox itself and the push step.

## Docker

For **Linux hosts** only: on macOS and Windows, Docker runs containers in a
VM that can't reach the host's `sbx`, so install the binary there. The
image builds Crowmark itself (no Rust on the host); the sandboxes still run
on the host, through the host's `sbx`.

**Not verified yet:** driving a real sbx from inside the container has
never been run (the image is tested end to end with a fake sbx only). If
you try it, check step 5 first: that the host's `sbx` binary runs inside
the container, reaches its daemon through the socket, and is signed in (it
runs as your user id but with `HOME=/data`, so it may not find the login
it has on the host).

1. Clone and enter the repo:

   ```bash
   git clone https://github.com/snehangsude/crowmark && cd crowmark
   ```

2. Find the host's sbx and its socket, and export them with your user id
   (the container runs as you, so files it writes are yours):

   ```bash
   which sbx                      # e.g. /usr/local/bin/sbx
   sbx daemon status              # look for the socket path
   export SBX_BIN=$(which sbx) SBX_SOCK=/path/to/the/socket UID
   ```

3. Mount folders at the **same path** inside and out (sbx on the host
   mounts crow folders by path, and `crow.toml` holds absolute paths).
   `compose.yaml` mounts `~/crowmark`; create it first (`mkdir -p
   ~/crowmark`), and add a line under `volumes:` for each folder of repos
   you'll add (`- ${HOME}/code:${HOME}/code`) and any slot folder to
   import. The slot folder can be read-only (`…:ro`), unless the repos its
   `sandbox.toml` points to are inside it: Send to my repo writes to those.

4. Build and start it:

   ```bash
   docker compose up -d --build
   ```

5. Check it, and get the token:

   ```bash
   docker compose exec crowmark sbx version        # sbx reachable from the container?
   docker compose exec crowmark crowmark doctor
   docker compose exec crowmark crowmark token show
   ```

6. Open http://127.0.0.1:7878, paste the token, and **Add project** (or
   **Import from slot**) with the paths as mounted.

Data (board, journal, token) lives in the `crowmark-data` volume. The port
is published on the host's 127.0.0.1 only, and requests must name
`localhost` or a loopback address as their Host; to reach it by another name
(a reverse proxy, a LAN name), set `CROWMARK_ALLOWED_HOSTS` (see
`compose.yaml`). Run CLI commands as `docker compose exec crowmark crowmark
…` from this folder; that's also what Open in terminal gives you to paste.

## Config

Optional. [`crowmark.example.toml`](crowmark.example.toml) documents every
field; `crowmark check` validates a file (its syntax, keys and values,
not whether the folders and sandboxes exist: that's `crowmark doctor`).
CLI commands exit 0 when done and 2 when refused or failed; see
[docs/api.md](docs/api.md#the-cli).

| Variable | Default |
|---|---|
| `CROWMARK_CONFIG` | `crowmark.toml` (in the current folder) |
| `CROWMARK_DATA` | Linux `~/.local/share/crowmark`, macOS `~/Library/Application Support/crowmark`, Windows `%APPDATA%\crowmark` (Docker: `/data`) |
| `CROWMARK_LISTEN` | `127.0.0.1:7878` |
| `CROWMARK_PROJECTS` | `~/crowmark` (where Add project and imports put project folders) |
| `CROWMARK_ADMIN_TOKEN` | unset: the token is made on first start and kept in `admin.token` in the data dir (private to you). When set (16+ characters), that is the token, for the server and the CLI alike: the CLI doesn't fall back to `admin.token` |
| `CROWMARK_URL` | for the CLI: the server's address (https, or http to localhost only) |
| `CROWMARK_ALLOWED_HOSTS` | none: extra `Host` names to accept, comma-separated (for a reverse proxy) |
| `CROWMARK_SBX` | `sbx` (the sbx program; tests point it at a fake) |
| `CROWMARK_IDLE_STOP_SECS` | `600`: how long an extra agent sandbox may sit idle before it's stopped |
| `CROWMARK_SAMPLE_SECS` | `10`: how often each running agent sandbox's usage and sessions are read |
| `CROWMARK_TAKEOVER_WAIT_SECS` | `120`: how long **Continue myself** waits for a running build step to finish before stopping it |
| `CROWMARK_SKIP_KVM_CHECK`, `CROWMARK_TEST_HOLD` | tests only, never in real use |

`crowmark token rotate` replaces the token and signs every browser out;
restart the server to apply it.

## Tests

No real sbx or Claude account needed: the tests use fakes. `cargo test`
runs the unit tests; [CONTRIBUTING.md](CONTRIBUTING.md) lists the
end-to-end (`tests/e2e/e2e.py`, `modes_e2e.py`, `edge_e2e.py`, edge
cases written from the docs alone, and `contract_e2e.py`, every route of
docs/api.md as documented), UI, Docker and installer tests. CI runs all of them on Linux,
and the unit tests and a start-up check on Windows, on every push. The macOS
unit tests and start-up check run weekly and on demand, since GitHub's macOS
runners are often short; release tags build the macOS binary too.

## Platforms

Crowmark runs wherever `sbx` does. Docker Desktop isn't needed on any of
them.

| | sbx needs | Crowmark status |
|---|---|---|
| macOS 14+, Apple silicon | Hypervisor.framework | unit tests and a start-up check in CI (weekly) |
| Windows 11, x64 | Windows Hypervisor Platform | unit tests and a start-up check in CI |
| Linux x64/arm64 (e.g. Ubuntu 24.04) | KVM (`/dev/kvm`, your user in the `kvm` group) | full test suite against a fake sbx |

The server, git, sessions and the CLI are the same code on all three. Not
yet run for real on any of them: a real `sbx` (the big one), Open in
terminal's terminal apps and desktops, the macOS LaunchAgent and the
Windows logon task, the Docker image driving the host's sbx, and the
installers against a published release. Details:
[SECURITY.md](SECURITY.md#not-verified-yet).

## Licence

MIT, see [LICENSE](LICENSE). Bundled third-party files: [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
