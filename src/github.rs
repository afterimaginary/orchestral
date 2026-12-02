//! The supervisor's GitHub poll: each minute it reads open issues, open PRs
//! and new comments with `gh`, compares them with the last snapshot, and
//! records one event per change.
//!
//! The snapshot, `github.json`, also holds the poll's failures and backoff,
//! so a restarted supervisor carries on from it. The first poll only takes
//! the snapshot, so a new run doesn't report everything already there.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::process::Command;

use jiff::{SignedDuration, Timestamp};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::commands::{self, Polls, Request};
use crate::findings;
use crate::outcome::Failure;
use crate::state::{State, Store};

/// Marks an issue waiting on the owner's decision.
pub const ESCALATION: &str = "needs-discussion";

/// Marks an issue the fleet gave up on after failed reviews, until the owner
/// looks.
pub const BLOCKED: &str = "blocked";

/// Labels that leave an issue waiting on the owner.
const WAITS_ON_OWNER: [&str; 2] = [ESCALATION, BLOCKED];

/// Marks new work that waits for the owner's batch approval.
pub const UNTRIAGED: &str = "untriaged";

/// Marks Orchestral's own comments, which are never reported back.
pub const MARKER: &str = "<!-- orchestral -->";

/// What an escalation comment puts before its question, on the line after
/// the marker. Reminders to the owner quote it.
pub const QUESTION: &str = "Question for the owner:";

/// Comments are read from this long before the last poll, so one that
/// GitHub indexes late isn't missed. Ids already seen aren't reported twice.
const OVERLAP: SignedDuration = SignedDuration::from_secs(300);

/// Failed polls in a row before one event says so.
const REPORT_AFTER: u32 = 5;

/// How long one `gh` call may take before the poll fails.
const GH_DEADLINE: std::time::Duration = std::time::Duration::from_secs(60);

/// The longest wait between polls while they keep failing.
const MAX_BACKOFF: SignedDuration = SignedDuration::from_secs(16 * 60);

#[derive(Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Snapshot {
    pub issues: BTreeMap<u64, Issue>,
    pub prs: BTreeMap<u64, Pr>,
    /// When the last successful poll started. Comments are read from here,
    /// less the overlap.
    pub polled_at: Option<Timestamp>,
    /// Comment ids from the overlap window, so none is reported twice.
    pub seen_comments: BTreeSet<String>,
    /// Failed polls since the last success.
    pub failures: u32,
    /// While failing, no poll runs before this.
    pub retry_after: Option<Timestamp>,
    /// Open issues that gained an escalation or `blocked` label during the run.
    /// A label that was there at the first poll counts only on an issue a
    /// worker is on; otherwise it isn't the fleet's.
    #[serde(default)]
    pub escalations: BTreeSet<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Issue {
    pub title: String,
    pub labels: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Pr {
    pub title: String,
    pub draft: bool,
    pub branch: String,
    pub head: String,
    pub ci: Ci,
    /// Review ids already reported.
    pub reviews: BTreeSet<String>,
    /// Whether GitHub reports it conflicting with its base. While GitHub
    /// hasn't worked it out, it keeps the last poll's answer.
    #[serde(default)]
    pub conflicting: bool,
    /// The decided findings in its body, text to tag, so one put back to
    /// `[pending]` or removed is reported. A body whose section doesn't
    /// parse keeps the last poll's.
    #[serde(default)]
    pub decided: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Ci {
    None,
    Pending,
    Passed,
    Failed,
}

/// One poll, if one is due. Returns the event lines it recorded. The poll
/// that first succeeds only takes the snapshot.
pub fn poll(store: &Store, gh: &Path) -> Result<Vec<String>, Failure> {
    let path = store.dir().join("github.json");
    let old = read_snapshot(&path)?;
    let now = Timestamp::now();
    if old
        .as_ref()
        .and_then(|old| old.retry_after)
        .is_some_and(|retry| now < retry)
    {
        return Ok(Vec::new());
    }
    let attempt = || -> Result<(Snapshot, Vec<String>), Failure> {
        let main = crate::spawn::main_checkout(store.dir())?;
        let state = store.read()?;
        let mut fetched = fetch(gh, &main, old.as_ref(), now)?;
        // The owner's commands are taken out of the comments, so they aren't
        // passed on as feedback too. Anyone else's is only a comment.
        let owner = match fetched
            .comments
            .iter()
            .any(|comment| comment.command(&fetched.snapshot.prs).is_some())
        {
            true => Some(owner_login(gh, &main)?),
            false => None,
        };
        let mut requests = Vec::new();
        fetched.comments.retain(|comment| {
            let command = comment
                .command(&fetched.snapshot.prs)
                .filter(|_| owner.as_deref() == Some(comment.author.as_str()));
            match (command, comment.created_at) {
                (Some(command), Some(created_at)) => {
                    requests.push(Request {
                        pr: comment.number,
                        command,
                        created_at,
                    });
                    false
                }
                _ => true,
            }
        });
        let mut lines = match old.as_ref().filter(|old| old.polled_at.is_some()) {
            Some(old) => changes(old, &fetched, &state, gh, &main)?,
            None => Vec::new(),
        };
        let empty = BTreeMap::new();
        let polls = Polls {
            before: old.as_ref().map_or(&empty, |old| &old.prs),
            before_at: old.as_ref().and_then(|old| old.polled_at),
            now: &fetched.snapshot.prs,
        };
        let subject = |number: u64| {
            let pr = &fetched.snapshot.prs[&number];
            let worker = state
                .workers
                .iter()
                .find(|(_, worker)| worker.branch == pr.branch)
                .map(|(name, _)| name.as_str());
            pr_subject(number, pr, worker)
        };
        // Applied with the rest of the poll's results. A crash before the
        // snapshot is saved applies them again with their events, which
        // never approves a commit the owner didn't see.
        lines.extend(store.update(|state| commands::apply(state, &requests, &polls, subject))?);
        let mut snapshot = fetched.snapshot;
        let worked: BTreeSet<u64> = state.workers.values().map(|worker| worker.issue).collect();
        snapshot.escalations = escalations(old.as_ref(), &snapshot, &worked);
        Ok((snapshot, lines))
    };
    let (snapshot, lines) = match attempt() {
        // A successful poll starts the snapshot afresh, failures included.
        Ok(result) => result,
        Err(err) => {
            let mut snapshot = old.unwrap_or_default();
            snapshot.failures += 1;
            let wait = SignedDuration::from_secs(60 << snapshot.failures.min(4));
            snapshot.retry_after = Some(now + wait.min(MAX_BACKOFF));
            let mut lines = Vec::new();
            if snapshot.failures == REPORT_AFTER {
                lines.push(format!(
                    "watcher: {REPORT_AFTER} polls failed: {}",
                    first_line(&crate::supervisor::failure_text(&err))
                ));
            }
            (snapshot, lines)
        }
    };
    // Events first, so a crash before the snapshot is saved repeats an event
    // rather than losing it.
    for line in &lines {
        let kind = line.split([' ', ':']).next().unwrap_or("github");
        store.record(kind, line)?;
    }
    write_snapshot(&path, &snapshot)?;
    Ok(lines)
}

/// Whether an issue escalated or blocked during the run still waits on the
/// owner. An unreadable snapshot counts as none.
pub fn waits_on_owner(store: &Store) -> bool {
    read_snapshot(&store.dir().join("github.json"))
        .ok()
        .flatten()
        .is_some_and(|snapshot| !snapshot.escalations.is_empty())
}

/// The login `gh` is authenticated as: the owner, whose account posts
/// Orchestral's comments.
pub(crate) fn owner_login(gh: &Path, main: &Path) -> Result<String, Failure> {
    let stdout = gh_output(gh, main, &["api", "user", "--jq", ".login"])?;
    Ok(String::from_utf8_lossy(&stdout).trim().to_owned())
}

/// The issues escalated during the run with `needs-discussion` that still
/// have it. An unreadable snapshot counts as none.
pub fn escalated(store: &Store) -> BTreeSet<u64> {
    let Ok(Some(snapshot)) = read_snapshot(&store.dir().join("github.json")) else {
        return BTreeSet::new();
    };
    snapshot
        .escalations
        .iter()
        .filter(|number| {
            snapshot
                .issues
                .get(number)
                .is_some_and(|issue| issue.labels.iter().any(|label| label == ESCALATION))
        })
        .copied()
        .collect()
}

/// The open issues labelled `blocked` as of the last poll.
pub fn blocked(store: &Store) -> BTreeSet<u64> {
    let Ok(Some(snapshot)) = read_snapshot(&store.dir().join("github.json")) else {
        return BTreeSet::new();
    };
    snapshot
        .issues
        .iter()
        .filter(|(_, issue)| issue.labels.iter().any(|label| label == BLOCKED))
        .map(|(number, _)| *number)
        .collect()
}

/// The open PRs as of the last successful poll, by number, or `None` before
/// one. A failed poll saves nothing, so this is never a partial read.
pub fn open_pr_snapshot(store: &Store) -> Result<Option<BTreeMap<u64, Pr>>, Failure> {
    Ok(read_snapshot(&store.dir().join("github.json"))?
        .filter(|snapshot| snapshot.polled_at.is_some())
        .map(|snapshot| snapshot.prs))
}

/// Drops a PR the supervisor just merged from the snapshot, so the next poll
/// doesn't report the merge again.
pub(crate) fn forget_pr(store: &Store, number: u64) -> Result<(), Failure> {
    let path = store.dir().join("github.json");
    let Some(mut snapshot) = read_snapshot(&path)? else {
        return Ok(());
    };
    if snapshot.prs.remove(&number).is_some() {
        write_snapshot(&path, &snapshot)?;
    }
    Ok(())
}

/// The open PRs as of the last poll, or `None` when the last poll failed or
/// none has run.
pub fn open_prs(store: &Store) -> Result<Option<BTreeSet<u64>>, Failure> {
    Ok(read_snapshot(&store.dir().join("github.json"))?
        .filter(|snapshot| snapshot.polled_at.is_some())
        .map(|snapshot| snapshot.prs.keys().copied().collect()))
}

/// The open issues in `new` waiting on the owner that either were counted
/// already or started waiting since `old`. Without an earlier poll, it's
/// those a worker is on.
fn escalations(old: Option<&Snapshot>, new: &Snapshot, worked: &BTreeSet<u64>) -> BTreeSet<u64> {
    let escalated = |issue: &Issue| {
        issue
            .labels
            .iter()
            .any(|label| WAITS_ON_OWNER.contains(&label.as_str()))
    };
    let old = old.filter(|old| old.polled_at.is_some());
    new.issues
        .iter()
        .filter(|(number, issue)| {
            escalated(issue)
                && match old {
                    Some(old) => {
                        old.escalations.contains(number)
                            || !old.issues.get(number).is_some_and(escalated)
                    }
                    // With nothing to compare against, an issue a worker is
                    // on counts, since its worker waits on the owner.
                    None => worked.contains(number),
                }
        })
        .map(|(number, _)| *number)
        .collect()
}

/// What one successful read of GitHub found.
struct Fetched {
    snapshot: Snapshot,
    comments: Vec<Comment>,
    undecided: Vec<Undecided>,
}

/// A finding the last poll saw decided that a PR body has back as
/// `[pending]`, or no longer has, as when a worker rewrites the body from
/// its own copy.
struct Undecided {
    pr: u64,
    text: String,
    /// Its tag before, such as `issue #12`.
    tag: String,
    /// Gone from the body, rather than back as `[pending]`.
    removed: bool,
}

/// A new comment or review.
struct Comment {
    number: u64,
    /// Whether `number` is a PR rather than an issue.
    on_pr: bool,
    author: String,
    body: String,
    kind: CommentKind,
    /// When it was posted. Read for conversation comments only.
    created_at: Option<Timestamp>,
}

impl Comment {
    /// The command it carries: only a PR conversation comment can.
    fn command(&self, prs: &BTreeMap<u64, Pr>) -> Option<commands::Command> {
        match self.kind {
            CommentKind::Conversation if prs.contains_key(&self.number) => {
                commands::parse(&self.body)
            }
            _ => None,
        }
    }
}

enum CommentKind {
    /// On an issue or a PR's conversation.
    Conversation,
    /// On a line of a PR's diff.
    Inline { path: String, line: Option<u64> },
    /// A PR review, with its state such as `APPROVED`.
    Review { state: String },
}

/// Reads open issues and PRs, and the comments since the last poll.
fn fetch(
    gh: &Path,
    main: &Path,
    old: Option<&Snapshot>,
    now: Timestamp,
) -> Result<Fetched, Failure> {
    let issues: Vec<GhIssue> = gh_json(
        gh,
        main,
        &[
            "issue",
            "list",
            "--state",
            "open",
            "--limit",
            "500",
            "--json",
            "number,title,labels",
        ],
    )?;
    let prs: Vec<GhPr> = gh_json(
        gh,
        main,
        &[
            "pr",
            "list",
            "--state",
            "open",
            "--limit",
            "200",
            "--json",
            "number,title,isDraft,headRefName,headRefOid,statusCheckRollup,reviews,mergeable,body",
        ],
    )?;
    let mut snapshot = Snapshot {
        polled_at: Some(now),
        ..Snapshot::default()
    };
    let mut comments = Vec::new();
    let mut undecided = Vec::new();
    for issue in issues {
        snapshot.issues.insert(
            issue.number,
            Issue {
                title: issue.title,
                labels: issue.labels.into_iter().map(|label| label.name).collect(),
            },
        );
    }
    for pr in prs {
        let known = old.and_then(|old| old.prs.get(&pr.number));
        let reviews = review_comments(pr.number, pr.reviews, known, &mut comments);
        let conflicting = match pr.mergeable.as_str() {
            "CONFLICTING" => true,
            "MERGEABLE" => false,
            // `UNKNOWN` while GitHub works it out, as after main moves.
            _ => known.is_some_and(|known| known.conflicting),
        };
        let decided = decided_findings(pr.number, &pr.body, known, &mut undecided);
        snapshot.prs.insert(
            pr.number,
            Pr {
                title: pr.title,
                draft: pr.is_draft,
                branch: pr.head_ref_name,
                head: pr.head_ref_oid,
                ci: ci(&pr.status_check_rollup),
                reviews,
                conflicting,
                decided,
            },
        );
    }
    // Comments are read only after a first snapshot, from where the last
    // successful poll started.
    if let Some(old) = old
        && let Some(since) = old.polled_at
    {
        let (seen, new) = new_comments(gh, main, old, since)?;
        snapshot.seen_comments = seen;
        comments.extend(new);
    }
    Ok(Fetched {
        snapshot,
        comments,
        undecided,
    })
}

/// Adds a PR's new submitted reviews to `comments`, and returns the ids of
/// every submitted review on it.
fn review_comments(
    number: u64,
    reviews: Vec<GhReview>,
    known: Option<&Pr>,
    comments: &mut Vec<Comment>,
) -> BTreeSet<String> {
    let mut ids = BTreeSet::new();
    for review in reviews {
        // A review that only holds inline comments has no body of its
        // own; its comments are reported one by one.
        // A pending review isn't submitted yet, so it's read again until
        // it is.
        if review.state == "PENDING" {
            continue;
        }
        let empty = review.body.trim().is_empty() && review.state == "COMMENTED";
        if !empty
            && !known.is_some_and(|known| known.reviews.contains(&review.id))
            && !is_ours(&review.body)
        {
            comments.push(Comment {
                number,
                on_pr: true,
                author: review.author.map(|author| author.login).unwrap_or_default(),
                body: review.body,
                kind: CommentKind::Review {
                    state: review.state,
                },
                created_at: None,
            });
        }
        ids.insert(review.id);
    }
    ids
}

/// A PR body's decided findings, text to tag. Adds each one the last poll
/// saw decided that's back to `[pending]` or gone to `undecided`. A body
/// whose section doesn't parse keeps the last poll's.
fn decided_findings(
    number: u64,
    body: &str,
    known: Option<&Pr>,
    undecided: &mut Vec<Undecided>,
) -> BTreeMap<String, String> {
    let decided_before = known.map(|known| known.decided.clone()).unwrap_or_default();
    let Ok(found) = findings::parse(body) else {
        return decided_before;
    };
    let mut decided = BTreeMap::new();
    let mut gone = decided_before.clone();
    for finding in found {
        gone.remove(&finding.text);
        match finding.outcome {
            findings::Outcome::Pending => {
                if let Some(tag) = decided_before.get(&finding.text) {
                    undecided.push(Undecided {
                        pr: number,
                        text: finding.text,
                        tag: tag.clone(),
                        removed: false,
                    });
                }
            }
            outcome => {
                decided.insert(finding.text, outcome.to_string());
            }
        }
    }
    undecided.extend(gone.into_iter().map(|(text, tag)| Undecided {
        pr: number,
        text,
        tag,
        removed: true,
    }));
    decided
}

/// Conversation and inline comments posted since the last poll started,
/// less the overlap. Returns the ids seen in that window, and the new
/// comments that aren't Orchestral's own.
fn new_comments(
    gh: &Path,
    main: &Path,
    old: &Snapshot,
    since: Timestamp,
) -> Result<(BTreeSet<String>, Vec<Comment>), Failure> {
    let since = since - OVERLAP;
    // Whole seconds, rounded down, as GitHub expects.
    let since_param = format!(
        "since={}",
        Timestamp::from_second(since.as_second()).unwrap_or(since)
    );
    // After downtime or backoff the window can hold more than a page.
    let comments_at = |endpoint: &str| -> Result<Vec<GhComment>, Failure> {
        gh_pages(
            gh,
            main,
            &[
                "api",
                "--method",
                "GET",
                "--paginate",
                &format!("repos/{{owner}}/{{repo}}/{endpoint}"),
                "-f",
                &since_param,
                "-f",
                "per_page=100",
            ],
        )
    };
    let conversation = comments_at("issues/comments")?;
    let inline = comments_at("pulls/comments")?;
    let mut seen = BTreeSet::new();
    let mut comments = Vec::new();
    let mut add = |prefix: &str, comment: GhComment, inline: bool| {
        // The query returns comments updated since, so an old comment
        // edited now is left out.
        if comment.created_at < since {
            return;
        }
        let id = format!("{prefix}{}", comment.id);
        let new = !old.seen_comments.contains(&id);
        seen.insert(id);
        let url = if inline {
            &comment.pull_request_url
        } else {
            &comment.issue_url
        };
        let Some(number) = url.as_deref().and_then(number_from_url) else {
            return;
        };
        if !new || is_ours(&comment.body) {
            return;
        }
        // A PR's conversation comments come from the issues endpoint
        // too, and only their page link tells them apart.
        let on_pr = inline
            || comment
                .html_url
                .as_deref()
                .is_some_and(|url| url.contains("/pull/"));
        comments.push(Comment {
            number,
            on_pr,
            author: comment.user.map(|user| user.login).unwrap_or_default(),
            body: comment.body,
            kind: if inline {
                CommentKind::Inline {
                    path: comment.path.unwrap_or_default(),
                    line: comment.line,
                }
            } else {
                CommentKind::Conversation
            },
            created_at: Some(comment.created_at),
        });
    };
    for comment in conversation {
        add("c", comment, false);
    }
    for comment in inline {
        add("r", comment, true);
    }
    Ok((seen, comments))
}

/// The workers in the state, looked up by issue or PR branch.
struct Workers<'a>(&'a State);

impl<'a> Workers<'a> {
    fn for_issue(&self, number: u64) -> Option<&'a str> {
        self.0
            .workers
            .iter()
            .find(|(_, worker)| worker.issue == number)
            .map(|(name, _)| name.as_str())
    }

    fn for_branch(&self, branch: &str) -> Option<&'a str> {
        self.0
            .workers
            .iter()
            .find(|(_, worker)| worker.branch == branch)
            .map(|(name, _)| name.as_str())
    }
}

/// The event lines between the last snapshot and this poll.
fn changes(
    old: &Snapshot,
    new: &Fetched,
    state: &State,
    gh: &Path,
    main: &Path,
) -> Result<Vec<String>, Failure> {
    let workers = Workers(state);
    let mut lines = issue_changes(old, &new.snapshot, &workers);
    lines.extend(open_pr_changes(old, &new.snapshot, &workers));
    lines.extend(undecided_changes(new, &workers));
    lines.extend(closed_pr_changes(old, &new.snapshot, &workers, gh, main)?);
    lines.extend(comment_changes(old, new, &workers));
    Ok(lines)
}

/// Issues opened, approved or closed.
fn issue_changes(old: &Snapshot, new: &Snapshot, workers: &Workers) -> Vec<String> {
    let mut lines = Vec::new();
    let untriaged = |issue: &Issue| issue.labels.iter().any(|label| label == UNTRIAGED);
    for (number, issue) in &new.issues {
        match old.issues.get(number) {
            None => {
                let labels = match issue.labels.is_empty() {
                    true => String::new(),
                    false => format!(" [{}]", issue.labels.join(", ")),
                };
                let action = match untriaged(issue) {
                    true => "it waits for the owner's approval; no action needed",
                    false => "decide whether it's ready for a worker",
                };
                lines.push(format!(
                    "issue #{number} \"{}\" opened{labels}: {action}",
                    issue.title
                ));
            }
            Some(before) if untriaged(before) && !untriaged(issue) => lines.push(format!(
                "issue #{number} \"{}\" approved: decide whether it's ready for a worker",
                issue.title
            )),
            Some(_) => {}
        }
    }
    for (number, issue) in &old.issues {
        if !new.issues.contains_key(number) {
            lines.push(match workers.for_issue(*number) {
                Some(worker) => format!(
                    "issue #{number} \"{}\" closed (worker {worker}): stop the worker if it's still on it",
                    issue.title
                ),
                None if untriaged(issue) => {
                    format!("issue #{number} \"{}\" closed: no action needed", issue.title)
                }
                None => format!(
                    "issue #{number} \"{}\" closed: check whether any approved work is left",
                    issue.title
                ),
            });
        }
    }
    lines
}

/// Open PRs that were opened, became ready, started conflicting, or have a
/// new CI result.
fn open_pr_changes(old: &Snapshot, new: &Snapshot, workers: &Workers) -> Vec<String> {
    let mut lines = Vec::new();
    for (number, pr) in &new.prs {
        let worker = workers.for_branch(&pr.branch);
        let subject = pr_subject(*number, pr, worker);
        let before = old.prs.get(number);
        if before.is_none() {
            lines.push(match (pr.draft, worker) {
                (true, Some(_)) => format!("{subject}: opened as a draft: no action needed"),
                (true, None) => format!("{subject}: opened as a draft: decide what to do with it"),
                (false, Some(_)) => {
                    format!("{subject}: opened, ready for review: its worker reviewed it")
                }
                (false, None) => {
                    format!("{subject}: opened, ready for review: decide what to do with it")
                }
            });
        } else if before.is_some_and(|before| before.draft) && !pr.draft {
            lines.push(match worker {
                Some(_) => format!("{subject}: ready for review: its worker reviewed it"),
                None => format!("{subject}: ready for review: decide what to do with it"),
            });
        }
        // A ready PR that starts conflicting, or is ready while conflicting.
        let conflicted_before = before.is_some_and(|before| !before.draft && before.conflicting);
        if !pr.draft && pr.conflicting && !conflicted_before {
            lines.push(match worker {
                Some(worker) => {
                    format!("{subject}: conflicts with main: have {worker} update it from main")
                }
                None => format!("{subject}: conflicts with main: decide who updates it from main"),
            });
        }
        // A result is new when it changed, or came from a new push.
        let ci_before = before.map_or(Ci::None, |before| before.ci);
        if pr.ci != ci_before || before.is_some_and(|before| before.head != pr.head) {
            match (pr.ci, worker) {
                (Ci::Failed, Some(worker)) => {
                    lines.push(format!("{subject}: CI failed: have {worker} fix it"))
                }
                (Ci::Failed, None) => {
                    lines.push(format!("{subject}: CI failed: check whether it matters"))
                }
                (Ci::Passed, _) => lines.push(format!("{subject}: CI passed: no action needed")),
                _ => {}
            }
        }
    }
    lines
}

/// Decided findings put back to `[pending]` or removed from a PR body.
fn undecided_changes(new: &Fetched, workers: &Workers) -> Vec<String> {
    let mut lines = Vec::new();
    for undecided in &new.undecided {
        let pr = &new.snapshot.prs[&undecided.pr];
        let worker = workers.for_branch(&pr.branch);
        let subject = pr_subject(undecided.pr, pr, worker);
        let (change, restore) = if undecided.removed {
            (
                format!("was removed from the body as [{}]", undecided.tag),
                "put it back",
            )
        } else {
            (
                format!("went back to [pending] from [{}]", undecided.tag),
                "restore its tag",
            )
        };
        let action = match worker {
            Some(worker) => {
                format!("{restore}, and tell {worker} to leave decided findings alone")
            }
            None => restore.to_owned(),
        };
        lines.push(format!(
            "{subject}: finding \"{}\" {change}: {action}",
            undecided.text
        ));
    }
    lines
}

/// PRs no longer open, merged or closed, read from GitHub.
fn closed_pr_changes(
    old: &Snapshot,
    new: &Snapshot,
    workers: &Workers,
    gh: &Path,
    main: &Path,
) -> Result<Vec<String>, Failure> {
    let mut lines = Vec::new();
    for (number, pr) in &old.prs {
        if new.prs.contains_key(number) {
            continue;
        }
        let worker = workers.for_branch(&pr.branch);
        let subject = pr_subject(*number, pr, worker);
        // Failing here fails the poll, so the outcome is read again rather
        // than guessed.
        let merged = gh_json::<GhPrState>(
            gh,
            main,
            &["pr", "view", &number.to_string(), "--json", "state"],
        )?
        .state
            == "MERGED";
        lines.push(match (merged, worker) {
            (true, worker) => merged_line(&subject, "merged", worker),
            (false, Some(worker)) => {
                format!("{subject}: closed without merging: stop {worker} if it's still on it")
            }
            (false, None) => format!("{subject}: closed without merging: no action needed"),
        });
    }
    Ok(lines)
}

/// New comments and reviews, each passed to its worker or to the
/// orchestrator.
fn comment_changes(old: &Snapshot, new: &Fetched, workers: &Workers) -> Vec<String> {
    let mut lines = Vec::new();
    for comment in &new.comments {
        let quoted = quote(&comment.body);
        let author = &comment.author;
        let pr = new
            .snapshot
            .prs
            .get(&comment.number)
            .or_else(|| old.prs.get(&comment.number));
        let (subject, worker) = match pr {
            Some(pr) => {
                let worker = workers.for_branch(&pr.branch);
                (pr_subject(comment.number, pr, worker), worker)
            }
            // A PR closed before the last poll is no longer in either
            // snapshot.
            None if comment.on_pr => (format!("pr #{}", comment.number), None),
            None => {
                let worker = workers.for_issue(comment.number);
                let title = new
                    .snapshot
                    .issues
                    .get(&comment.number)
                    .or_else(|| old.issues.get(&comment.number))
                    .map(|issue| format!(" \"{}\"", issue.title))
                    .unwrap_or_default();
                let subject = match worker {
                    Some(worker) => format!("issue #{}{title} (worker {worker})", comment.number),
                    None => format!("issue #{}{title}", comment.number),
                };
                (subject, worker)
            }
        };
        let action = match worker {
            Some(worker) => format!("pass it to {worker}"),
            None => "answer it if it needs you".to_owned(),
        };
        let what = match &comment.kind {
            CommentKind::Conversation => format!("comment from {author}: {quoted}"),
            CommentKind::Inline { path, line } => match line {
                Some(line) => format!("inline comment from {author} on {path}:{line}: {quoted}"),
                None => format!("inline comment from {author} on {path}: {quoted}"),
            },
            CommentKind::Review { state } => {
                let verdict = match state.as_str() {
                    "APPROVED" => "approved",
                    "CHANGES_REQUESTED" => "changes requested",
                    _ => "commented",
                };
                match comment.body.trim().is_empty() {
                    true => format!("review from {author}, {verdict}"),
                    false => format!("review from {author}, {verdict}: {quoted}"),
                }
            }
        };
        lines.push(format!("{subject}: {what}: {action}"));
    }
    lines
}

/// The event for a merged PR, from the poll or the supervisor's merge:
/// `merged`, or how it was.
pub(crate) fn merged_line(subject: &str, merged: &str, worker: Option<&str>) -> String {
    match worker {
        Some(worker) => {
            format!("{subject}: {merged}: clean up {worker}, and start any work it unblocks")
        }
        None => format!("{subject}: {merged}: start any work it unblocks"),
    }
}

pub(crate) fn pr_subject(number: u64, pr: &Pr, worker: Option<&str>) -> String {
    match worker {
        Some(worker) => format!("pr #{number} \"{}\" (worker {worker})", pr.title),
        None => format!("pr #{number} \"{}\" (branch {})", pr.title, pr.branch),
    }
}

/// The CI result for a PR's head, from its status check rollup.
pub(crate) fn ci(checks: &[GhCheck]) -> Ci {
    if checks.is_empty() {
        return Ci::None;
    }
    let failed = |result: &str| {
        matches!(
            result,
            "FAILURE" | "ERROR" | "TIMED_OUT" | "CANCELLED" | "ACTION_REQUIRED" | "STARTUP_FAILURE"
        )
    };
    let mut pending = false;
    for check in checks {
        // A check run has a status and a conclusion; a commit status has a
        // state.
        let result = check
            .conclusion
            .as_deref()
            .or(check.state.as_deref())
            .unwrap_or("");
        if failed(result) {
            return Ci::Failed;
        }
        let complete = match &check.status {
            Some(status) => status == "COMPLETED",
            None => !matches!(result, "PENDING" | "EXPECTED" | ""),
        };
        pending |= !complete;
    }
    if pending { Ci::Pending } else { Ci::Passed }
}

/// Whether any check succeeded, so a rollup of only skipped or neutral
/// checks doesn't count as passing.
pub(crate) fn succeeded(checks: &[GhCheck]) -> bool {
    checks
        .iter()
        .any(|check| check.conclusion.as_deref().or(check.state.as_deref()) == Some("SUCCESS"))
}

fn is_ours(body: &str) -> bool {
    body.trim_start().starts_with(MARKER)
}

/// A comment's first line with text, quoted and cut to a readable length.
fn quote(body: &str) -> String {
    let line = first_line(body);
    let mut quoted: String = line.chars().take(160).collect();
    if quoted.len() < line.len() {
        quoted.push('…');
    }
    format!("\"{quoted}\"")
}

fn first_line(text: &str) -> &str {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
}

/// The issue or PR number at the end of an API URL.
fn number_from_url(url: &str) -> Option<u64> {
    url.rsplit('/').next()?.parse().ok()
}

pub(crate) fn gh_json<T: DeserializeOwned>(
    gh: &Path,
    main: &Path,
    args: &[&str],
) -> Result<T, Failure> {
    let stdout = gh_output(gh, main, args)?;
    serde_json::from_slice(&stdout).map_err(|err| unexpected(args, err))
}

/// Every page of a `gh api --paginate` list. gh prints each page as its own
/// JSON array.
fn gh_pages<T: DeserializeOwned>(gh: &Path, main: &Path, args: &[&str]) -> Result<Vec<T>, Failure> {
    let stdout = gh_output(gh, main, args)?;
    let mut items = Vec::new();
    for page in serde_json::Deserializer::from_slice(&stdout).into_iter::<Vec<T>>() {
        items.extend(page.map_err(|err| unexpected(args, err))?);
    }
    Ok(items)
}

pub(crate) fn gh_output(gh: &Path, main: &Path, args: &[&str]) -> Result<Vec<u8>, Failure> {
    let output = crate::deadline::output(
        Command::new(gh).args(args).current_dir(main),
        GH_DEADLINE,
        "gh",
    )
    .map_err(Failure::Error)?;
    if !output.status.success() {
        return Err(Failure::Error(format!(
            "gh {} failed: {}",
            args[..2.min(args.len())].join(" "),
            first_line(&String::from_utf8_lossy(&output.stderr))
        )));
    }
    Ok(output.stdout)
}

fn unexpected(args: &[&str], err: serde_json::Error) -> Failure {
    Failure::Error(format!(
        "gh {} gave unexpected output: {err}",
        args[..2.min(args.len())].join(" ")
    ))
}

fn read_snapshot(path: &Path) -> Result<Option<Snapshot>, Failure> {
    match fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text)
            .map(Some)
            .map_err(|err| Failure::Error(format!("{} is invalid: {err}", path.display()))),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(Failure::Error(format!("{}: {err}", path.display()))),
    }
}

fn write_snapshot(path: &Path, snapshot: &Snapshot) -> Result<(), Failure> {
    let temp = path.with_extension("json.tmp");
    let json = serde_json::to_string_pretty(snapshot).expect("a snapshot always serializes");
    fs::write(&temp, json)
        .and_then(|()| fs::rename(&temp, path))
        .map_err(|err| Failure::Error(format!("{}: {err}", path.display())))
}

#[derive(Deserialize)]
struct GhIssue {
    number: u64,
    title: String,
    labels: Vec<GhLabel>,
}

#[derive(Deserialize)]
struct GhLabel {
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhPr {
    number: u64,
    title: String,
    is_draft: bool,
    head_ref_name: String,
    head_ref_oid: String,
    #[serde(default)]
    status_check_rollup: Vec<GhCheck>,
    #[serde(default)]
    reviews: Vec<GhReview>,
    #[serde(default)]
    mergeable: String,
    #[serde(default)]
    body: String,
}

#[derive(Deserialize)]
pub(crate) struct GhCheck {
    status: Option<String>,
    conclusion: Option<String>,
    state: Option<String>,
}

#[derive(Deserialize)]
struct GhReview {
    id: String,
    author: Option<GhUser>,
    #[serde(default)]
    body: String,
    state: String,
}

#[derive(Deserialize)]
struct GhUser {
    login: String,
}

#[derive(Deserialize)]
struct GhPrState {
    state: String,
}

#[derive(Deserialize)]
struct GhComment {
    id: u64,
    user: Option<GhUser>,
    #[serde(default)]
    body: String,
    created_at: Timestamp,
    issue_url: Option<String>,
    html_url: Option<String>,
    pull_request_url: Option<String>,
    path: Option<String>,
    line: Option<u64>,
}
