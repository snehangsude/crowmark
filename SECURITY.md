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
| Sandbox → your repos | Only **Send to my repo**, which you click. Crowmark notes your repo's branch and tag tips, then your repo fetches the branch's commit into a holding ref (`refs/crowmark/incoming/…`) from the copy of the clone that only this machine writes (next row): the clone never pushes and your repo never opens it, so its config (URL rewrites, remotes) isn't used. No tags are sent; if any other ref changes meanwhile, the push is refused. Everything new to your repo is scanned for credentials: each commit's changes (binary and UTF-16 files as text, merges against their first parent), file names, messages, authors and committers. Then your branch is created or fast-forwarded (never rewritten). |
| Shared folder → host git | Agents can write the clones' `.git` (config, hooks, objects, attributes). Three layers keep that from running anything on your machine. **1.** Git on your machine never opens a clone as its repository. A bare copy outside the shared folder (`<project>/mirrors/crow-N/<repo>.git`) fetches the clone's branches; diffs, histories, merge-bases and the push read the copy. On the clone's side only `git upload-pack` runs, which git designs for repositories you don't trust; what arrives is checked (`transfer.fsckObjects`). Checkouts, status and worktree diffs run inside the sandbox. **2.** Every git call carries the hardening: hooks, fsmonitor, external diff, textconv, pagers, editors, proxies, credential helpers, submodules, replace refs and non-file transports off, and lazy fetching off (`GIT_NO_LAZY_FETCH`: a missing object is an error, never a fetch from a remote the clone's config names). **3.** A tripwire: before the copy fetches, the clone's config (and worktree configs) are read as plain files, and any setting outside an allowlist (the basics, plus what ordinary work writes and `git upload-pack` never acts on: husky's `core.hooksPath`, git-lfs, submodules, aliases, editor and other preferences), a `.git` that isn't a plain folder, or borrowed objects (`alternates`) refuse the clone: the card stops with the setting's name and how to reset it. The check and the fetch are two steps, so the tripwire is an alarm, not the lock. Your base branch reaches the clone as a bundle file your repo writes and the sandbox reads: git never fetches in the clone on your machine (the clone's `url.*.insteadOf` could point that fetch at another repo of yours). Clones are made without hard links, so a sandbox can't edit your repo's object files. |
| Browser/network → Crowmark | Listens on loopback only (inside the Docker image: published on the host's 127.0.0.1). Every `/api` route needs the admin token or a browser session (HMAC-signed, HttpOnly, SameSite=Strict, Origin-checked; cross-site requests refused). WebSocket handshakes (`crowmark attach`, the Session box's terminal) count as state-changing: a browser session needs this host's Origin, so another site can't open one. Every response carries a Content-Security-Policy (scripts, fonts and connections from this server only, no inline script, no framing, forms post only here), `X-Frame-Options: DENY`, `nosniff` and `no-referrer`. |
| Agent text → the UI | Escaped, or sanitised when it's markdown (DOMPurify): no forms, inputs, buttons, images or styles, and no `data-*`, `id`, `class` or `name`, so nothing an agent writes can pass for one of the page's controls; clicks inside agent text never reach the page's actions. Links are http(s) only, without `user@`, and open in a new tab that can't reach back. A card stopped on a refused tool takes only the rule it stopped on (or a narrower one). |
| Agent output → your terminal | `crowmark attach` filters what the session prints: clipboard writes (OSC 52), titles and every other OSC but http(s) hyperlinks, DCS/APC/PM/SOS strings, and the queries a terminal answers by typing (device attributes, cursor and status reports, DECRQSS, XTGETTCAP, window reports) are dropped; pending input is discarded before your terminal leaves raw mode. Everything the CLI prints from the server has its control characters removed. In the browser terminal no clipboard addon is loaded and window operations are off. |
| Hooks | Your scripts in the project folder's `hooks/`, which no sandbox mounts. They run on your machine with the project folder as working directory, also when a crow grows another sandbox. `mode = "safe"` in crow.toml gives them an allowlisted environment; in either mode Crowmark's own secrets (`CROWMARK_ADMIN_TOKEN`) are removed. `CROW_DIR` names the crow's folder, which agents write: treat what's in it as data. |
| Import from slot | The slot tool's folder is only read (its sandbox.toml, hooks, `.env.agents` and the secret files it lists), never written; its clones and sandboxes aren't used. A test hashes the folder before and after an import. |
| Secrets you give agents | `[[project.secrets]]` files are copied into the clone private to you (0600), and never through a symlink the repo planted. |
| Crowmark's own files | Token, journal and run logs are private to you (0600/0700 on macOS and Linux; your user profile's ACLs on Windows). |

## Guardrails, not walls

These are Claude Code settings inside the sandbox. They stop mistakes; an
agent determined to get round them (or one that rewrites the sandbox's own
Claude Code) can. Headless builds run with the `Bash` tool allowed as a
whole: the denies below are rules on the command line, and a command that
reaches the same program through something the rules can't read (a script,
another interpreter) isn't matched by them. **What an agent can't get round is outside the
sandbox:** nothing reaches your repos except Send to my repo, which you
click, with its scan; and git on your machine never runs with a clone's
settings (above). Keep push and deploy credentials out of the sandbox.

- `git push` is denied by a rule (`Bash(git push:*)`), and so are
  terraform, tofu and terragrunt ([below](#terraform)).
- A background build that Claude Code refuses a tool stops for you. **Allow
  for this card** (or `crowmark allow <card> '<rule>'`) adds that rule to
  the card's `--allowedTools` for its later headless runs only, and is
  journaled (`tool.allowed`, with who allowed it). The hard denies stay:
  a rule that would cover `git push` or terraform/tofu/terragrunt
  (including `Bash`, `Bash(git:*)` and the like: a path or quotes around
  the program, a wildcard that isn't at the end, a shell or a wrapper that
  runs anything, such as `Bash(sh:*)` or `Bash(env:*)`) is refused, and the
  `--disallowedTools` denies are passed on every run regardless. This
  keeps an allowed rule from widening the guardrail; it doesn't make the
  guardrail a wall (previous paragraph).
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

### Terraform

Terraform files are code like any other: background builds may change them,
the review reads them, and Send to my repo sends them. What Crowmark guards
is running terraform (and tofu, terragrunt), with Claude Code permission
rules (`src/terraform_rules.json`):

- **Background runs** have a deny for every subcommand, which no allowed
  rule can lift. Planner, reviewer, auto-answerer and master agent have no
  `Bash` at all. Plan checks that name one of the three are never run.
- **Sessions you drive** (manual, Continue myself, Reopen, `crowmark
  start`) have an ask rule: Claude Code shows the command and waits for your Yes,
  each time, for `plan`, `init`, `validate`, `fmt`, `show`, `output`,
  `version` and `providers`. What changes infrastructure or state is denied:
  `apply`, `destroy`, `import`, `state`, `taint`, `untaint`, `workspace`,
  `force-unlock`, `login`, `refresh`, `init -migrate-state`, terragrunt's
  `run` and `run-all`, and more. So is a subcommand nobody has heard of,
  with the exceptions below.

Checked with Claude Code 2.1.358 (`tests/fakes/claude_contract.py`): deny
beats ask, and ask beats allow, wherever the allow comes from (your
settings, the repo's `.claude/settings.json`, a hook's `allow` before the
tool runs) and in every permission mode, `bypassPermissions` and
`acceptEdits` included. Options before the subcommand
(`terraform -chdir=x apply`), paths, quotes, variables set in the same
line, `cd x && …`, `env`, `sudo`, `timeout`, `xargs`, `$(…)`, `sh -c '…'`,
`eval` and `find -exec` are all caught.

These are **not** caught:

- terraform started from inside something else: a script or Makefile
  (`sh deploy.sh`, `make apply`), a heredoc fed to a shell (`bash <<E`),
  another interpreter (`python3 -c …`), a whole command kept in a variable
  (`X="terraform apply"; $X`), or a renamed copy of the program. In a
  session Claude Code then goes by your usual permissions (it asks, unless
  you or the repo allowed it); in a background build it runs.
- In a session, a subcommand the rules don't know **asks** instead of being
  denied if it starts with the same letter as one you can be asked for (f,
  i, o, p, s, v), or comes after a global option. Rules can't say "all but
  these".
- A `PermissionRequest` hook in the repo's `.claude/settings.json` can
  answer the question in your place, so `plan` runs unasked. Denies hold.
- `plan` itself runs the configuration's providers and `external` data
  sources: a Yes runs code from the branch.

So the lock is the credentials: terraform can't change what it can't sign
in to. Keep cloud credentials that can write out of the sandbox, and apply
from your own machine or CI after reading the changes.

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
- The session cookie belongs to the host, not the port (browsers don't
  separate cookies by port): another server on `127.0.0.1` at another port
  is sent it. It can't carry the `__Host-` prefix, which needs https.
  State-changing requests need this server's Origin, so a page of that
  other server can't use it; a hostile local server could still read it.
- The clone-settings tripwire reads the config, then git fetches: an
  agent can change the config between the two. The layers that don't
  depend on the check (git never opening the clone as its repository, no
  lazy fetch, the `-c` overrides) are what holds then.
- Git on your machine never fetches missing objects by itself any more.
  If your own repo is a partial clone (`--filter`), a diff that needs an
  object you haven't fetched fails with an error instead of fetching it.
- `SHA256SUMS` is downloaded from the same release as the binary: the
  installers' check shows the download arrived whole, not who built it.
- A session whose program stops reading its input: Stop, cancel and
  finish no longer wait behind it, but the one thread writing to it can
  stay parked until Crowmark exits.
- The style part of the Content-Security-Policy allows inline styles (the
  terminal and the UI need them); agent text can't carry any.
- Block stops are read from agent output, which the agent controls: it
  can print a fake "Blocked by network policy" for a host it wants you to
  allow, or a sign-in link of its choosing. Hosts are limited to letters,
  digits, dots and dashes (nothing a shell would run), links to http(s)
  without a `user@` part, opened in a new tab without access to Crowmark's
  page, and the card names the site the link goes to; still, read the
  host or link before you act on it. A login command counts only when
  it's the command being run (not words in a commit message), and a block
  message printed by a command that only reads files (`cat`, `grep`)
  isn't a block; an agent can still stage either on purpose.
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

## Changed in 0.1.7

From an independent security and code review:

- **Fixed: a command could run on your machine from a clone's git
  config.** With `extensions.partialClone`, a promisor remote whose
  `uploadpack` was a command, and one deleted object, the next diff
  Crowmark ran in the clone fetched the object by running that command.
  Lazy fetching is off, git no longer opens a clone at all, and changed
  clone settings refuse the clone (Shared folder → host git).
- **Fixed: another repo of yours could be read into the shared folder.**
  `url.<other>.insteadOf = <your repo>` in the clone redirected the fetch
  of your base. Your base now arrives as a bundle; the base branch is
  never taken from the clone's HEAD unless your repo has that branch.
- **Fixed: agent markdown could trigger the UI's actions** (a planted
  element with `data-act`, or an `id` of one of the page's inputs), and
  Allow accepted any rule on a card stopped for a tool.
- Hooks never see the admin token; crow.toml's safe mode is honoured.
- `crowmark attach` no longer passes clipboard, title and query sequences
  to your terminal.
- Allow, Retry, Finish and the start of a build or session check the
  card and journal in one step (no double continue, no build finished
  under); housekeeping commands in a sandbox have time limits; Stop
  never waits behind a session's input.
- Block stops: fewer false alarms (see Known limits).
- Response headers: Content-Security-Policy and the others above.
- Session ids from a run are checked before they're put on a command
  line; imports don't follow links and refuse project names that aren't
  one folder's name; `install.sh` is https-only.
- Interactive sessions now get their brief (it was read as a tool rule),
  and a build that can't find its conversation in the sandbox starts a
  fresh one with a brief instead of failing.
- Adding a project never writes into a folder Crowmark didn't make (409
  instead); a header naming the actor with bytes that aren't text is
  refused (400) rather than ignored.
- The diff shows files the session hasn't added yet, so what you review
  (and the credential scan of the diff) covers them. They are read by the
  sandbox's git inside the sandbox; a new symlink shows as a link and is
  never read through.
- The approval card says when a check can't fail (the rule auto mode
  uses).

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
