# Changelog

## 0.2.0 (2026-12-01)

### Setup

- `/orchestral:init` sets a project up in one step, and the README's quick start is copy-pasteable.
- Tested on Claude Code 2.1.327. `doctor` accepts later patch releases and warns on older ones.
- `fleet_token_budget: off` runs without a budget.
- `require_ci: false` lets a repository without CI merge, while a failed or running check still holds a PR back. Planning adds a CI issue first only when `require_ci` is on.

### Status and events

- `status` lists open PRs without a worker and who merges them, or `not routed`.
- The supervisor reports a worker that stays busy without writing to its transcript, and a ready PR that starts conflicting with `main`.
- A decided finding put back to `[pending]` or removed from a PR body records an event.
- A PR blocked after two review rounds stays open, and the owner is asked whether to carry it on, with reminders.

### Workers and review

- Workers are asked for screenshots only when the policy has a `preview`, and point them at the host-served preview.
- `review --pass` refuses until the PR has a `## Findings` section.

### Fixes

- A worker that's still starting, or idle within its start grace, isn't reported as exited.
- A worker being stopped isn't reported by the supervisor.
- No heartbeat is recorded while the orchestrator's watch is stopped.

## 0.1.0 (2026-11-20)

First release: planning from a brief, one worker session per issue with fresh-subagent review, owner decisions with reminders, a supervisor that merges approved PRs, and limits on workers, plan usage and a fleet token budget.
