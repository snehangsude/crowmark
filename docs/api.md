# API notes: workspaces and their sandboxes

Every route is under `/api/cm/` and needs the admin token (or its browser
session). This page covers the part the UI's sandbox panels use; the rest
is in `src/api.rs`.

## `GET /api/cm/state` → `workspaces[]`

Fields added for sandboxes are marked *new*; the others were there before
and stay.

| Field | Type | |
|---|---|---|
| `id`, `crow`, `mode_cap`, `running`, `max_sessions`, `held`, `limit_gb`, `projects` | | as before (`max_sessions` is the per-sandbox cap from `memory`) |
| `max_sandboxes` | int | *new*: how many agent sandboxes the crow may grow to (1–8) |
| `growing` | bool | *new*: an agent sandbox is being made for it right now |
| `from_config` | bool | *new*: set in crowmark.toml (its `mode_cap` and `max_sandboxes` can't be changed over the API) |
| `agents` | array | one per agent sandbox of the crow, lowest `n` first (below) |

`GET /api/cm/projects` returns the same `agents[]` objects, and
`max_sandboxes` and `growing` on its workspaces too.

### `agents[]`

| Field | Type | |
|---|---|---|
| `n` | int | agent number (`crow-<prefix>-<crow>-<n>`) |
| `sandbox` | string | the sbx sandbox name |
| `status` | string | as `sbx ls` says (`running`, `stopped`, …; `unknown` before the first listing) |
| `running` | int | sessions Crowmark holds in it (planning or building) |
| `external` | int | Claude sessions you started that count against its room (0 if the workspace has `count_external_sessions = false`) |
| `est_gb` | number | the admission estimate for its sessions |
| `cpu_pct` | number \| null | *new*: CPU busy, 0–100 over all its CPUs, from the last sample |
| `mem_used_gb` | number \| null | *new*: MemTotal − MemAvailable, GB (2 decimals) |
| `mem_total_gb` | number \| null | *new*: the VM's memory, GB |
| `sampled_at` | rfc3339 \| null | *new*: when that sample was taken. All four are null for a stopped sandbox (never sampled: that would start it), before the first sample, and when sampling failed |
| `max_sessions` | int | *new*: sessions this sandbox can hold by admission's rules: the session cap and the memory estimate, whichever is lower |
| `free` | int | *new*: `max_sessions − running − external`, at least 0 |
| `sessions` | array | *new*: what runs in it (below) |
| `auto` | bool | *new*: Crowmark made it (auto-grow) |
| `idle_since` | rfc3339 \| null | *new*: since when it has had no session at all, for a sandbox that is stopped after `CROWMARK_IDLE_STOP_SECS` of that (agents 2+ only; null otherwise) |

### `sessions[]`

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

## `POST /api/cm/workspaces/{id}/max_sandboxes`

Body `{"max_sandboxes": n}`, `n` 1–8. Returns `{"ok": true, "max_sandboxes": n}`.
422 if out of range, 404 for an unknown workspace, 409 for one set in
crowmark.toml. Journaled as `workspace.max_sandboxes`. CLI:
`crowmark set <ws> --max-sandboxes N`.

## `POST /api/cm/tasks/{id}/allow`

Body `{"rule": "WebFetch(domain:docs.rs)"}`: a tool, or `Tool(pattern)`.
Adds it to the card's `--allowedTools` for its headless runs (journaled as
`tool.allowed`). If the card is waiting on a refused tool, its build carries
on (`continued: true`). 422 for a malformed rule, 409 for one covering
`git push` or terraform/tofu/terragrunt (`info.hard_deny: true`) or when the
refused tool itself is one of those. CLI: `crowmark allow <card> '<rule>'`.

`POST /api/cm/tasks/{id}/retry` also continues a card stopped by a network
block or a login (journaled as `block.retried`).

## `POST /api/cm/tasks/{id}/session`

What `crowmark start --card <id>` runs in your terminal. Body optional:
`{"sandbox": "<agent sandbox>"}` (default: the card's). The conversation is
chosen as Reopen chooses it: the card's conversation resumed by id, a
headless one (or one a running build or session holds) forked, a fresh
session briefed from the card if it's gone from the sandbox (`notice` says
so). Returns `{sandbox, tree, subdir, claude, session_id, notice, adopted}`;
`claude` is the argument list for `claude`. Journaled as `session.terminal`.
When nothing of the card is running, a fork or fresh session becomes the
card's conversation (`adopted: true`), so the next session resumes it.
409 for a card without a worktree, 422 for an unknown sandbox.

## Journal entries

| Kind | Data |
|---|---|
| `sandbox.created` | `workspace`, `sandbox`, `n`, `auto: true`, `reason` |
| `sandbox.create_failed` | `workspace`, `sandbox`, `n`, `error` |
| `sandbox.idle_stopped` | `workspace`, `sandbox`, `idle_since`, `idle_seconds` |
| `workspace.max_sandboxes` | `workspace`, `max_sandboxes`, `was` |
| `question.asked` (block stops) | `source`: `network` (`host`, `origin`, `detail`, `approval`, `managed`, `commands`), `login` (`url`, `code`, `login_command`, `attach`) or `tool` (`tool`, `what`, `rule`, `allowable`, `why`, `command`) |
| `tool.allowed` | `rule`, `continued` |
| `block.retried` | `source`, `host` |
| `session.terminal` | `sandbox`, `tree`, `session_id`, `resumed`, `forked`, `session_missing`, `notice`, `adopted` |
| `session.network_blocked` | `host`, `origin`, `detail`, `approval`, `managed`, `commands`, `pane` |
