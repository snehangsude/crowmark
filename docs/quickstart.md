# Quickstart

From nothing to a reviewed branch in your repo, in about ten minutes.

## 1. Install what it needs

- **sbx** (Docker Sandboxes): https://docs.docker.com/sandboxes-cli/install/
  then `sbx login`. Runs on macOS 14+ (Apple silicon), Windows 11 (x64) and
  Linux with KVM. Docker Desktop isn't needed.
- **git**, and a **Claude account** for Claude Code in the sandboxes.
- **Crowmark**. No Rust, Docker or admin rights needed:

  ```bash
  # macOS (Apple silicon), Linux (x64, arm64)
  curl -fsSL https://raw.githubusercontent.com/snehangsude/crowmark/main/install.sh | sh
  ```

  ```powershell
  # Windows (x64), in PowerShell
  irm https://raw.githubusercontent.com/snehangsude/crowmark/main/install.ps1 | iex
  ```

  It checks the download's SHA-256 and puts `crowmark` on your PATH. The
  installers need a published release: if the
  [releases page](https://github.com/snehangsude/crowmark/releases) is
  empty, build it with `cargo build --release` (Rust stable) and use
  `target/release/crowmark`, or on Linux run it in
  [Docker](../README.md#docker).

Check the machine:

```bash
crowmark doctor
```

Anything marked ✗ comes with what to do; [troubleshooting](troubleshooting.md)
has more.

## 2. Start it and sign in

```bash
crowmark service install   # runs it now and at every login
crowmark token show        # copy this
```

(Or `crowmark serve` to run it in a terminal instead.) Open
http://127.0.0.1:7878 and paste the token. The browser stays signed in
for 30 days.

![Sign-in page](images/0-sign-in.png)

## 3. Add a project

**Add project** (top right) → give the path to a git repo on your machine.
Crowmark makes a project folder `~/crowmark/<name>/` with a `crow.toml`,
clones your repo into it (`crow-1/`) and creates a sandbox for it
(that can take a minute). Your repo itself isn't touched.

Coming from the slot tool? Choose **Import from slot** in Add project (or
`crowmark add --import ~/my-slot`). Crowmark only reads that folder and
makes a project of its own from its `sandbox.toml`, hooks and `.env.agents`.

## 4. Make a card and plan it

**New card** (or **+** in Backlog), write what you want, then drag it to
**To do** (or open it and press **Move to To do**).
Crowmark makes a branch and a working folder for it (`cm-<id>`, from the
latest commit of your repo's branch) and a read-only agent writes a plan: what it
will touch, which checks prove it works, the steps, and any questions. If
the card stays in To do, the reason is written under it.

The screen has three columns: **Fleet** on the left (the project, its
sandboxes, how busy each is and what runs in it), the **board** in the
middle, and **Running** on the right (what's working right now, such as
*Planning #7f3a*). Cards waiting on you have an amber edge and sit at the
top of their column; **N waiting on you** in the top bar opens them one
after another. Drag the edges to resize the columns; the arrows fold them
away. The ⓘ next to things explain them. On a phone the three are tabs.

![The board](images/1-board.png)

## 5. Approve

Open the card: it takes the board's place (**Board** or Esc goes back).
Read the plan, then choose:

- **Mode**: *manual* (you drive the build, then checks and review run by themselves), *assisted* (it builds and stops
  at every question), or *auto* (it also answers small technical questions
  itself; needs at least one real check).
- **Models & budget** (folded): a model per step (the ⓘ next to each
  explains it) and an optional budget. Leave it empty for no limit.

![Approving a plan](images/2-approve.png)

Then **Approve & run** in the **Your call** bar at the bottom: it always
holds the card's next move. Anything that touches terraform always runs in
manual.

## 6. Watch it build

Assisted and auto builds run on their own: the card's **Activity** shows
what the agent does as readable rows (**⋯ → Show raw output** for the stream itself), and
its live activity is under **Running**. When it stops for you (a question,
failed checks), the card turns amber: answer in the card (after failed checks, the
build is told what failed along with your note). When the build is done,
the plan's checks run in the sandbox, then a reviewer agent reads the diff.

Manual builds open a live Claude Code session under **Running** (*Your
terminal #…*): a terminal, so
click it and type (arrow keys, Esc, Tab, Ctrl+C and paste work as in your
own; click outside it to leave). Or press **Open in terminal** to drive the same session from
your own terminal app (`crowmark attach <card>` does the same from any
terminal; Ctrl+] detaches and the session keeps running). Tick **Open
manual sessions in my terminal** to have that happen every time. You can
also **Continue myself** on an assisted or auto build: a run in progress gets up
to 2 minutes to finish, then it's stopped and your session opens. Running shows one, two or
four at a time (2×2 widens over the board).

When you're done, commit and leave with `/exit`: the plan's checks and the
review run by themselves, and the card becomes **Ready** or stops with what's
wrong. Then **Reopen session** to fix it yourself, or **Let Claude fix it**.

![A manual session](images/3-session.png)

## 7. Review and push

When the card says **Ready**, it opens on **Changes**: the checks, the
review and the diff.

![Changes](images/4-changes.png)

**Send to my repo** copies the card's branch into your repo. It never rewrites a branch
you already have, and it refuses if the commits look like they contain
credentials (you can override that if they're not real). Then open a pull
request from your repo as usual.

Drag the card to **Done** when you're finished: its working folder is
removed, and the branch stays. A card still being planned or built can't go
to Done: cancel it first, or wait until it's ready.

## Next

- [README](../README.md): projects and crows (copies), the CLI, config, Docker.
- [Troubleshooting](troubleshooting.md): stuck cards, failed plans,
  refused pushes, logs, uninstalling.
- [SECURITY.md](../SECURITY.md): what is and isn't protected.
