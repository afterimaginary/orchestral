---
description: A project's own instructions decide how its PRs are reviewed and which findings need a fix, with the policy's `review_command` above them and a built-in brief below, while Orchestral keeps the merge gate: a pass recorded at the exact head.
status: accepted
---

# ADR-0015: Projects decide how their PRs are reviewed

## Context

Under ADR-0011 the worker prompt prescribes the whole review: the subagent's brief, its report and what happens next. A project that has its own review process then gives its workers two sets of instructions, with different briefs, report formats and round limits.

The prompt also asks the worker to "fix the defects that hold up", which sets no bar. A review can pass with minor findings, the worker fixes them, the new head needs a new verdict, and the next review finds more minor things. Each round costs a full review for changes nobody needed.

A verdict holds only for the commit it names, and a merge needs a pass at the head. That is what stops an unreviewed change from merging, and the binary can't see whether a review happened, since the worker records its own verdict.

## Decision

- What a review checks comes from the first of these that exists: the policy's `review_command`, the project's own review instructions, the built-in brief against the issue's acceptance criteria and non-goals. The worker prompt is rendered with only the source that applies, so the worker doesn't decide between them.
- Every PR gets at least one review by a fresh subagent. Where the project's instructions would skip review, the worker uses the lightest level they define.
- The project's instructions decide which findings need a fix. Without any, those are unmet acceptance criteria, crossed non-goals and defects that would fail in normal use. A finding that needs a fix makes the review a fail unless it's wrong. On a PR the orchestrator told the worker is routed to the owner, the worker may decline a finding it believes is wrong by posting its evidence in a PR comment, where the owner sees it. On any other PR, including when the worker doesn't know the route, a fresh subagent examines the worker's evidence, even if no code changed, and the worker declines the finding only if that subagent agrees it's wrong. After every review, the findings the worker declined and any optional improvements go to Findings as `[pending]`, and optional improvements stay out of the PR. After a second failed review, the worker tells the orchestrator which findings still need a fix, not only unmet acceptance criteria.
- A re-review covers only what changed since the last commit a reviewer saw, and whether that resolves the earlier findings.
- A pass carries to a new head without a re-review only after an existing pass, in two cases: a merge from `main` without conflicts that leaves the PR's own diff the same, and a minor fix that adds no new risk on a PR the orchestrator told the worker is routed to the owner. For the fix, the worker reruns the affected checks and says in a PR comment what no reviewer has seen. A fix after a failed review always gets a re-review.
- The orchestrator tells a worker right away when its PR is routed to the owner. Before it moves a PR to the supervisor's route, it tells the worker the owner's-route exceptions no longer apply, and has a fresh subagent review any changes no reviewer has seen and any findings the worker declined itself, routing the PR only once that review has passed at its head.
- The worker prompt says it decides when a PR is reviewed or re-reviewed, who may decline a finding, when to stop and who merges, even where the project's instructions differ, so projects don't have to mention Orchestral. The project's instructions still decide what a review checks and which findings need a fix.
- Orchestral's gate is unchanged: a verdict holds only for its exact head, a merge needs a recorded pass, and two failed reviews block the issue.

## Alternatives Considered

- Tie a verdict to the PR's diff rather than its commit, so a merge from `main` keeps the pass on its own: it moves the gate into code that has to compute and compare diffs, for a case the worker covers by recording the pass again.
- Let Orchestral choose a review level from the changed paths or the diff's size: it would duplicate, and often contradict, what a project's own instructions already say.
- Record "review not needed" for changes a project wouldn't review: it would let a PR merge without any review, and the binary couldn't check the claim.
- Bring back separate reviewer sessions: ADR-0011's reasons still hold, and a separate session doesn't change which instructions the review follows.

## Rationale

The project knows how its code should be reviewed, and Orchestral knows when a PR may merge. Keeping the two apart lets each project's process apply unchanged while the merge gate stays where the binary can enforce it. Carrying a pass is limited to cases where either nothing in the PR's own diff changed or the owner checks the change before it merges.

## Consequences

- A project's review process applies to its workers' PRs as it does to anyone's, and the built-in brief still covers projects that have none.
- A review that passes with minor findings ends there, so the repeat reviews they used to cause stop.
- On the owner's route, a minor fix can reach the owner without a reviewer having seen it. The owner approves every merge on that route, and the worker's PR comment says what to look at. The supervisor's route has no such check, so it never accepts a carried pass over an unreviewed change.
- An author can't overrule its review alone on a PR that may merge without the owner looking: a second fresh subagent has to agree. It costs one more subagent for each disputed finding there.
- A verdict still names a commit rather than a diff, so a merge from `main` needs the worker to record the pass again.
- This changes ADR-0011's brief, which was always the policy's `review_command` or the built-in check, and its "fixes what holds up", which is now the project's bar or the built-in one. Authors still review their own PRs with a fresh subagent and record the verdict.
