//! `orchestral spawn` against a local origin, with a stub `claude`.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::Stubs;
use orchestral::sessions;
use orchestral::state::{Review, Store, WoundDown};
use serde_json::{Value, json};
use tempfile::TempDir;

const ORCHESTRATOR: &str = "00000000-0000-4000-8000-0000000000c1";

fn git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git should run");
    assert!(output.status.success(), "git {args:?}: {output:?}");
}

/// A bare origin with one commit on `main`, a clone of it named `app`, a
/// policy, and a Claude config directory.
struct Repo {
    dir: TempDir,
    main: PathBuf,
    stubs: Stubs,
}

impl Repo {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        git(&root, &["init", "-q", "--bare", "-b", "main", "origin.git"]);
        git(&root, &["clone", "-q", "origin.git", "app"]);
        let main = root.join("app");
        fs::write(main.join("README.md"), "An app.\n").unwrap();
        git(&main, &["add", "."]);
        git(&main, &["commit", "-q", "-m", "start"]);
        git(&main, &["push", "-q", "origin", "main"]);
        fs::create_dir(root.join("config")).unwrap();

        let stubs = Stubs::new();
        stubs.write_policy(
            "---\nfleet_token_budget: 1000\ndefault_model: claude-sonnet-5-5\ndefault_effort: medium\n---\nRules.\n",
        );
        stubs.respond(
            "claude",
            &["plugin", "list", "--json"],
            r#"[{"id":"orchestral@local","enabled":true},{"id":"other@market","enabled":true}]"#,
            0,
        );
        Repo { dir, main, stubs }
    }

    fn config(&self) -> PathBuf {
        self.dir.path().canonicalize().unwrap().join("config")
    }

    fn launches(&self, stdout: &str, code: i32) {
        self.stubs.respond("claude", &["--bg"], stdout, code);
    }

    fn spawn(&self, args: &[&str]) -> Output {
        self.stubs
            .orchestral()
            .arg("spawn")
            .args(args)
            .current_dir(&self.main)
            .env("CLAUDE_CONFIG_DIR", self.config())
            .env("CLAUDE_CODE_SESSION_ID", ORCHESTRATOR)
            .output()
            .unwrap()
    }

    fn store(&self) -> Store {
        Store::for_repo(&self.main).unwrap()
    }

    fn worker_file(&self, name: &str, file: &str) -> String {
        fs::read_to_string(self.store().dir().join("workers").join(name).join(file)).unwrap()
    }

    fn bg_calls(&self) -> Vec<Vec<String>> {
        self.stubs
            .calls("claude")
            .into_iter()
            .filter(|call| call.first().map(String::as_str) == Some("--bg"))
            .collect()
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

const STARTED: &str = "backgrounded · 558b988a · app-issue-12\n  claude agents   list sessions\n";

#[test]
fn starts_a_worker_in_its_own_worktree() {
    let repo = Repo::new();
    repo.launches(STARTED, 0);

    let output = repo.spawn(&["issue-12", "--issue", "12", "--prompt", "Implement #12."]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let worktree = repo.main.join(".claude/worktrees/issue-12");
    assert!(stdout(&output).starts_with("Started issue-12 as app-issue-12 (job 558b988a)"));
    assert!(worktree.join("README.md").exists());

    let settings_path = repo.store().dir().join("workers/issue-12/settings.json");
    let prompt_path = repo.store().dir().join("workers/issue-12/prompt.md");
    let expected: Vec<String> = [
        "--bg",
        "--name",
        "app-issue-12",
        "--remote-control",
        "app-issue-12",
        "--settings",
        settings_path.to_str().unwrap(),
        "--append-system-prompt-file",
        prompt_path.to_str().unwrap(),
        "--permission-mode",
        "auto",
        "--model",
        "claude-sonnet-5-5",
        "--effort",
        "medium",
        "--",
        "Implement #12.",
    ]
    .map(String::from)
    .to_vec();
    assert_eq!(repo.bg_calls(), vec![expected]);

    let state = repo.store().read().unwrap();
    let worker = &state.workers["issue-12"];
    assert_eq!(worker.job_id.as_deref(), Some("558b988a"));
    assert_eq!(worker.issue, 12);
    assert_eq!(worker.branch, "issue-12");
    assert_eq!(worker.worktree, worktree);

    let exclude = fs::read_to_string(repo.main.join(".git/info/exclude")).unwrap();
    assert!(exclude.lines().any(|line| line == "/.claude/worktrees/"));
    assert!(exclude.lines().any(|line| line == "/.proposals/"));
    assert!(state.proposals.is_empty());
    // Only a proposal worker is told how to propose.
    let prompt = repo.worker_file("issue-12", "prompt.md");
    assert!(!prompt.contains("design proposal"), "{prompt}");
}

/// Writes `text` to `path` under `dir`, making its directories.
fn put(dir: &Path, path: &str, text: &str) {
    let path = dir.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

/// A main checkout with a tracked `.claude/settings.json` and `.gitignore`,
/// and agent files kept out of git by `.git/info/exclude`.
fn repo_with_ignored_files() -> Repo {
    let repo = Repo::new();
    put(&repo.main, ".claude/settings.json", "{}\n");
    put(&repo.main, ".gitignore", "/.env\n");
    git(&repo.main, &["add", "."]);
    git(&repo.main, &["commit", "-q", "-m", "settings"]);
    git(&repo.main, &["push", "-q", "origin", "main"]);
    put(
        &repo.main,
        ".git/info/exclude",
        "/.claude/CLAUDE.md\n/.claude/skills/\n",
    );
    put(&repo.main, ".claude/CLAUDE.md", "Workflow.\n");
    put(&repo.main, ".claude/skills/review/SKILL.md", "Review.\n");
    put(&repo.main, ".env", "TOKEN=x\n");
    // Untracked but not ignored, and a tracked file with a local change.
    put(&repo.main, "notes.txt", "Notes.\n");
    put(&repo.main, ".claude/settings.json", "{\"local\": true}\n");
    repo
}

#[test]
fn a_worktree_gets_the_ignored_files_worktreeinclude_names() {
    let repo = repo_with_ignored_files();
    put(
        &repo.main,
        ".worktreeinclude",
        "# Agent files and secrets.\n.claude/*\n.env\nnotes.txt\n",
    );
    repo.launches(STARTED, 0);

    let output = repo.spawn(&["issue-12", "--issue", "12", "--prompt", "Go."]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let worktree = repo.main.join(".claude/worktrees/issue-12");
    let read = |path: &str| fs::read_to_string(worktree.join(path)).unwrap();
    assert_eq!(read(".claude/CLAUDE.md"), "Workflow.\n");
    assert_eq!(read(".claude/skills/review/SKILL.md"), "Review.\n");
    assert_eq!(read(".env"), "TOKEN=x\n");
    // Tracked files come from the branch, and a file git doesn't ignore
    // stays behind.
    assert_eq!(read(".claude/settings.json"), "{}\n");
    assert!(!worktree.join("notes.txt").exists());

    // A second worker gets the files too, but not the first one's worktree.
    let started = STARTED.replace("app-issue-12", "app-issue-13");
    repo.launches(&started, 0);
    let output = repo.spawn(&["issue-13", "--issue", "13", "--prompt", "Go."]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let second = repo.main.join(".claude/worktrees/issue-13");
    assert!(second.join(".claude/CLAUDE.md").exists());
    assert!(!second.join(".claude/worktrees").exists());
}

#[test]
fn without_a_worktreeinclude_no_ignored_files_are_copied() {
    let repo = repo_with_ignored_files();
    repo.launches(STARTED, 0);

    let output = repo.spawn(&["issue-12", "--issue", "12", "--prompt", "Go."]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let worktree = repo.main.join(".claude/worktrees/issue-12");
    assert!(worktree.join(".claude/settings.json").exists());
    assert!(!worktree.join(".claude/CLAUDE.md").exists());
    assert!(!worktree.join(".env").exists());
}

#[test]
fn a_proposal_worker_is_recorded_and_told_how_to_propose() {
    let repo = Repo::new();
    repo.launches(STARTED, 0);

    let output = repo.spawn(&[
        "issue-12",
        "--issue",
        "12",
        "--proposal",
        "--prompt",
        "Propose.",
    ]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let state = repo.store().read().unwrap();
    assert_eq!(
        state.proposals.get("issue-12"),
        Some(&state.workers["issue-12"].created_at)
    );
    let prompt = repo.worker_file("issue-12", "prompt.md");
    let words = prompt.split_whitespace().collect::<Vec<_>>().join(" ");
    // The policy's default of 4 variants, and the excluded directory.
    assert!(words.contains("canvas with 4 variants"), "{prompt}");
    assert!(words.contains("under `.proposals/`"), "{prompt}");

    let reviewer = repo.spawn(&[
        "review-40",
        "--issue",
        "12",
        "--role",
        "reviewer",
        "--pr",
        "40",
        "--proposal",
        "--prompt",
        "Review.",
    ]);
    assert_eq!(reviewer.status.code(), Some(2));
    assert!(stderr(&reviewer).contains("--proposal is only for a worker"));
}

#[test]
fn the_worker_gets_its_own_settings_and_prompt() {
    let repo = Repo::new();
    repo.launches(STARTED, 0);

    repo.spawn(&["issue-12", "--issue", "12", "--prompt", "Go."]);

    let settings: Value =
        serde_json::from_str(&repo.worker_file("issue-12", "settings.json")).unwrap();
    assert_eq!(settings["crossSessionInbound"], "accept");
    assert_eq!(settings["worktree"]["bgIsolation"], "none");
    assert_eq!(
        settings["enabledPlugins"],
        json!({"orchestral@local": false})
    );
    assert_eq!(settings["env"]["ORCHESTRAL_WORKER"], "issue-12");
    assert_eq!(
        settings["env"]["ORCHESTRAL_REPO"],
        repo.main.to_str().unwrap()
    );
    assert!(
        settings["env"]["PATH"]
            .as_str()
            .unwrap()
            .contains(repo.stubs.dir().to_str().unwrap())
    );
    // Only the exact forms it needs, for its own branch and issue.
    assert_eq!(
        settings["permissions"]["allow"],
        json!([
            "Bash(git commit *)",
            "Bash(git push)",
            "Bash(git push origin issue-12)",
            "Bash(git push -u origin issue-12)",
            "Bash(git push origin HEAD)",
            "Bash(git push -u origin HEAD)",
            "Bash(git push --force-with-lease)",
            "Bash(git push --force-with-lease origin issue-12)",
            "Bash(gh pr create *)",
            "Bash(gh pr ready)",
            "Bash(gh pr ready *)",
            "Bash(gh pr comment *)",
            "Bash(gh pr edit * --body-file *)",
            "Bash(gh issue comment 12 *)",
            "Bash(gh issue edit 12 --add-label needs-discussion)",
            // It records its own review's verdict (ADR-0011).
            format!("Bash('{}' review *)", env!("CARGO_BIN_EXE_orchestral")),
            // Its boot check before the PR reaches the owner.
            format!("Bash('{}' try --check)", env!("CARGO_BIN_EXE_orchestral")),
            format!("Bash('{}' policy)", env!("CARGO_BIN_EXE_orchestral")),
        ])
    );
    // It can't edit the policy (ADR-0013).
    assert_eq!(
        settings["permissions"]["deny"],
        json!([format!("Edit(/{}/**)", repo.stubs.config().display())])
    );
    let hook = settings["hooks"]["PreToolUse"][0]["hooks"][0]["command"]
        .as_str()
        .unwrap();
    assert!(
        hook.starts_with("'/") && hook.ends_with("' hook worker-guard"),
        "{hook}"
    );

    let prompt = repo.worker_file("issue-12", "prompt.md");
    // The worker finds its orchestrator's address with this binary.
    let resolve = format!(
        "`'{}' resolve orchestrator`",
        env!("CARGO_BIN_EXE_orchestral")
    );
    assert!(prompt.contains(&resolve), "{prompt}");
    // It reviews its own PR with a fresh subagent and records the verdict.
    assert!(
        prompt.contains("meets the issue's acceptance criteria"),
        "{prompt}"
    );
    assert!(
        prompt.contains("' review <pr> --pass --sha <reviewed head>`"),
        "{prompt}"
    );
}

#[test]
fn model_and_effort_override_the_policy() {
    let repo = Repo::new();
    repo.launches(STARTED, 0);

    repo.spawn(&[
        "issue-12",
        "--issue",
        "12",
        "--model",
        "claude-opus-5-5",
        "--effort",
        "xhigh",
        "--prompt",
        "Go.",
    ]);

    let call = &repo.bg_calls()[0];
    let after = |flag: &str| &call[call.iter().position(|arg| arg == flag).unwrap() + 1];
    assert_eq!(after("--model"), "claude-opus-5-5");
    assert_eq!(after("--effort"), "xhigh");
}

#[test]
fn a_worker_name_in_use_is_refused() {
    let repo = Repo::new();
    repo.launches(STARTED, 0);
    repo.spawn(&["issue-12", "--issue", "12", "--prompt", "Go."]);

    let output = repo.spawn(&["issue-12", "--issue", "13", "--prompt", "Go."]);

    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).contains("a worker named issue-12 already exists"));
    assert_eq!(repo.bg_calls().len(), 1);
}

#[test]
fn a_live_session_with_the_name_is_refused() {
    let repo = Repo::new();
    // This test's own process stands in for the live session.
    let pid = std::process::id();
    let started = sessions::process(pid).unwrap().unwrap().started;
    let records = repo.config().join("sessions");
    fs::create_dir(&records).unwrap();
    fs::write(
        records.join(format!("{pid}.json")),
        json!({"pid": pid, "sessionId": "s", "cwd": "/", "name": "app-issue-12", "procStart": started}).to_string(),
    )
    .unwrap();

    let output = repo.spawn(&["issue-12", "--issue", "12", "--prompt", "Go."]);

    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).contains("a live session is already named app-issue-12"));
    assert!(repo.bg_calls().is_empty());
    assert!(!repo.main.join(".claude/worktrees/issue-12").exists());
}

#[test]
fn a_session_name_over_32_characters_is_refused() {
    let repo = Repo::new();

    let output = repo.spawn(&[
        "a-very-long-worker-name-indeed",
        "--issue",
        "12",
        "--prompt",
        "Go.",
    ]);

    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).contains("longer than 32 characters"));
}

#[test]
fn a_failed_launch_is_undone_so_the_name_can_be_retried() {
    let repo = Repo::new();
    repo.launches("", 1);

    let output = repo.spawn(&["issue-12", "--issue", "12", "--prompt", "Go."]);

    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).contains("didn't start app-issue-12"));
    assert!(repo.store().read().unwrap().workers.is_empty());
    assert!(!repo.main.join(".claude/worktrees/issue-12").exists());
    let branch = Command::new("git")
        .args(["rev-parse", "--verify", "--quiet", "refs/heads/issue-12"])
        .current_dir(&repo.main)
        .status()
        .unwrap();
    assert!(!branch.success());
}

#[test]
fn a_launch_that_exits_0_without_a_job_id_keeps_the_worker() {
    let repo = Repo::new();
    repo.launches("something unexpected\n", 0);

    let output = repo.spawn(&["issue-12", "--issue", "12", "--prompt", "Go."]);

    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).contains("didn't start app-issue-12"));
    // A session may be running there, so nothing is removed.
    assert_eq!(
        repo.store().read().unwrap().workers["issue-12"].job_id,
        None
    );
    assert!(repo.main.join(".claude/worktrees/issue-12").exists());
}

#[test]
fn an_untrusted_repository_is_refused_with_how_to_trust_it() {
    let repo = Repo::new();
    // As 2.1.314 prints it, with the worktree's path.
    repo.launches(
        "Workspace not trusted. Run `claude` in /x/.claude/worktrees/issue-12 once and accept the trust prompt, then retry.\n",
        1,
    );

    let output = repo.spawn(&["issue-12", "--issue", "12", "--prompt", "Go."]);

    assert_eq!(output.status.code(), Some(2));
    let main = repo.main.display();
    assert!(stderr(&output).contains(&format!(
        "fix: run `claude` in {main} once and accept the trust prompt"
    )));
}

impl Repo {
    fn orchestral(&self, args: &[&str]) -> Output {
        self.stubs
            .orchestral()
            .args(args)
            .current_dir(&self.main)
            .output()
            .unwrap()
    }

    /// Starts a run with a worker whose transcript holds about 3,011 tokens
    /// since the run started, over the default policy's 1,000.
    fn run_over_budget(&self) {
        const SESSION: &str = "00000000-0000-4000-8000-00000000b002";
        let worktree = self.main.join(".claude/worktrees/issue-11");
        let projects = self
            .config()
            .join("projects")
            .join(orchestral::transcript::project_dir_name(&worktree));
        fs::create_dir_all(&projects).unwrap();
        fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/claude/2.1.314/fleet")
                .join(format!("{SESSION}.jsonl")),
            projects.join(format!("{SESSION}.jsonl")),
        )
        .unwrap();
        self.store()
            .update(|state| {
                state.run_started_at = Some("2026-11-02T00:00:00Z".into());
                state.workers.insert(
                    "issue-11".into(),
                    orchestral::state::Worker {
                        session_name: "app-issue-11".into(),
                        issue: 11,
                        model: "claude-sonnet-5-5".into(),
                        effort: "medium".into(),
                        worktree: worktree.clone(),
                        branch: "issue-11".into(),
                        job_id: Some("job11".into()),
                        review_of: None,
                        created_at: "2026-11-02T00:00:01Z".into(),
                    },
                );
            })
            .unwrap();
        self.stubs.respond(
            "claude",
            &["agents"],
            &json!([{"id": "job11", "sessionId": SESSION, "cwd": worktree}]).to_string(),
            0,
        );
    }

    /// Replaces the policy's settings, keeping the budget.
    fn policy(&self, settings: &str) {
        self.stubs.write_policy(&format!(
            "---\nfleet_token_budget: 1000\n{settings}---\nRules.\n"
        ));
    }

    fn usage(&self, output: &str) {
        self.stubs.respond("claude", &["-p", "/usage"], output, 0);
    }
}

fn assert_refused(output: &Output, reason: &str, fix: &str) {
    assert_eq!(output.status.code(), Some(2), "{}", stderr(output));
    let stderr = stderr(output);
    assert!(stderr.contains(&format!("refused: {reason}")), "{stderr}");
    assert!(stderr.contains(&format!("fix: {fix}")), "{stderr}");
}

#[test]
fn a_paused_fleet_refuses_until_unpaused() {
    let repo = Repo::new();
    repo.launches(STARTED, 0);

    assert_eq!(repo.orchestral(&["pause"]).status.code(), Some(0));
    let refused = repo.spawn(&["issue-12", "--issue", "12", "--prompt", "Go."]);
    assert_eq!(repo.orchestral(&["unpause"]).status.code(), Some(0));
    let started = repo.spawn(&["issue-12", "--issue", "12", "--prompt", "Go."]);

    assert_refused(&refused, "the fleet is paused", "run `orchestral unpause`");
    assert_eq!(started.status.code(), Some(0), "{}", stderr(&started));
    assert_eq!(repo.bg_calls().len(), 1);
    let events = fs::read_to_string(repo.store().dir().join("events.jsonl")).unwrap();
    assert!(
        events.contains(r#""text":"the fleet is paused""#),
        "{events}"
    );
    assert!(
        events.contains(r#""text":"the fleet is unpaused""#),
        "{events}"
    );
}

#[test]
fn spawning_past_the_worker_cap_is_refused() {
    let repo = Repo::new();
    repo.policy("workers: 1\n");
    repo.launches(STARTED, 0);

    let first = repo.spawn(&["issue-12", "--issue", "12", "--prompt", "Go."]);
    let second = repo.spawn(&["issue-13", "--issue", "13", "--prompt", "Go."]);

    assert_eq!(first.status.code(), Some(0), "{}", stderr(&first));
    assert_refused(
        &second,
        "the fleet is at its cap of 1 workers",
        "wait until a worker is cleaned up after its PR merges",
    );
    assert!(!repo.main.join(".claude/worktrees/issue-13").exists());
    assert_eq!(repo.bg_calls().len(), 1);
}

#[test]
fn a_window_at_the_plan_limit_is_refused() {
    let repo = Repo::new();
    repo.policy("plan_limit_percent: 80\n");
    repo.usage(
        "Current session: 95% used · resets Nov 2 at 6:49am (Europe/Berlin)\n\
         Current week (all models): 80% used · resets Nov 4 at 1pm (Europe/Berlin)\n",
    );
    repo.launches(STARTED, 0);

    let output = repo.spawn(&["issue-12", "--issue", "12", "--prompt", "Go."]);

    assert_refused(
        &output,
        "the week (all models) window is 80% used, at or past plan_limit_percent (80%)",
        "wait until it resets at Nov 4 at 1:00pm CET",
    );
    assert!(repo.bg_calls().is_empty());
}

#[test]
fn windows_under_the_plan_limit_spawn() {
    let repo = Repo::new();
    repo.usage("Current session: 84% used · resets Nov 2 at 6:49am (Europe/Berlin)\n");
    repo.launches(STARTED, 0);

    let output = repo.spawn(&["issue-12", "--issue", "12", "--prompt", "Go."]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(!stderr(&output).contains("warning"), "{}", stderr(&output));
}

#[test]
fn unreadable_plan_limits_warn_and_spawn() {
    let repo = Repo::new();
    repo.stubs.respond("claude", &["-p", "/usage"], "", 1);
    repo.launches(STARTED, 0);

    let output = repo.spawn(&["issue-12", "--issue", "12", "--prompt", "Go."]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(
        stderr(&output).starts_with("warning: plan limits are unavailable"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn a_wound_down_fleet_with_unreadable_limits_is_refused() {
    let repo = Repo::new();
    repo.stubs.respond("claude", &["-p", "/usage"], "", 1);
    repo.store()
        .update(|state| {
            state.wound_down = Some(WoundDown {
                window: "session".into(),
                resets_at: None,
            })
        })
        .unwrap();

    let output = repo.spawn(&["issue-12", "--issue", "12", "--prompt", "Go."]);

    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(stderr(&output).contains("the fleet is wound down for the session window"));
}

#[test]
fn the_plan_limit_applies_with_the_budget_off() {
    let repo = Repo::new();
    repo.stubs
        .write_policy("---\nfleet_token_budget: off\nplan_limit_percent: 80\n---\n");
    repo.usage("Current week (all models): 80% used · resets Nov 4 at 1pm (Europe/Berlin)\n");
    repo.launches(STARTED, 0);

    let output = repo.spawn(&["issue-12", "--issue", "12", "--prompt", "Go."]);

    assert_refused(
        &output,
        "the week (all models) window is 80% used, at or past plan_limit_percent (80%)",
        "wait until it resets at Nov 4 at 1:00pm CET",
    );
}

#[test]
fn a_run_over_its_fleet_budget_is_refused() {
    let repo = Repo::new();
    repo.run_over_budget();
    repo.launches(STARTED, 0);

    let output = repo.spawn(&["issue-12", "--issue", "12", "--prompt", "Go."]);

    assert_refused(
        &output,
        "the fleet has used about 3011 tokens (estimate), and fleet_token_budget is 1000",
        "ask the owner to raise fleet_token_budget in the policy",
    );
    assert!(repo.bg_calls().is_empty());
}

#[test]
fn a_budget_that_s_off_never_refuses() {
    let repo = Repo::new();
    repo.run_over_budget();
    repo.stubs
        .write_policy("---\nfleet_token_budget: off\n---\n");
    repo.launches(STARTED, 0);

    let output = repo.spawn(&["issue-12", "--issue", "12", "--prompt", "Go."]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(repo.bg_calls().len(), 1);
}

#[test]
fn a_worker_s_review_subagent_gets_the_policy_s_review_command() {
    let repo = Repo::new();
    repo.policy("review_command: Run the review checklist on the PR.\n");
    repo.launches(STARTED, 0);

    let output = repo.spawn(&["issue-12", "--issue", "12", "--prompt", "Go."]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let prompt = repo.worker_file("issue-12", "prompt.md");
    assert!(
        prompt.contains("\"Run the review checklist on the PR. Flag"),
        "{prompt}"
    );
}

#[test]
fn a_reviewer_gets_the_review_prompt_and_the_policy_s_review_command() {
    let repo = Repo::new();
    repo.policy("review_command: Run the review checklist on the PR.\n");
    repo.launches(STARTED, 0);

    let output = repo.spawn(&[
        "review-40",
        "--issue",
        "12",
        "--role",
        "reviewer",
        "--pr",
        "40",
        "--prompt",
        "Review PR #40.",
    ]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let prompt = repo.worker_file("review-40", "prompt.md");
    assert!(
        prompt.contains("reviewing PR #40 against issue #12"),
        "{prompt}"
    );
    assert!(
        prompt.contains("- Run the review checklist on the PR.\n"),
        "{prompt}"
    );
    assert!(prompt.contains("review 40 --pass --sha <head>"), "{prompt}");
    // A reviewer may comment on its PR, and push nothing.
    let settings: Value =
        serde_json::from_str(&repo.worker_file("review-40", "settings.json")).unwrap();
    assert_eq!(
        settings["permissions"]["allow"],
        json!([
            "Bash(gh pr comment 40 *)",
            format!("Bash('{}' review 40 *)", env!("CARGO_BIN_EXE_orchestral")),
        ])
    );
    let state = repo.store().read().unwrap();
    assert_eq!(state.workers["review-40"].review_of, Some(40));
}

#[test]
fn a_pr_gets_one_reviewer() {
    let repo = Repo::new();
    repo.launches(STARTED, 0);
    let review = |name: &str| {
        repo.spawn(&[
            name,
            "--issue",
            "12",
            "--role",
            "reviewer",
            "--pr",
            "40",
            "--prompt",
            "Review PR #40.",
        ])
    };
    assert_eq!(review("review-40").status.code(), Some(0));

    let second = review("review-40b");

    assert_eq!(second.status.code(), Some(2));
    assert!(stderr(&second).contains("PR #40 already has a reviewer, review-40"));
}

#[test]
fn a_reviewer_needs_a_pr() {
    let repo = Repo::new();

    let reviewer = repo.spawn(&[
        "review-40",
        "--issue",
        "12",
        "--role",
        "reviewer",
        "--prompt",
        "Review.",
    ]);

    assert_eq!(reviewer.status.code(), Some(1), "{}", stderr(&reviewer));
}

impl Repo {
    /// Pushes a branch `branch` with one commit beyond `main`, and returns
    /// that commit.
    fn push_branch(&self, branch: &str) -> String {
        git(&self.main, &["switch", "-q", "-c", branch]);
        fs::write(self.main.join("work.txt"), "Work.\n").unwrap();
        git(&self.main, &["add", "."]);
        git(&self.main, &["commit", "-q", "-m", "work"]);
        git(&self.main, &["push", "-q", "origin", branch]);
        let head = rev_parse(&self.main, "HEAD");
        git(&self.main, &["switch", "-q", "main"]);
        git(&self.main, &["branch", "-q", "-D", branch]);
        head
    }

    /// Makes `gh pr view <pr>` show it with `head` on `branch`.
    fn pr(&self, pr: &str, state: &str, branch: &str, head: &str, fork: bool) {
        let view = json!({
            "state": state,
            "headRefName": branch,
            "headRefOid": head,
            "isCrossRepository": fork,
        });
        self.stubs
            .respond("gh", &["pr", "view", pr], &view.to_string(), 0);
    }
}

fn rev_parse(dir: &Path, rev: &str) -> String {
    let output = Command::new("git")
        .args(["rev-parse", rev])
        .current_dir(dir)
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

#[test]
fn a_worker_takes_over_an_open_pr_on_its_branch() {
    let repo = Repo::new();
    let head = repo.push_branch("issue-2");
    repo.pr("40", "OPEN", "issue-2", &head, false);
    repo.launches(STARTED, 0);
    // The PR used up its rounds before the owner unblocked it.
    repo.store()
        .update(|state| {
            state.reviews.insert(
                40,
                Review {
                    sha: head.clone(),
                    passed: false,
                    failed: vec!["a".repeat(40), head.clone()],
                },
            );
        })
        .unwrap();

    let output = repo.spawn(&[
        "issue-2-fix",
        "--issue",
        "2",
        "--pr",
        "40",
        "--prompt",
        "Carry on PR #40.",
    ]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let worktree = repo.main.join(".claude/worktrees/issue-2-fix");
    assert_eq!(rev_parse(&worktree, "HEAD"), head);
    // On the PR's branch, tracking it, so a plain `git push` updates the PR.
    let upstream = Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD", "HEAD@{upstream}"])
        .current_dir(&worktree)
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&upstream.stdout),
        "issue-2\norigin/issue-2\n"
    );

    let state = repo.store().read().unwrap();
    let worker = &state.workers["issue-2-fix"];
    assert_eq!(worker.branch, "issue-2");
    assert_eq!(worker.review_of, None);
    // Its review rounds start over.
    assert!(state.reviews[&40].failed.is_empty());

    let settings: Value =
        serde_json::from_str(&repo.worker_file("issue-2-fix", "settings.json")).unwrap();
    let allow = settings["permissions"]["allow"].as_array().unwrap();
    assert!(
        allow.contains(&json!("Bash(git push origin issue-2)")),
        "{allow:?}"
    );
    assert!(
        !allow.contains(&json!("Bash(git push origin issue-2-fix)")),
        "{allow:?}"
    );
    let prompt = repo.worker_file("issue-2-fix", "prompt.md");
    let words = prompt.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        words.contains("your own branch, issue-2, which"),
        "{prompt}"
    );
    assert!(words.contains("You take over PR #40"), "{prompt}");

    // It records verdicts on the PR as its worker.
    repo.stubs.respond("gh", &["issue", "edit"], "", 0);
    let review = repo.orchestral(&["review", "40", "--fail", "--sha", &head]);
    assert_eq!(review.status.code(), Some(0), "{}", stderr(&review));
    assert!(
        stdout(&review).contains("failed review"),
        "{}",
        stdout(&review)
    );
    let state = repo.store().read().unwrap();
    assert_eq!(state.reviews[&40].failed, [head]);
    let events = fs::read_to_string(repo.store().dir().join("events.jsonl")).unwrap();
    assert!(
        events.contains("issue-2-fix took over PR #40 on issue #2"),
        "{events}"
    );
    assert!(
        events.contains("pr #40 (worker issue-2-fix): review failed at")
            && events.contains("(round 1 of 2): issue-2-fix is fixing it"),
        "{events}"
    );
}

#[test]
fn a_takeover_needs_an_open_pr_of_this_repository_without_a_worker() {
    let repo = Repo::new();
    let head = repo.push_branch("issue-2");
    repo.pr("41", "MERGED", "issue-2", &head, false);
    repo.pr("42", "OPEN", "issue-2", &head, true);
    repo.pr("40", "OPEN", "issue-2", &head, false);
    repo.launches(STARTED, 0);
    let take = |name: &str, pr: &str| {
        repo.spawn(&[name, "--issue", "2", "--pr", pr, "--prompt", "Carry on."])
    };

    assert_refused(
        &take("issue-2-a", "41"),
        "PR #41 is merged",
        "only an open PR can be taken over",
    );
    assert_refused(
        &take("issue-2-a", "42"),
        "PR #42 is from a fork",
        "only a PR from a branch in this repository can be taken over",
    );
    assert_eq!(take("issue-2-a", "40").status.code(), Some(0));
    assert_refused(
        &take("issue-2-b", "40"),
        "PR #40 already has a worker, issue-2-a",
        "clean up issue-2-a first",
    );
    let proposal = repo.spawn(&[
        "issue-2-c",
        "--issue",
        "2",
        "--pr",
        "40",
        "--proposal",
        "--prompt",
        "Propose.",
    ]);
    assert_refused(
        &proposal,
        "--proposal is only for a worker starting fresh",
        "drop --proposal or --pr",
    );
    let state = repo.store().read().unwrap();
    assert_eq!(state.workers.keys().collect::<Vec<_>>(), ["issue-2-a"]);
}

#[test]
fn worker_settings_carry_no_credentials_from_the_orchestrator() {
    let repo = Repo::new();
    repo.launches(STARTED, 0);
    let secret = "prod-secret-4f2c9e1a";

    let output = repo
        .stubs
        .orchestral()
        .args(["spawn", "issue-12", "--issue", "12", "--prompt", "Go."])
        .current_dir(&repo.main)
        .env("CLAUDE_CONFIG_DIR", repo.config())
        .env("CLAUDE_CODE_SESSION_ID", ORCHESTRATOR)
        .env("AWS_SECRET_ACCESS_KEY", secret)
        .env("VERCEL_TOKEN", secret)
        .env(
            "DATABASE_URL",
            format!("postgres://app:{secret}@db.example.com/app"),
        )
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let text = repo.worker_file("issue-12", "settings.json");
    assert!(!text.contains(secret), "{text}");
    let settings: Value = serde_json::from_str(&text).unwrap();
    let keys: Vec<&str> = settings["env"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    // The config directory comes through, so the worker reads the same policy.
    assert_eq!(
        keys,
        [
            "ORCHESTRAL_REPO",
            "ORCHESTRAL_WORKER",
            "PATH",
            "XDG_CONFIG_HOME"
        ]
    );
}
