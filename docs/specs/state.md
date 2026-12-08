# State

CLI commands and the supervisor share state through files. There is no IPC: a command changes the desired state under a lock, and the supervisor reconciles on its next tick, so a crash recovers by reconciling again.

## Location

State lives in `orchestral/` inside the repository's git common directory, which `git rev-parse --git-common-dir` gives. Every worktree of a repository resolves to the same directory, normally `.git/orchestral/` in the main checkout. Git never tracks it.

| File | Holds |
| --- | --- |
| `state.json` | The current state. |
| `events.jsonl` | Every event, one per line, append-only. |
| `github.json` | The supervisor's last GitHub snapshot: open issues and PRs, PR drafts, heads, CI results and reviews, comment ids seen recently, when the last poll succeeded, and its failures and backoff. |
| `watch-cursor` | The `seq` of the last event `orchestral watch` delivered to the orchestrator, as a number and a newline. |
| `watch/<session id>` | The beat of a running `orchestral watch` for that session: its pid, rewritten every second, so its modification time says whether it still runs. `claim` reads it. |
| `lock` | The advisory lock. Its contents don't matter. |
| `supervisor.pid` | The running supervisor, as `{"pid": n, "started": "<ps lstart>"}`. The start time tells it from a later process that reuses the pid. |
| `logs/supervisor.log` | The supervisor's log, one timestamped line per entry. |
| `logs/preview-<pr>.log` | A preview's setup and server output. |

## `state.json`

A JSON object with a `schema` version, currently `15`. A file with any other version is an error, so an older or newer binary never misreads it. A missing file reads as the default state, except that `next_seq` follows the highest `seq` in `events.jsonl`, so a state set aside (as after an upgrade to another schema) never reuses a seq and `watch`'s cursor stays valid.

| Field | Meaning |
| --- | --- |
| `schema` | The schema version. |
| `next_seq` | The `seq` the next event gets, starting at `1`. |
| `workers` | Each worker by name: its session name, issue, model, effort, worktree, branch, the job id `claude --bg` printed (null until launched), for a reviewer the PR it reviews as `review_of` (null for a worker), and when it was created. |
| `orchestrator` | The session that claimed the repository, as its session id and when it claimed, or null. |
| `paused` | Whether the fleet is paused. While it is, spawns are refused. |
| `run_started_at` | When the current run started, in RFC 3339 UTC, or null before the first run. The supervisor sets it when it starts with no worker open, and the fleet budget counts from here. |
| `observed` | What the supervisor last saw each launched worker's session doing, by worker name: `busy`, `idle`, `waiting` or `exited`, `lost` once a restarted supervisor finds it can't be resumed, or `stopping` while `orchestral stop` ends its session. |
| `reviews` | The latest review verdict on each PR, by PR number: the head commit it's for as `sha`, whether it `passed`, and the commits that `failed` review, oldest first. A worker taking over the PR with `spawn --pr` clears `failed`. |
| `wound_down` | The plan window the fleet wound down for, as `window` and its reset time `resets_at` (RFC 3339 UTC, or null), until it resets. Null otherwise. |
| `usage` | The run's fleet usage as the supervisor last read it: `estimated_tokens` and when, `at`. Null until the first read of a run. |
| `budget_reached` | Whether this run's usage has reached `fleet_token_budget`. A new run clears it and `usage`. |
| `routes` | Each PR's merge route, by PR number: `to` (`human` or `supervisor`) and `reason`. A PR without one is the owner's to merge. |
| `asked` | The open PRs the supervisor asked the owner to merge, labelled `needs-discussion`. Such a PR can't be routed to the supervisor. A PR that's no longer open is removed. |
| `approvals` | The head commit the owner approved on each open PR with `/approve`, by PR number. A new head lapses it. |
| `holds` | The open PRs the owner put on hold with `/hold`. |
| `proposals` | Workers on their issue's design proposal, by name, with when it started in RFC 3339 UTC. `orchestral proposal-done` and `cleanup` remove one. |
| `proposal_tokens` | Weighted tokens this run's finished design proposals used. A new run resets it. |
| `previews` | Each PR's preview, by PR number: `want` (`running`, `made_room`, `off` after `try --stop`, or `closed` once its PR merged or closed), when `try` last asked for it as `requested_at`, its `worktree`, the PR's `branch`, its `server` (`pid`, process `group`, `started` from `ps`, `port`, the worktree's `head` when it started, whether `portless` runs it, and its link as `url`, or null; under portless, `pid` is the route's), the lockfile hash setup last ran for as `set_up_for`, `restarts` since it last started at its commit, and `failure`, why it stopped trying (`at`, the commit then, and `why`), or null, and `comment`, the id of the PR comment holding its tailnet link, or null. A `closed` preview is removed once its server has stopped. |
| `nags` | Each worker waiting on the owner, by name, `pr-<n>` for a PR the owner was asked to merge whose worker is gone, or `issue-<n>` for a `blocked` issue the owner was asked about whose worker is gone: `since` (when it started waiting), `sent` (reminders so far) and `last_sent_at`. A worker that stops waiting is removed. |
| `nag_sessions` | Reminder sessions not yet stopped: `job_id` and `started_at`. |
| `next_nag` | The number in the next reminder session's name, starting at `1`. |

Later features add their own fields here. Any change to the fields raises `schema`, so an older binary refuses the file rather than dropping fields it doesn't know.

## `events.jsonl`

Each line is one event:

```json
{"seq":1,"ts":"2026-11-02T08:52:10.123Z","kind":"worker","text":"issue-12 opened PR #40"}
```

| Field | Meaning |
| --- | --- |
| `seq` | Increases by one per event. A process crash can skip one, but never reuses one. A power loss can, since the files aren't synced to disk on every write. |
| `ts` | When the event was recorded, in RFC 3339 UTC. |
| `kind` | What the event is about. |
| `text` | The event, for people and the orchestrator. |

Lines are only ever appended. `orchestral watch` delivers them to the orchestrator and records the last one delivered in `watch-cursor` (see `docs/specs/cli.md`).

## Writes

- Every change to `state.json`, and every event appended, happens while holding an exclusive advisory lock on `lock`.
- `state.json` is written to a temp file in the same directory, synced, then renamed over the old file. A reader never sees a partial write, so reading doesn't take the lock.
- Recording an event writes `state.json` first, with `next_seq` advanced, and then appends the line. If a crash left the last line without its newline, the append ends that line first, so only the torn event is lost.
