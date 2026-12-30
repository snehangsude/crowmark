# Troubleshooting

Start with `crowmark doctor` (in Docker: `docker compose exec crowmark
crowmark doctor`). It checks sbx, virtualization, git, the data dir, and
each project's `crow.toml`, sandbox and clones, and says what to do about
anything marked ✗.

## The installer stops

- **couldn't find the latest release**: no release is published yet. Build
  from source (`cargo build --release`), or on Linux use Docker.
- **the macOS build for v… isn't attached to the release yet**: the release
  is out, but its macOS archive comes later than the Linux and Windows ones
  (GitHub's macOS build machines are sometimes all busy). Try again later,
  pick an earlier release with `CROWMARK_VERSION=<tag>`, or build from
  source.
- **checksum mismatch** / **isn't listed in SHA256SUMS**: the download
  doesn't match the release's `SHA256SUMS`, so nothing was installed. Try
  again in a few minutes (the release may be mid-update); if it persists,
  open an issue.

## `crowmark doctor` fails

| ✗ | What to do |
|---|---|
| `` `sbx` is not on PATH `` | [Install sbx](https://docs.docker.com/sandboxes-cli/install/), then `sbx login`. If it lives somewhere unusual, set `CROWMARK_SBX` to its path. |
| `sbx` installed but didn't respond | `sbx login`, then `sbx daemon status`. |
| sbx daemon is the same version as sbx | sbx was updated but its daemon wasn't restarted (below). |
| KVM: no `/dev/kvm` (Linux) | Turn on virtualization in the firmware; inside a VM, turn on nested virtualization on its host. `lsmod \| grep kvm` should list it. |
| KVM: no permission (Linux) | `sudo usermod -aG kvm $USER`, then log out and back in. |
| Apple silicon (macOS) | sbx needs an M-series Mac on macOS 14+. |
| data dir | Make it writable, or point `CROWMARK_DATA` (or `data_dir` in crowmark.toml) somewhere that is. |
| `<workspace>: sandbox crow-…` | The crow's sandbox is gone: add the project again (or remove `crow-N/` and add the crow again). |
| `<workspace>: your repo …` | The repo moved: fix its `path` in the project's `crow.toml`. |

On Windows, doctor leaves the Windows Hypervisor Platform check to sbx: if
sandboxes won't start, turn that Windows feature on.

The service keeps the `PATH` it was installed with. If you install sbx (or
move it) afterwards, run `crowmark service install` again.

## sbx was updated and its daemon needs a restart

After an sbx update, every sandbox command fails until its daemon is
restarted, and sbx wants you to confirm that in a terminal. Crowmark says:

> sbx was updated and its daemon needs a restart (client v0.57.0, daemon
> v0.47.0). Run `sbx daemon restart` in a terminal — note it stops every
> running sandbox, including ones you use outside Crowmark — then try again.

Crowmark never restarts the daemon itself, because of what that stops. Run
`sbx daemon restart` when that's fine, then repeat what failed: adding a
project or importing just works again (a failed one leaves nothing behind),
and cards waiting for the sandbox carry on. `crowmark doctor` shows it as a
✗ line, and the UI as **sbx needs a restart** (top bar and above the board).

## Import from slot leaves projects out

Each `[[project]]` in the slot folder's `sandbox.toml` is checked before
anything is made. One whose repo path doesn't exist (moved or deleted) or
isn't a git repository is left out, and the import says which and why (the
new `crow.toml` lists them in a comment). The rest is imported. To add one
later, put the repo back (or find where it went) and run
`crowmark add <repo> --to <workspace>` (or **Add project → Repo into a
workspace**). If none of the projects can be cloned, nothing is imported:
fix the paths in `sandbox.toml` and import again.

A failed import leaves no project folder or sandbox behind, so running it
again works. A folder left by an older Crowmark, or by an import that was
killed halfway, is cleared on the next try if it's clearly that (its
`crow.toml` starts with `# Imported from the slot folder <same folder>`,
no workspace uses it and it holds no card worktrees). A folder Crowmark
didn't make is never touched: you get "already exists".

## A card stays in To do

The reason is shown under the card on the board, and in the card's
**Your call** bar ("Waiting: …"). `crowmark status` prints it too.

- **sandbox stopped**: someone pressed Stop on its project (or on its copy,
  when a project has several). Press **Start** in the Fleet column, or `crowmark start-sandbox <workspace>`.
- **paused: no new cards start**: press **Resume** above the board (or
  Resume in the Fleet column). The master agent can pause it too; its page
  (Fleet → Master agent → Open) says why.
- **sessions already running** / **one more session would use about N GB**
  / **all N sandboxes are full**: every sandbox of the crow is full. The
  Fleet column (and `crowmark status`) lists what runs in each, including
  sessions you opened by hand (they count too). Wait for a card to finish,
  close sessions of yours, or make room: let the crow grow
  (`crowmark set <workspace> --max-sandboxes 2`), create an agent sandbox
  yourself (`sbx create` one named `crow-<prefix>-<N>-<n>`), or add another
  crow (`crowmark add --to <workspace> --new-crow`).
- **making another sandbox…**: the crow is getting another agent sandbox
  (its `max_sandboxes` allows it); creating one can take a minute.
- **…; couldn't make another sandbox: …**: creating it failed (the reason
  follows; often a leftover sandbox or network with that name, see
  `sbx ls`). It's tried again after 5 minutes; the journal has
  `sandbox.create_failed`.

## A sandbox stopped by itself

An extra agent sandbox (2 and up) with no Claude session in it for 10
minutes is stopped to free its memory: the journal says
`sandbox.idle_stopped`. Nothing is lost; the next card sent there (or
`crowmark start <ws> --agent <n>`) starts it again. Agent 1 is never
stopped this way. Crowmark never removes a sandbox: `sbx rm` one yourself
if you no longer want it (and lower `max_sandboxes`, or it's made again
when the crow is full).

## CPU or memory shows "—"

Usage is read from inside each **running** agent sandbox every 10 s
(`/proc/stat`, `/proc/meminfo`, `pgrep`). A stopped sandbox isn't read,
since that would start it, and nothing shows until the first reading.
If it stays empty for a running one, `sbx exec <sandbox> bash -c 'head -1
/proc/stat; pgrep -x claude'` shows what failed.

A card shown as **Blocked** couldn't get a worktree (or its project has no
workspace). The card says why; fix that and press **Retry**.

## A card stopped: Network blocked

The sbx firewall refused a host the build needed (e.g. `pip install`
reaching `pypi.org`). The card shows the command to run **on your machine**
(not in the sandbox), with a Copy button:

```bash
sbx policy allow network pypi.org
sbx policy approval ls        # when it says "Approval required"
```

Then press **Retry**: the build carries on and is told the host was allowed.
Crowmark never runs `sbx policy` itself. If the block says `origin:
corporate policy` or `system policy`, your organisation or the system set
it: there's no command to run; ask your IT team, or **Continue myself**.
In a manual session the same block shows as a note above the terminal;
allow the host, then try again in the session. `sbx policy log` on your
machine lists recent blocks.

## A card stopped: Login needed

A command in a background build was waiting for a sign-in in a browser
(`gh auth login`, a device code, an OAuth link). The run was stopped
rather than left waiting. Open the link on the card (it opens in a new
tab), or **Continue myself** and run the login in the session's terminal
(`crowmark attach <card>`); then **Retry**. Better: give the sandbox the
credentials it needs up front (`[[project.secrets]]`, or `sbx secret`).

## A card stopped: Tool not allowed

Claude Code refused a tool the build isn't allowed (it runs with a fixed
`--allowedTools` list). **Allow for this card**, or on the command line
`crowmark allow <card> 'WebFetch(domain:docs.rs)'`, adds that rule for this
card's later runs only and carries on. `git push` and terraform/tofu/
terragrunt can't be allowed (the API answers 409): the card says why and
offers **Continue myself**.

## A plan fails

The card turns **Failed** (or Blocked) with the reason at its top.
Its **Activity** shows what the planner did, and **Details** lists every
step of the log, with the error (`plan.failed`). Common causes:
the planning run timed out or hit its cost cap (`plan_minutes`,
`plan_dollars` in crowmark.toml), Claude Code in the sandbox couldn't run,
or the reply had no plan in it. **Plan again** starts over. Full
transcripts of every run are in the project folder's `runs/`.

## A session's pane shows a text view instead of a terminal

It says the terminal couldn't connect, and why. The terminal is a WebSocket
to Crowmark (`/api/cm/tasks/<card>/attach`); a proxy in between that drops
WebSockets or rewrites the Host header (the browser's Origin must match it)
stops it.
The text view still works (Send types a line and presses Enter), but keys
like the arrows and Esc need the terminal: **Retry terminal**, or **Open in
terminal**.

## Open in terminal doesn't open a window

When Crowmark can't open a window it says why on the card (or in the pane) and shows
the command to run instead (**Copy**). Paste it into any terminal: it is
the same `crowmark attach <card>`. In Docker, run it from the folder with
`compose.yaml`.

- **Linux** needs a desktop (`DISPLAY` or `WAYLAND_DISPLAY`) and a terminal
  app: `$TERMINAL`, else the first of x-terminal-emulator, gnome-terminal,
  konsole, kitty, alacritty, wezterm, xterm. Set `TERMINAL` before
  `crowmark service install` and the service keeps it.
- **Linux service**: a systemd user unit can start before your desktop.
  Crowmark then reads the desktop variables from the user manager; if your
  desktop doesn't put them there, `crowmark service install` prints a
  `systemctl --user import-environment DISPLAY …` line. Run it (no restart
  needed), or have your desktop run it at login. Check with
  `systemctl --user show-environment`.
- **macOS** uses Terminal, or the app named in `$TERMINAL` (e.g. iTerm).
  **Windows** uses Windows Terminal, else a console window.

These terminals and desktops haven't all been tried yet: if yours doesn't
work, the pasted command does.

## Reopen session or Continue myself exits at once

Sessions resume the card's Claude Code conversation by id (`claude --resume
<id>`, never `--continue`, which can't see conversations a headless build
started). The first time a session opens one a headless run started, it
forks it into an interactive copy with the whole history, which `/resume`
in Claude Code lists. If the conversation is gone from the sandbox (it was
reset or recreated), the session starts fresh with a brief from the card and
the card says so. If Claude Code exits within seconds with an error, the card
shows its last line ("Claude exited: …"); the full screen is in the card's
terminal. Usually that's a login problem in the sandbox: open a shell in it
(`sbx exec -it <sandbox> bash -l`) and run `claude` once.

## Send to my repo is refused

The message says which:

- **looks like it contains credentials**: the findings are listed. Remove
  them (Reopen session or Continue myself, then commit), or, if they're not real,
  push anyway: confirm in the UI, or `crowmark push <card> --allow-secrets`.
  That is journaled (`secrets_overridden`).
- **has commits the card's branch doesn't: not overwriting it**: the branch
  in your repo moved on (not a fast-forward). Crowmark never rewrites a
  branch: merge or rename it in your repo, then push again.
- **the branch changes terraform files** / **the build changed terraform**:
  terraform only goes out after a session you drove. Continue myself,
  check it there, then push.
- **uncommitted file(s) in the worktree**: open a session and commit them.
- **push once the build has stopped**: wait for Ready (or for the card to
  wait on you, or for the session to end).
- **the push changed other refs in your repo**: something else wrote to
  your repo meanwhile. Push again.

## Where things live

| | Data dir (board, journal, token) | Logs |
|---|---|---|
| Linux | `~/.local/share/crowmark` | service: `journalctl --user -u crowmark` |
| macOS | `~/Library/Application Support/crowmark` | service: `crowmark.log` in the data dir |
| Windows | `%APPDATA%\crowmark` | service: `crowmark.log` in the data dir |
| Docker | the `crowmark-data` volume (`/data`) | `docker compose logs crowmark` |

`crowmark serve` logs to its terminal. `crowmark service status` prints
where the service logs. The data dir holds `board.db`, `journal.jsonl`
(everything that happened, append-only), `admin.token` and
`workspaces.json` (the projects you added). Project folders are in
`~/crowmark/<name>/` (`CROWMARK_PROJECTS`): clones, worktrees, and
transcripts in `runs/`.

## Stop or uninstall

1. Stop Crowmark: `crowmark service uninstall` (stops and removes the
   service), or Ctrl+C on `crowmark serve`. Docker: `docker compose down`
   (add `-v` to delete the data volume too).
2. Stop the sandboxes: **Stop** on each crow, or `crowmark stop <workspace>`
   (while Crowmark runs). They're named `crow-<prefix>-<N>-<n>`; remove
   them with sbx if you don't want them.
3. Delete the data dir (above) and, if you don't need them, the project
   folders in `~/crowmark/`. Branches you pushed are already in your repos,
   which Crowmark never changed otherwise.
4. Delete the binary: `~/.local/bin/crowmark`, or on Windows
   `%LOCALAPPDATA%\Programs\crowmark` (and remove it from your user PATH).
