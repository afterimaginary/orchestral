# Security

Orchestral runs on your machine: a Claude Code plugin and the `orchestral` binary it builds. The binary starts Claude Code sessions, runs `git` and `gh` as you, and keeps its state under the repository's git directory and its policy in your config directory. Its only network use is through those tools: GitHub through `gh`, and, if you turn previews on, `portless` and Tailscale for preview links.

Workers act with your Claude Code login and your GitHub credentials, so the binary's guard (no merging, approving or pushing to `main` from a worker) is a guard against mistakes, not a security boundary. Run a fleet only on repositories and issues you trust.

The guard reads each command's text before a worker runs it. It denies the common ways around it, such as `bash -c`, `eval`, inline interpreter code that runs `gh` or `git`, aliases, `--no-verify`, unsetting `ORCHESTRAL_WORKER`, and the REST endpoints and GraphQL mutations it knows that merge. It can't see into a script file, a script or body piped in on stdin, git config set through `GIT_CONFIG_*` variables, a token read from the environment, or a GitHub API write it doesn't know. The full list is in [`docs/specs/cli.md`](docs/specs/cli.md#orchestral-hook-worker-guard-and-orchestral-hook-pre-push). Turn on branch protection for `main` (a ruleset that requires a pull request and your checks): that's the real boundary.

## Reporting a vulnerability

Please report it privately through GitHub: on the repository's **Security** tab, choose **Report a vulnerability**. Don't open a public issue for it.

Include what you found, how to reproduce it, and the version (`orchestral --version`, or the commit). You'll get a reply within a week.

## Supported versions

Only the latest release gets fixes.
