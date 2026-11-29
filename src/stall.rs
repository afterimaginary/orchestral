//! The supervisor's check for stalled workers: a worker whose session stays
//! busy while its transcript stops growing, such as one stuck on a command
//! that never returns. Its session never turns idle, so the 2-second check
//! never reports it.
//!
//! What each worker's transcript looked like, and since when, is kept in
//! memory: a restarted supervisor starts every worker's clock again.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use jiff::{SignedDuration, Timestamp};

use crate::observe::Observed;
use crate::outcome::Failure;
use crate::sessions;
use crate::state::Store;
use crate::transcript;

/// How long a busy worker's transcript may stay the same before it's
/// reported. Longer than the Bash tool's 10-minute limit on a command, so a
/// long build or test run isn't reported while it may still finish.
pub const THRESHOLD: SignedDuration = SignedDuration::from_secs(15 * 60);

/// A longer gap between checks means the machine slept or the supervisor
/// was held up, and the transcripts couldn't have grown meanwhile, so every
/// clock starts again.
const MAX_GAP: SignedDuration = SignedDuration::from_secs(5 * 60);

/// A transcript as last seen: its path and length. A new path, such as after
/// `/clear`, counts as progress, as does any change in length.
pub type Mark = (PathBuf, u64);

struct Progress {
    mark: Mark,
    since: Timestamp,
    reported: bool,
}

/// Each busy worker's transcript, and since when it has stayed the same.
#[derive(Default)]
pub struct Stalls {
    last_check: Option<Timestamp>,
    progress: BTreeMap<String, Progress>,
}

impl Stalls {
    /// Takes the busy workers with their transcripts, and returns the names
    /// of those that just stalled: busy with the same transcript for
    /// `THRESHOLD`. A worker is returned once per stall, and again only after
    /// its transcript changes and stays the same for `THRESHOLD` again. A
    /// worker that stops being busy, or whose transcript can't be found,
    /// starts again from scratch.
    pub fn update(&mut self, busy: Vec<(String, Option<Mark>)>, now: Timestamp) -> Vec<String> {
        if self
            .last_check
            .is_some_and(|last| now.duration_since(last) > MAX_GAP)
        {
            self.progress.clear();
        }
        self.last_check = Some(now);
        self.progress
            .retain(|name, _| busy.iter().any(|(busy, _)| busy == name));
        let mut stalled = Vec::new();
        for (name, mark) in busy {
            let Some(mark) = mark else {
                self.progress.remove(&name);
                continue;
            };
            match self.progress.get_mut(&name) {
                Some(progress) if progress.mark == mark => {
                    if !progress.reported && now.duration_since(progress.since) >= THRESHOLD {
                        progress.reported = true;
                        stalled.push(name);
                    }
                }
                _ => {
                    self.progress.insert(
                        name,
                        Progress {
                            mark,
                            since: now,
                            reported: false,
                        },
                    );
                }
            }
        }
        stalled
    }
}

/// The event text for a stalled worker.
pub fn text(name: &str) -> String {
    format!(
        "{name} has been busy for {} minutes without writing to its transcript: check whether it's stuck, such as on a command that never returns",
        THRESHOLD.as_secs() / 60
    )
}

/// One check: finds each busy worker's transcript, and records a `worker`
/// event for each one that just stalled. Returns the event texts.
pub fn check(store: &Store, stalls: &mut Stalls, now: Timestamp) -> Result<Vec<String>, Failure> {
    let state = store.read()?;
    let records = match sessions::records_dir() {
        Some(dir) => sessions::read_records(&dir)?,
        None => Vec::new(),
    };
    let projects = transcript::projects_dir();
    let now_ms = now.as_millisecond();
    let busy = state
        .workers
        .iter()
        .filter(|(name, _)| state.observed.get(*name) == Some(&Observed::Busy))
        .map(|(name, worker)| {
            let mark = records
                .iter()
                .find(|record| {
                    record.name.as_deref() == Some(&worker.session_name)
                        && sessions::process(record.pid)
                            .ok()
                            .flatten()
                            .is_some_and(|process| {
                                sessions::is_alive(record, Some(&process), now_ms)
                            })
                })
                .and_then(|record| {
                    transcript::find(projects.as_deref()?, &worker.worktree, &record.session_id)
                })
                .and_then(|path| mark(&path));
            (name.clone(), mark)
        })
        .collect();
    let texts: Vec<String> = stalls
        .update(busy, now)
        .iter()
        .map(|name| text(name))
        .collect();
    for text in &texts {
        store.record("worker", text)?;
    }
    Ok(texts)
}

fn mark(path: &Path) -> Option<Mark> {
    let len = fs::metadata(path).ok()?.len();
    Some((path.to_owned(), len))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(minutes: i64) -> Timestamp {
        Timestamp::UNIX_EPOCH + SignedDuration::from_secs(minutes * 60)
    }

    fn busy(len: u64) -> Vec<(String, Option<Mark>)> {
        vec![("issue-1".into(), Some((PathBuf::from("t.jsonl"), len)))]
    }

    /// Checks once a minute from `from` to `to`, inclusive, with the same
    /// transcript length, and returns every stall reported.
    fn run(stalls: &mut Stalls, len: u64, from: i64, to: i64) -> Vec<(i64, String)> {
        (from..=to)
            .flat_map(|minute| {
                stalls
                    .update(busy(len), at(minute))
                    .into_iter()
                    .map(move |name| (minute, name))
            })
            .collect()
    }

    #[test]
    fn a_growing_transcript_never_stalls() {
        let mut stalls = Stalls::default();
        for minute in 0..60 {
            assert!(stalls.update(busy(minute as u64), at(minute)).is_empty());
        }
    }

    #[test]
    fn reports_once_after_the_threshold() {
        let mut stalls = Stalls::default();
        assert_eq!(
            run(&mut stalls, 100, 0, 60),
            vec![(15, "issue-1".to_owned())]
        );
    }

    #[test]
    fn reports_again_only_after_progress_and_a_new_stall() {
        let mut stalls = Stalls::default();
        assert_eq!(run(&mut stalls, 100, 0, 20).len(), 1);
        // Progress at minute 21, then the same length until minute 50.
        assert_eq!(
            run(&mut stalls, 200, 21, 50),
            vec![(36, "issue-1".to_owned())]
        );
    }

    #[test]
    fn a_worker_that_stops_being_busy_starts_again() {
        let mut stalls = Stalls::default();
        run(&mut stalls, 100, 0, 10);
        assert!(stalls.update(vec![], at(11)).is_empty());
        assert_eq!(
            run(&mut stalls, 100, 12, 40),
            vec![(27, "issue-1".to_owned())]
        );
    }

    #[test]
    fn a_missing_transcript_never_stalls() {
        let mut stalls = Stalls::default();
        for minute in 0..60 {
            assert!(
                stalls
                    .update(vec![("issue-1".into(), None)], at(minute))
                    .is_empty()
            );
        }
    }

    #[test]
    fn a_new_transcript_counts_as_progress() {
        let mut stalls = Stalls::default();
        run(&mut stalls, 100, 0, 10);
        // The same length in a new transcript from minute 11.
        let new = vec![("issue-1".into(), Some((PathBuf::from("u.jsonl"), 100)))];
        let stalled: Vec<i64> = (11..=40)
            .filter(|minute| !stalls.update(new.clone(), at(*minute)).is_empty())
            .collect();
        assert_eq!(stalled, vec![26]);
    }

    #[test]
    fn a_long_gap_between_checks_starts_every_clock_again() {
        let mut stalls = Stalls::default();
        run(&mut stalls, 100, 0, 10);
        // The machine slept from minute 10 to minute 40.
        assert_eq!(
            run(&mut stalls, 100, 40, 60),
            vec![(55, "issue-1".to_owned())]
        );
    }

    #[test]
    fn the_text_names_the_worker_and_suggests_a_check() {
        assert_eq!(
            text("issue-1"),
            "issue-1 has been busy for 15 minutes without writing to its transcript: check whether it's stuck, such as on a command that never returns"
        );
    }
}
