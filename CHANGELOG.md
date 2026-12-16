# Changelog

## Unreleased

### Workers and review

- Workers review a PR the way the project's own instructions say, below the policy's `review_command` and above the built-in check, and every PR still gets at least one review (ADR-0015).
- The project's instructions decide which findings need a fix. A review that passes with minor findings ends there, and optional improvements go to Findings as `[pending]`.
- A re-review covers only what changed since the last reviewed commit. A clean merge from `main`, or a minor fix on a PR routed to the owner, lets the worker record the pass again without a re-review.
- A worker declines a finding it must fix only by posting its evidence in a PR comment on a PR routed to the owner, or elsewhere when a fresh subagent agrees the finding is wrong.

## 0.2.1 (2026-12-02)

### Worker guard

- The guard blocks more ways around it: shell `-c` scripts and `eval`, inline interpreter code that runs `gh` or `git`, push targets filled in by the shell, `gh` and `git` aliases, `gh auth token`, REST and GraphQL merges and approvals, `--no-verify` and `core.hooksPath`, unsetting `ORCHESTRAL_WORKER`, and comment bodies it can't read.
- The CLI spec and `SECURITY.md` list what the guard leaves to branch protection, and the `known_bypasses_documented` test keeps that list current.

### Docs

- The README explains branch protection and adds it to setup.
- Approving a PR with `/approve` now asks for a line on what you checked, so the approval shows on GitHub.
- The default branch must be `main` for now (#178).
- `STATE.md` lives in `docs/process/`.

### Internal

- GitHub polling is split into one function per entity, with no change in behaviour.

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
