//! `orchestral review`, with a stub `gh`.

mod common;

use std::path::PathBuf;
use std::process::{Command, Output};

use common::Stubs;
use orchestral::state::{Store, Worker};
use serde_json::json;
use tempfile::TempDir;

const FIRST: &str = "1111111aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SECOND: &str = "2222222bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

struct Repo {
    _dir: TempDir,
    main: PathBuf,
}

impl Repo {
    /// Worker `issue-12` on PR #40, and its reviewer `review-40`.
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let main = dir.path().canonicalize().unwrap();
        let status = Command::new("git")
            .args(["init", "-q"])
            .current_dir(&main)
            .status()
            .unwrap();
        assert!(status.success());
        let worker = |branch: &str, review_of| Worker {
            session_name: format!("app-{branch}"),
            issue: 12,
            model: "claude-sonnet-5-5".into(),
            effort: "low".into(),
            worktree: main.join(branch),
            branch: branch.into(),
            job_id: None,
            review_of,
            created_at: "2026-11-02T10:00:00Z".into(),
        };
        Store::for_repo(&main)
            .unwrap()
            .update(|state| {
                state
                    .workers
                    .insert("issue-12".into(), worker("issue-12", None));
                state
                    .workers
                    .insert("review-40".into(), worker("review-40", Some(40)));
            })
            .unwrap();
        Repo { _dir: dir, main }
    }

    /// Runs `review` with PR #40 at `head` in state `state`, its body ending
    /// with a valid Findings section.
    fn review(&self, args: &[&str], head: &str, state: &str) -> (Output, Stubs) {
        self.review_with_body(args, head, state, "Fixes #12.\n\n## Findings\n\nNone\n")
    }

    fn review_with_body(
        &self,
        args: &[&str],
        head: &str,
        state: &str,
        body: &str,
    ) -> (Output, Stubs) {
        let stubs = Stubs::new();
        let view =
            json!({"state": state, "headRefOid": head, "headRefName": "issue-12", "body": body});
        stubs.respond("gh", &["pr", "view", "40"], &view.to_string(), 0);
        stubs.respond("gh", &["issue", "edit"], "", 0);
        let output = stubs
            .orchestral()
            .arg("review")
            .args(args)
            .current_dir(&self.main)
            .output()
            .unwrap();
        (output, stubs)
    }

    fn events(&self) -> Vec<String> {
        let text = std::fs::read_to_string(self.main.join(".git/orchestral/events.jsonl"))
            .unwrap_or_default();
        text.lines()
            .map(|line| {
                serde_json::from_str::<serde_json::Value>(line).unwrap()["text"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect()
    }

    fn store(&self) -> Store {
        Store::for_repo(&self.main).unwrap()
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn a_pass_is_recorded_for_the_head_commit() {
    let repo = Repo::new();

    let (output, _) = repo.review(&["40", "--pass", "--sha", "1111111"], FIRST, "OPEN");

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let review = &repo.store().read().unwrap().reviews[&40];
    assert_eq!(review.sha, FIRST);
    assert!(review.passed);
    assert_eq!(
        repo.events(),
        ["pr #40 (worker issue-12): review passed at 1111111: clean up review-40"]
    );
}

#[test]
fn a_verdict_for_another_commit_is_refused() {
    let repo = Repo::new();

    let (output, _) = repo.review(&["40", "--pass", "--sha", "1111111"], SECOND, "OPEN");

    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).contains("PR #40's head is 2222222, not 1111111"));
    assert!(repo.store().read().unwrap().reviews.is_empty());
}

#[test]
fn two_failed_rounds_block_the_issue() {
    let repo = Repo::new();

    let (first, _) = repo.review(&["40", "--fail", "--sha", FIRST], FIRST, "OPEN");
    assert_eq!(first.status.code(), Some(0), "{}", stderr(&first));
    // A second verdict on the same commit isn't another round.
    let (again, stubs) = repo.review(&["40", "--fail", "--sha", FIRST], FIRST, "OPEN");
    assert_eq!(again.status.code(), Some(0), "{}", stderr(&again));
    assert!(stubs.calls("gh").iter().all(|call| call[0] != "issue"));
    assert_eq!(repo.store().read().unwrap().reviews[&40].failed, [FIRST]);

    let (second, stubs) = repo.review(&["40", "--fail", "--sha", SECOND], SECOND, "OPEN");

    assert_eq!(second.status.code(), Some(0), "{}", stderr(&second));
    assert!(
        stubs.calls("gh").contains(
            &["issue", "edit", "12", "--add-label", "blocked"]
                .map(String::from)
                .to_vec()
        )
    );
    assert!(
        stubs
            .calls("gh")
            .contains(&["label", "create", "blocked"].map(String::from).to_vec())
    );
    let events = repo.events();
    assert_eq!(
        events.first().unwrap(),
        "pr #40 (worker issue-12): review failed at 1111111 (round 1 of 2): clean up review-40, and have issue-12 fix it"
    );
    assert_eq!(
        events.last().unwrap(),
        "pr #40 (worker issue-12): review failed at 2222222 (round 2 of 2): issue #12 is now blocked and the PR stays open: ask the owner whether to carry it on, then clean up review-40 and issue-12"
    );
}

#[test]
fn the_author_records_its_own_review_without_a_reviewer() {
    let repo = Repo::new();
    repo.store()
        .update(|state| state.workers.remove("review-40"))
        .unwrap();

    let (failed, _) = repo.review(&["40", "--fail", "--sha", FIRST], FIRST, "OPEN");
    assert_eq!(failed.status.code(), Some(0), "{}", stderr(&failed));
    let (passed, _) = repo.review(&["40", "--pass", "--sha", SECOND], SECOND, "OPEN");
    assert_eq!(passed.status.code(), Some(0), "{}", stderr(&passed));

    let review = &repo.store().read().unwrap().reviews[&40];
    assert_eq!(review.sha, SECOND);
    assert!(review.passed);
    assert_eq!(
        repo.events(),
        [
            "pr #40 (worker issue-12): review failed at 1111111 (round 1 of 2): issue-12 is fixing it",
            "pr #40 (worker issue-12): review passed at 2222222: decide its findings",
        ]
    );
}

#[test]
fn the_author_s_second_failed_round_blocks_the_issue() {
    let repo = Repo::new();
    repo.store()
        .update(|state| state.workers.remove("review-40"))
        .unwrap();

    repo.review(&["40", "--fail", "--sha", FIRST], FIRST, "OPEN");
    let (second, stubs) = repo.review(&["40", "--fail", "--sha", SECOND], SECOND, "OPEN");

    assert_eq!(second.status.code(), Some(0), "{}", stderr(&second));
    assert!(
        stubs.calls("gh").contains(
            &["issue", "edit", "12", "--add-label", "blocked"]
                .map(String::from)
                .to_vec()
        )
    );
    assert_eq!(
        String::from_utf8_lossy(&second.stdout).trim_end(),
        "Recorded: PR #40 failed review at 2222222. That was round 2 of 2, so its issue is now blocked. The PR stays open while the owner is asked whether to carry it on."
    );
    assert_eq!(
        repo.events().last().unwrap(),
        "pr #40 (worker issue-12): review failed at 2222222 (round 2 of 2): issue #12 is now blocked and the PR stays open: ask the owner whether to carry it on, then clean up issue-12"
    );
}

#[test]
fn a_closed_pr_or_one_without_a_worker_is_refused() {
    let repo = Repo::new();
    let (closed, _) = repo.review(&["40", "--pass", "--sha", FIRST], FIRST, "MERGED");
    assert_eq!(closed.status.code(), Some(2));
    assert!(stderr(&closed).contains("PR #40 is merged"));

    repo.store().update(|state| state.workers.clear()).unwrap();
    let (unowned, _) = repo.review(&["40", "--pass", "--sha", FIRST], FIRST, "OPEN");
    assert_eq!(unowned.status.code(), Some(2));
    assert!(stderr(&unowned).contains("PR #40 has no worker in this fleet"));
}

#[test]
fn a_pass_after_a_fix_clears_the_failure() {
    let repo = Repo::new();
    repo.review(&["40", "--fail", "--sha", FIRST], FIRST, "OPEN");

    let (output, stubs) = repo.review(&["40", "--pass", "--sha", SECOND], SECOND, "OPEN");

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let review = &repo.store().read().unwrap().reviews[&40];
    assert!(review.passed);
    assert_eq!(review.sha, SECOND);
    assert!(stubs.calls("gh").iter().all(|call| call[0] != "issue"));
}

#[test]
fn a_failed_label_edit_records_nothing() {
    let repo = Repo::new();
    repo.review(&["40", "--fail", "--sha", FIRST], FIRST, "OPEN");
    let stubs = Stubs::new();
    let view = json!({"state": "OPEN", "headRefOid": SECOND, "headRefName": "issue-12"});
    stubs.respond("gh", &["pr", "view", "40"], &view.to_string(), 0);
    stubs.respond("gh", &["issue", "edit"], "", 1);

    let output = stubs
        .orchestral()
        .args(["review", "40", "--fail", "--sha", SECOND])
        .current_dir(&repo.main)
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(repo.store().read().unwrap().reviews[&40].failed, [FIRST]);
    assert_eq!(repo.events().len(), 1);
}

#[test]
fn a_pass_without_a_valid_findings_section_is_refused() {
    let repo = Repo::new();
    for (body, problem) in [
        ("Fixes #12.", "the PR body has no `## Findings` section"),
        (
            "Fixes #12.\n\n## Findings\n",
            "the `## Findings` section is empty",
        ),
        (
            "## Findings\n\n- [maybe] Slow seed script",
            "`[maybe]` in `## Findings`",
        ),
    ] {
        let (output, _) =
            repo.review_with_body(&["40", "--pass", "--sha", FIRST], FIRST, "OPEN", body);

        assert_eq!(output.status.code(), Some(2), "{body}");
        assert!(stderr(&output).contains(problem), "{}", stderr(&output));
    }
    assert!(repo.store().read().unwrap().reviews.is_empty());
    assert!(repo.events().is_empty());
}

#[test]
fn a_pass_with_pending_findings_is_recorded() {
    let repo = Repo::new();
    let body = "## Findings\n\n- [pending] Slow seed script (scripts/seed.ts)\n";

    let (output, _) = repo.review_with_body(&["40", "--pass", "--sha", FIRST], FIRST, "OPEN", body);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(repo.store().read().unwrap().reviews[&40].passed);
}

#[test]
fn a_fail_needs_no_findings_section() {
    let repo = Repo::new();

    let (output, _) = repo.review_with_body(
        &["40", "--fail", "--sha", FIRST],
        FIRST,
        "OPEN",
        "Fixes #12.",
    );

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(!repo.store().read().unwrap().reviews[&40].passed);
}
