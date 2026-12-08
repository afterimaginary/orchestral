//! `orchestral init` and `orchestral doctor`, with stub tools and a local
//! origin.

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, SystemTime};

use common::Stubs;
use serde_json::{Value, json};
use tempfile::TempDir;

const VERSION: &str = "2.1.327 (Claude Code)\n";

fn git(dir: &Path, args: &[&str]) -> Output {
    let output = Command::new("git")
        .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
        .args(args)
        .current_dir(dir)
        .env_remove("ORCHESTRAL_WORKER")
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    output
}

struct Repo {
    dir: TempDir,
    main: PathBuf,
    stubs: Stubs,
}

impl Repo {
    /// A clone of a bare origin, trusted by Claude Code, with every tool
    /// working.
    fn new() -> Self {
        Repo::with(VERSION, true, true)
    }

    /// Claude Code at `version`, both tools logged in or not, and portless
    /// and Tailscale present or missing.
    fn with(version: &str, logged_in: bool, preview_tools: bool) -> Self {
        let repo = Repo::bare();
        let stubs = &repo.stubs;
        stubs.respond("claude", &["--version"], version, 0);
        if logged_in {
            stubs.respond("claude", &["auth", "status"], r#"{"loggedIn": true}"#, 0);
            stubs.respond("gh", &["auth", "status"], "", 0);
        } else {
            stubs.respond("claude", &["auth", "status"], r#"{"loggedIn": false}"#, 1);
            stubs.respond("gh", &["auth", "status"], "", 1);
        }
        if preview_tools {
            stubs.respond("portless", &["--version"], "0.15.6\n", 0);
            stubs.respond(
                "tailscale",
                &["status", "--json"],
                r#"{"BackendState": "Running"}"#,
                0,
            );
        }
        repo
    }

    /// A trusted repository whose stub tools have no replies, so each one
    /// fails as if it were missing.
    fn bare() -> Self {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        git(&root, &["init", "-q", "--bare", "-b", "main", "origin.git"]);
        git(&root, &["clone", "-q", "origin.git", "app"]);
        let main = root.join("app");
        git(&main, &["commit", "-q", "--allow-empty", "-m", "start"]);
        fs::create_dir(root.join("config")).unwrap();
        let repo = Repo {
            dir,
            main,
            stubs: Stubs::new(),
        };
        repo.trust(true);
        repo
    }

    fn trust(&self, trusted: bool) {
        let config = json!({"projects": {
            self.main.display().to_string(): {"hasTrustDialogAccepted": trusted}
        }});
        fs::write(self.config().join(".claude.json"), config.to_string()).unwrap();
    }

    fn config(&self) -> PathBuf {
        self.dir.path().canonicalize().unwrap().join("config")
    }

    fn run(&self, args: &[&str]) -> Output {
        self.stubs
            .orchestral()
            .args(args)
            .current_dir(&self.main)
            .env("CLAUDE_CONFIG_DIR", self.config())
            .output()
            .unwrap()
    }

    /// Writes a valid global policy.
    fn write_policy(&self) {
        self.stubs
            .write_policy("---\nfleet_token_budget: 1000\n---\nRules.\n");
    }

    /// Pushes a policy tracked in the repository, where it used to live.
    fn track_policy(&self) {
        fs::create_dir_all(self.main.join(".orchestral")).unwrap();
        fs::write(
            self.main.join(".orchestral/policy.md"),
            "---\nfleet_token_budget: 2000\n---\nTracked rules.\n",
        )
        .unwrap();
        git(&self.main, &["add", "."]);
        git(&self.main, &["commit", "-q", "-m", "policy"]);
        git(&self.main, &["push", "-q", "origin", "main"]);
    }

    /// Points `origin` at GitHub's `Acme/App`, which git rewrites to the
    /// local bare repository.
    fn on_github(&self) {
        let bare = self.main.parent().unwrap().join("origin.git");
        let url = "https://github.com/Acme/App.git";
        git(&self.main, &["config", "remote.origin.url", url]);
        git(
            &self.main,
            &["config", &format!("url.{}.insteadOf", bare.display()), url],
        );
    }

    /// The per-repository policy for `Acme/App`.
    fn repo_policy(&self) -> PathBuf {
        self.stubs.config().join("acme/app/policy.md")
    }

    /// Each check's status from `doctor --json`, by name.
    fn doctor(&self) -> (Option<i32>, Value) {
        let output = self.run(&["doctor", "--json"]);
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        let statuses = report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| (c["name"].as_str().unwrap().to_owned(), c["status"].clone()))
            .collect();
        (output.status.code(), Value::Object(statuses))
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn doctor_passes_a_ready_project() {
    let repo = Repo::new();
    repo.write_policy();
    repo.run(&["init"]);

    let (code, statuses) = repo.doctor();

    assert_eq!(code, Some(0));
    assert_eq!(
        statuses,
        json!({"claude": "ok", "auth": "ok", "gh": "ok", "git": "ok", "trust": "ok",
               "policy": "ok", "hook": "ok", "mcp": "ok", "portless": "ok", "tailscale": "ok"})
    );
}

#[test]
fn doctor_warns_about_mcp_servers_a_worker_would_be_asked_to_approve() {
    let repo = Repo::new();
    repo.write_policy();
    repo.run(&["init"]);
    let mcp = |repo: &Repo| repo.doctor().1["mcp"].clone();
    let put = |path: &str, text: &str| {
        let path = repo.main.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    assert_eq!(mcp(&repo), "ok");

    put(".mcp.json", r#"{"mcpServers": {"docs": {}, "db": {}}}"#);
    let output = repo.run(&["doctor"]);
    assert!(String::from_utf8_lossy(&output.stdout).contains("db, docs"));
    assert_eq!(mcp(&repo), "warn");

    // An approval in the main checkout's untracked settings doesn't reach a
    // worker's worktree, unless `.worktreeinclude` copies it there.
    put(".gitignore", ".claude/settings.local.json\n");
    put(
        ".claude/settings.local.json",
        r#"{"enableAllProjectMcpServers": true}"#,
    );
    assert_eq!(mcp(&repo), "warn");
    put(".worktreeinclude", ".claude/settings.local.json\n");
    assert_eq!(mcp(&repo), "ok");
    fs::remove_file(repo.main.join(".worktreeinclude")).unwrap();

    // Project settings reach a worktree only once pushed to `origin/main`; a
    // rejection decides a server too.
    put(
        ".claude/settings.json",
        r#"{"enabledMcpjsonServers": ["docs"], "disabledMcpjsonServers": ["db"]}"#,
    );
    assert_eq!(mcp(&repo), "warn");
    git(&repo.main, &["add", ".claude/settings.json"]);
    git(&repo.main, &["commit", "-q", "-m", "settings"]);
    assert_eq!(mcp(&repo), "warn");
    git(&repo.main, &["push", "-q", "origin", "main"]);
    assert_eq!(mcp(&repo), "ok");

    put(".mcp.json", "{");
    assert!(
        String::from_utf8_lossy(&repo.run(&["doctor"]).stdout).contains("can't read .mcp.json")
    );
    assert_eq!(mcp(&repo), "warn");
}

#[test]
fn init_warns_about_mcp_servers_a_worker_would_be_asked_to_approve() {
    let repo = Repo::new();
    repo.write_policy();
    fs::write(
        repo.main.join(".mcp.json"),
        r#"{"mcpServers": {"docs": {}}}"#,
    )
    .unwrap();

    let output = repo.run(&["init"]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("warn mcp: workers would stop"), "{stdout}");
}

#[test]
fn doctor_warns_on_an_untested_claude_code() {
    let repo = Repo::with("2.2.0 (Claude Code)\n", true, true);
    repo.write_policy();

    let (code, statuses) = repo.doctor();

    assert_eq!(code, Some(0));
    assert_eq!(statuses["claude"], "warn");
}

#[test]
fn doctor_accepts_a_later_patch_and_warns_on_an_earlier_one() {
    for (version, status) in [
        ("2.1.330 (Claude Code)\n", "ok"),
        ("2.1.326 (Claude Code)\n", "warn"),
        ("2.0.999 (Claude Code)\n", "warn"),
    ] {
        let repo = Repo::with(version, true, true);
        repo.write_policy();

        let (code, statuses) = repo.doctor();

        assert_eq!(code, Some(0));
        assert_eq!(statuses["claude"], status, "{version}");
    }
}

#[test]
fn missing_portless_and_tailscale_only_warn() {
    let repo = Repo::with(VERSION, true, false);
    repo.write_policy();

    let (code, statuses) = repo.doctor();

    assert_eq!(code, Some(0));
    assert_eq!(statuses["portless"], "warn");
    assert_eq!(statuses["tailscale"], "warn");
}

#[test]
fn doctor_fails_an_untrusted_repository() {
    let repo = Repo::new();
    repo.write_policy();
    repo.trust(false);

    let (code, statuses) = repo.doctor();

    assert_eq!(code, Some(1));
    assert_eq!(statuses["trust"], "fail");
}

#[test]
fn doctor_fails_when_logged_out() {
    let repo = Repo::with(VERSION, false, true);
    repo.write_policy();

    let (code, statuses) = repo.doctor();

    assert_eq!(code, Some(1));
    assert_eq!(statuses["auth"], "fail");
    assert_eq!(statuses["gh"], "fail");
}

#[test]
fn doctor_warns_about_a_tracked_policy_left_behind() {
    let repo = Repo::new();
    repo.write_policy();
    repo.track_policy();

    let (code, statuses) = repo.doctor();

    assert_eq!(code, Some(0));
    assert_eq!(statuses["policy"], "warn");
    // init hasn't run.
    assert_eq!(statuses["hook"], "warn");
}

#[test]
fn init_creates_the_global_policy_and_installs_the_hook() {
    let repo = Repo::new();

    let output = repo.run(&["init"]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    // The origin isn't on GitHub, so there's no per-repository file.
    let policy = fs::read_to_string(repo.stubs.config().join("policy.md")).unwrap();
    assert!(policy.contains("fleet_token_budget: 3000000"));
    assert!(!repo.main.join(".orchestral").exists());
    let hook = fs::read_to_string(repo.main.join(".git/hooks/pre-push")).unwrap();
    assert!(hook.starts_with("#!/bin/sh\n# >>> orchestral >>>\n"));
}

#[test]
fn init_creates_the_repository_policy_for_a_github_origin() {
    let repo = Repo::new();
    repo.on_github();

    let output = repo.run(&["init"]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(repo.repo_policy().is_file());
    assert!(!repo.stubs.config().join("policy.md").exists());
}

#[test]
fn init_moves_a_tracked_policy_and_the_policy_layers_over_the_global_one() {
    let repo = Repo::new();
    repo.on_github();
    repo.track_policy();
    repo.stubs
        .write_policy("---\nfleet_token_budget: 1000\nworkers: 1\n---\nGlobal rules.\n");

    let output = repo.run(&["init"]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("Remove it from the repository"),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let moved = fs::read_to_string(repo.repo_policy()).unwrap();
    assert!(moved.contains("Tracked rules."));
    let output = repo.run(&["policy", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let policy: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(policy["settings"]["fleet_token_budget"], 2000);
    assert_eq!(policy["settings"]["workers"], 1);
    assert_eq!(policy["rules"], "Global rules.\n\nTracked rules.");
    // The tracked file is still there until the owner removes it.
    assert_eq!(repo.doctor().1["policy"], "warn");
}

#[test]
fn a_tracked_policy_is_an_error_until_init_moves_it_even_with_a_global_policy() {
    let repo = Repo::new();
    repo.on_github();
    repo.track_policy();
    repo.write_policy();

    let output = repo.run(&["policy"]);

    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains(&format!(
            "the policy is still in the repository's .orchestral/policy.md, which isn't read; run `orchestral init` to move it to {}",
            repo.repo_policy().display()
        )),
        "{}",
        stderr(&output)
    );
}

#[test]
fn init_keeps_an_existing_policy_and_runs_twice_cleanly() {
    let repo = Repo::new();
    repo.write_policy();

    repo.run(&["init"]);
    let output = repo.run(&["init"]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(String::from_utf8_lossy(&output.stdout).contains("Kept the policy in"));
    let hook = fs::read_to_string(repo.main.join(".git/hooks/pre-push")).unwrap();
    assert_eq!(hook.matches("# >>> orchestral >>>").count(), 1);
}

#[test]
fn init_respects_hooks_path_and_keeps_an_existing_hook_working() {
    let repo = Repo::new();
    git(&repo.main, &["config", "core.hooksPath", ".githooks"]);
    fs::create_dir(repo.main.join(".githooks")).unwrap();
    // An existing hook that reads the refs git passes on stdin.
    let existing = "#!/bin/sh\ncat > \"$(git rev-parse --git-dir)/refs-seen\"\n";
    let hook = repo.main.join(".githooks/pre-push");
    fs::write(&hook, existing).unwrap();

    let output = repo.run(&["init"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let text = fs::read_to_string(&hook).unwrap();
    assert!(text.contains("# >>> orchestral >>>"));
    assert!(text.ends_with("cat > \"$(git rev-parse --git-dir)/refs-seen\"\n"));

    // A worker's push to main is rejected.
    let worker = Command::new("git")
        .args(["push", "-q", "origin", "HEAD:main"])
        .current_dir(&repo.main)
        .env("ORCHESTRAL_WORKER", "issue-12")
        .output()
        .unwrap();
    assert!(!worker.status.success());
    assert!(stderr(&worker).contains("workers can't push to main"));

    // The owner's push goes through, and the existing hook still sees the refs.
    git(&repo.main, &["push", "-q", "origin", "HEAD:main"]);
    let seen = fs::read_to_string(repo.main.join(".git/refs-seen")).unwrap();
    assert!(seen.contains("refs/heads/main"), "{seen:?}");
}

#[test]
fn the_hook_still_rejects_a_workers_push_to_main_after_the_binary_moves() {
    let repo = Repo::new();
    repo.write_policy();
    repo.run(&["init"]);
    assert_eq!(repo.doctor().1["hook"], "ok");
    // A plugin update moves the binary the hook calls.
    let hook = repo.main.join(".git/hooks/pre-push");
    let exe = env!("CARGO_BIN_EXE_orchestral");
    let text = fs::read_to_string(&hook).unwrap();
    assert!(text.contains(exe), "{text}");
    fs::write(&hook, text.replace(exe, "/gone/orchestral")).unwrap();
    git(&repo.main, &["commit", "-q", "--allow-empty", "-m", "work"]);

    let push = |target: &str, worker: Option<&str>| {
        let mut command = Command::new("git");
        command
            .args(["push", "-q", "origin", &format!("HEAD:{target}")])
            .current_dir(&repo.main)
            .env_remove("ORCHESTRAL_WORKER");
        if let Some(worker) = worker {
            command.env("ORCHESTRAL_WORKER", worker);
        }
        command.output().unwrap()
    };
    let worker = push("main", Some("issue-12"));
    assert!(!worker.status.success());
    assert!(stderr(&worker).contains("workers can't push to main"));
    assert!(push("issue-12", Some("issue-12")).status.success());
    let owner = push("main", None);
    assert!(owner.status.success(), "{}", stderr(&owner));
    assert!(stderr(&owner).contains("run orchestral init again"));
    assert_eq!(repo.doctor().1["hook"], "warn");
}

#[test]
fn the_hook_runs_the_newest_install_after_a_plugin_update() {
    let repo = Repo::new();
    repo.write_policy();
    // A marketplace install, built in its version's directory in the plugin
    // cache.
    let versions = repo
        .dir
        .path()
        .join("claude/plugins/cache/market/orchestral");
    let build = |version: &str| versions.join(version).join("target/release/orchestral");
    let old = build("v1");
    fs::create_dir_all(old.parent().unwrap()).unwrap();
    fs::copy(env!("CARGO_BIN_EXE_orchestral"), &old).unwrap();
    let output = repo
        .stubs
        .command(&old)
        .arg("init")
        .current_dir(&repo.main)
        .env("CLAUDE_CONFIG_DIR", repo.config())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let hook = fs::read_to_string(repo.main.join(".git/hooks/pre-push")).unwrap();
    assert!(hook.contains(&old.display().to_string()), "{hook}");

    // An update installs and builds a new version, which records each run,
    // and later removes the old one.
    let new = build("v2");
    fs::create_dir_all(new.parent().unwrap()).unwrap();
    let runs = repo.dir.path().join("runs");
    fs::write(
        &new,
        format!(
            "#!/bin/sh\necho \"$@\" >> '{}'\nexec '{}' \"$@\"\n",
            runs.display(),
            env!("CARGO_BIN_EXE_orchestral")
        ),
    )
    .unwrap();
    fs::set_permissions(&new, fs::Permissions::from_mode(0o755)).unwrap();
    let earlier = SystemTime::now() - Duration::from_secs(3600);
    fs::File::options()
        .write(true)
        .open(&old)
        .unwrap()
        .set_modified(earlier)
        .unwrap();

    let push = |target: &str, worker: Option<&str>| {
        let mut command = Command::new("git");
        command
            .args(["push", "-q", "origin", &format!("HEAD:{target}")])
            .current_dir(&repo.main)
            .env_remove("ORCHESTRAL_WORKER");
        if let Some(worker) = worker {
            command.env("ORCHESTRAL_WORKER", worker);
        }
        command.output().unwrap()
    };
    for removed in [false, true] {
        if removed {
            fs::remove_dir_all(versions.join("v1")).unwrap();
        }
        fs::remove_file(&runs).ok();
        git(&repo.main, &["commit", "-q", "--allow-empty", "-m", "work"]);
        let worker = push("main", Some("issue-12"));
        assert!(!worker.status.success(), "{}", stderr(&worker));
        assert!(stderr(&worker).contains("workers can't push to main"));
        assert!(!stderr(&worker).contains("run orchestral init again"));
        let ran = fs::read_to_string(&runs).unwrap_or_default();
        assert!(ran.contains("hook pre-push"), "{ran:?}");
        let owner = push("main", None);
        assert!(owner.status.success(), "{}", stderr(&owner));
        assert!(!stderr(&owner).contains("run orchestral init again"));
        let output = repo.run(&["doctor"]);
        let printed = String::from_utf8_lossy(&output.stdout);
        assert!(
            printed.contains(&format!("calls {}", new.display())),
            "{printed}"
        );
    }
}

#[test]
fn init_refuses_an_untrusted_repository() {
    let repo = Repo::new();
    repo.trust(false);

    let output = repo.run(&["init"]);

    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).contains("doesn't trust"));
    assert!(!repo.stubs.config().join("policy.md").exists());
}

#[test]
fn doctor_fails_missing_tools_and_reports_each_failure() {
    let repo = Repo::bare();
    repo.write_policy();
    repo.stubs.respond(
        "tailscale",
        &["status", "--json"],
        r#"{"BackendState": "Stopped"}"#,
        0,
    );

    let output = repo.run(&["doctor"]);
    let (code, statuses) = repo.doctor();

    assert_eq!(code, Some(1));
    assert_eq!(statuses["claude"], "fail");
    assert_eq!(statuses["auth"], "fail");
    assert_eq!(statuses["gh"], "fail");
    assert_eq!(statuses["tailscale"], "warn");
    let printed = String::from_utf8_lossy(&output.stdout);
    assert!(printed.contains("FAIL claude     not found; install Claude Code"));
    assert!(printed.contains("warn tailscale  Stopped;"));
    assert!(stderr(&output).contains("error: 3 checks failed"));
}

#[test]
fn doctor_fails_a_missing_policy() {
    let repo = Repo::new();

    let (code, statuses) = repo.doctor();

    assert_eq!(code, Some(1));
    assert_eq!(statuses["policy"], "fail");
}

#[test]
fn doctor_fails_outside_a_repository() {
    let repo = Repo::new();
    let outside = TempDir::new().unwrap();

    let output = repo
        .stubs
        .orchestral()
        .args(["doctor", "--json"])
        .current_dir(outside.path())
        .env("CLAUDE_CONFIG_DIR", repo.config())
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == "repo" && c["status"] == "fail")
    );
}

#[test]
fn init_keeps_an_existing_hook_in_the_default_directory() {
    let repo = Repo::new();
    let hook = repo.main.join(".git/hooks/pre-push");
    fs::write(
        &hook,
        "#!/bin/bash
echo checked
",
    )
    .unwrap();

    let output = repo.run(&["init"]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let text = fs::read_to_string(&hook).unwrap();
    assert!(text.starts_with("#!/bin/bash\n# >>> orchestral >>>\n"));
    assert!(text.ends_with("# <<< orchestral <<<\necho checked\n"));
}

#[test]
fn init_refuses_a_hook_that_isnt_a_shell_script() {
    let repo = Repo::new();
    let hook = repo.main.join(".git/hooks/pre-push");
    fs::write(&hook, "#!/usr/bin/env python3\nprint('checked')\n").unwrap();

    let output = repo.run(&["init"]);

    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).contains("isn't a shell script"));
}
