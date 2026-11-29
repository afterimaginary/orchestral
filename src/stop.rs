//! `orchestral stop` and `orchestral resume`: pausing a worker and picking it
//! up later, with its worktree and conversation intact.

use std::fmt;
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::observe::Observed;
use crate::outcome::Failure;
use crate::sessions::{self, Agent};
use crate::spawn::parse_job_id;
use crate::state::{Store, Worker};

/// `claude stop` returns before the session's process exits, and a resume
/// before then starts a copy, so stop waits up to this long.
const EXIT_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Serialize)]
pub struct Stopped {
    pub name: String,
    pub was_running: bool,
}

impl fmt::Display for Stopped {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        if self.was_running {
            write!(
                f,
                "Stopped {}. Its worktree and conversation are kept.",
                self.name
            )
        } else {
            write!(f, "{} was already stopped.", self.name)
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Resumed {
    pub name: String,
    pub job_id: String,
}

impl fmt::Display for Resumed {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(
            f,
            "Resumed {} (job {}). It's idle until it gets a message.",
            self.name, self.job_id
        )
    }
}

pub fn stop(cwd: &Path, name: &str) -> Result<Stopped, Failure> {
    let store = Store::for_repo(cwd)?;
    let (_, job_id, agent) = find(&store, name)?;
    let Some(pid) = agent.pid else {
        return Ok(Stopped {
            name: name.into(),
            was_running: false,
        });
    };
    // The supervisor leaves a stopping worker alone, so it doesn't report
    // the session going idle on its way out, or exiting, as a change.
    store.update(|state| state.observed.insert(name.into(), Observed::Stopping))?;
    let ended = end_session(&job_id, pid, name);
    // Exited even when the stop failed, so the supervisor watches the worker
    // again and reports a session that's still running.
    store.update(|state| {
        if state.workers.contains_key(name) {
            state.observed.insert(name.into(), Observed::Exited);
        }
    })?;
    ended?;
    store.record("worker", &format!("{name} stopped"))?;
    Ok(Stopped {
        name: name.into(),
        was_running: true,
    })
}

/// Runs `claude stop` and waits for the session's process to exit.
fn end_session(job_id: &str, pid: u32, name: &str) -> Result<(), Failure> {
    run_claude(&["stop", job_id])?;
    let deadline = Instant::now() + EXIT_TIMEOUT;
    while sessions::process(pid)?.is_some() {
        if Instant::now() >= deadline {
            return Err(Failure::Error(format!(
                "{name}'s session (pid {pid}) is still running after `claude stop`"
            )));
        }
        thread::sleep(Duration::from_millis(200));
    }
    Ok(())
}

pub fn resume(cwd: &Path, name: &str) -> Result<Resumed, Failure> {
    let store = Store::for_repo(cwd)?;
    let (worker, job_id, agent) = find(&store, name)?;
    if agent.pid.is_some() {
        return Err(Failure::Refused {
            reason: format!("{name} is still running"),
            fix: format!("send it a message, or run `orchestral stop {name}` first"),
        });
    }
    // A stop that was interrupted leaves the worker stopping, which the
    // supervisor skips, so watch the resumed session again.
    store.update(|state| {
        if state.observed.get(name) == Some(&Observed::Stopping) {
            state.observed.insert(name.into(), Observed::Exited);
        }
    })?;
    // Any other flag starts a copy under a new id, and a bare resume keeps
    // the options the worker was started with.
    let output = Command::new("claude")
        .args(["--bg", "--resume", &agent.session_id])
        .current_dir(&worker.worktree)
        .output()
        .map_err(|err| Failure::Error(format!("can't run claude: {err}")))?;
    let printed = String::from_utf8_lossy(&output.stdout);
    match parse_job_id(&printed) {
        Some(id) if output.status.success() && id == job_id => {}
        Some(copy) if output.status.success() => {
            // A copy would work in the worker's worktree unrecorded.
            run_claude(&["stop", &copy])?;
            return Err(Failure::Error(format!(
                "claude started a copy of {name}'s session as {copy}, which was stopped; try again once {name} has exited"
            )));
        }
        _ => {
            return Err(Failure::Error(format!(
                "claude --bg --resume didn't resume {name}: {}\n{}",
                printed.trim_end(),
                String::from_utf8_lossy(&output.stderr).trim_end()
            )));
        }
    }
    store.record("worker", &format!("{name} resumed"))?;
    Ok(Resumed {
        name: name.into(),
        job_id,
    })
}

/// The worker named `name`, its job id, and its session in `claude agents`.
/// Only background sessions are touched, so an interactive session is never
/// stopped or restarted.
fn find(store: &Store, name: &str) -> Result<(Worker, String, Agent), Failure> {
    let worker = store
        .read()?
        .workers
        .remove(name)
        .ok_or_else(|| Failure::Error(format!("there's no worker named {name}")))?;
    let Some(job_id) = worker.job_id.clone() else {
        return Err(Failure::Error(format!("{name} never started")));
    };
    let agent = sessions::agents(Path::new("claude"))?
        .into_iter()
        .find(|agent| agent.id.as_deref() == Some(job_id.as_str()))
        .ok_or_else(|| {
            Failure::Error(format!(
                "`claude agents` doesn't list {name}'s session {job_id}"
            ))
        })?;
    if agent.kind.as_deref() != Some("background") {
        return Err(Failure::Refused {
            reason: format!("{name}'s session isn't a background session"),
            fix: "manage it from where it runs".into(),
        });
    }
    Ok((worker, job_id, agent))
}

fn run_claude(args: &[&str]) -> Result<(), Failure> {
    let output = Command::new("claude")
        .args(args)
        .output()
        .map_err(|err| Failure::Error(format!("can't run claude: {err}")))?;
    if !output.status.success() {
        return Err(Failure::Error(format!(
            "claude {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim_end()
        )));
    }
    Ok(())
}
