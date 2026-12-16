//! `orchestral spawn`: starts a worker in its own worktree, with its own
//! settings and prompt.

use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde::Serialize;
use serde_json::json;

use crate::git::git;
use crate::github::gh_json;
use crate::outcome::Failure;
use crate::policy::{Policy, PreviewStart, Settings};
use crate::state::{State, Store, Worker};
use crate::{gate, limits, sessions};

/// Claude Code renames a session whose name is taken, and names longer than
/// this get cut, so session names stay within it.
const MAX_SESSION_NAME: usize = 32;

/// Where worker worktrees live, relative to the main checkout.
const WORKTREES: &str = ".claude/worktrees";

/// Where a worker writes its design proposal's files, inside its worktree so
/// it can publish them (ADR-0002), and kept out of git.
const PROPOSALS: &str = ".proposals";

const PLUGIN: &str = "orchestral";

/// The main checkout's list of ignored files a new worktree should get, in
/// Claude Code's format.
const WORKTREE_INCLUDE: &str = ".worktreeinclude";

pub struct Request {
    pub name: String,
    pub issue: u64,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// What the worker is asked to do first.
    pub prompt: String,
    /// For a reviewer, the PR it reviews.
    pub review_of: Option<u64>,
    /// The worker starts on its issue's design proposal.
    pub proposal: bool,
    /// For a worker taking over an open PR, that PR.
    pub takes_over: Option<u64>,
}

#[derive(Debug, Serialize)]
pub struct Spawned {
    pub name: String,
    pub session_name: String,
    pub job_id: String,
    pub worktree: PathBuf,
}

impl fmt::Display for Spawned {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(
            f,
            "Started {} as {} (job {}) in {}",
            self.name,
            self.session_name,
            self.job_id,
            self.worktree.display()
        )
    }
}

pub fn spawn(cwd: &Path, request: Request) -> Result<Spawned, Failure> {
    let store = Store::for_repo(cwd)?;
    let main = main_checkout(store.dir())?;
    let policy = Policy::load(cwd)?;
    let slug = repo_slug(&main);
    let name = &request.name;
    let session_name = format!("{slug}-{name}");
    check_name(name, &session_name)?;
    refuse_live_duplicate(&session_name)?;
    let state = store.read()?;
    if state.workers.contains_key(name) {
        return Err(Failure::Refused {
            reason: format!("a worker named {name} already exists"),
            fix: "choose another name".into(),
        });
    }
    check_one_reviewer(&state, request.review_of)?;
    // A worker taking over a PR works on its branch, and Orchestral finds the
    // PR's worker by it.
    let branch = match request.takes_over {
        Some(pr) => {
            let branch = open_pr_branch(&main, pr)?;
            check_no_author(&state, pr, &branch)?;
            branch
        }
        None => name.clone(),
    };
    gate::check_capacity(&state, &policy.settings)?;
    // With the budget off, usage isn't read, so a failure to read it can't
    // hold up a spawn.
    if policy.settings.fleet_token_budget.limit().is_some() {
        let agents = match state.run_started_at {
            Some(_) => sessions::agents(Path::new("claude"))?,
            None => Vec::new(),
        };
        let used = gate::fleet_usage(&state, &main, &agents)?;
        gate::check_budget(&used, &policy.settings)?;
    }
    let limits = limits::read();
    if let Some(reason) = &limits.reason {
        eprintln!("warning: plan limits are unavailable, so they weren't checked: {reason}");
    }
    gate::check_wound_down(&state, &limits)?;
    gate::check_plan_limits(&limits, &policy.settings)?;

    let worktree = main.join(WORKTREES).join(name);
    git(&main, &["fetch", "--quiet", "origin", "main"])?;
    if request.takes_over.is_some() {
        let remote = format!("origin/{branch}");
        git(
            &main,
            &[
                "fetch",
                "--quiet",
                "origin",
                &format!("+refs/heads/{branch}:refs/remotes/{remote}"),
            ],
        )?;
        // Tracking the PR's branch, so a plain `git push` updates the PR.
        git(
            &main,
            &[
                "worktree",
                "add",
                "--quiet",
                "--track",
                "-b",
                &branch,
                path_str(&worktree)?,
                &remote,
            ],
        )?;
    } else {
        git(
            &main,
            &[
                "worktree",
                "add",
                "--quiet",
                "--no-track",
                "-b",
                name,
                path_str(&worktree)?,
                "origin/main",
            ],
        )?;
    }
    let model = request
        .model
        .clone()
        .unwrap_or_else(|| policy.settings.default_model.clone());
    let effort = request
        .effort
        .clone()
        .unwrap_or_else(|| policy.settings.default_effort.clone());
    let launch = Launch {
        store: &store,
        main: &main,
        worktree: &worktree,
        branch: &branch,
        session_name: &session_name,
        model: &model,
        effort: &effort,
        settings: &policy.settings,
    };
    let job_id = match launch.run(&request) {
        Ok(id) => id,
        Err(Launched::No(failure)) => {
            // Nothing ran, so undo the worker and its empty worktree to let
            // the same name be retried. The launch failure is what matters,
            // so a failed undo doesn't replace it.
            let _ = store.update(|state| {
                state.workers.remove(name);
                state.proposals.remove(name);
            });
            let _ = git(
                &main,
                &["worktree", "remove", "--force", path_str(&worktree)?],
            );
            let _ = git(&main, &["branch", "-D", &branch]);
            return Err(failure);
        }
        Err(Launched::Maybe(failure)) => return Err(failure),
    };
    let event = match request.takes_over {
        Some(pr) => format!("{name} took over PR #{pr} on issue #{}", request.issue),
        None => format!("{name} started on issue #{}", request.issue),
    };
    store.record("worker", &event)?;

    Ok(Spawned {
        name: name.clone(),
        session_name,
        job_id,
        worktree,
    })
}

/// Refuses a second reviewer for the same PR.
fn check_one_reviewer(state: &State, review_of: Option<u64>) -> Result<(), Failure> {
    if let Some(pr) = review_of
        && let Some((other, _)) = state
            .workers
            .iter()
            .find(|(_, worker)| worker.review_of == Some(pr))
    {
        return Err(Failure::Refused {
            reason: format!("PR #{pr} already has a reviewer, {other}"),
            fix: format!("wait for {other}'s verdict, or clean it up first"),
        });
    }
    Ok(())
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct PrView {
    state: String,
    head_ref_name: String,
    is_cross_repository: bool,
}

/// The head branch of PR `pr`, which must be open and from this repository
/// for a worker to take it over.
fn open_pr_branch(main: &Path, pr: u64) -> Result<String, Failure> {
    let view: PrView = gh_json(
        Path::new("gh"),
        main,
        &[
            "pr",
            "view",
            &pr.to_string(),
            "--json",
            "state,headRefName,isCrossRepository",
        ],
    )?;
    if view.state != "OPEN" {
        return Err(Failure::Refused {
            reason: format!("PR #{pr} is {}", view.state.to_lowercase()),
            fix: "only an open PR can be taken over".into(),
        });
    }
    if view.is_cross_repository {
        return Err(Failure::Refused {
            reason: format!("PR #{pr} is from a fork"),
            fix: "only a PR from a branch in this repository can be taken over".into(),
        });
    }
    Ok(view.head_ref_name)
}

/// Refuses to take over PR `pr` while another worker is on its branch.
fn check_no_author(state: &State, pr: u64, branch: &str) -> Result<(), Failure> {
    if let Some((other, _)) = state
        .workers
        .iter()
        .find(|(_, worker)| worker.branch == branch && worker.review_of.is_none())
    {
        return Err(Failure::Refused {
            reason: format!("PR #{pr} already has a worker, {other}"),
            fix: format!("clean up {other} first"),
        });
    }
    Ok(())
}

/// Whether a failed launch may have left a session running.
enum Launched {
    No(Failure),
    Maybe(Failure),
}

/// Everything from the new worktree to a running session.
struct Launch<'a> {
    store: &'a Store,
    main: &'a Path,
    worktree: &'a Path,
    branch: &'a str,
    session_name: &'a str,
    model: &'a str,
    effort: &'a str,
    settings: &'a Settings,
}

impl Launch<'_> {
    fn run(&self, request: &Request) -> Result<String, Launched> {
        let name = &request.name;
        let prepare = || -> Result<(PathBuf, PathBuf), Failure> {
            exclude_worktrees(self.store.dir())?;
            copy_included(self.main, self.worktree)?;
            let dir = self.store.dir().join("workers").join(name);
            fs::create_dir_all(&dir).map_err(|err| io_error(&dir, err))?;
            let settings = dir.join("settings.json");
            let prompt = dir.join("prompt.md");
            let exe = std::env::current_exe()
                .map_err(|err| Failure::Error(format!("can't find this binary: {err}")))?;
            write(
                &settings,
                &settings_json(
                    name,
                    self.main,
                    &allow_rules(request, self.branch, &exe),
                    &plugin_ids()?,
                    &crate::policy::config_dir()?,
                )?,
            )?;
            let text = match request.review_of {
                Some(pr) => reviewer_prompt(
                    name,
                    request.issue,
                    pr,
                    self.settings.review_command.as_deref(),
                    &exe,
                ),
                None => worker_prompt(
                    name,
                    request.issue,
                    self.branch,
                    request.takes_over,
                    request.proposal,
                    self.settings,
                    &exe,
                ),
            };
            write(&prompt, &text)?;
            // Recorded before launching, so a crash leaves a visible entry.
            // Pause, the cap and the PR's reviewer are checked again under
            // the lock, so two spawns at once can't both take the last place.
            let now = jiff::Timestamp::now().to_string();
            self.store.update(|state| {
                gate::check_capacity(state, self.settings)?;
                check_one_reviewer(state, request.review_of)?;
                if let Some(pr) = request.takes_over {
                    check_no_author(state, pr, self.branch)?;
                    // A fresh worker gets the PR's review rounds over again.
                    if let Some(review) = state.reviews.get_mut(&pr) {
                        review.failed.clear();
                    }
                }
                state.workers.insert(
                    name.clone(),
                    Worker {
                        session_name: self.session_name.into(),
                        issue: request.issue,
                        model: self.model.into(),
                        effort: self.effort.into(),
                        worktree: self.worktree.into(),
                        branch: self.branch.into(),
                        job_id: None,
                        review_of: request.review_of,
                        created_at: now.clone(),
                    },
                );
                if request.proposal {
                    state.proposals.insert(name.clone(), now);
                }
                Ok(())
            })??;
            Ok((settings, prompt))
        };
        let (settings, prompt) = prepare().map_err(Launched::No)?;

        let output = Command::new("claude")
            .args([
                "--bg",
                "--name",
                self.session_name,
                "--remote-control",
                self.session_name,
            ])
            .arg("--settings")
            .arg(&settings)
            .arg("--append-system-prompt-file")
            .arg(&prompt)
            .args([
                "--permission-mode",
                "auto",
                "--model",
                self.model,
                "--effort",
                self.effort,
            ])
            .arg("--")
            .arg(&request.prompt)
            .current_dir(self.worktree)
            .output()
            .map_err(|err| Launched::No(Failure::Error(format!("can't run claude: {err}"))))?;
        let job_id = launched_job_id(&output, self.session_name, self.main)?;
        self.store
            .update(|state| {
                if let Some(worker) = state.workers.get_mut(name) {
                    worker.job_id = Some(job_id.clone());
                }
            })
            .map_err(Launched::Maybe)?;
        Ok(job_id)
    }
}

/// The job id `claude --bg` printed. Claude Code trusts a worktree when it
/// trusts the main checkout, so an untrusted workspace is fixed there.
fn launched_job_id(output: &Output, session_name: &str, main: &Path) -> Result<String, Launched> {
    let printed = String::from_utf8_lossy(&output.stdout);
    let errors = String::from_utf8_lossy(&output.stderr);
    if let (true, Some(id)) = (output.status.success(), parse_job_id(&printed)) {
        return Ok(id);
    }
    if printed.contains("Workspace not trusted") || errors.contains("Workspace not trusted") {
        return Err(Launched::No(Failure::Refused {
            reason: format!("Claude Code doesn't trust {}", main.display()),
            fix: format!(
                "run `claude` in {} once and accept the trust prompt",
                main.display()
            ),
        }));
    }
    let failure = Failure::Error(format!(
        "claude --bg didn't start {session_name}: {}{}",
        printed.trim_end(),
        errors.trim_end()
    ));
    // Exiting 0 means a session may be running, so nothing is undone.
    if output.status.success() {
        Err(Launched::Maybe(failure))
    } else {
        Err(Launched::No(failure))
    }
}

/// Names become a branch, a directory and part of the session name, so they
/// stay to lowercase letters, digits and dashes.
fn check_name(name: &str, session_name: &str) -> Result<(), Failure> {
    let valid = !name.is_empty()
        && !name.starts_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    // `resolve` reads this name as the orchestrator.
    if !valid || name == crate::claim::ORCHESTRATOR {
        return Err(Failure::Error(format!(
            "{name} isn't a valid worker name: use lowercase letters, digits and dashes"
        )));
    }
    if session_name.chars().count() > MAX_SESSION_NAME {
        return Err(Failure::Refused {
            reason: format!(
                "the session name {session_name} is longer than {MAX_SESSION_NAME} characters"
            ),
            fix: format!(
                "use a name of at most {} characters",
                MAX_SESSION_NAME.saturating_sub(session_name.chars().count() - name.len())
            ),
        });
    }
    Ok(())
}

fn refuse_live_duplicate(session_name: &str) -> Result<(), Failure> {
    let Some(dir) = sessions::records_dir() else {
        return Ok(());
    };
    let now_ms = jiff::Timestamp::now().as_millisecond();
    for record in sessions::read_records(&dir)? {
        if record.name.as_deref() != Some(session_name) {
            continue;
        }
        let process = sessions::process(record.pid)?;
        if sessions::is_alive(&record, process.as_ref(), now_ms) {
            return Err(Failure::Refused {
                reason: format!("a live session is already named {session_name}"),
                fix: "choose another name, or stop that session".into(),
            });
        }
    }
    Ok(())
}

/// The main checkout: the parent of the git common directory that holds the
/// store.
pub(crate) fn main_checkout(store: &Path) -> Result<PathBuf, Failure> {
    let common = store.parent().unwrap_or(store);
    let main = common.parent().unwrap_or(common);
    main.canonicalize().map_err(|err| io_error(main, err))
}

/// The main checkout's directory name.
pub(crate) fn repo_slug(main: &Path) -> String {
    main.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "repo".into())
}

/// Adds `.claude/worktrees/`, and the proposal files workers write in their
/// worktrees, to `.git/info/exclude` once each.
fn exclude_worktrees(store: &Path) -> Result<(), Failure> {
    let info = store.parent().unwrap_or(store).join("info");
    fs::create_dir_all(&info).map_err(|err| io_error(&info, err))?;
    let exclude = info.join("exclude");
    let mut text = match fs::read_to_string(&exclude) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => return Err(io_error(&exclude, err)),
    };
    let missing: Vec<String> = [format!("/{WORKTREES}/"), format!("/{PROPOSALS}/")]
        .into_iter()
        .filter(|line| !text.lines().any(|existing| existing == line))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    for line in missing {
        text.push_str(&line);
        text.push('\n');
    }
    write(&exclude, &text)
}

/// Copies the main checkout's files that its `.worktreeinclude` names into
/// the new worktree, so a worker has the ignored files a session in the main
/// checkout has, such as `.env` or excluded `.claude/` files. Git matches the
/// patterns as it does `.gitignore`'s, and only untracked files it also
/// ignores are copied. A file the worktree already has is never overwritten.
fn copy_included(main: &Path, worktree: &Path) -> Result<(), Failure> {
    if !main.join(WORKTREE_INCLUDE).is_file() {
        return Ok(());
    }
    let listed = git(
        main,
        &[
            "ls-files",
            "-z",
            "--others",
            "--ignored",
            &format!("--exclude-from={WORKTREE_INCLUDE}"),
        ],
    )?;
    // Other workers' worktrees are nested repositories, listed with a
    // trailing slash, and never copied.
    let candidates: Vec<&str> = listed
        .split_terminator('\0')
        .filter(|path| !path.ends_with('/') && !path.starts_with(&format!("{WORKTREES}/")))
        .collect();
    for path in ignored(main, &candidates)? {
        let from = main.join(&path);
        let to = worktree.join(&path);
        if to.symlink_metadata().is_ok() {
            continue;
        }
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent).map_err(|err| io_error(parent, err))?;
        }
        let meta = from
            .symlink_metadata()
            .map_err(|err| io_error(&from, err))?;
        if meta.file_type().is_symlink() {
            let target = fs::read_link(&from).map_err(|err| io_error(&from, err))?;
            std::os::unix::fs::symlink(target, &to).map_err(|err| io_error(&to, err))?;
        } else {
            fs::copy(&from, &to).map_err(|err| io_error(&to, err))?;
        }
    }
    Ok(())
}

/// Which of `paths` git ignores in `main`.
fn ignored(main: &Path, paths: &[&str]) -> Result<Vec<String>, Failure> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let mut child = Command::new("git")
        .args(["check-ignore", "-z", "--stdin"])
        .current_dir(main)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| Failure::Error(format!("can't run git: {err}")))?;
    let input: Vec<u8> = paths
        .iter()
        .flat_map(|path| path.bytes().chain([0]))
        .collect();
    let mut stdin = child.stdin.take().expect("stdin is piped");
    // Written from a thread, so a long answer can't block the input.
    let writer = std::thread::spawn(move || stdin.write_all(&input));
    let output = child
        .wait_with_output()
        .map_err(|err| Failure::Error(format!("can't run git: {err}")))?;
    let _ = writer.join();
    // Exit 1 means none of them is ignored.
    if !matches!(output.status.code(), Some(0 | 1)) {
        return Err(Failure::Error(format!(
            "git check-ignore: {}",
            String::from_utf8_lossy(&output.stderr).trim_end()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .split_terminator('\0')
        .map(str::to_owned)
        .collect())
}

/// The worker's settings. Hooks use the binary's absolute path and `PATH` is
/// set, since a background session doesn't inherit the launching shell's.
fn settings_json(
    name: &str,
    main: &Path,
    allow: &[String],
    plugin_ids: &[String],
    config: &Path,
) -> Result<String, Failure> {
    let exe = std::env::current_exe()
        .map_err(|err| Failure::Error(format!("can't find this binary: {err}")))?;
    let enabled_plugins: serde_json::Map<String, serde_json::Value> = plugin_ids
        .iter()
        .map(|id| (id.clone(), json!(false)))
        .collect();
    let mut env = json!({
        "ORCHESTRAL_WORKER": name,
        "ORCHESTRAL_REPO": main.display().to_string(),
        "PATH": std::env::var("PATH").unwrap_or_default(),
    });
    // So the worker's own orchestral calls read the same policy.
    if let Some(dir) =
        std::env::var_os("XDG_CONFIG_HOME").filter(|dir| Path::new(dir).is_absolute())
    {
        env["XDG_CONFIG_HOME"] = json!(dir.to_string_lossy());
    }
    let settings = json!({
        "crossSessionInbound": "accept",
        "isolatePeerMachines": true,
        "worktree": {"bgIsolation": "none"},
        "env": env,
        // A worker can't change its own limits by accident (ADR-0013). `//`
        // makes the path absolute, and Edit covers Write and shell redirects.
        "permissions": {
            "allow": allow,
            "deny": [format!("Edit(/{}/**)", config.display())],
        },
        "hooks": {"PreToolUse": [{
            "matcher": "Bash",
            "hooks": [{"type": "command", "command": format!("{} hook worker-guard", shell_quote(&exe.display().to_string()))}],
        }]},
        // The plugin's monitor would make a worker look busy (ADR-0001).
        "enabledPlugins": enabled_plugins,
    });
    Ok(serde_json::to_string_pretty(&settings).expect("settings always serialize"))
}

/// The commands a worker runs that auto mode would deny: ones its
/// orchestrator asks for later in the run, since auto mode only counts the
/// first message as the owner's request, and recording its own review's
/// verdict, which it treats as self-approval (ADR-0011). Narrow allow rules
/// skip its classifier (ADR-0010). Each is the exact form the worker needs;
/// anything else still goes through auto mode, and the worker guard and
/// pre-push hook still apply.
fn allow_rules(request: &Request, branch: &str, orchestral: &Path) -> Vec<String> {
    // The prompt gives the binary's path quoted, so the rule matches it so.
    let orchestral = shell_quote(&orchestral.display().to_string());
    let rules = match request.review_of {
        Some(pr) => vec![
            format!("gh pr comment {pr} *"),
            format!("{orchestral} review {pr} *"),
        ],
        None => {
            let issue = request.issue;
            vec![
                "git commit *".into(),
                "git push".into(),
                format!("git push origin {branch}"),
                format!("git push -u origin {branch}"),
                "git push origin HEAD".into(),
                "git push -u origin HEAD".into(),
                "git push --force-with-lease".into(),
                format!("git push --force-with-lease origin {branch}"),
                "gh pr create *".into(),
                "gh pr ready".into(),
                "gh pr ready *".into(),
                "gh pr comment *".into(),
                "gh pr edit * --body-file *".into(),
                format!("gh issue comment {issue} *"),
                format!("gh issue edit {issue} --add-label needs-discussion"),
                format!("{orchestral} review *"),
                format!("{orchestral} try --check"),
                format!("{orchestral} policy"),
            ]
        }
    };
    rules
        .into_iter()
        .map(|rule| format!("Bash({rule})"))
        .collect()
}

/// Every installed ID of the Orchestral plugin, such as
/// `orchestral@<marketplace>`.
fn plugin_ids() -> Result<Vec<String>, Failure> {
    let output = Command::new("claude")
        .args(["plugin", "list", "--json"])
        .output()
        .map_err(|err| Failure::Error(format!("can't run claude: {err}")))?;
    if !output.status.success() {
        return Err(Failure::Error(format!(
            "claude plugin list failed: {}",
            String::from_utf8_lossy(&output.stderr).trim_end()
        )));
    }
    let plugins: Vec<serde_json::Value> =
        serde_json::from_slice(&output.stdout).map_err(|err| {
            Failure::Error(format!(
                "unexpected `claude plugin list --json` output: {err}"
            ))
        })?;
    Ok(plugins
        .iter()
        .filter_map(|plugin| plugin["id"].as_str())
        .filter(|id| id.split('@').next() == Some(PLUGIN))
        .map(str::to_owned)
        .collect())
}

/// What a review checks when neither the policy's `review_command` nor the
/// project's own instructions say.
const DEFAULT_REVIEW: &str =
    "Check that the PR meets the issue's acceptance criteria and keeps to its non-goals.";

/// Asked of every review the worker briefs itself.
const REALISTIC: &str = "Flag realistic failures in normal use, not speculative hardening.";

/// What the worker tells its review subagent to check: the policy's
/// `review_command` when set, over the project's instructions, or else the
/// project's instructions, falling back to `DEFAULT_REVIEW`. The prompt
/// names only the source that applies, so the worker never has to choose.
fn worker_review(review_command: Option<&str>) -> String {
    match review_command {
        Some(command) => format!(
            "\"{command} {REALISTIC}\", which replaces what this project's instructions say a review checks."
        ),
        None => format!(
            "what this project's instructions say a PR review checks, at the lightest level they define if they would skip review, or without any, \"{DEFAULT_REVIEW} {REALISTIC}\""
        ),
    }
}

/// What a reviewer checks, in the same order as `worker_review`.
fn reviewer_review(review_command: Option<&str>) -> String {
    match review_command {
        Some(command) => command.to_owned(),
        None => format!(
            "Review the PR as this project's instructions say to review one. Without any: {DEFAULT_REVIEW}"
        ),
    }
}

/// The worker's prompt. `takes_over` is the PR a worker carries on, which
/// adds how to take it over. `proposal` marks a worker starting on a design
/// proposal, which adds how to make one. Screenshot steps appear only when
/// the policy has a `preview`, since without one there's nothing to show,
/// and point at the host's URL when it serves the previews.
fn worker_prompt(
    name: &str,
    issue: u64,
    branch: &str,
    takes_over: Option<u64>,
    proposal: bool,
    settings: &Settings,
    orchestral: &Path,
) -> String {
    let screenshots = match settings.preview.as_ref().map(|preview| &preview.start) {
        Some(PreviewStart::Run(_)) => include_str!("prompts/screenshots.md").trim_end().to_owned(),
        // The worker knows its branch now but not its PR's number, which it
        // fills in itself once the PR is open.
        Some(PreviewStart::Url(url)) => {
            let pr_note = if url.contains("{pr}") {
                ", with `{pr}` as its number,"
            } else {
                ""
            };
            include_str!("prompts/screenshots-url.md")
                .trim_end()
                .replace("{{url}}", &url.replace("{branch}", branch))
                .replace("{{pr_note}}", pr_note)
        }
        None => String::new(),
    };
    // A worker runs with the plugin turned off, so it calls this binary by
    // its path (ADR-0001).
    let mut prompt = include_str!("prompts/worker.md")
        .replace("{{name}}", name)
        .replace("{{branch}}", branch)
        .replace("{{screenshots}}", &screenshots)
        .replace(
            "{{review}}",
            &worker_review(settings.review_command.as_deref()),
        )
        .replace("{{issue}}", &issue.to_string())
        .replace(
            "{{orchestral}}",
            &shell_quote(&orchestral.display().to_string()),
        );
    if let Some(pr) = takes_over {
        prompt.push_str(
            &include_str!("prompts/takeover.md")
                .replace("{{pr}}", &pr.to_string())
                .replace("{{branch}}", branch),
        );
    }
    if proposal {
        prompt.push_str(
            &include_str!("prompts/proposal.md")
                .replace("{{design_variants}}", &settings.design_variants.to_string())
                .replace("{{proposals}}", PROPOSALS),
        );
    }
    prompt
}

fn reviewer_prompt(
    name: &str,
    issue: u64,
    pr: u64,
    review_command: Option<&str>,
    orchestral: &Path,
) -> String {
    let review = reviewer_review(review_command);
    include_str!("prompts/reviewer.md")
        .replace("{{name}}", name)
        .replace("{{issue}}", &issue.to_string())
        .replace("{{pr}}", &pr.to_string())
        .replace("{{review}}", &review)
        .replace(
            "{{orchestral}}",
            &shell_quote(&orchestral.display().to_string()),
        )
}

/// The job id from `backgrounded · <id> · <name>`, after removing any ANSI
/// escape sequences.
pub(crate) fn parse_job_id(output: &str) -> Option<String> {
    strip_ansi(output).lines().find_map(|line| {
        let mut parts = line.trim().strip_prefix("backgrounded")?.split('·');
        parts.next()?;
        // A session without a name has a note after its id instead.
        let id = parts.next()?.split_whitespace().next().unwrap_or_default();
        (!id.is_empty()).then(|| id.to_owned())
    })
}

/// Removes `ESC [ ... <letter>` sequences.
fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.next() == Some('[') {
                for c in chars.by_ref() {
                    if c.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Single-quotes `text` for a shell command line.
fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

fn path_str(path: &Path) -> Result<&str, Failure> {
    path.to_str()
        .ok_or_else(|| Failure::Error(format!("{} isn't valid UTF-8", path.display())))
}

fn write(path: &Path, text: &str) -> Result<(), Failure> {
    fs::write(path, text).map_err(|err| io_error(path, err))
}

fn io_error(path: &Path, err: std::io::Error) -> Failure {
    Failure::Error(format!("{}: {err}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_job_id_with_and_without_ansi() {
        let plain = "backgrounded · 558b988a · app-issue-12\n  claude agents   list sessions\n";
        let colored =
            "\u{1b}[2mbackgrounded\u{1b}[0m · \u{1b}[1m558b988a\u{1b}[0m · app-issue-12\n";

        assert_eq!(parse_job_id(plain).as_deref(), Some("558b988a"));
        assert_eq!(parse_job_id(colored).as_deref(), Some("558b988a"));
        assert_eq!(
            parse_job_id("backgrounded · 20c5e5d0 (idle — send a prompt to start)\n").as_deref(),
            Some("20c5e5d0")
        );
        assert_eq!(parse_job_id("Error: not trusted\n"), None);
    }

    #[test]
    fn names_are_lowercase_letters_digits_and_dashes() {
        assert!(check_name("issue-12", "app-issue-12").is_ok());
        for bad in ["", "-x", "Issue-12", "issue_12", "a/b", "orchestrator"] {
            assert!(
                matches!(check_name(bad, "app-x"), Err(Failure::Error(_))),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_session_name_over_32_characters_is_refused() {
        let name = "a-rather-long-worker-name";
        let session_name = format!("my-project-{name}");

        let Err(Failure::Refused { fix, .. }) = check_name(name, &session_name) else {
            panic!("expected a refusal");
        };
        assert_eq!(fix, "use a name of at most 21 characters");
    }

    #[test]
    fn quotes_paths_for_the_shell() {
        assert_eq!(shell_quote("/a b/it's"), r"'/a b/it'\''s'");
    }

    fn settings(frontmatter: &str) -> Settings {
        let text = format!("---\nfleet_token_budget: 1\n{frontmatter}---\n");
        Policy::parse(&text, false).unwrap().settings
    }

    fn prompt_with(settings: &Settings) -> String {
        worker_prompt(
            "issue-12",
            12,
            "issue-12",
            None,
            false,
            settings,
            Path::new("/opt/orchestral"),
        )
    }

    #[test]
    fn the_prompt_names_the_worker_and_its_issue() {
        let prompt = prompt_with(&settings(""));

        assert!(prompt.starts_with("You are worker issue-12 on issue #12."));
        assert!(prompt.contains("`'/opt/orchestral' resolve orchestrator`"));
        assert!(prompt.contains("Start every GitHub comment with <!-- orchestral -->."));
        assert!(prompt.contains("Never merge"));
        assert!(!prompt.contains("{{"));
    }

    #[test]
    fn the_prompt_asks_for_screenshots_only_with_a_preview() {
        let with = prompt_with(&settings("preview:\n  run: pnpm dev\n"));
        let without = prompt_with(&settings(""));

        assert!(with.contains(
            "what the owner should check. If the PR changes anything shown in the\n  preview,"
        ));
        assert!(with.contains("If you can't take screenshots, say so in it instead.\n- Once"));
        assert!(without.contains("what the owner should check.\n- Once the review"));
        assert!(!without.contains("screenshot"));
        assert!(!with.contains("{{") && !without.contains("{{"));
    }

    #[test]
    fn every_review_names_the_unmet_criteria_and_the_suggested_fix_even_with_a_review_command() {
        let settings = settings("review_command: Run /refine.\n");
        let worker = prompt_with(&settings).replace("\n  ", " ");
        let reviewer = reviewer_prompt(
            "review-40",
            12,
            40,
            settings.review_command.as_deref(),
            Path::new("/opt/orchestral"),
        );

        let ask = "Name each acceptance criterion the PR doesn't meet and the fix you suggest.";
        assert!(worker.contains("\"Run /refine. Flag realistic"));
        assert!(worker.contains(ask), "{worker}");
        assert!(reviewer.contains(ask), "{reviewer}");
        // A worker blocked after its rounds passes both on, for the owner.
        assert!(worker.contains(
            "stop and tell your orchestrator which findings still need a fix, including any unmet acceptance criteria, and the fix the reviewer suggested"
        ));
    }

    fn reviewer_with(review_command: Option<&str>) -> String {
        reviewer_prompt(
            "review-40",
            12,
            40,
            review_command,
            Path::new("/opt/orchestral"),
        )
    }

    #[test]
    fn without_a_review_command_the_project_decides_the_review_with_a_built_in_fallback() {
        let worker = prompt_with(&settings("")).replace("\n  ", " ");
        let reviewer = reviewer_with(None);

        assert!(worker.contains(
            "what to check: what this project's instructions say a PR review checks, at the lightest level they define if they would skip review, or without any, \"Check that the PR meets the issue's acceptance criteria and keeps to its non-goals. Flag realistic"
        ), "{worker}");
        assert!(worker.contains("Every PR gets at least one review"));
        assert!(!worker.contains("which replaces what"));
        assert!(reviewer.contains(
            "- Review the PR as this project's instructions say to review one. Without any: Check that the PR meets"
        ), "{reviewer}");
    }

    #[test]
    fn a_review_command_replaces_the_projects_review_instructions() {
        let worker = prompt_with(&settings("review_command: Run /refine.\n")).replace("\n  ", " ");
        let reviewer = reviewer_with(Some("Run /refine."));

        assert!(worker.contains(
            "what to check: \"Run /refine. Flag realistic failures in normal use, not speculative hardening.\", which replaces what this project's instructions say a review checks."
        ), "{worker}");
        assert!(!worker.contains("lightest level"));
        assert!(!worker.contains(DEFAULT_REVIEW));
        assert!(reviewer.contains("- Run /refine.\n"));
        assert!(!reviewer.contains("project's instructions"));
    }

    #[test]
    fn the_worker_fixes_only_what_needs_it_and_reviews_again_only_what_changed() {
        for review_command in ["", "review_command: Run /refine.\n"] {
            let worker = prompt_with(&settings(review_command)).replace("\n  ", " ");

            for rule in [
                "The project's instructions decide which findings need a fix. Without any, those are unmet acceptance criteria, crossed non-goals and defects that would fail in normal use.",
                "A finding that needs a fix fails the review, unless it's wrong. If you believe one is wrong and your orchestrator said the PR is routed to the owner, you may decline it by posting your evidence in a PR comment. On any other PR, decline it only if a fresh subagent examines your evidence and agrees it's wrong.",
                "After every review, add every finding you decline and any optional improvements to Findings as `[pending]`, and don't make the optional improvements in this PR. Then record the verdict",
                "covers only what changed since the last reviewed commit and whether that resolves the earlier findings. Give it that commit and those findings as well.",
                "on a PR your orchestrator said is routed to the owner: rerun the checks it affects, say in a PR comment what no reviewer has seen, and record the pass at the new head.",
                "A merge from `main` without conflicts that leaves the PR's own diff the same needs no re-review either",
                "This prompt decides when a PR is reviewed or re-reviewed, who may decline a finding, when to stop and who merges, even if the project's instructions differ.",
            ] {
                assert!(worker.contains(rule), "{rule}\n\n{worker}");
            }
        }
    }

    #[test]
    fn the_screenshot_steps_point_at_a_host_served_preview() {
        let prompt = prompt_with(&settings(
            "preview:\n  url: https://pr-{pr}.example.com/{branch}\n",
        ));

        assert!(prompt.contains(
            "at\n  `https://pr-{pr}.example.com/issue-12`, with `{pr}` as its number, once"
        ));
        assert!(prompt.contains("If you can't take screenshots, say so in it instead.\n- Once"));
        assert!(!prompt.contains("start the app"));
        assert!(!prompt.contains("Stop the app"));
        assert!(!prompt.contains("{{"));
    }

    #[test]
    fn a_preview_url_without_a_pr_number_needs_no_note() {
        let prompt = prompt_with(&settings("preview:\n  url: https://{branch}.example.com\n"));

        assert!(prompt.contains("`https://issue-12.example.com` once it has deployed"));
    }
}
