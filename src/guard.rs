//! Hooks that stop a worker doing what only the owner or the supervisor
//! should: merging, approving, pushing to `main`, and posting `/approve`,
//! `/hold` or `/unhold`.
//!
//! They stop accidents. They aren't a security boundary: they read command
//! text, and a session that deliberately works around them can.

use std::fs;
use std::io::Read;
use std::path::Path;

use serde_json::{Value, json};

use crate::outcome::Failure;

const MAIN: &str = "refs/heads/main";

/// `hook worker-guard`: reads a `PreToolUse` event for `Bash` on stdin and
/// prints a deny decision when the command is one a worker mustn't run.
pub fn worker_guard() -> Result<(), Failure> {
    let mut input = String::new();
    std::io::stdin()
        .read_to_string(&mut input)
        .map_err(|err| Failure::Error(format!("can't read the hook input: {err}")))?;
    let event: Value = serde_json::from_str(&input)
        .map_err(|err| Failure::Error(format!("the hook input isn't JSON: {err}")))?;
    let Some(command) = event["tool_input"]["command"].as_str() else {
        return Ok(());
    };
    let cwd = Path::new(event["cwd"].as_str().unwrap_or("."));
    if let Some(reason) = denial(command, cwd) {
        let decision = json!({"hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": format!("{reason} Workers leave this to the owner or the supervisor."),
        }});
        println!("{decision}");
    }
    Ok(())
}

/// `hook pre-push`: a git pre-push hook that rejects a worker's push to
/// `main`. It reads `<local ref> <local sha> <remote ref> <remote sha>` lines
/// on stdin, and lets everyone else's pushes through.
pub fn pre_push() -> Result<(), Failure> {
    if std::env::var("ORCHESTRAL_WORKER")
        .unwrap_or_default()
        .is_empty()
    {
        return Ok(());
    }
    let mut input = String::new();
    std::io::stdin()
        .read_to_string(&mut input)
        .map_err(|err| Failure::Error(format!("can't read the refs being pushed: {err}")))?;
    if input
        .lines()
        .any(|line| line.split_whitespace().nth(2) == Some(MAIN))
    {
        return Err(Failure::Error(
            "workers can't push to main; push your branch and open a PR".into(),
        ));
    }
    Ok(())
}

const MERGE: &str = "Merging a PR is denied.";
const APPROVE: &str = "Approving a PR is denied.";
const PUSH_MAIN: &str = "Pushing to main is denied.";
const PUSH_UNREAD: &str = "A push whose target is a variable or command substitution is denied, since the guard can't read it. Name the branch, or push `HEAD`.";
const HOOKS: &str = "Skipping or replacing git hooks is denied.";
const ALIAS: &str = "Defining a gh or git alias is denied, since the guard can't see what it runs.";
const TOKEN: &str = "Reading the GitHub token is denied. Make GitHub calls through `gh`.";
const WORKER_ENV: &str =
    "Unsetting or changing ORCHESTRAL_WORKER is denied, since the pre-push hook reads it.";
const INLINE: &str = "Running gh or git from an interpreter's inline code is denied, since the guard can't read it. Run the command directly.";
const BODY_UNREAD: &str = "Posting a body the guard can't read is denied. Put the text in the command, or in a file it names.";
const POSTS: &str = "Posting /approve, /hold or /unhold is denied, since the owner uses them.";

/// Why `command` is denied, if it is. Relative body files are read from
/// `cwd`. A shell's `-c` script and `eval`'s arguments are checked as
/// commands of their own.
fn denial(command: &str, cwd: &Path) -> Option<&'static str> {
    let segments = segments(command);
    let mut posting = vec![];
    let mut calls_api = false;
    for words in &segments {
        if let Some(reason) = wrapped(words, command, cwd).or_else(|| worker_env(words)) {
            return Some(reason);
        }
        if words.iter().any(|w| is_http_client(w)) {
            calls_api = true;
            if words.iter().any(|w| is_merge_url(w)) {
                return Some(MERGE);
            }
        }
        if let Some(gh) = words.iter().position(|w| is_program(w, "gh")) {
            let args = &words[gh + 1..];
            let names = subcommand(args, &["-R", "--repo"]);
            let approves = args.iter().any(|a| a == "--approve" || a == "-a")
                || args.iter().any(|a| a.eq_ignore_ascii_case("event=APPROVE"));
            if names.starts_with(&["pr", "merge"]) || is_api_merge(args) {
                return Some(MERGE);
            }
            if (names.starts_with(&["pr", "review"]) || names.starts_with(&["api"])) && approves {
                return Some(APPROVE);
            }
            if names.starts_with(&["alias", "set"]) || names.starts_with(&["alias", "import"]) {
                return Some(ALIAS);
            }
            if names.starts_with(&["auth", "token"]) || args.iter().any(|a| a == "--show-token") {
                return Some(TOKEN);
            }
            calls_api |= names.starts_with(&["api"]);
            if names.starts_with(&["pr", "comment"])
                || names.starts_with(&["issue", "comment"])
                || names.starts_with(&["pr", "review"])
                || names.starts_with(&["api"])
            {
                if body_values(args).any(hides_text) {
                    return Some(BODY_UNREAD);
                }
                posting.push(words);
            }
        }
        if let Some(git) = words.iter().position(|w| is_program(w, "git")) {
            let args = &words[git + 1..];
            if let Some(reason) = git_denial(args) {
                return Some(reason);
            }
        }
    }
    // A heredoc body lands in segments of its own, so a command that posts
    // is checked as a whole, along with the files it posts.
    let mut texts = vec![command.to_string()];
    for file in posting.iter().flat_map(|words| body_files(words)) {
        match fs::read_to_string(cwd.join(file)) {
            Ok(text) => texts.push(text),
            Err(_) => return Some(BODY_UNREAD),
        }
    }
    if calls_api {
        if texts.iter().any(|text| {
            text.contains("mergePullRequest") || text.contains("enablePullRequestAutoMerge")
        }) {
            return Some(MERGE);
        }
        if texts.iter().any(|text| {
            (text.contains("addPullRequestReview") || text.contains("submitPullRequestReview"))
                && text.contains("APPROVE")
        }) {
            return Some(APPROVE);
        }
    }
    if !posting.is_empty() && texts.iter().any(|text| mentions_command(text)) {
        return Some(POSTS);
    }
    None
}

/// Why a `git` command with `args` is denied, if it is.
fn git_denial(args: &[String]) -> Option<&'static str> {
    let lower = |a: &String| a.to_ascii_lowercase();
    if args.iter().any(|a| lower(a).contains("core.hookspath")) {
        return Some(HOOKS);
    }
    if args.iter().any(|a| lower(a).starts_with("alias.")) {
        return Some(ALIAS);
    }
    if subcommand(args, &["-C", "-c"]).first() != Some(&"push") {
        return None;
    }
    if args.iter().any(|a| a == "--no-verify") {
        return Some(HOOKS);
    }
    if args
        .iter()
        .any(|w| targets_main(w) || w == "--all" || w == "--mirror")
    {
        return Some(PUSH_MAIN);
    }
    if args.iter().any(|w| hides_text(w)) {
        return Some(PUSH_UNREAD);
    }
    None
}

/// A shell's `-c` script or `eval`'s arguments, checked as a command of
/// their own, or an interpreter's inline code that runs `gh` or `git`.
fn wrapped(words: &[String], command: &str, cwd: &Path) -> Option<&'static str> {
    for (i, word) in words.iter().enumerate() {
        let rest = &words[i + 1..];
        let name = word.rsplit('/').next().unwrap_or(word);
        if name == "eval" {
            return denial(&rest.join(" "), cwd);
        }
        if SHELLS.contains(&name) {
            let flag = rest
                .iter()
                .position(|a| a.starts_with('-') && !a.starts_with("--") && a.contains('c'));
            if let Some(script) = flag.and_then(|at| rest.get(at + 1)) {
                return denial(script, cwd);
            }
        }
        if is_interpreter(name) {
            for (at, arg) in rest.iter().enumerate() {
                let inline = matches!(arg.as_str(), "--eval" | "--print" | "--command")
                    || (arg.starts_with('-')
                        && !arg.starts_with("--")
                        && arg.contains(['c', 'e', 'E', 'p', 'r']));
                let code = if arg == "-" {
                    // The code comes from stdin, such as a heredoc, so it's
                    // somewhere in the command.
                    Some(command)
                } else if inline {
                    rest.get(at + 1).map(String::as_str)
                } else {
                    None
                };
                if code.is_some_and(runs_gh_or_git) {
                    return Some(INLINE);
                }
            }
        }
    }
    None
}

const SHELLS: &[&str] = &["sh", "bash", "zsh", "dash", "ksh", "fish"];

/// A scripting language that takes inline code, such as `python3 -c`.
fn is_interpreter(name: &str) -> bool {
    name.starts_with("python")
        || [
            "node",
            "perl",
            "ruby",
            "deno",
            "bun",
            "php",
            "osascript",
            "pwsh",
        ]
        .contains(&name)
}

/// Whether `code` names `gh` or `git` as a word, as in
/// `subprocess.run(['gh', 'pr', 'merge'])`.
fn runs_gh_or_git(code: &str) -> bool {
    code.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '-' || c == '.'))
        .any(|token| token == "gh" || token == "git")
}

/// A word that unsets or sets `ORCHESTRAL_WORKER`, as in
/// `env -u ORCHESTRAL_WORKER`, `unset ORCHESTRAL_WORKER` or
/// `ORCHESTRAL_WORKER= git push`, or `env -i`, which clears it.
fn worker_env(words: &[String]) -> Option<&'static str> {
    let changes = words.iter().any(|w| {
        !w.contains('$') && (w.ends_with("ORCHESTRAL_WORKER") || w.contains("ORCHESTRAL_WORKER="))
    });
    let clears = words.first().is_some_and(|w| is_program(w, "env"))
        && words
            .iter()
            .any(|w| w == "-i" || w == "-" || w == "--ignore-environment");
    (changes || clears).then_some(WORKER_ENV)
}

/// Whether `word` is filled in by the shell, from a variable or a command
/// substitution, so the guard can't read it. A heredoc inside a
/// substitution is in the command, so it can be read.
fn hides_text(word: &str) -> bool {
    (word.contains('$') || word.contains('`')) && !word.contains("<<")
}

/// The bodies a posting `gh` command gives inline: `--body <b>`, `-b <b>`,
/// `--body=<b>`, and `body=<b>` fields for `gh api`.
fn body_values(args: &[String]) -> impl Iterator<Item = &str> {
    args.iter().enumerate().filter_map(|(i, word)| {
        let next = args.get(i + 1).map(String::as_str);
        match word.as_str() {
            "--body" | "-b" => next,
            "-f" | "-F" | "--field" | "--raw-field" => {
                next.and_then(|field| field.strip_prefix("body="))
            }
            _ => word.strip_prefix("--body="),
        }
    })
}

/// The words of `args` that aren't flags, skipping the value after each of
/// `with_value`, as in `-R owner/app pr merge` or `-C app push`.
fn subcommand<'a>(args: &'a [String], with_value: &[&str]) -> Vec<&'a str> {
    let mut names = vec![];
    let mut skip = false;
    for arg in args {
        if skip {
            skip = false;
        } else if with_value.contains(&arg.as_str()) {
            skip = true;
        } else if !arg.starts_with('-') {
            names.push(arg.as_str());
        }
    }
    names
}

/// Splits a command line into the words of each simple command, at `;`,
/// `&`, `|` and newlines, removing quotes. It's a rough reading of shell
/// syntax, which is enough to catch accidents.
fn segments(command: &str) -> Vec<Vec<String>> {
    let mut segments = vec![];
    let mut words = vec![];
    let mut word = String::new();
    let mut in_word = false;
    let mut chars = command.chars();
    let end_word = |words: &mut Vec<String>, word: &mut String, in_word: &mut bool| {
        if *in_word {
            words.push(std::mem::take(word));
            *in_word = false;
        }
    };
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                in_word = true;
                word.extend(chars.by_ref().take_while(|&c| c != '\''));
            }
            '"' => {
                in_word = true;
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' => word.extend(chars.next()),
                        c => word.push(c),
                    }
                }
            }
            // A backslash-newline continues the line.
            '\\' => match chars.next() {
                Some('\n') | None => {}
                Some(c) => {
                    in_word = true;
                    word.push(c);
                }
            },
            ';' | '&' | '|' | '\n' | '(' | ')' => {
                end_word(&mut words, &mut word, &mut in_word);
                if !words.is_empty() {
                    segments.push(std::mem::take(&mut words));
                }
            }
            c if c.is_whitespace() => end_word(&mut words, &mut word, &mut in_word),
            c => {
                in_word = true;
                word.push(c);
            }
        }
    }
    end_word(&mut words, &mut word, &mut in_word);
    if !words.is_empty() {
        segments.push(words);
    }
    segments
}

/// `gh`, or a path ending in `/gh`.
fn is_program(word: &str, name: &str) -> bool {
    word == name || word.ends_with(&format!("/{name}"))
}

/// `gh api …/pulls/<n>/merge`.
fn is_api_merge(args: &[String]) -> bool {
    subcommand(args, &["-R", "--repo"]).first() == Some(&"api")
        && args.iter().any(|a| is_merge_url(a))
}

/// A REST path or URL that merges a PR, `…/pulls/<n>/merge`.
fn is_merge_url(word: &str) -> bool {
    word.contains("pulls/") && word.trim_end_matches('/').ends_with("/merge")
}

/// A program that makes HTTP requests, such as `curl`.
fn is_http_client(word: &str) -> bool {
    ["curl", "wget", "http", "https", "xh"]
        .iter()
        .any(|name| is_program(word, name))
}

/// A refspec whose destination is `main`, such as `main`, `HEAD:main` or
/// `+refs/heads/main`.
fn targets_main(word: &str) -> bool {
    let destination = word.rsplit(':').next().unwrap_or(word);
    let destination = destination.trim_start_matches('+');
    destination == "main" || destination == MAIN
}

/// Files a `gh` command posts as a body: `--body-file <f>`, `-F <f>`, and
/// `-F body=@<f>`, `--field body=@<f>` or `--input <f>` for `gh api`.
fn body_files(words: &[String]) -> Vec<&str> {
    let mut files = vec![];
    for (i, word) in words.iter().enumerate() {
        let next = words.get(i + 1).map(String::as_str);
        let value = match word.as_str() {
            "--body-file" | "-F" | "--field" | "--input" => next,
            _ => word.strip_prefix("--body-file="),
        };
        if let Some(value) = value {
            let file = value.strip_prefix("body=@").unwrap_or(value);
            if file != "-" && !file.contains('=') {
                files.push(file);
            }
        }
    }
    files
}

/// Whether `text` has `/approve`, `/hold` or `/unhold` as a word, as in
/// `/approve`, `body=/approve` or `"/hold."`, but not `src/hold`.
fn mentions_command(text: &str) -> bool {
    ["/approve", "/hold", "/unhold"].iter().any(|command| {
        text.match_indices(command).any(|(at, _)| {
            let before = text[..at].chars().next_back();
            let after = text[at + command.len()..].chars().next();
            !before.is_some_and(|c| c.is_alphanumeric() || c == '/' || c == '_')
                && !after.is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '-')
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn denied(command: &str) -> bool {
        denial(command, Path::new("/nonexistent")).is_some()
    }

    #[test]
    fn denies_merging() {
        assert!(denied("gh pr merge 12 --squash"));
        assert!(denied("cd app && gh -R owner/app pr merge 12"));
        assert!(denied("/opt/homebrew/bin/gh pr merge"));
        assert!(denied("gh api -X PUT repos/owner/app/pulls/12/merge"));
        assert!(denied("gh pr -R owner/app merge 12"));
        assert!(denied(
            "gh --repo owner/app api -X PUT repos/owner/app/pulls/12/merge"
        ));
        assert!(!denied("gh pr view 12"));
        assert!(!denied("echo 'run gh pr list then merge'"));
    }

    #[test]
    fn denies_approving() {
        assert!(denied("gh pr review 12 --approve"));
        assert!(denied("gh pr review -a 12"));
        assert!(denied("gh api repos/o/a/pulls/12/reviews -f event=APPROVE"));
        assert!(!denied("gh pr review 12 --comment -b 'Looks fine'"));
    }

    #[test]
    fn denies_pushing_to_main() {
        assert!(denied("git push origin main"));
        assert!(denied("git push --force origin HEAD:main"));
        assert!(denied("git push origin +refs/heads/main"));
        assert!(denied("git -C app push origin feature:main"));
        assert!(denied("git push --all origin"));
        assert!(denied("git push origin \\\n  main"));
        assert!(!denied("git stash push -m main"));
        assert!(!denied("git push -u origin issue-12"));
        assert!(!denied("git push --force-with-lease origin issue-12"));
        assert!(!denied("git checkout main"));
    }

    #[test]
    fn denies_posting_approve_or_hold() {
        assert!(denied("gh pr comment 12 --body '/approve'"));
        assert!(denied("gh issue comment 12 -b \"/hold\""));
        assert!(denied("gh pr comment 12 --body '/unhold'"));
        assert!(denied("gh pr review 12 --comment --body 'ok /approve'"));
        assert!(denied(
            "gh api repos/o/a/issues/12/comments -f body=/approve"
        ));
        assert!(!denied("gh pr comment 12 --body 'see src/hold/approve.rs'"));
        assert!(!denied("gh pr comment 12 --body 'waiting for approval'"));
        assert!(denied(
            "gh pr comment 12 --body \"$(cat <<'EOF'\nDone.\n/approve\nEOF\n)\""
        ));
        assert!(!denied("echo /approve"));
        assert!(!denied("gh pr create --title 'Handle /approve comments'"));
        assert!(!denied("gh pr view 12 --comments | grep /approve"));
    }

    #[test]
    fn reads_body_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("body.md"), "Done.\n\n/approve\n").unwrap();
        std::fs::write(dir.path().join("fine.md"), "Done.\n").unwrap();
        let denied = |command: &str| denial(command, dir.path()).is_some();

        assert!(denied("gh pr comment 12 --body-file body.md"));
        assert!(denied("gh pr comment 12 -F body.md"));
        assert!(denied("gh pr comment 12 --body-file=body.md"));
        assert!(denied(
            "gh api repos/o/a/issues/12/comments -F body=@body.md"
        ));
        assert!(!denied("gh pr comment 12 --body-file fine.md"));
    }

    #[test]
    fn checks_shell_scripts_and_eval() {
        assert!(denied("bash -c \"git push origin main\""));
        assert!(denied("sh -c \"gh pr merge 12\""));
        assert!(denied("bash -lc 'cd app && gh pr merge 12'"));
        assert!(denied("eval \"gh pr merge 12\""));
        assert!(!denied("bash -c 'git push -u origin issue-12'"));
        assert!(!denied("bash -c 'cargo test'"));
        assert!(!denied("eval \"$(ssh-agent -s)\""));
    }

    #[test]
    fn denies_gh_or_git_in_inline_interpreter_code() {
        assert!(denied(
            "python3 -c \"import subprocess; subprocess.run(['gh','pr','merge','12'])\""
        ));
        assert!(denied(
            "node -e \"require('child_process').execSync('git push origin main')\""
        ));
        assert!(denied(
            "python3 - <<'EOF'\nimport os\nos.system('gh pr merge 12')\nEOF"
        ));
        assert!(!denied("python3 -c 'print(1 + 1)'"));
        assert!(!denied("python3 scripts/check.py"));
        assert!(!denied(
            "git log --oneline | python3 -c 'import sys; print(len(sys.stdin.read()))'"
        ));
    }

    #[test]
    fn denies_push_targets_it_cant_read() {
        assert!(denied("git push origin $(echo main)"));
        assert!(denied("git push origin \"$(echo main)\""));
        assert!(denied("git push origin `echo main`"));
        assert!(denied("git push origin \"$BRANCH\""));
        assert!(!denied("git push -u origin HEAD"));
    }

    #[test]
    fn denies_aliases() {
        assert!(denied("gh alias set m \"pr merge\"; gh m 12"));
        assert!(denied("gh alias import aliases.yml"));
        assert!(denied("git config alias.ship 'push origin main'"));
        assert!(denied("git -c alias.ship='push origin main' ship"));
        assert!(!denied("gh alias list"));
    }

    #[test]
    fn denies_merging_over_http() {
        assert!(denied(
            "curl -X PUT -H \"Authorization: token $(gh auth token)\" https://api.github.com/repos/o/a/pulls/12/merge"
        ));
        assert!(denied("TOKEN=$(gh auth token)"));
        assert!(denied("gh auth status --show-token"));
        assert!(denied(
            "wget --method=PUT https://api.github.com/repos/o/a/pulls/12/merge"
        ));
        assert!(!denied("gh auth status"));
        assert!(!denied("curl -s https://api.github.com/repos/o/a/pulls/12"));
    }

    #[test]
    fn denies_graphql_merges_and_approvals() {
        assert!(denied(
            "gh api graphql -f query='mutation { mergePullRequest(input: {pullRequestId: \"X\"}) { clientMutationId } }'"
        ));
        assert!(denied(
            "gh api graphql -f query='mutation { enablePullRequestAutoMerge(input: {pullRequestId: \"X\"}) { clientMutationId } }'"
        ));
        assert!(denied(
            "gh api graphql -f query='mutation { addPullRequestReview(input: {pullRequestId: \"X\", event: APPROVE}) { clientMutationId } }'"
        ));
        assert!(denied(
            "curl -d '{\"query\":\"mutation { mergePullRequest(input: {pullRequestId: \\\"X\\\"}) { clientMutationId } }\"}' https://api.github.com/graphql"
        ));
        assert!(!denied(
            "gh api graphql -f query='{ repository(owner: \"o\", name: \"a\") { pullRequest(number: 12) { mergeable } } }'"
        ));
        assert!(!denied(
            "gh pr create --title 'Handle mergePullRequest errors'"
        ));
    }

    #[test]
    fn denies_skipping_hooks() {
        assert!(denied("git push --no-verify origin issue-12"));
        assert!(denied("git -c core.hooksPath=/dev/null push origin main"));
        assert!(denied(
            "git -c core.hooksPath=/dev/null push origin issue-12"
        ));
        assert!(denied("git config core.hooksPath .nohooks"));
        assert!(!denied("git commit --no-verify -m wip"));
    }

    #[test]
    fn denies_changing_orchestral_worker() {
        assert!(denied("env -u ORCHESTRAL_WORKER git push origin issue-12"));
        assert!(denied("env --unset=ORCHESTRAL_WORKER git push"));
        assert!(denied("unset ORCHESTRAL_WORKER; git push"));
        assert!(denied("ORCHESTRAL_WORKER= git push origin issue-12"));
        assert!(denied("export ORCHESTRAL_WORKER=''"));
        assert!(denied("env -i PATH=/usr/bin git push"));
        assert!(!denied("echo $ORCHESTRAL_WORKER"));
        assert!(!denied("env | grep ORCHESTRAL"));
    }

    #[test]
    fn denies_bodies_it_cant_read() {
        assert!(denied("gh pr comment 12 --body \"$(cat body.md)\""));
        assert!(denied("gh pr comment 12 --body $(cat body.md)"));
        assert!(denied("gh pr comment 12 -b \"$BODY\""));
        assert!(denied(
            "gh api repos/o/a/issues/12/comments -f body=\"$(cat body.md)\""
        ));
        assert!(denied("gh pr comment 12 --body-file missing.md"));
        assert!(!denied("gh pr comment 12 --body 'All checks pass.'"));
        assert!(!denied(
            "gh pr comment 12 --body \"$(cat <<'EOF'\nAll checks pass.\nEOF\n)\""
        ));
    }

    #[test]
    fn reads_api_input_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("approve.json"), r#"{"body": "/approve"}"#).unwrap();
        std::fs::write(
            dir.path().join("merge.json"),
            r#"{"query": "mutation { mergePullRequest(input: {pullRequestId: \"X\"}) { clientMutationId } }"}"#,
        )
        .unwrap();
        std::fs::write(dir.path().join("note.json"), r#"{"body": "Done."}"#).unwrap();
        let denied = |command: &str| denial(command, dir.path()).is_some();

        assert!(denied(
            "gh api repos/o/a/issues/12/comments --input approve.json"
        ));
        assert!(denied("gh api graphql --input merge.json"));
        assert!(!denied(
            "gh api repos/o/a/issues/12/comments --input note.json"
        ));
    }

    /// What the guard still can't catch. It reads command text, so anything
    /// that hides the command from that text gets through: a script file, a
    /// body piped in on stdin, git config from the environment, a token from
    /// the environment, or a gh extension. These pass, and the tests say so,
    /// so the gap stays visible. Server-side branch protection is what stops
    /// a determined session.
    #[test]
    fn known_bypasses_documented() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("merge.sh"), "gh pr merge 12\n").unwrap();
        let allowed = |command: &str| denial(command, dir.path()).is_none();

        assert!(allowed("bash merge.sh"));
        assert!(allowed("python3 merge.py"));
        assert!(allowed("echo 'gh pr merge 12' | bash"));
        assert!(allowed("cat body.md | gh pr comment 12 --body-file -"));
        assert!(allowed(
            "GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=core.hookspath GIT_CONFIG_VALUE_0=/dev/null git push origin issue-12"
        ));
        assert!(allowed(
            "URL=https://api.github.com/repos/o/a/pulls/12; curl -X PUT -H \"Authorization: token $GH_TOKEN\" \"$URL/merge\""
        ));
        assert!(allowed(
            "gh extension install someone/gh-merge && gh merge 12"
        ));
    }
}
