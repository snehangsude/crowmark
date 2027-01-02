# HTTP API

Everything the UI and the CLI do goes through this API. One server serves
it, the board and the web UI. This page lists every route, what it takes,
what it returns and every error it can give.

Contents:

1. [Conventions](#conventions): auth, errors, actors
2. [Sign-in and health](#sign-in-and-health)
3. [Board](#board)
4. [Dispatcher state and feed](#dispatcher-state-and-feed)
5. [Card actions](#card-actions), in lifecycle order
6. [Sessions and terminals](#sessions-and-terminals)
7. [Projects and workspaces](#projects-and-workspaces)
8. [Master agent](#master-agent)
9. [Live stream](#live-stream)
10. [Journal entries](#journal-entries)

## Conventions

### Auth

Every request passes one gate, in this order:

1. **Host.** The `Host` header must name this machine: `localhost` or a
   loopback IP (`127.0.0.1`, `[::1]`, …), with or without a port, matched
   case-insensitively, or a name listed in `CROWMARK_ALLOWED_HOSTS`
   (comma-separated). Anything else is **403**: a missing or empty Host,
   more than one Host header, a value that isn't a plain `host[:port]`
   (`@`, `/`, blanks, non-ASCII, a bad port, an unbracketed IPv6 address).
   This applies to public routes too.
2. **Public routes** need nothing more: every path not under `/api/`, plus
   `/api/health` and `/api/session`.
3. **Bearer token.** `Authorization: Bearer <admin token>` (the scheme is
   case-insensitive). A wrong token is **401**, even if a valid cookie is
   sent too. With a bearer token you may name yourself with
   `X-Crowmark-Actor: <name>`: trimmed and lowercased, then it must be 1–32
   characters of `a-z`, `0-9`, `_`, `-`, starting with a letter or digit,
   else **400**. Without the header (or with an empty one) the actor is
   `admin`.
4. **Browser session.** The `cm_session` cookie that sign-in sets
   (`HttpOnly; SameSite=Strict; Path=/; Max-Age=2592000`, 30 days). The
   actor is `you`. With a valid cookie:
   - `Sec-Fetch-Site: cross-site` is **403**, for any method.
   - Methods other than GET, HEAD and OPTIONS, and every WebSocket
     handshake (a request with `Sec-WebSocket-Key`, or an `Upgrade` header
     naming `websocket`), need an `Origin` that is exactly
     `http://<Host>` (same host and port). `https://<Host>` is accepted
     only when the host is one `CROWMARK_ALLOWED_HOSTS` adds. Missing or
     other: **403**.
5. Anything else (no credentials, an expired or tampered cookie, an
   `Authorization` header that isn't `Bearer` and no valid cookie) is
   **401**.

Every 401 carries `WWW-Authenticate: Bearer`. Gate errors have the body
`{"detail": "<why>"}`.

The gate runs before routing, so an unknown `/api/...` path or a wrong
method is 401 without credentials, and 404 or 405 with them.

Rotating the admin token (`crowmark token rotate`) invalidates every
session cookie.

The cookie belongs to the host, not the port: browsers don't keep cookies
apart by port, so another server on the same host name (another port of
`127.0.0.1`) is sent it too. It can't be given the `__Host-` prefix, which
needs `Secure`, which needs https. What another local server can't do is
use it from a page: every state-changing request needs this server's own
Origin.

### Response headers

Every response (pages, static files, the API, refusals) carries:

| Header | Value |
|---|---|
| `Content-Security-Policy` | `default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; font-src 'self'; connect-src 'self' ws://<Host> wss://<Host>; object-src 'none'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'` |
| `X-Frame-Options` | `DENY` |
| `X-Content-Type-Options` | `nosniff` |
| `Referrer-Policy` | `no-referrer` |

`<Host>` is the request's Host header (left out if it isn't a plain
`host[:port]`). The pages have no inline script. Styles may be inline:
the terminal (xterm.js) and the UI need it.

### Errors

| Status | When | Body |
|---|---|---|
| 400 | Gate: bad `X-Crowmark-Actor` (anything but 1–32 of a–z, 0–9, `_`, `-` after lower-casing; bytes that aren't ASCII included). Axum: JSON that isn't well formed (see below), or a query string that doesn't parse (e.g. `?limit=abc`) | gate: `{"detail"}`; axum: plain text |
| 401 | Gate: no or wrong credentials | `{"detail"}` |
| 403 | Gate: Host not allowed, cross-site request, Origin missing or wrong | `{"detail"}` |
| 404 | Unknown route; or the thing named doesn't exist | see below |
| 405 | Known path, wrong method (`Allow` header lists the right ones) | empty |
| 409 | The action doesn't fit the card's state now | `{"detail", "info"}` |
| 413 | Request body over 2 MB (axum's default limit) | plain text |
| 415 | JSON body sent without `Content-Type: application/json` (or `application/*+json`) | plain text |
| 422 | Axum: wrong field types, missing required fields, unknown fields where noted. Handlers: a value out of range | axum: plain text; handlers: see below |
| 500 | Something failed underneath (git, sbx, the database, a run) | see below |

Handler errors under `/api/cm/` all have the body
`{"detail": "<why>", "info": {...}}`. `info` is `{}` unless a 409 below
says what it holds. Board errors (`/api/tasks`, `/api/projects`,
`/api/events`) are `{"detail": "<why>"}`.

Routes whose body is optional (cancel, session, push) take no body when
`Content-Type` is absent; a non-JSON `Content-Type` is 415, and
`application/json` with an empty body is 400.

Unknown fields in a JSON body are ignored, except where a route says
"unknown fields: 422".

400 or 422 for a broken body: the body is read front to back, and the
first problem met decides. JSON that stops being JSON (a stray comma, a
missing colon, text that ends early) is **400**. A value of the wrong
type, an unknown field where the route refuses them, or a missing
required field is **422**, also when the text breaks further on
(`{"question": 5,,}` sent to the master agent is 422: the number is met
before the stray comma; `{"title": ` sent to settings is 422: settings
refuses unknown fields, and the key is met before the end). A body that
is an array is read as the fields in order, so `[1,` is a wrong type
(422) wherever the first field isn't a number. A body cut off in the
middle is 400 as long as nothing before the cut was already wrong for
the route.

### Actors

Journal entries name who caused them (`actor`): `you` (browser),
`admin` (bearer token), a name from `X-Crowmark-Actor` (the `crowmark`
CLI sends `cli`, so what you do from the command line is journaled as
`cli`), `crowmark` (the dispatcher), `master` (the master agent), or `board:<actor>` (a change
the dispatcher picked up from the board). Card actions record the caller
(approve, reject, retry, answer, allow, finish, cancel, push); a few
record `you` whatever the caller (board changes, typing into a session,
take-over: see the notes per route).

### Card statuses

`status` on a dispatcher card (snake_case):

| Status | |
|---|---|
| `queued` | Picked up from To do; waiting for room to plan |
| `blocked` | Can't run: its project has no sandbox, or making the worktree failed (`note` says why) |
| `planning` | A read-only planning run is going |
| `awaiting_approval` | The plan is ready for you |
| `approved` | Approved; waiting for room to build (also between headless steps) |
| `building` | A build is running: a live session (manual, taken over, reopened; `pane` is set) or a headless step (`phase` is set), the checks and review after a session included |
| `ended` | The session you drove exited. With `check_next` its checks and review start by themselves ([After a session](#after-a-session)); else finish it, or reopen |
| `needs_you` | Stopped for you (a question, failing checks, review notes, credentials, the budget, an error, a network block, a login, a refused tool) |
| `ready` | Built, checked and reviewed; waiting for your sign-off |
| `done`, `failed`, `cancelled` | Finished. Only moving the card to To do again (or Retry, for `failed`) brings it back |

A card that "isn't active" is one with no dispatcher record, or one in
`done`, `failed` or `cancelled`.

## Sign-in and health

### `GET /`

Public. The board (`index.html`) for a valid session cookie, else the
sign-in page; both 200, `Cache-Control: no-store`.
`/?token=<admin token>` sets the session cookie and answers **303** to `/`
(so the token leaves the address bar). A wrong `?token=` gets the sign-in
page with **401**.

### `GET /static/{path}`

Public. The UI's embedded files (`app.js`, `styles.css`, fonts, icons, …),
`Cache-Control: no-cache`. Unknown file: **404**, plain text `not found`.

### `GET /api/health`

Public. `{"status": "healthy", "ok": true, "service": "crowmark", "version": "<x.y.z>"}`.

### `POST /api/session`

Public: sign in. Body `{"token": "<admin token>"}`. Returns `{"ok": true}`
and sets the `cm_session` cookie. Missing, empty or wrong token: **401**
(`WWW-Authenticate: Bearer`). The body must be JSON (400/415 otherwise).

### `DELETE /api/session`

Public: sign out. Returns `{"ok": true}` and clears the cookie
(`Max-Age=0`). Needs no credentials.

## Board

Projects and cards in four columns. Projects are made by
[Add project](#post-apicmprojects); cards are yours. Board changes are
recorded with actor `you`, whoever calls (bearer clients too).

### Card object

| Field | Type | |
|---|---|---|
| `id` | string | 8 hex characters |
| `title` | string | |
| `body` | string \| null | |
| `column` | string | `backlog`, `todo`, `in_progress` or `done` |
| `project_id` | string | a board project |
| `plan_model` | string \| null | the model to plan this card with (null: the default) |
| `created_at`, `updated_at` | string | UTC, milliseconds: `2026-12-21T20:41:54.123Z` |

### Card fields (create and update)

| Field | Type | Rule |
|---|---|---|
| `title` | string | 1–300 characters, not only blanks. Required on create |
| `project_id` | string | must be an existing board project. Required on create |
| `body` | string \| null | at most 50 000 characters; null clears it |
| `column` | string | one of `backlog`, `todo`, `in_progress`, `done` (default `backlog`) |
| `plan_model` | string \| null | a Claude model id: starts with `claude-`, at most 64 characters of letters, digits, `-` and `.`; null clears it |

Other keys are ignored. Any rule broken: **422** (`title must be a string`,
`title: 1–300 characters`, `project not found`, `title is required`, …).
A body that is JSON but not an object: **422**.

### `GET /api/tasks`

All cards, oldest first: `[card, …]`. `?project_id=<id>` keeps one
project's (an empty value is ignored).

### `POST /api/tasks`

Make a card. Body: card fields. Returns the card. A card made straight
into `todo` starts planning (see [What moves do](#what-moves-do)).

### `GET /api/tasks/{id}`

The card. **404** `card not found`.

### `PUT /api/tasks/{id}`

Change a card: only the fields sent change. Returns the card. An empty
object changes nothing and returns the card as it is.

- **404** `card not found`.
- **422** for a field that breaks the rules above (checked first).
- **409** `{"detail": "the card is still being planned|about to be built|being built: cancel it, or wait until it's ready, before moving it to Done"}`
  when you move the card to `done` while the dispatcher has it
  `planning`, `approved` or `building`. The card stays where it is, the
  work goes on, and `board.move_refused` is journaled (actor `board:you`).

Editing the title or body of an active card is journaled as `task.edited`.
While it is `queued`, `planning` or `awaiting_approval` the new text
counts: a plan being written is stopped (`run.killed`, reason
`card edited`), a waiting plan is dropped, and the card is planned again.
From `approved` on, the build keeps the text it was approved with (the
edit shows as `late_edit` on the task).

### `DELETE /api/tasks/{id}`

Delete a card. Returns `{"ok": true}`. **404** `card not found`. An active
card is cancelled and its worktree removed (the branch stays).

### `GET /api/projects`

Board projects, oldest first: `[{"id", "name", "created_at"}, …]`.

### `GET /api/events`

The board's change feed. Query: `since` (seq, default 0; negative counts
as 0), `limit` (default 500, clamped to 1–1000). Returns
`{"events": [...], "cursor": <last seq, or since>}`. Each event:
`{seq, task_id, kind, from, to, project_id, actor, at}`, `kind` one of
`created`, `moved`, `updated`, `deleted`; `from`/`to` are columns (null
where none).

### What moves do

The dispatcher reads the board's feed and acts on your changes (its own
moves, actor `crowmark`, are skipped):

| Change | Effect |
|---|---|
| Card made in, or moved to, **To do** (not active) | `task.queued`; planning starts when a sandbox has room. If the project has no sandbox: `task.blocked` |
| Moved **out of To do** while `queued`, `blocked`, `planning` or `awaiting_approval` | Cancelled (`task.cancelled`, reason `card moved out of todo on the board`); its worktree is removed (nothing was built in it) |
| Moved to **Done** while `ended`, `ready` or `needs_you` | Finished as done, as [Finish](#post-apicmtasksidfinish) does (note `moved to done on the board`). If it can't be finished: `board.move_refused`, card back to In progress |
| Moved to **Done** while `planning`, `approved` or `building` | Refused with 409 by `PUT` (above) |
| **Deleted** while active | Cancelled; worktree removed |

Other moves (e.g. a building card dragged to Backlog) change nothing for
the dispatcher. Approving moves the card from To do to In progress;
cancel moves it to Backlog; finishing moves it to Done (done) or Backlog
(failed).

## Dispatcher state and feed

### `GET /api/cm/state`

Everything the board view needs, in one call.

| Field | Type | |
|---|---|---|
| `paused` | bool | no new cards start (see [pause](#post-apicmdispatchpause)) |
| `board_cursor` | int | the last board event the dispatcher read |
| `journal_seq` | int | the last journal entry |
| `dispatch_error` | string \| null | why the last board poll failed |
| `sbx_error` | string \| null | why sbx can't list sandboxes |
| `workspaces` | array | below |
| `tasks` | array | every card the dispatcher knows, finished ones too (below) |

#### `tasks[]`

| Field | Type | |
|---|---|---|
| `id`, `title`, `project_id` | string | |
| `status` | string | a [card status](#card-statuses) |
| `workspace` | string \| null | null if its project has no sandbox |
| `note` | string \| null | why it's blocked, failed or cancelled; a session's notice; the finish note |
| `waiting` | string \| null | why a `queued` or `approved` card, or the checks of an ended session (`check_next`), haven't started (paused, no room, sandbox stopped, …) |
| `current_run` | string \| null | the headless run going now |
| `updated_at` | rfc3339 | |
| `plan_title` | string \| null | |
| `mode` | string \| null | the approved mode |
| `phase` | string \| null | the headless step: `build`, `checks`, `review`, `auto_answer` |
| `question` | object \| null | why it stopped for you (see `question.asked`) |
| `spent` | object | `{turns, seconds, dollars}` since approval |
| `take_over` | bool | taking over was asked for (or happened) |
| `sandbox` | string \| null | the agent sandbox it runs in |
| `plan_model` | string \| null | the model that wrote the plan |
| `pushed` | object \| null | the last push (see `branch.pushed`) |
| `secrets` | int | credentials spotted in the plan or the diff |
| `build_sessions` | int | live sessions opened for it |
| `check_next` | bool | its session ended normally: checks and review are next |

#### `workspaces[]`

| Field | Type | |
|---|---|---|
| `id` | string | |
| `crow` | int | the crow number |
| `mode_cap` | string | the highest build mode allowed: `manual`, `assisted`, `auto` |
| `running` | int | sessions Crowmark holds in it (planning or building) |
| `max_sessions` | int | the per-sandbox session cap (from `memory`) |
| `limit_gb` | number | the per-sandbox memory limit |
| `held` | bool | its sandboxes were stopped: nothing new starts until started again |
| `projects` | object | board project id → project name |
| `max_sandboxes` | int | how many agent sandboxes the crow may grow to (1–8) |
| `growing` | bool | an agent sandbox is being made for it right now |
| `from_config` | bool | set in crowmark.toml (its `mode_cap` and `max_sandboxes` can't be changed over the API) |
| `agents` | array | one per agent sandbox, lowest `n` first (below) |

#### `agents[]`

| Field | Type | |
|---|---|---|
| `n` | int | agent number (`crow-<prefix>-<crow>-<n>`) |
| `sandbox` | string | the sbx sandbox name |
| `status` | string | as `sbx ls` says (`running`, `stopped`, …; `unknown` before the first listing) |
| `running` | int | sessions Crowmark holds in it (planning or building) |
| `external` | int | Claude sessions you started that count against its room (0 if the workspace has `count_external_sessions = false`) |
| `est_gb` | number | the admission estimate for its sessions |
| `cpu_pct` | number \| null | CPU busy, 0–100 over all its CPUs, from the last sample |
| `mem_used_gb` | number \| null | MemTotal − MemAvailable, GB (2 decimals) |
| `mem_total_gb` | number \| null | the VM's memory, GB |
| `sampled_at` | rfc3339 \| null | when that sample was taken. All four are null for a stopped sandbox (never sampled: that would start it), before the first sample, and when sampling failed |
| `max_sessions` | int | sessions this sandbox can hold by admission's rules: the session cap and the memory estimate, whichever is lower |
| `free` | int | `max_sessions − running − external`, at least 0 |
| `sessions` | array | what runs in it (below) |
| `auto` | bool | Crowmark made it (auto-grow) |
| `idle_since` | rfc3339 \| null | since when it has had no session at all, for a sandbox that is stopped after `CROWMARK_IDLE_STOP_SECS` of that (agents 2+ only; null otherwise) |

#### `sessions[]`

Crowmark's sessions first (oldest first), then yours.

| Field | Type | |
|---|---|---|
| `kind` | string | `plan`, `build`, `review`, `auto_answer`, `manual` (a live terminal session: manual mode, take-over or reopen), or `external` (a Claude you started: `crowmark start`, or `claude` in a shell) |
| `task` | string \| null | the card. For `external`: the card whose worktree it runs in, if any |
| `title` | string \| null | the card's title |
| `stage` | string \| null | `planning`; a headless build's phase (`build`, `checks`, `review`, `auto_answer`); `session` or `taken over` for `manual`; null for `external` |
| `mode` | string \| null | the approved build mode (`manual`, `assisted`, `auto`); null while planning and for `external` |
| `since` | rfc3339 \| null | when this session (this step, for headless builds) started; null for `external` |
| `folder` | string \| null | where it works: a worktree's name (`cm-…`), a repo name, `.` for the crow's folder, or the full path if it's elsewhere; null if unknown |

A build's `checks` step runs the plan's commands, not Claude; it shows as
`kind: build, stage: checks`.

### `GET /api/cm/tasks/{id}`

One card, in full. **404** `no task <id>` for a card the dispatcher has
never picked up. Returns the task (every field below) plus `proposal`,
`waiting` and, once approved, `budget_left`.

| Field | Type | |
|---|---|---|
| `id`, `title`, `body`, `project_id` | string | the text it was queued (or last edited before approval) with |
| `workspace`, `slot_project` | string \| null | its workspace and the project's name there |
| `status` | string | a [card status](#card-statuses) |
| `note` | string \| null | as in `/state` |
| `tree` | string \| null | its worktree and branch (`cm-…`) |
| `tree_removed` | bool | the worktree was removed (Done, or a cancel before building); the branch stays |
| `base_sha` | string \| null | the branch's commit when it was planned (what an approval binds to) |
| `diff_base` | string \| null | what its changes are measured from |
| `plan` | object \| null | `{text, hash, title, risk, touches[], checks[]}` |
| `plan_session` | string \| null | the planning run's Claude session |
| `plan_attempts` | int | |
| `feedback` | string[] | your reject notes, oldest first |
| `runs` | string[] | every run id, oldest first |
| `current_run` | string \| null | |
| `current_pid` | int \| null | older journals only |
| `approval` | object \| null | the binding approved (same shape as the approve body, with `task_id`) |
| `approval_digest` | string \| null | sha256 of the binding |
| `pane`, `window`, `session_run` | string \| null | the live session, if any |
| `build_sessions` | int | live sessions opened for it (manual, take-over, reopen) |
| `driven` | bool | the last thing that built was a session you drove (no headless build run since): auto mode starts no fix run on it by itself |
| `terraform` | bool | it became `ready` with changes to terraform files (`.tf`, `.tfvars`, `.hcl`, …); set by `task.ready` |
| `check_next` | bool | its session ended normally: checks and review are next ([After a session](#after-a-session)) |
| `check_run` | string \| null | the id of the checks running now |
| `exit_status` | int \| null | how the last session exited |
| `queued_seq` | int | the journal seq it was queued at |
| `updated_at` | rfc3339 | |
| `phase` | string \| null | the headless step |
| `session_id` | string \| null | the card's Claude conversation (what the next run or session resumes) |
| `session_headless` | bool | that conversation was started by a headless run |
| `next_prompt` | string \| null | what the next headless build run is told |
| `question` | object \| null | why it stopped for you |
| `spent`, `extra_budget` | object | `{turns, seconds, dollars}`: used since approval, and added with answers |
| `fix_attempts` | int | automatic fix rounds (auto mode) |
| `checks` | object \| null | the last `checks.finished` data |
| `review` | object \| null | the last `review.finished` data |
| `take_over` | bool | |
| `sandbox` | string \| null | |
| `plan_model` | string \| null | |
| `pushed` | object \| null | `{branch, sha, to, at, secrets_overridden}` |
| `secrets` | array | `[{kind, file?, line?, preview}]` found in the plan or diff |
| `late_edit` | object \| null | `{title, body}` edited after approval (the build keeps the old text) |
| `resume` | string \| null | `checks` or `review`: the step to pick up after a restart (or once budget was added for it) |
| `running_since` | rfc3339 \| null | when the session it holds now started |
| `allowed_tools` | string[] | tools you allowed for its headless runs |
| `session_blocks` | array | network blocks seen in its live session |
| `waiting` | string \| null | as in `/state` |
| `budget_left` | object | only once approved: `{turns, minutes, dollars}`, each null for no limit |
| `proposal` | object \| null | while it has a plan (below) |

#### `proposal`

What the approval card shows. Null without a plan or a workspace.

| Field | Type | |
|---|---|---|
| `binding` | object | a ready approve body: this plan's `plan_hash`, `criteria_hash`, `base_sha`, the default `mode` capped as below, and the default `budget` and `models` |
| `why` | string[] | why the default mode was lowered, if it was |
| `modes` | array | `[{requested, effective, why[], available}]` for `manual`, `assisted`, `auto`; `available` is true only when `effective == requested` |
| `mode_cap` | string | the workspace's cap |
| `terraform` | bool | the plan touches or mentions terraform (it changes nothing about the modes) |
| `planned_by` | string \| null | the model that planned it |
| `secrets` | array | credentials spotted (masked) |
| `check_warnings` | array | per check: null, or one line of why it doesn't look like a real check. A check that can't fail (`true`, `x \|\| true`, `x &`, `echo ok`: what auto mode doesn't count, decided by the same rule) says so; a check that can fail may still be warned about when it seems to rely on what it prints (a bare `grep`, a comment that expects output) |

The mode rules: a mode above the workspace's `mode_cap` drops to the cap;
`auto` without at least one real check drops to `assisted` (a check that
names terraform isn't one: Crowmark never runs it). Terraform in the plan
doesn't matter otherwise.

### `GET /api/cm/feed`

The journal. Query: `since` (seq, default 0), `limit` (default 500,
clamped to 1–1000: 0 and negative numbers count as 1, as in
`/api/events`; only something that isn't a whole number is 400). Returns `{"entries": [...], "cursor": <last seq, or since>}`.
Each entry: `{seq, at, task_id?, kind, actor, data}` (`task_id` left out
for entries about no card). A `plan` in `data` is cut to `{"hash"}`; read
the plan from the task. See [Journal entries](#journal-entries).

### `GET /api/cm/runs/{run_id}/transcript`

A headless run's output, a page at a time. Query: `from` (line, default 0),
`limit` (default 500, clamped to 1–2000). Returns
`{"lines": [...], "next": <line to continue from>, "prompt": <string|null>}`.
Each line is the JSON Claude Code wrote, or `{"type": "crowmark.raw", "text"}`
for a line that isn't JSON or is too long. A page stops early at 8 MiB
(at least one line is served). `prompt` (the run's prompt) only when
`from` is 0.

- **422** `bad run id` (allowed: 1–80 of letters, digits, `-`, `_`, `.`,
  not starting with `.`).
- **404** no transcript for that run.

### `GET /api/cm/models`

The defaults the approval card starts from:
`{"defaults": {plan, build, sub, auto, review}, "budget": {turns, minutes, dollars}, "mode": "<mode>"}`.

### `GET /api/cm/settings`

`{"open_sessions_in_terminal": bool, "default": {"open_sessions_in_terminal": bool}}`:
whether manual sessions open your terminal when they start (your choice,
else crowmark.toml's default).

### `POST /api/cm/settings`

Body `{"open_sessions_in_terminal": bool}` (required; unknown fields:
422). Journaled as `settings.changed` if it changes. Returns what `GET`
returns.

### `POST /api/cm/dispatch/pause`

No new cards start planning or building (running work goes on). Returns
`{"paused": true}`. Journaled as `dispatch.paused` (only if it wasn't
paused).

### `POST /api/cm/dispatch/resume`

Returns `{"paused": false}`. Journaled as `dispatch.resumed` (only if it
was paused).

## Card actions

In the order a card meets them. `{id}` is the board card id. **404**
`no task <id>` wherever the dispatcher doesn't know the card.

### `POST /api/cm/tasks/{id}/approve`

Approve the plan, exactly as you saw it. Body: the proposal's `binding`.

| Field | Type | |
|---|---|---|
| `task_id` | string | optional; if sent it must be `{id}`, else **422** |
| `plan_hash` | string | required |
| `base_sha` | string | required |
| `criteria_hash` | string | required: sha256 of the plan's checks |
| `mode` | string | required: exactly `manual`, `assisted` or `auto` (lower case); anything else is **422** (`mode must be "manual", "assisted" or "auto"`), like any other malformed field, before the card is looked at |
| `budget` | object | required: `{turns, minutes, dollars}`, each optional (null or left out: no limit); turns 1–500, minutes 1–1440, dollars above 0 and at most 200 |
| `models` | object | required: `{plan, build, sub, auto, review}`; a step left out takes the built-in default; each must be a Claude model id |

Returns `{"binding": {...}, "digest": "<sha256>"}`. Journaled as
`task.approved` (actor: the caller); the card moves from To do to In progress.
A manual build opens a session when its sandbox has room; assisted and
auto run headless steps.

The plan hash binds the card's text too: editing the title or body while
it awaits approval voids the binding and the card is planned again.

Errors, in the order they're checked:

| Status | When | `info` |
|---|---|---|
| 409 | the card isn't `awaiting_approval` (`task is <Status>, not awaiting approval`), including after an edit put it back to `queued` | |
| 422 | `task_id` isn't `{id}`; a budget field out of range; a model that isn't a Claude model id | |
| 409 | the worktree's branch moved since planning (`reject to replan`) | `{"planned_on", "now"}` |
| 409 | `plan_hash`, `criteria_hash` or `base_sha` doesn't match (`the plan changed since you looked at it`) | `{"mismatched": [names]}` |
| 409 | `mode` isn't allowed: the cap or the plan lowers it (`<mode> isn't allowed for this plan: it would run as <eff>`) | `{"effective", "why": [...]}` |
| 409 | the card isn't in To do on the board (`the card was moved on the board`) | `{"column"}` |
| 409 | the card was edited and the dispatcher hasn't caught up yet (`… it's being planned again`) | |
| 409 | lost a race: another approval, a reject, a cancel, an edit or a replan landed first | |
| 409 | the card was dragged out of To do after the approval was recorded: the approval is withdrawn and the card cancelled | |
| 500 | reading the branch failed, or the card has no plan, worktree or workspace | |

The state check and the journal entry are one step: of simultaneous
approvals exactly one returns 200; the others get 409
(`task is approved: it was approved already`, or the race message).

### `POST /api/cm/tasks/{id}/reject`

Send the plan back with feedback; the card is planned again with it.
Body `{"feedback": "<text>"}` (required string). Returns `{"ok": true}`.
Journaled as `task.rejected` (actor: the caller).

- **409** the card isn't `awaiting_approval`.
- **422** feedback empty (after trimming).
- **409** `the plan was approved, cancelled or replanned meanwhile`: the
  check and the journal entry are one step, so a reject that loses a race
  journals nothing.

### `POST /api/cm/tasks/{id}/cancel`

Stop the card. Body optional: `{"reason": "<text>"}` (default
`cancelled by <actor>`). Returns `{"ok": true}`.

Journaled as `task.cancelled` (actor: the caller). A live session is
stopped and a headless run killed (`run.killed`). An unbuilt card
(`queued`, `blocked`, `planning`, `awaiting_approval`) loses its worktree
(`tree.removed`; the branch stays); a cancelled build keeps it. The card
moves to Backlog.

- **404** `no active task <id>`: unknown, or already `done`, `failed` or
  `cancelled` (so a cancel after a finished cancel is 404).
- **500** if the journal can't be written.

The check and the journal entry are one step: a cancel racing an
approval, an answer or another cancel either lands first or finds the
card already cancelled, in which case it does nothing and still returns
200.

### `POST /api/cm/tasks/{id}/retry`

- A `blocked` card whose project had no sandbox: queued again
  (`task.queued`) if the project has one now.
- Any other `blocked` card, or a `failed` one: `task.retried`, and the
  card goes back to To do (so its new plan can be approved). It is
  planned as the card reads on the board now: a title or body fixed
  while it sat failed counts (`task.retried` carries that text).
- A `needs_you` card stopped by a network block or a login: its build
  carries on (`block.retried`, then `build.continue`).

Returns `{"ok": true}`. Actor: the caller.

- **409** any other status (`only blocked or failed tasks can be retried`).
- **409** blocked for want of a sandbox, and its project still has none.
- **409** a `needs_you` card stopped for anything but a network block or
  a login.
- **409** the approved budget is used up (`info.spent`): answer with more
  budget instead.
- **409** `the card moved on meanwhile`: the status check and the journal
  entry are one step. For a network block or a login that includes the
  stop itself: of two retries at once one continues the build, the other
  gets 409 (`it was retried or the card moved on meanwhile`).

### `POST /api/cm/tasks/{id}/answer`

Answer a Needs You stop; the build carries on with the next run. That is
a background build run, also on a manual card: it runs because you asked
for it, and stops for you as an assisted one does. Body:

| Field | Type | |
|---|---|---|
| `text` | string | required: 1–20 000 characters after trimming (may be empty when the stop has `question.then`, below) |
| `add_budget` | object | optional: `{turns, minutes, dollars}`, each optional (default 0); turns ≤ 500, minutes ≤ 1440, dollars 0–200, at least one above 0 |

Returns `{"ok": true}`. Journaled (actor: the caller): `budget.extended` (if
budget was added), `question.answered`, `build.continue`. The next build
run is told your text; after failing checks it also gets each failing
check's command, exit code and output, and after a review of a card you
drove a session of, the reviewer's notes.

When the budget was used up before the checks or the review could start,
the stop's `question.then` names that step: added budget carries on with
it (`step.resumed` instead of `build.continue`), not with a build run, and
`text` is only journaled. A card that stopped before 0.1.8 because its
build changed terraform files (`question.source` `terraform`) has `then`
`checks` too: answering it runs its checks and review.

| Status | When | `info` |
|---|---|---|
| 409 | the card isn't `needs_you` | |
| 422 | text empty or over 20 000 characters; `add_budget` out of range | |
| 409 | the budget is used up and `add_budget` doesn't cover it | `{"spent"}` |
| 409 | lost a race: another answer, a cancel or a take-over landed first | |

The check and the journal entries are one step: of simultaneous answers
one is taken, the others get 409.

### `POST /api/cm/tasks/{id}/allow`

Body `{"rule": "WebFetch(domain:docs.rs)"}`: a tool, or `Tool(pattern)`
(required; unknown fields: 422). Adds it to the card's `--allowedTools`
for its headless runs (journaled as `tool.allowed`, once per rule). If
the card is waiting on a refused tool, its build carries on
(`build.continue`), and then only the rule it stopped on (its
`question.rule`) is taken, or a narrower one: the same tool with a pattern
where the stop had none, or a longer prefix of the same Bash command
(`Bash(npm install:*)` → `Bash(npm install left-pad:*)`). The check and
the journal entries are one step: of two requests at once one continues
the build. Returns `{"ok": true, "rule": "<rule>", "continued": bool}`.
CLI: `crowmark allow <card> '<rule>'`.

| Status | When | `info` |
|---|---|---|
| 409 | the card is `done`, `failed` or `cancelled` | |
| 422 | a malformed rule | |
| 409 | the rule covers `git push` or terraform/tofu/terragrunt, or is broad enough to: `Bash`, `Bash(git:*)`, a wildcard that isn't at the end (`Bash(* push)`), a shell or a wrapper that runs anything (`Bash(sh:*)`, `Bash(env:*)`, `Bash(bash -c:*)`). A path or quotes around the program change nothing (`Bash(/usr/bin/git push:*)`) | `{"why", "hard_deny": true}` |
| 409 | waiting on a refused tool, and the rule isn't the one it stopped on or a narrower one | `{"stopped_on": "<rule>"}` |
| 409 | the card moved on between the check and the journal entry | |
| 409 | the refused tool the card waits on is itself one of those | `{"why", "hard_deny": true}` |
| 409 | waiting on a refused tool and the budget is used up | `{"spent"}` |

### `POST /api/cm/tasks/{id}/takeover`

Switch an assisted or auto build to a live session you drive (stage
`taken over`). Journaled as `takeover.requested` (actor `you`).

- While a headless step runs: returns
  `{"ok": true, "pending": true, "wait_seconds": N}`. The run gets up to
  `CROWMARK_TAKEOVER_WAIT_SECS` (default 120) to finish; one still going
  then is stopped (journaled `run.killed`). Then a `manual` session opens.
- `needs_you`, `ready` or `approved`: the session opens now; returns
  `{"ok": true, "pending": false}`. With no room in its sandbox it stays
  `approved` and opens when there is.

| Status | When |
|---|---|
| 409 | not an assisted or auto build (manual, or not approved yet) |
| 409 | taking over was already asked for and is pending |
| 409 | the card moved on between the check and the request (the check and `takeover.requested` are one step, like answer) |
| 409 | any other status (`building` in a live session, `ended`, finished, …) |
| 409 | its sandboxes are stopped, or its worktree or workspace was removed |
| 409 | `the card moved on meanwhile: look again`: another session was being opened for it, or it changed before the terminal opened |
| 500 | the session couldn't be opened for another reason |

### `POST /api/cm/tasks/{id}/finish`

Mark the build done or failed. Body:
`{"outcome": "done" | "failed", "note": "<text>"}` (`note` optional).
Returns `{"ok": true}`. Journaled as `task.finished` (actor: the caller). A live
session is stopped (and a run of the card still going, which is waited
for before its worktree is removed). Done: the worktrees are removed (`tree.removed`; the
branch stays) and the card moves to Done. Failed: the worktree stays and
the card moves to Backlog.

- **422** `outcome must be done or failed` (checked before anything else,
  so even for an unknown card).
- **409** the card isn't `ended`, `needs_you` or `ready`.
- **409** `the card was finished or cancelled meanwhile`, or `task is
  <status>: it moved on meanwhile` (the status check and the
  journal entry are one step: a card is finished once, and not under a
  build that an answer started in between).

### `GET /api/cm/tasks/{id}/diff`

The card's changes against where its branch forks, uncommitted work
included: changes to tracked files, and files the session made and
hasn't `git add`ed (each shown whole, as a new file; ignored files are
left out; a new symlink is shown as a link, never read through). The
uncommitted part is read by the sandbox's git inside the sandbox, so it
is there only while the sandbox can be reached; committed work is read
on this machine. Returns `{"branch", "base", "files": [...], "diff", "truncated", "secrets": [...]}`.
`diff` is cut at 400 000 bytes (`truncated: true`) and credentials in it
are masked.

- **409** the card has no workspace, or hasn't been planned yet.
- **409** `this clone's git settings were changed in a way Crowmark won't
  run on your machine: <key>` (`info.clone_refused: true`): the crow's
  clone has a git setting outside the ones Crowmark allows (everyday ones,
  like husky's `core.hooksPath`, git-lfs and submodules, are fine), or its
  `.git` isn't a plain folder. `detail` names it and how to reset it. Approve and
  push answer the same way; a card being planned is `blocked` with it,
  a build stops (`needs_you`) with it.
- **500** git failed.

### `POST /api/cm/tasks/{id}/push`

Send the card's branch to your repo (the repo the project was added
from). Body optional: `{"allow_secrets": bool}` (default false). Returns
`{"branch", "sha", "to", "at", "secrets_overridden"}`, journaled as
`branch.pushed` (actor: the caller).

| Status | When | `info` |
|---|---|---|
| 409 | the card isn't `ready`, `ended`, `needs_you` or `done` | |
| 409 | no workspace; nothing to push (no worktree or base) | |
| 409 | uncommitted files in the worktree | |
| 409 | `push failed: …` (copying or landing the branch; a clone whose git settings were changed, see [diff](#get-apicmtasksiddiff)) | |
| 409 | no committed changes on the branch | |
| 409 | the changes look like credentials and `allow_secrets` isn't true | `{"secrets"}` |

## Sessions and terminals

A live session is Claude Code in a terminal Crowmark holds, in the card's
worktree inside its sandbox: a manual build, a take-over or a reopen.

### Terraform

Terraform files are changed, reviewed, scanned and sent like any others,
in every mode. Running terraform, tofu or terragrunt is another matter,
and goes by Claude Code's permission rules, which Crowmark passes on the
command line (what they can't catch: [SECURITY.md](../SECURITY.md#terraform)):

| Where | What |
|---|---|
| Background runs (plan, build, review, answers, master agent) | Denied, every subcommand. [Allow](#post-apicmtasksidallow) can't lift it |
| A plan check that names one of them | Never run: listed in `checks.not_run` |
| A session you drive (manual, taken over, reopened, `crowmark start`): `plan`, `init`, `validate`, `fmt`, `show`, `output`, `version`, `providers` | Claude asks you every time (Yes or No), also when your settings or the repo's allow it, and in every permission mode |
| The same session: everything else (`apply`, `destroy`, `import`, `state`, `taint`, `untaint`, `workspace`, `force-unlock`, `login`, `init -migrate-state`, `run-all`, `run`, …) | Denied |
| What you type in a shell yourself | Yours: not restricted |

A session gets these rules with `--settings` (`permissions.ask` and
`permissions.deny`), a background build with `--disallowedTools`.

### After a session

Manual mode is about the build only. When a session you drove (manual,
taken over or reopened) ends because Claude exited normally (status 0:
`/exit`, Ctrl+C or Ctrl+D twice), the card's checks and review run by
themselves, as after an assisted build, whatever the card's mode:

1. `build.ended` with `check_next: true`; the card is `ended`.
2. Nothing changed against `diff_base` (commits and uncommitted work):
   `checks.skipped`, and the card stays `ended`.
3. Else `step.started` with `after_session: true` (phase `checks`, or
   `review` when the plan has no checks), and the card is `building` with
   no `pane`. Credentials in the changes stop it; then the plan's checks
   run; then the review. The card ends `ready`, or `needs_you` with what's
   wrong.

- They don't start when Claude failed (any other status), when the session
  ended with Crowmark (stopped or restarted), or when the card was
  cancelled.
- While new cards are paused, the sandboxes are stopped or there is no
  room, the card stays `ended` with `check_next: true`, `waiting` says
  why, and they run once that's lifted. A restart of Crowmark during the
  checks or the review resumes that step.
- A failure never starts a build run by itself, in auto mode either:
  [reopen](#post-apicmtasksidreopen) the session, or
  [answer](#post-apicmtasksidanswer) to have a background build fix it.
- Uncommitted work is treated as an assisted build's: the checks run on
  it, the reviewer and the diff show it, and push refuses (409) until it's
  committed.
- The approved budget holds: used up, the card stops with
  `question.source` `budget` and `question.then`.

### `POST /api/cm/tasks/{id}/send`

Type into the live session (the UI's prompt box). Body
`{"text": "<text>"}` (required). Trailing newlines are dropped. Returns
`{"ok": true}`. Journaled as `build.input` (first 2000 characters, actor
`you`).

- **409** the card isn't `building`.
- **422** nothing to send; over 20 000 characters; control characters
  other than newline and tab.
- **409** the card builds on its own (assisted or auto): it has no
  terminal session.
- **409** `the session has exited`.

### `GET /api/cm/tasks/{id}/screen`

The session's screen as text (also after it exited). Query `lines`
(default 200, clamped to 10–5000): how far back to read, counted from
the bottom of the screen. The visible screen always comes whole (`rows`
lines), so `lines` below `rows` returns the screen and no history;
above it, the screen plus `lines − rows` lines of scrollback. Blank
lines at the end are dropped, trailing blanks of each line too. Returns
`{"text", "alive": bool, "status", "rows", "cols", "attached": <viewers>}`.

- **409** the card isn't `building` or `ended`.
- **404** no session screen (a headless build), or the session is gone
  (Crowmark restarted: reopen it).

### `GET /api/cm/tasks/{id}/attach`

A WebSocket onto the live session: what `crowmark attach <card>` uses.
Query `rows`, `cols` (default 24×80). With a browser session the
handshake needs the Origin check (see [Auth](#auth)); the CLI uses the
bearer token.

Refused before the upgrade, with the usual JSON error:

- **409** a headless build (take over first), an exited session (reopen
  it first), a session gone after a restart, or any status but `building`.
- **422** not a WebSocket handshake.

Frames:

- Client → server: **binary** = terminal input, written as is (raw
  keystrokes; the `send` limits don't apply). **Text** = JSON control,
  only `{"resize": {"rows": R, "cols": C}}` (1–1000 each; the session
  is never made smaller than 2 rows × 10 columns, so a smaller size is
  taken as that); anything else closes the connection.
- Server → client: first **text** `{"type": "hello", "card", "title", "rows", "cols", "viewers"}`,
  then **binary** output (the first binary frame is the whole screen).
  At the end a **text** `{"type": "ended", "status", "message"}` or
  `{"type": "closed", "message"}`, then a close frame.
- Frames are capped at 1 MiB. Keystrokes aren't journaled; attaching and
  detaching are (`session.attached`, `session.detached`).

### `POST /api/cm/tasks/{id}/terminal`

Open in terminal: your terminal app, attached to the live session. No
body. Returns `{"opened": true, "terminal"}` (journaled as
`session.terminal_opened`), or `{"opened": false, "command", "why"}`
where Crowmark can't open one (no desktop, the Docker image): paste
`command` yourself.

- **409** as attach.
- **500** the opener failed.

### `POST /api/cm/tasks/{id}/reopen`

Start a new session for a card you drove a session of (`build_sessions`
above 0), resuming its conversation: when it's `ended`, `needs_you` or
`ready`, and while a headless step of it runs or waits (its checks, its
review, a build run you asked for). A step is stopped first
(`step.stopped`, and `run.killed` for a run), and the session opens once
nothing of it is left in the worktree, which can take some seconds. If
the session then can't be opened, stopped checks or a stopped review are
put back (`step.resumed`). No body. Returns `{"ok": true}`.

- **409** any other status (a live session, finished, …), or a card you
  never drove (use [takeover](#post-apicmtasksidtakeover)).
- **409** `the card's checks are still stopping in the sandbox: try again
  in a moment`.
- **409** `paused: no new cards start`.
- **409** no room in its sandbox (`detail` says why).
- **409** its worktree was removed, its workspace was removed, or its
  sandboxes are stopped (`sandbox stopped: start it to continue`).
- **409** `the card moved on meanwhile: look again` (two reopens at once:
  one opens the session).
- **500** the session couldn't be opened for another reason (sbx, the
  terminal).

### `POST /api/cm/tasks/{id}/session`

What `crowmark start --card <id>` runs in your terminal. Body optional:
`{"sandbox": "<agent sandbox>"}` (default: the card's; unknown fields:
422). The conversation is chosen as Reopen chooses it: the card's
conversation resumed by id, a headless one (or one a running build or
session holds) forked, a fresh session briefed from the card if it's gone
from the sandbox (`notice` says so). Returns
`{sandbox, tree, subdir, claude, session_id, notice, adopted}`; `claude`
is the argument list for `claude` (a brief, when there is one, is its last
item, after `--`). A conversation counts as there when `claude --resume`
would find it from the card's worktree: started in that folder or in
another worktree of the same clone, in that sandbox. Journaled as `session.terminal`
(actor `you`). When nothing of the card is running, a fork or fresh
session becomes the card's conversation (`adopted: true`), so the next
session resumes it.

- **409** the card has no worktree: none yet (it's planned first), or it
  was removed (after Done, or a cancel before building).
- **409** its workspace was removed; no sandbox for the card.
- **422** `sandbox` isn't an agent sandbox Crowmark knows.

## Projects and workspaces

A workspace is one crow of a project: a folder with clones of its repos
and one or more agent sandboxes.

### `GET /api/cm/projects`

`{"workspaces": [...], "projects_dir": "<path>"}`. Each workspace:

| Field | Type | |
|---|---|---|
| `id`, `root`, `crow`, `mode_cap` | | |
| `imported_from` | string \| null | the slot folder it was imported from |
| `from_config` | bool | set in crowmark.toml |
| `memory` | object | `{total_gb, base_gb, per_session_gb, limit_gb, max_sessions}`: `total_gb` is the sandbox's memory as asked for (`memory` when the project was added); the rest are Crowmark's estimates for admitting one more session (a base for the VM, a cost per session, a limit under the total) |
| `agents` | array | as in `/state` |
| `projects` | array | `[{name, repo, board_project, cloned, branch, base}]` |
| `running`, `held`, `max_sandboxes`, `growing` | | as in `/state` |

### `POST /api/cm/projects`

Add a project. One of four forms:

| Form | Fields |
|---|---|
| A new project | `repo` (absolute path to a git repo on the machine Crowmark runs on), `name` (default: the repo folder's name; letters, digits, `-`, `_`, `.`, up to 60, not starting with `.`), `memory` (default `4g`; 1–64 GB) |
| One more repo in a workspace | `repo`, `workspace`, optional `name`. Cloned into every crow of that project |
| Another crow | `workspace`, `new_crow: true` (no `repo`) |
| Import from the slot tool | `import` (absolute path to a slot folder or its sandbox.toml), nothing else |

A new project's workspace id (and its folder under the projects folder)
is the name as a slug: lower-cased, with `_`, `.` and spaces turned into
`-`, and `-` trimmed from both ends (`Lit.Name_2` → `lit-name-2`). The
name itself is kept for the clone's folder and `projects[].name`.

Returns `{"workspace": "<id>", "log": [...], "skipped": [...], "warnings": [...]}`
(`skipped`: imported projects left out, with `name`, `path`, `reason`,
`fix`). Journaled as `project.added`.

- **422** none of the forms; a relative path; not a git repository; a bad
  name or memory; `new_crow` with a repo, or without a workspace; `import`
  with other fields; an unreadable slot folder; the projects folder inside
  the slot folder; board projects that can't be mapped.
- **404** `no workspace <id>`.
- **409** already exists: a workspace by that name, the repo already in
  the workspace, the project folder (any folder, file or link of that
  name that Crowmark didn't make: nothing is written into it), a slot
  folder there, the slot folder already imported.
- **409** making the imported project failed.
- **500** making the folder, clones or sandbox failed.

### `POST /api/cm/workspaces/{id}/pull`

Update the crow's clones from your repos (fast-forward only). Returns
`{"results": [{"project", "ok", "message"}]}`. Journaled as
`project.pulled`. **404** unknown workspace; **500** no sandbox found.

### `POST /api/cm/workspaces/{id}/stop`

Stop every agent sandbox of the crow, and hold the workspace: nothing new
starts in it until you start it again. Waits up to 60 s for cancelled
runs to finish stopping. Returns `{"stopped": [sandboxes]}`. Journaled:
`workspace.held`, `sandbox.stopped`.

- **404** unknown workspace.
- **409** cards are planning or building there.
- **409** a cancelled run is still stopping after 60 s.
- **409** sbx couldn't stop a sandbox.

### `POST /api/cm/workspaces/{id}/start`

Lift the hold; the sandboxes start on their next use. Returns
`{"released": bool}` (false if it wasn't held). Journaled as
`workspace.released`. **404** unknown workspace.

### `POST /api/cm/workspaces/{id}/mode_cap`

Body `{"mode_cap": "manual" | "assisted" | "auto"}`. Returns
`{"ok": true}`. Journaled as `workspace.mode_cap`.

- **422** another value (checked first).
- **409** the workspace is set in crowmark.toml.
- **404** unknown workspace.

### `POST /api/cm/workspaces/{id}/max_sandboxes`

Body `{"max_sandboxes": n}`, `n` 1–8 (unknown fields: 422). Returns
`{"ok": true, "max_sandboxes": n}`. Journaled as
`workspace.max_sandboxes`. CLI: `crowmark set <ws> --max-sandboxes N`.

- **422** out of range (checked first).
- **409** the workspace is set in crowmark.toml.
- **404** unknown workspace.

## Master agent

A Claude run with no tools that looks over running work. It may ask for
two actions only, each checked: `pause`, and `stop` (cancel a card that is
planning, or building headless).

### `GET /api/cm/master`

`{"history": [{seq, at, kind, data}], "model", "watch_minutes"}`:
the last 100 `master.asked` and `master.said` entries, oldest first.

### `POST /api/cm/master`

Ask it. Body `{"question": "<text>"}`: 1–2000 characters after trimming,
no control characters but newline. Journaled as `master.asked`, then
`master.said`. Returns the `master.said` data:
`{"trigger": "you", "run_id", "summary", "actions": [{action, allowed, why}], "dollars", "model"}`.

Each of `actions` is one thing the master asked for, after Crowmark
checked it (at most 10 are read):

| Field | Type | |
|---|---|---|
| `action` | object | what it asked, as it wrote it: `{"do": "pause", "why"?}` or `{"do": "stop", "task": "<card id>", "why"?}` |
| `allowed` | bool | true: it passed the check and was done (the dispatcher paused; the card cancelled, journaled with actor `master`) |
| `why` | string | empty when allowed; else why not (`no such task`, `it's an interactive session: only you can stop it`, `it's <status>, not running`, `"<x>" isn't something the master agent may do`, or the error of doing it) |

- **422** a question out of range.
- **409** no sandbox has room for it (or no project is added yet).
- **500** its run failed or its reply wasn't in the expected form
  (journaled as `master.said` with `error`).

## Live stream

### `GET /api/cm/stream`

Server-sent events for the UI. Each event is a `data:` line of JSON (no
event names); a keep-alive comment every 15 s. The UI refetches what
changed.

| `kind` | Other fields | |
|---|---|---|
| `journal` | `entry` | a journal entry was written (the full entry, plan included) |
| `board` | | a card changed |
| `run` | `task`, `run_id` | a run wrote output (at most ~3 a second per run) |
| `workspaces` | | the workspace list, or an auto-grow, changed |
| `resync` | | this client fell behind: refetch everything |

## Journal entries

Every decision is a journal line first: `{seq, at, task_id?, kind, actor, data}`
(`at` RFC 3339, UTC). Read them with `/api/cm/feed` or the stream.

### Cards

| Kind | Data |
|---|---|
| `task.queued` | `title`, `body`, `project_id`, `workspace`, `slot_project`, `plan_model` |
| `task.blocked` | `reason`, `run_id`? |
| `task.edited` | `title`, `body`, `status_was` |
| `plan.started` | `run_id`, `model`, `sandbox` |
| `tree.ready` | `tree`, `base_sha`, `diff_base`, `run_id` |
| `run.started` | `run_id`, `sandbox` |
| `plan.ready` | `run_id`, `plan` (`{text, hash, title, risk, touches, checks}`; `{hash}` in the feed), `session_id`, `base_sha`, `diff_base`, `cost_usd`, `num_turns`, `model` |
| `plan.failed` | `run_id`, `error` |
| `secrets.found` | `where` (`plan` or `diff`), `findings` (`[{kind, file?, line?, preview}]`) |
| `task.rejected` | `feedback` |
| `task.retried` | `title`?, `body`? (the card's text on the board when it was retried: what is planned), `reason`? |
| `task.approved` | `binding`, `digest`, `brief` (the headless brief; null for manual) |
| `task.cancelled` | `reason` |
| `run.killed` | `run_id`; `reason`? (`card edited`, `card finished`, `session reopened`, a take-over; left out when the card was cancelled: the `task.cancelled` next to it says why), or `orphaned: true` (after a restart) |
| `run.finished` | `run_id`, `phase`, `session_id`, `exit_code`, `timed_out`, `cancelled`, `turns`, `seconds`, `dollars`, `is_error`, `block` |
| `step.started` | `phase` (`build`, `checks`, `review`, `auto_answer`), and per phase `run_id`, `mode`, `resumed`, `after_session` (the first step after a session you drove), `check_run`, `tree`, `head` |
| `step.resumed` | `phase`, `reason` (Crowmark restarted during checks or review, budget was added for them, you carried on from a stop before them, or the session they were stopped for couldn't be reopened) |
| `step.stopped` | `phase`, `reason` (you reopened the session while the step ran or waited; actor `you`) |
| `checks.skipped` | `reason` (`nothing changed`: a session you drove left nothing to check) |
| `question.asked` | `source`, `kind`, `text`, and per source below |
| `question.auto_answered` | `question`, `answer`, `model` |
| `question.answered` | `text`, `question` |
| `budget.extended` | `turns`, `minutes`, `dollars` |
| `build.continue` | `prompt`, `fix`? (an automatic fix round), `reason`? |
| `checks.finished` | `passed`, `results` (`[{cmd, exit_code, passed, seconds, output}]`), `not_run`? (checks that name terraform: yours to run) |
| `review.finished` | `approved`, `notes`, `head`, `model` |
| `task.ready` | `head`, `terraform` (the branch changes terraform files) |
| `takeover.requested` | `when`, `wait_seconds` (while a step runs); `{}` otherwise |
| `task.finished` | `outcome` (`done` or `failed`), `note` |
| `tree.removed` | `tree` |
| `tree.remove_failed` | `tree`, `error` |
| `branch.pushed` | `branch`, `sha`, `to`, `at`, `secrets_overridden` |
| `tool.allowed` | `rule`, `continued` |
| `block.retried` | `source`, `host` |
| `board.move_refused` | `to` (`done`), `reason` |
| `board.update_failed` | `error` (moving the card on the board failed) |

`question.asked` by `source`:

| Source | Extra data |
|---|---|
| `agent` | `questions` (`[{kind, text, bounded}]`); `escalated_by`, `reply` when the auto-answerer couldn't answer |
| `checks` | `failing` (each failing check's command, exit and output) |
| `review` | `notes`, or `reply` if the review didn't finish |
| `terraform` | `files` (only in journals from before 0.1.8: a build that changed terraform files stopped there) |
| `secrets` | `findings` |
| `budget` | `then`? (`checks` or `review`: the step that was next, which added budget carries on with) |
| `error` | none |
| `network` | `host`, `origin`, `detail`, `approval`, `managed`, `commands` |
| `login` | `url`, `code`, `login_command`, `attach` |
| `tool` | `tool`, `what`, `rule`, `allowable`, `why`, `command` |

`kind` says who should answer. For a question the agent asked
(`source: agent`) it is `product` or `technical`, as labelled. Stops
Crowmark raises after a build step or a session have a fixed one: `checks`, `review`
and `secrets` are `technical`, `terraform` is `product`. For the other
sources (`budget`, `error`, `network`, `login`, `tool`) `kind` is the
source itself.

### Sessions

| Kind | Data |
|---|---|
| `build.started` | `mode`, `pane`, `window`, `session_run`, `reopen`, `take_over`, `resumed_plan_session`, `model`, `sandbox`, `session_id`, `resumed`, `forked`, `session_missing`, `notice` |
| `build.failed_to_start` | `error` |
| `build.ended` | `exit_status`, `reason`, `screen_tail`?, `check_next` (checks and review are next: Claude exited normally) |
| `build.input` | `text`, `chars` |
| `session.killed` | `session_run`, `orphaned` |
| `session.check_failed` | `session`, `error` |
| `session.fresh` | `session_missing`, `sandbox`, `run_id`, `notice`: a headless build run couldn't resume the card's conversation (not in that sandbox) and started a fresh one with a brief |
| `session.trusted` | `folders`, `config` |
| `session.trust_failed` | `error` |
| `session.terminal` | `sandbox`, `tree`, `session_id`, `resumed`, `forked`, `session_missing`, `notice`, `adopted` |
| `session.terminal_opened` | `terminal`, `auto`? |
| `session.terminal_not_opened` | `why`, `command`?, `auto` |
| `session.attached` | `viewers`, `rows`, `cols` |
| `session.detached` | `why`, `viewers` |
| `session.network_blocked` | `host`, `origin`, `detail`, `approval`, `managed`, `commands`, `pane` |

### Workspaces, sandboxes and the rest

| Kind | Data |
|---|---|
| `project.added` | `workspace`, `log`, `skipped`, `warnings` |
| `project.pulled` | `workspace`, `results` |
| `workspace.mode_cap` | `workspace`, `mode_cap` |
| `workspace.max_sandboxes` | `workspace`, `max_sandboxes`, `was` |
| `workspace.held` | `workspace` |
| `workspace.released` | `workspace`, `reason`? |
| `sandbox.stopped` | `workspace`, `sandboxes` |
| `sandbox.created` | `workspace`, `sandbox`, `n`, `auto: true`, `reason` |
| `sandbox.create_failed` | `workspace`, `sandbox`, `n`, `error` |
| `sandbox.idle_stopped` | `workspace`, `sandbox`, `idle_since`, `idle_seconds` |
| `dispatch.paused`, `dispatch.resumed` | none |
| `settings.changed` | `open_sessions_in_terminal` |
| `master.asked` | `text` |
| `master.said` | `trigger` (`you` or `watch`), `run_id`, `summary`, `actions`, `dollars`, `model`; or `error`, `reply` |

## The CLI

`crowmark <command>` talks to the server over this API with the admin
token (`add`, `status`, `pull`, `push`, `diff`, `start`, `attach`,
`allow`, `set`, `stop`, `start-sandbox`), so the same errors apply: a
refusal prints `crowmark: <detail>` on stderr. It sends
`X-Crowmark-Actor: cli`: journal entries it causes have the actor `cli`.

Exit codes:

| Code | |
|---|---|
| 0 | done |
| 1 | done, with something to look at: `pull` when a repo couldn't be pulled; `doctor` when a check failed |
| 2 | refused or failed: the server said no (any 4xx/5xx), it can't be reached, a bad settings file, a missing token, wrong arguments (clap's usage errors), `attach` without a terminal |
| other | `start` and `attach` end with the session's own exit code (`claude`'s) |

`crowmark check` reads the settings file (`--config`, `CROWMARK_CONFIG`,
else `crowmark.toml`) and validates it without starting anything or
touching sbx: the TOML parses and every value has the right type (unknown keys are
ignored); model ids look
like Claude model ids; workspace ids are unique and made of letters,
digits, `-`, `_`; crow numbers start at 1; `max_sandboxes` is 1–8;
`mode_cap` is `manual`, `assisted` or `auto`; the memory numbers leave
room for one session (`base_gb + per_session_gb ≤ limit_gb ≤ total_gb`,
`max_sessions ≥ 1`); no board project is mapped to two workspaces. It
prints `ok: …` and exits 0, or the first problem and exits 2. It doesn't
check that folders, repos or sandboxes exist: `crowmark doctor` looks at
the machine.
