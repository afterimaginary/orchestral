# Project State

**Goal:** A small workflow layer for Claude Code that plans the work from a brief, runs a fleet of workers within a budget, and brings the user in for designs and decisions that are theirs.

## Where We Are

v0.2.1 is released. Every part runs end to end, from a brief through planning, review and merge, and an Orchestral fleet took [cc-notify-tts](https://github.com/afterimaginary/cc-notify-tts) from a brief to a public release. What's left is testing long unattended runs, such as a fleet idling for days.

## Features

- [x] Plan from a brief: milestones and issues, filed once the owner approves
- [x] Workers: one session per issue, in its own worktree, from issue to reviewed PR
- [x] Limits: worker cap, plan usage limit and fleet token budget, enforced by the binary
- [x] Owner decisions: designs, questions, merges and previews, with reminders until answered
- [x] Supervisor: watches workers and GitHub, wakes the orchestrator and merges approved PRs
- [x] Pacing and recovery: winds down at the plan limit, resumes after the reset, and catches up after a restart
- [ ] Long unattended runs: a fleet idling for days (#2, #44)

## Recently Done

- README: how Orchestral was built and who did what, a diagram of the flow, and the tested Claude Code version explained against the fixtures (#192)
- The worker guard closes the common ways around it (shell `-c`, `eval`, inline interpreter code, aliases, `--no-verify`, `ORCHESTRAL_WORKER`, REST and GraphQL merges, bodies it can't read), and `known_bypasses_documented` lists what it still can't catch; the README asks for branch protection (#179)
- `/orchestral:init` sets a project up in one step, `doctor` accepts later Claude Code patch releases, and Orchestral is tested on Claude Code 2.1.327
- `status` lists open PRs without a worker, with who merges them or `not routed` (#151)
- A PR blocked after two review rounds stays open, and the orchestrator asks the owner whether to carry it on, with reminders after the worker is gone (#167)
- A decided finding removed from a PR body records an event too (#165)
- Planning makes "add CI" the first issue only when the policy's `require_ci` is on (#146)
- A decided finding put back to `[pending]` in a PR body records an event, and workers are told to edit the current body (#159)
- The supervisor reports a worker that stays busy for 15 minutes without writing to its transcript (#138)
- Release preparation: `verify` on GitHub-hosted macOS and Ubuntu runners, `SECURITY.md`, and v0.1.0 (#133)
- The policy moves out of managed repositories into `~/.config/orchestral`, and the plugin installs at local scope (#132)
- README: how to install, set up and use Orchestral (#127)
- Installs from this repository's marketplace, building its binary on first use (#125)

## Up Next

1. A fleet through a long idle (#44)
2. A plugin monitor across a multi-day idle (#2), once a machine can stay up that long
3. A default branch other than `main` (#178)

## Needs Your Decision

- None.

## Notes

- `verify` runs on GitHub-hosted macOS and Ubuntu runners; the final `verify` job passes only when both do.
- Work order: earliest milestone, then the lowest-numbered issue whose dependencies are closed.
