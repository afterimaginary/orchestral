//! `orchestral status` against a local origin, with stub `claude` and `gh`
//! and fixture transcripts.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::{Stubs, fixture};
use orchestral::state::{MergeRoute, Route, Store, Worker};
use orchestral::transcript::project_dir_name;
use serde_json::{Value, json};
use tempfile::TempDir;

const SESSION: &str = "00000000-0000-4000-8000-00000000a001";

fn git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git should run");
    assert!(output.status.success(), "git {args:?}: {output:?}");
}

/// A repository with a policy, two recorded workers, and a
/// Claude config directory holding the first worker's transcript.
struct Fleet {
    _dir: TempDir,
    main: PathBuf,
    config: PathBuf,
    stubs: Stubs,
}

impl Fleet {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        git(&root, &["init", "-q", "--bare", "-b", "main", "origin.git"]);
        git(&root, &["clone", "-q", "origin.git", "app"]);
        let main = root.join("app");
        git(&main, &["commit", "-q", "--allow-empty", "-m", "start"]);
        git(&main, &["push", "-q", "origin", "main"]);

        let config = root.join("config");
        let worktree = main.join(".claude/worktrees/issue-12");
        let projects = config.join("projects").join(project_dir_name(&worktree));
        fs::create_dir_all(&projects).unwrap();
        // A Max account, whose Opus sessions get a 1M window.
        fs::write(
            config.join(".claude.json"),
            r#"{"oauthAccount":{"organizationType":"claude_max"}}"#,
        )
        .unwrap();
        // Moved into the past, so the cache is cold whenever the test runs.
        let transcript = fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/claude/2.1.314/transcripts/basic.jsonl"),
        )
        .unwrap()
        .replace("2026-11-02T", "2026-01-02T");
        fs::write(projects.join(format!("{SESSION}.jsonl")), transcript).unwrap();

        let worker = |name: &str, issue: u64, job: Option<&str>| Worker {
            session_name: format!("app-{name}"),
            issue,
            model: "claude-opus-5-5".into(),
            effort: "high".into(),
            worktree: main.join(".claude/worktrees").join(name),
            branch: name.into(),
            job_id: job.map(String::from),
            review_of: None,
            created_at: "2026-11-02T00:00:00Z".into(),
        };
        let stubs = Stubs::new();
        stubs.write_policy("---\nfleet_token_budget: 1000\nworkers: 3\n---\nRules.\n");
        Store::for_repo(&main)
            .unwrap()
            .update(|state| {
                state.paused = true;
                state
                    .workers
                    .insert("issue-12".into(), worker("issue-12", 12, Some("a001")));
                state
                    .workers
                    .insert("issue-13".into(), worker("issue-13", 13, None));
            })
            .unwrap();

        Fleet {
            _dir: dir,
            main,
            config,
            stubs,
        }
    }

    fn start_run(&self) {
        Store::for_repo(&self.main)
            .unwrap()
            .update(|state| state.run_started_at = Some("2026-01-01T00:00:00Z".into()))
            .unwrap();
    }

    fn reads_everything(&self) {
        let worktree = self.main.join(".claude/worktrees/issue-12");
        self.stubs.respond(
            "claude",
            &["agents"],
            &json!([{
                "id": "a001", "pid": 41001, "sessionId": SESSION, "cwd": worktree,
                "kind": "background", "state": "done"
            }])
            .to_string(),
            0,
        );
        self.stubs.respond(
            "claude",
            &["-p", "/usage"],
            &fixture("claude/2.1.314/usage.txt"),
            0,
        );
        self.stubs.respond(
            "gh",
            &["pr", "list"],
            r#"[{"number":40,"headRefName":"issue-12","isDraft":true},{"number":41,"headRefName":"other","isDraft":false}]"#,
            0,
        );
    }

    fn status(&self, args: &[&str]) -> Output {
        self.stubs
            .orchestral()
            .arg("status")
            .args(args)
            .current_dir(&self.main)
            .env("CLAUDE_CONFIG_DIR", &self.config)
            .output()
            .unwrap()
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn shows_workers_limits_budget_and_pause() {
    let fleet = Fleet::new();
    fleet.reads_everything();

    let output = fleet.status(&[]);

    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let text = stdout(&output);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[0], "Fleet: paused");
    assert_eq!(lines[1], "Budget: no run has started; 1000 tokens per run");
    assert_eq!(lines[2], "Plan limits:");
    assert!(
        lines[3].starts_with("  session: 2% used, resets Nov 2 at 6:49am"),
        "{text}"
    );
    assert_eq!(lines[6], "Workers: 2 of 3");
    // basic.jsonl's last response: 20,505 tokens, a 1-hour cache gone cold,
    // so waking rewrites it at 2 per token.
    assert_eq!(
        lines[7],
        "  issue-12 · issue #12 · PR #40 (draft), not routed, so the owner merges · running, done · context 20505 tokens (2%) · cache cold · wake about 41010 tokens (estimate)"
    );
    assert_eq!(lines[8], "  issue-13 · issue #13 · unknown");
    assert_eq!(lines[9], "PRs without a worker:");
    assert_eq!(
        lines[10],
        "  PR #41 (other), not routed, so the owner merges"
    );
    assert_eq!(lines.len(), 11, "{text}");
}

#[test]
fn json_carries_the_same_data() {
    let fleet = Fleet::new();
    fleet.reads_everything();

    let output = fleet.status(&["--json"]);

    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let status: Value = serde_json::from_str(stdout(&output).trim_end()).unwrap();
    assert_eq!(status["paused"], true);
    assert_eq!(status["worker_cap"], 3);
    assert_eq!(status["budget"]["fleet_token_budget"], 1000);
    assert_eq!(status["budget"]["run_started_at"], Value::Null);
    assert_eq!(status["limits"]["windows"][1]["percent"], 26);
    let worker = &status["workers"][0];
    assert_eq!(worker["name"], "issue-12");
    assert_eq!(worker["pr"], 40);
    assert_eq!(worker["draft"], true);
    assert_eq!(worker["session"], "running");
    assert_eq!(worker["activity"], "done");
    assert_eq!(worker["context"]["tokens"], 20_505);
    assert_eq!(worker["context"]["warm"], false);
    assert_eq!(worker["context"]["window"], 1_000_000);
    assert_eq!(worker["wake_cost"]["estimated_tokens"], 41_010);
    assert_eq!(status["workers"][1]["session"], "unknown");
    assert_eq!(status["workers"][1]["context"], Value::Null);
    assert_eq!(status["warnings"], json!([]));
}

#[test]
fn a_waiting_worker_shows_what_it_waits_for() {
    let fleet = Fleet::new();
    fleet.stubs.respond(
        "claude",
        &["agents"],
        &json!([{"id": "a001", "pid": 41001, "sessionId": SESSION, "state": "blocked",
                 "waitingFor": "input needed"}])
        .to_string(),
        0,
    );

    let output = fleet.status(&["--json"]);

    let status: Value = serde_json::from_str(stdout(&output).trim_end()).unwrap();
    assert_eq!(status["workers"][0]["activity"], "waiting");
    assert_eq!(status["workers"][0]["waiting_for"], "input needed");
}

#[test]
fn a_lost_worker_shows_as_lost_even_while_its_session_runs() {
    let fleet = Fleet::new();
    fleet.reads_everything();
    Store::for_repo(&fleet.main)
        .unwrap()
        .update(|state| {
            state
                .observed
                .insert("issue-12".into(), orchestral::observe::Observed::Lost)
        })
        .unwrap();

    let output = fleet.status(&["--json"]);

    let status: Value = serde_json::from_str(stdout(&output).trim_end()).unwrap();
    assert_eq!(status["workers"][0]["session"], "lost");
}

#[test]
fn shows_the_verdict_on_each_open_pr() {
    let fleet = Fleet::new();
    fleet.reads_everything();
    let review = |sha: &str| orchestral::state::Review {
        sha: sha.into(),
        passed: true,
        failed: Vec::new(),
    };
    Store::for_repo(&fleet.main)
        .unwrap()
        .update(|state| {
            state.reviews.insert(41, review("4f2c9e1a0b"));
            // Merged since, so no longer open.
            state.reviews.insert(39, review("1111111"));
        })
        .unwrap();

    let text = stdout(&fleet.status(&[]));
    let json: Value = serde_json::from_str(stdout(&fleet.status(&["--json"])).trim_end()).unwrap();

    assert!(
        text.contains("\nReviews:\n  PR #41 passed at 4f2c9e1"),
        "{text}"
    );
    assert_eq!(
        json["reviews"],
        json!([{"pr": 41, "sha": "4f2c9e1a0b", "passed": true}])
    );
}

#[test]
fn parts_that_cant_be_read_are_warnings() {
    let fleet = Fleet::new();
    // No stub replies: `claude` and `gh` both fail.

    let output = fleet.status(&[]);

    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let text = stdout(&output);
    assert!(text.contains("Plan limits are unavailable"), "{text}");
    assert!(
        text.contains("  issue-12 · issue #12 · unknown\n"),
        "{text}"
    );
    assert!(text.contains("warning: sessions are unknown"), "{text}");
    assert!(text.contains("warning: PRs are unknown"), "{text}");
}

#[test]
fn a_started_run_shows_its_usage() {
    let fleet = Fleet::new();
    fleet.start_run();
    fleet.reads_everything();

    let text = stdout(&fleet.status(&[]));
    let json: Value = serde_json::from_str(stdout(&fleet.status(&["--json"])).trim_end()).unwrap();

    let budget = text.lines().nth(1).unwrap();
    assert!(budget.starts_with("Budget: about "), "{text}");
    assert!(
        budget.ends_with(" tokens (estimate) of 1000 used this run"),
        "{text}"
    );
    assert!(json["budget"]["used"]["estimated_tokens"].as_u64().unwrap() > 0);
    // The worker rows and the budget come from one `claude agents` call.
    let agents_calls = fleet
        .stubs
        .calls("claude")
        .iter()
        .filter(|call| call[0] == "agents")
        .count();
    assert_eq!(agents_calls, 2, "one per status run");
}

#[test]
fn a_budget_that_s_off_shows_no_budget() {
    let fleet = Fleet::new();
    fleet
        .stubs
        .write_policy("---\nfleet_token_budget: off\n---\n");
    fleet.start_run();
    fleet.reads_everything();

    let text = stdout(&fleet.status(&[]));
    let json: Value = serde_json::from_str(stdout(&fleet.status(&["--json"])).trim_end()).unwrap();

    assert_eq!(text.lines().nth(1), Some("Budget: off"), "{text}");
    assert_eq!(json["budget"]["fleet_token_budget"], "off");
}

#[test]
fn usage_is_unknown_when_the_sessions_are() {
    let fleet = Fleet::new();
    fleet.start_run();

    let text = stdout(&fleet.status(&[]));

    assert_eq!(
        text.lines().nth(1),
        Some("Budget: usage unknown, of 1000"),
        "{text}"
    );
    assert_eq!(
        text.matches("warning: sessions are unknown").count(),
        1,
        "{text}"
    );
}

#[test]
fn an_unreadable_transcript_is_a_warning() {
    let fleet = Fleet::new();
    fleet.reads_everything();
    let worktree = fleet.main.join(".claude/worktrees/issue-12");
    let path = fleet
        .config
        .join("projects")
        .join(project_dir_name(&worktree))
        .join(format!("{SESSION}.jsonl"));
    fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o000)).unwrap();

    let text = stdout(&fleet.status(&[]));

    assert!(
        text.contains("warning: issue-12's context is unknown"),
        "{text}"
    );
}

#[test]
fn proposals_show_their_spend_until_done() {
    let fleet = Fleet::new();
    fleet.start_run();
    fleet.reads_everything();
    Store::for_repo(&fleet.main)
        .unwrap()
        .update(|state| {
            state
                .proposals
                .insert("issue-12".into(), "2026-01-01T00:00:00Z".into());
            state.proposal_tokens = 1000;
        })
        .unwrap();

    let json: Value = serde_json::from_str(stdout(&fleet.status(&["--json"])).trim_end()).unwrap();
    let text = stdout(&fleet.status(&[]));

    let open = json["workers"][0]["proposal_used"]["estimated_tokens"]
        .as_u64()
        .unwrap();
    assert!(open > 0);
    assert_eq!(json["workers"][0]["proposing"], true);
    assert_eq!(json["workers"][1]["proposing"], false);
    assert_eq!(json["budget"]["proposals"]["estimated_tokens"], 1000 + open);
    assert!(
        text.contains(&format!(
            "\nDesign proposals: about {} tokens (estimate) this run\n",
            1000 + open
        )),
        "{text}"
    );
    assert!(
        text.contains(&format!(
            "  issue-12 · issue #12 · PR #40 (draft), not routed, so the owner merges · proposal, about {open} tokens (estimate) · "
        )),
        "{text}"
    );

    let done = fleet
        .stubs
        .orchestral()
        .args(["proposal-done", "issue-12"])
        .current_dir(&fleet.main)
        .env("CLAUDE_CONFIG_DIR", &fleet.config)
        .output()
        .unwrap();
    assert_eq!(
        stdout(&done),
        format!("issue-12's proposal is done. It used about {open} tokens (estimate).\n")
    );
    let state = Store::for_repo(&fleet.main).unwrap().read().unwrap();
    assert!(state.proposals.is_empty());
    assert_eq!(state.proposal_tokens, 1000 + open);
    let text = stdout(&fleet.status(&[]));
    assert!(!text.contains("· proposal"), "{text}");

    let again = fleet
        .stubs
        .orchestral()
        .args(["proposal-done", "issue-12"])
        .current_dir(&fleet.main)
        .env("CLAUDE_CONFIG_DIR", &fleet.config)
        .output()
        .unwrap();
    assert_eq!(again.status.code(), Some(2));
}

#[test]
fn a_proposal_whose_usage_cant_be_read_still_ends() {
    let fleet = Fleet::new();
    fleet.start_run();
    // No stub replies, so `claude agents` fails.
    let store = Store::for_repo(&fleet.main).unwrap();
    store
        .update(|state| {
            state
                .proposals
                .insert("issue-12".into(), "2026-01-01T00:00:00Z".into());
        })
        .unwrap();

    let done = fleet
        .stubs
        .orchestral()
        .args(["proposal-done", "issue-12"])
        .current_dir(&fleet.main)
        .env("CLAUDE_CONFIG_DIR", &fleet.config)
        .output()
        .unwrap();

    assert_eq!(
        stdout(&done),
        "issue-12's proposal is done. Its usage couldn't be read, so it isn't counted.\n"
    );
    let state = store.read().unwrap();
    assert!(state.proposals.is_empty());
    assert_eq!(state.proposal_tokens, 0);
}

#[test]
fn shows_running_previews_with_branch_and_link() {
    let fleet = Fleet::new();
    fleet.reads_everything();
    let preview = |want, url: &str| orchestral::state::Preview {
        want,
        requested_at: "2026-11-02T00:00:00Z".into(),
        worktree: fleet.main.join(".claude/worktrees/issue-12"),
        branch: "issue-12".into(),
        server: Some(orchestral::state::Server {
            pid: 1,
            group: 1,
            started: String::new(),
            port: 4321,
            head: "abc".into(),
            portless: true,
            url: Some(url.into()),
        }),
        set_up_for: None,
        restarts: 0,
        failure: None,
        comment: None,
    };
    Store::for_repo(&fleet.main)
        .unwrap()
        .update(|state| {
            let running = preview(
                orchestral::state::Want::Running,
                "https://host.example.ts.net:8443",
            );
            state.previews.insert(40, running);
            // Being stopped, so not listed.
            state
                .previews
                .insert(41, preview(orchestral::state::Want::Off, "https://other"));
        })
        .unwrap();

    let text = stdout(&fleet.status(&[]));
    let json: Value = serde_json::from_str(stdout(&fleet.status(&["--json"])).trim_end()).unwrap();

    assert!(
        text.contains("\nPreviews:\n  PR #40 (issue-12) at https://host.example.ts.net:8443"),
        "{text}"
    );
    assert_eq!(
        json["previews"],
        json!([{"pr": 40, "branch": "issue-12", "url": "https://host.example.ts.net:8443"}])
    );
}

#[test]
fn a_routed_pr_shows_who_merges_it_and_whether_the_owner_was_asked() {
    let fleet = Fleet::new();
    fleet.reads_everything();
    let store = Store::for_repo(&fleet.main).unwrap();
    let status: Value =
        serde_json::from_str(stdout(&fleet.status(&["--json"])).trim_end()).unwrap();
    assert_eq!(status["workers"][0]["route"], "human");
    assert_eq!(status["workers"][0]["routed"], false);
    assert_eq!(status["workers"][1]["routed"], false);

    store
        .update(|state| {
            state.routes.insert(
                40,
                Route {
                    to: MergeRoute::Human,
                    reason: "touches auth".into(),
                },
            )
        })
        .unwrap();

    let text = stdout(&fleet.status(&[]));
    assert!(
        text.contains("PR #40 (draft), the owner merges ·"),
        "{text}"
    );
    store
        .update(|state| state.routes.get_mut(&40).unwrap().to = MergeRoute::Supervisor)
        .unwrap();
    let text = stdout(&fleet.status(&[]));
    assert!(
        text.contains("PR #40 (draft), the supervisor merges ·"),
        "{text}"
    );

    store.update(|state| state.asked.insert(40)).unwrap();
    let text = stdout(&fleet.status(&[]));
    assert!(
        text.contains("PR #40 (draft), ready for you to merge ·"),
        "{text}"
    );
    let status: Value =
        serde_json::from_str(stdout(&fleet.status(&["--json"])).trim_end()).unwrap();
    assert_eq!(status["workers"][0]["route"], "supervisor");
    assert_eq!(status["workers"][0]["routed"], true);
    assert_eq!(status["workers"][0]["asked_owner"], true);
}

#[test]
fn an_open_pr_without_a_worker_shows_its_route() {
    let fleet = Fleet::new();
    fleet.reads_everything();
    let store = Store::for_repo(&fleet.main).unwrap();
    let json = |fleet: &Fleet| -> Value {
        serde_json::from_str(stdout(&fleet.status(&["--json"])).trim_end()).unwrap()
    };
    assert_eq!(
        json(&fleet)["prs"],
        json!([{"pr": 41, "branch": "other", "draft": false, "route": "human",
                "routed": false, "asked_owner": false}])
    );

    store
        .update(|state| {
            state.routes.insert(
                41,
                Route {
                    to: MergeRoute::Supervisor,
                    reason: "docs only".into(),
                },
            )
        })
        .unwrap();
    let text = stdout(&fleet.status(&[]));
    assert!(
        text.contains("\n  PR #41 (other), the supervisor merges"),
        "{text}"
    );

    store.update(|state| state.asked.insert(41)).unwrap();
    let text = stdout(&fleet.status(&[]));
    assert!(
        text.contains("\n  PR #41 (other), ready for you to merge"),
        "{text}"
    );
    let status = json(&fleet);
    assert_eq!(status["prs"][0]["route"], "supervisor");
    assert_eq!(status["prs"][0]["routed"], true);
    assert_eq!(status["prs"][0]["asked_owner"], true);
}

#[test]
fn a_draft_pr_without_a_worker_says_so() {
    let fleet = Fleet::new();
    fleet.stubs.respond(
        "gh",
        &["pr", "list"],
        r#"[{"number":42,"headRefName":"by-hand","isDraft":true}]"#,
        0,
    );

    let text = stdout(&fleet.status(&[]));
    assert!(
        text.contains("\n  PR #42 (by-hand, draft), not routed, so the owner merges"),
        "{text}"
    );
    let status: Value =
        serde_json::from_str(stdout(&fleet.status(&["--json"])).trim_end()).unwrap();
    assert_eq!(status["prs"][0]["draft"], true);
}
