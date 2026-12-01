---
description: doctor passes a later patch release of the tested Claude Code minor version, naming the tested version, and warns on older versions and other minor releases.
status: accepted
---

# ADR-0014: doctor passes later Claude Code patch releases

## Context

Orchestral reads formats Claude Code doesn't document: transcripts, session records, `claude agents --json` and the plan's usage windows (`docs/specs/claude-code-internals.md`). `doctor` compared `claude --version` with the one version Orchestral was tested on and warned on anything else.

Claude Code ships every release as a patch of the same minor version, often several a week. An exact match warned on the current release within days of each test run, so every new user saw a warning on a setup that worked, and a warning that's always there stops being read.

## Decision

- `doctor` reports `ok` for the tested version, and for a later patch of the same minor version, with the tested version in the detail, such as `2.1.330 (tested on 2.1.327)`.
- It warns on an older version, and on any other minor or major release.
- The tested version is the one `make e2e` last passed on. Its `compatibility` run rereads each format with the parsers, so it's how a change in Claude Code gets caught, rather than the warning.

## Consequences

- A newer patch that changes a format passes `doctor`, and the break shows up as a parse failure or a wrong reading until `make e2e` is run on it. Running `make e2e` on new Claude Code releases, and moving the tested version forward, is the maintainer's part.
- The detail still names the tested version, so a bug report shows how far the user's Claude Code is from it.
