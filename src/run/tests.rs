use super::*;
use crate::{
    config::{self, CONFIG_NAME, TEMPLATE},
    git::{git, inspect_changes},
    testing::{COMMIT_SCRIPT, Fixture, git as run_git, write, write_executable},
};
use std::{fs, io::sink, os::unix::fs::PermissionsExt, thread, time::Instant};

const MAIN: &str = "main";

fn cycle_output(fixture: &Fixture, config: &Config) -> (Result, String) {
    let mut output = Vec::new();
    let result = run(&fixture.context(), config, false, &mut output);
    (result, String::from_utf8(output).unwrap())
}

fn published(fixture: &Fixture) -> String {
    run_git(&fixture.context(), &fixture.remote, &["rev-parse", MAIN])
}

fn head(fixture: &Fixture) -> String {
    run_git(&fixture.context(), &fixture.repo, &["rev-parse", "HEAD"])
}

fn stored(config: &Config) -> state::State {
    state::load(&config.state_path()).unwrap()
}

fn failure_report(config: &Config) -> std::path::PathBuf {
    config.state_dir.join("LOG.md")
}

#[test]
fn a_cycle_commits_quiet_changes_and_publishes_them() {
    let mut fixture = Fixture::new();
    fixture.codex(COMMIT_SCRIPT);
    let config = fixture.config();
    write(&fixture.repo.join("file"), "changed\n");
    let (result, output) = cycle_output(&fixture, &config);
    result.unwrap();
    let status = ["status", "--porcelain"];
    assert_eq!(run_git(&fixture.context(), &fixture.repo, &status), "");
    assert_eq!(head(&fixture), published(&fixture));
    let prefix = format!("[{}] ", fixture.repo.display());
    let lines: Vec<_> = output
        .lines()
        .map(|line| line.strip_prefix(&prefix).unwrap())
        .collect();
    assert_eq!(lines[0], format!("Repository: {}", fixture.repo.display()));
    assert!(lines[1].starts_with("Started: 20"));
    assert_eq!(lines[2], "ready");
    assert!(lines[3].starts_with("Codex sweep 20"));
    assert_eq!(lines[4], "Committed successfully");
    let directory = config.state_dir.display();
    assert_eq!(lines[5], format!("Output: {directory}"));
    assert!(!failure_report(&config).exists());
    let log = fs::read_to_string(config.state_dir.join("latest.log")).unwrap();
    assert_eq!(log, lines.join("\n") + "\n");
    let mut logged = Vec::new();
    logs(&config, &mut logged).unwrap();
    assert_eq!(logged, log.as_bytes());
    let latest = fs::read(config.state_dir.join("latest.json")).unwrap();
    let latest: serde_json::Value = serde_json::from_slice(&latest).unwrap();
    assert_eq!(latest["success"], true);
    assert_eq!(latest["error"], "");
    let mut text = Vec::new();
    status_text(&fixture, &config, &mut text);
    let text = String::from_utf8(text).unwrap();
    let lines: Vec<_> = text.lines().collect();
    assert_eq!(lines[0], format!("Repository: {}", fixture.repo.display()));
    assert_eq!(lines[1], "Activity: idle");
    assert_eq!(lines[2], "State: clean");
    assert!(lines[3].starts_with("Latest attempt: 20"));
    assert_eq!(lines[4], format!("Output: {directory}"));
    assert!(lines[5].starts_with(&format!("Events: {directory}/runs/20")));
    assert!(lines[5].ends_with("/events.jsonl"));
}

fn status_text(fixture: &Fixture, config: &Config, output: &mut Vec<u8>) {
    status(&fixture.context(), config, output).unwrap();
}

#[test]
fn failing_cycles_report_and_keep_the_final_synchronization() {
    for mode in ["failure", "timeout", "after-sync", "scanner"] {
        let mut fixture = Fixture::new();
        let mut config = fixture.config();
        write(&fixture.repo.join("file"), "changed\n");
        let mut script = COMMIT_SCRIPT;
        match mode {
            "failure" => script = "cat >/dev/null; exit 2",
            "timeout" => {
                script = "sleep 5";
                config.agent.timeout = Duration::from_millis(30);
            }
            "after-sync" => config.after_sync = vec!["false".into()],
            _ => config.scanner = vec!["false".into()],
        }
        fixture.codex(script);
        let (result, output) = cycle_output(&fixture, &config);
        let error = result.unwrap_err().to_string();
        assert!(output.contains("Output: "), "{mode}: {output}");
        assert!(failure_report(&config).exists(), "{mode}");
        let log = fs::read_to_string(config.state_dir.join("latest.log")).unwrap();
        assert!(log.contains("Failed: "), "{mode}: {log}");
        let latest = fs::read(config.state_dir.join("latest.json")).unwrap();
        let latest: serde_json::Value = serde_json::from_slice(&latest).unwrap();
        assert_eq!(latest["success"], false);
        assert_eq!(latest["error"], error.as_str());
        status(&fixture.context(), &config, &mut sink()).unwrap();
        match mode {
            "failure" => {
                let state = stored(&config);
                let now = state::now();
                let waiting = state.readiness(config.windows(), now, false);
                assert!(waiting.starts_with("waiting: failure cooldown until "));
                assert_eq!(state.readiness(config.windows(), now, true), "ready");
            }
            "after-sync" => {
                assert_eq!(error, "command [\"false\"]: exit status 1");
                assert_eq!(head(&fixture), published(&fixture), "the sweep still ran");
            }
            "scanner" => assert_ne!(head(&fixture), published(&fixture)),
            _ => {}
        }
    }
}

#[test]
fn a_failure_cools_down_until_retried_or_changed() {
    let mut fixture = Fixture::new();
    let config = fixture.config();
    let launches = fixture.directory().join("launches");
    fixture.codex(&format!("echo x >> '{}'; exit 2", launches.display()));
    write(&fixture.repo.join("file"), "changed\n");
    let count = || fs::read_to_string(&launches).unwrap().lines().count();
    let attempt = |retry| {
        let mut output = Vec::new();
        let _ = run(&fixture.context(), &config, retry, &mut output);
        String::from_utf8(output).unwrap()
    };
    attempt(false);
    assert!(attempt(false).contains("waiting: failure cooldown until "));
    assert_eq!(count(), 1);
    attempt(true);
    assert_eq!(count(), 2);
    write(&fixture.repo.join("file"), "changed again\n");
    attempt(false);
    assert_eq!(count(), 3);
}

#[test]
fn busy_checkouts_are_skipped() {
    let mut fixture = Fixture::new();
    let launched = fixture.directory().join("launched");
    fixture.codex(&format!("touch '{}'", launched.display()));
    let context = fixture.context();
    let mut config = fixture.config();
    write(&fixture.repo.join("file"), "changed\n");
    config.agent.quiet = Duration::from_secs(900);
    let (result, output) = cycle_output(&fixture, &config);
    result.unwrap();
    assert!(
        output.contains("waiting: quiet window remaining 1"),
        "{output}"
    );
    config.agent.quiet = Duration::from_nanos(1);
    let skipped = "skipped: staged changes, active Git operation, or detached checkout";
    run_git(&context, &fixture.repo, &["add", "file"]);
    let (result, output) = cycle_output(&fixture, &config);
    result.unwrap();
    assert!(output.contains(skipped), "{output}");
    run_git(&context, &fixture.repo, &["restore", "--staged", "file"]);
    run_git(&context, &fixture.repo, &["switch", "-q", "--detach"]);
    let (result, output) = cycle_output(&fixture, &config);
    result.unwrap();
    assert!(output.contains(skipped), "{output}");
    assert!(!launched.exists());
}

#[test]
fn active_operations_and_odd_upstreams_make_a_checkout_ineligible() {
    let fixture = Fixture::new();
    let context = fixture.context();
    let repo = &fixture.repo;
    let branch = OsStr::new(MAIN);
    assert!(eligible(&context, repo, branch).unwrap());
    for marker in [
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "rebase-merge",
        "rebase-apply",
        "sequencer",
        "index.lock",
    ] {
        let path = repo.join(".git").join(marker);
        write(&path, "busy");
        assert!(!eligible(&context, repo, branch).unwrap(), "{marker}");
        fs::remove_file(path).unwrap();
    }
    assert!(!eligible(&context, repo, OsStr::new("other")).unwrap());
    run_git(&context, repo, &["config", "branch.main.remote", "."]);
    let error = eligible(&context, repo, branch).unwrap_err().to_string();
    assert_eq!(error, "expected a single remote tracking branch");
    run_git(&context, repo, &["config", "branch.main.remote", "origin"]);
    run_git(
        &context,
        repo,
        &["config", "branch.main.merge", "refs/tags/x"],
    );
    assert!(eligible(&context, repo, branch).is_err());
    run_git(&context, repo, &["config", "--unset", "branch.main.merge"]);
    assert!(eligible(&context, repo, branch).is_err());
    assert!(run(&context, &fixture.config(), false, &mut sink()).is_err());
}

#[test]
fn only_one_cycle_runs_per_repository_and_three_agents_per_machine() {
    let mut fixture = Fixture::new();
    let launched = fixture.directory().join("launched");
    fixture.codex(&format!("touch '{}'", launched.display()));
    let context = fixture.context();
    let config = fixture.config();
    let slots: Vec<_> = (0..3).map(|_| slot(&context).unwrap()).collect();
    assert!(slot(&context).unwrap_err().is_locked());
    write(&fixture.repo.join("file"), "changed\n");
    let mut output = Vec::new();
    sweep(&context, &config, OsStr::new(MAIN), false, &mut output).unwrap();
    assert!(
        String::from_utf8(output)
            .unwrap()
            .ends_with("waiting: three agent jobs already running\n")
    );
    assert!(!launched.exists());
    drop(slots);
    slot(&context).unwrap();
    // A linked worktree shares the repository's lock.
    let worktree = fixture.repo.with_file_name("worktree");
    let add = ["worktree", "add", "-q", worktree.to_str().unwrap()];
    run_git(&context, &fixture.repo, &add);
    let path = lock_path(&context, &worktree).unwrap();
    assert_eq!(path, fixture.repo.join(".git/repo-person.lock"));
    assert_eq!(activity(&context, &fixture.repo).unwrap(), "idle");
    let guard = files::lock(&path).unwrap();
    assert_eq!(activity(&context, &worktree).unwrap(), "running");
    for repo in [&fixture.repo, &worktree] {
        let config = Config {
            repo: repo.clone(),
            ..config.clone()
        };
        assert!(
            run(&context, &config, false, &mut sink())
                .unwrap_err()
                .is_locked()
        );
    }
    drop(guard);
    assert_eq!(activity(&context, &fixture.repo).unwrap(), "idle");
}

#[test]
fn missing_tools_prevent_an_attempt_without_cooldown() {
    let mut fixture = Fixture::new();
    let context = fixture.context();
    let mut config = fixture.config();
    write(&fixture.repo.join("file"), "changed\n");
    let branch = OsStr::new(MAIN);
    config.scanner = vec!["repo-person-missing-scanner".into()];
    let error = sweep(&context, &config, branch, false, &mut sink()).unwrap_err();
    assert_eq!(
        error.to_string(),
        "exec: \"repo-person-missing-scanner\": executable file not found in $PATH"
    );
    config.scanner = vec!["true".into()];
    let bin = fixture.directory().join("minimal");
    fs::create_dir(&bin).unwrap();
    for tool in ["git", "true"] {
        let target = look_path(&context, OsStr::new(tool)).unwrap();
        let path = std::env::var("PATH").unwrap();
        let script = format!(
            "#!/bin/sh\nPATH='{path}' exec '{}' \"$@\"\n",
            target.display()
        );
        write_executable(&bin.join(tool), &script);
    }
    fixture.set("PATH", bin.as_os_str());
    let context = fixture.context();
    let error = sweep(&context, &config, branch, false, &mut sink()).unwrap_err();
    assert_eq!(
        error.to_string(),
        "exec: \"codex\": executable file not found in $PATH"
    );
    let state = stored(&config);
    assert!(state.failed_at.is_none() && state.last_attempt.is_none());
}

#[test]
fn a_broken_agent_never_becomes_an_attempt() {
    let mut fixture = Fixture::new();
    let mut config = fixture.config();
    config.sync = false;
    write(&fixture.repo.join("file"), "pending");
    fixture.executable("codex", "#!/bin/sh\necho missing-node >&2\nexit 127\n");
    let (result, _) = cycle_output(&fixture, &config);
    assert_eq!(
        result.unwrap_err().to_string(),
        "Codex startup check: command [\"codex\" \"--version\"]: exit status 127"
    );
    let state = stored(&config);
    assert!(state.failed_at.is_none() && state.last_run.is_empty());
}

#[test]
fn short_budgets_defer_the_agent() {
    let fixture = Fixture::new();
    let mut config = fixture.config();
    config.sync = false;
    write(&fixture.repo.join("file"), "pending");
    let context = fixture.context().with_timeout(Duration::from_secs(60));
    let mut output = Vec::new();
    run(&context, &config, false, &mut output).unwrap();
    assert!(
        String::from_utf8(output)
            .unwrap()
            .contains("deferred: insufficient time for agent and final sync")
    );
    let state = stored(&config);
    assert!(state.failed_at.is_none() && state.last_run.is_empty());
}

#[test]
fn incomplete_attempts_block_every_run() {
    let fixture = Fixture::new();
    let context = fixture.context();
    let config = fixture.config();
    let before = published(&fixture);
    write(&fixture.repo.join("file"), "orphan commit");
    run_git(&context, &fixture.repo, &["commit", "-qam", "orphan"]);
    let marker = config.state_dir.join("incomplete.json");
    write(&marker, "{\"run_id\":\"interrupted\"}");
    for retry in [false, true] {
        let error = run(&context, &config, retry, &mut sink()).unwrap_err();
        assert!(error.to_string().contains("incomplete agent attempt"));
    }
    let mut text = Vec::new();
    status(&context, &config, &mut text).unwrap();
    let text = String::from_utf8(text).unwrap();
    assert!(
        text.contains("State: blocked: incomplete agent attempt: "),
        "{text}"
    );
    assert!(text.contains("Latest attempt: never\n"));
    assert!(text.ends_with("Events: none\n"));
    assert_eq!(published(&fixture), before);
    fs::remove_file(&marker).unwrap();
    run(&context, &config, false, &mut sink()).unwrap();
    assert_eq!(published(&fixture), head(&fixture));
}

#[test]
fn rejected_commits_stay_unpublished_in_later_cycles() {
    let mut fixture = Fixture::new();
    let config = fixture.config();
    let before = published(&fixture);
    write(&fixture.repo.join("file"), "changed\n");
    fixture.codex(&COMMIT_SCRIPT.replace("fix(sweep):", "fix:"));
    for _ in 0..2 {
        assert!(cycle_output(&fixture, &config).0.is_err());
        assert_eq!(published(&fixture), before);
    }
}

#[test]
fn resolved_failures_clear_their_report() {
    let fixture = Fixture::new();
    let mut config = fixture.config();
    config.sync = false;
    config.sweep = false;
    config.after_sync = vec![
        "sh".into(),
        "-c".into(),
        "printf out; printf err >&2; exit 1".into(),
    ];
    let (result, output) = cycle_output(&fixture, &config);
    assert!(result.is_err());
    assert!(output.contains("] outerrOutput: "), "{output}");
    assert!(failure_report(&config).exists());
    config.after_sync.clear();
    cycle_output(&fixture, &config).0.unwrap();
    assert!(!failure_report(&config).exists());
}

#[test]
fn the_final_synchronization_survives_the_deadline() {
    let fixture = Fixture::new();
    let mut config = fixture.config();
    config.sweep = false;
    // Initial sync sees a dirty tree; the command commits and then outlives the budget.
    write(&fixture.repo.join("file"), "pending");
    let script = "git add file && git commit -qm finished && sleep 30";
    config.after_sync = vec!["sh".into(), "-c".into(), script.into()];
    let context = fixture.context().with_timeout(Duration::from_secs(1));
    let error = run(&context, &config, false, &mut sink()).unwrap_err();
    assert!(error.is_deadline(), "{error}");
    assert_eq!(published(&fixture), head(&fixture));
}

#[test]
fn cancellation_during_validation_blocks_without_cooldown() {
    let mut fixture = Fixture::new();
    let mut config = fixture.config();
    let marker = fixture.directory().join("validating");
    config.scanner = ["sh", "-c", "touch \"$1\"; sleep 300", "scanner"]
        .map(str::to_owned)
        .to_vec();
    config.scanner.push(marker.to_str().unwrap().into());
    write(&fixture.repo.join("file"), "pending");
    let before = published(&fixture);
    fixture.codex(COMMIT_SCRIPT);
    let (context, canceller) = Context::cancellable(fixture.environment());
    thread::scope(|scope| {
        let canceled = scope.spawn(move || {
            while !marker.exists() {
                thread::sleep(Duration::from_millis(10));
            }
            drop(canceller);
            Instant::now()
        });
        assert!(run(&context, &config, false, &mut sink()).is_err());
        assert!(canceled.join().unwrap().elapsed() < Duration::from_secs(60));
    });
    assert!(stored(&config).failed_at.is_none());
    assert!(config.state_dir.join("blocked-head").exists());
    assert_eq!(published(&fixture), before);
}

#[test]
fn unreadable_state_is_reported() {
    let fixture = Fixture::new();
    let context = fixture.context();
    let mut config = fixture.config();
    write(&config.state_path(), "broken");
    assert!(status(&context, &config, &mut sink()).is_err());
    assert!(sweep(&context, &config, OsStr::new(MAIN), false, &mut sink()).is_err());
    assert!(run(&context, &config, false, &mut sink()).is_err());
    config.state_dir = fixture.directory().join("occupied");
    write(&config.state_dir, "file");
    assert!(run(&context, &config, false, &mut sink()).is_err());
    assert!(logs(&config, &mut sink()).is_err());
    let mut fixture = fixture;
    fixture.set("XDG_STATE_HOME", "relative");
    assert!(slot(&fixture.context()).is_err());
}

#[test]
fn directories_without_a_repository_are_refused() {
    let fixture = Fixture::new();
    let context = fixture.context();
    let bad = fixture.directory().join("plain");
    fs::create_dir(&bad).unwrap();
    let config = Config {
        repo: bad.clone(),
        state_dir: fixture.directory().join("plain-state"),
        ..Config::default()
    };
    let branch = OsStr::new(MAIN);
    assert!(config::root(&context, &bad).is_err());
    assert!(config::init(&context, &bad).is_err());
    assert!(config::load(&context, &bad).is_err());
    assert!(run(&context, &config, false, &mut sink()).is_err());
    assert!(eligible(&context, &bad, branch).is_err());
    assert!(inspect_changes(&context, &bad).is_err());
    let log = config.state_dir.join("log");
    assert!(synchronize(&context, &config, branch, &log).is_err());
    assert!(status(&context, &config, &mut sink()).is_err());
    assert!(logs(&config, &mut sink()).is_err());
}

#[test]
fn configuration_is_validated() {
    let fixture = Fixture::new();
    let context = fixture.context();
    let repo = &fixture.repo;
    assert!(
        config::init(&context, repo)
            .unwrap_err()
            .to_string()
            .ends_with("file exists")
    );
    for (text, want) in [
        ("bogus=true", "repo-person.toml: strict mode: "),
        (
            "[agent]\nquiet=\"bad\"",
            "agent.quiet must be a positive duration",
        ),
        ("[agent]\neffort=\"bogus\"", "invalid agent.effort"),
        ("[agent]\nmodel=\"\"", "agent.model must not be empty"),
        ("checks=[[]]", "check command must not be empty"),
        ("checks=[[\"\"]]", "command executable must not be empty"),
        ("after_sync=[\"\"]", "command executable must not be empty"),
        ("scanner=[\"\"]", "command executable must not be empty"),
        (
            "state_dir=\"state\"",
            "state_dir inside repository must be Git-ignored",
        ),
    ] {
        write(&repo.join(CONFIG_NAME), text);
        let error = config::load(&context, repo).unwrap_err().to_string();
        assert!(error.starts_with(want), "{text}: {error}");
    }
    write(&repo.join(CONFIG_NAME), "state_dir=\".tmp/person\"\n");
    let loaded = config::load(&context, &repo.join(".git/..")).unwrap();
    assert_eq!(loaded.state_dir, repo.join(".tmp/person"));
    write(&repo.join(CONFIG_NAME), "state_dir=\"../outside\"\n");
    let loaded = config::load(&context, repo).unwrap();
    assert_eq!(loaded.state_dir, repo.with_file_name("outside"));
    fs::remove_file(repo.join(CONFIG_NAME)).unwrap();
    assert!(config::load(&context, repo).is_err());
    config::init(&context, repo).unwrap();
    let path = repo.join(CONFIG_NAME);
    assert_eq!(fs::read_to_string(&path).unwrap(), TEMPLATE);
    let mode = fs::metadata(path).unwrap().permissions().mode();
    assert_eq!(mode & 0o600, 0o600);
    assert_eq!(mode & 0o133, 0);
    assert!(
        config::load(&context, repo)
            .unwrap()
            .state_dir
            .is_absolute()
    );
}

#[test]
fn every_kind_of_change_moves_the_fingerprint() {
    let fixture = Fixture::new();
    let context = fixture.context();
    let repo = &fixture.repo;
    let fingerprint = || inspect_changes(&context, repo).unwrap().fingerprint;
    let mut seen = vec![fingerprint()];
    assert_eq!(seen[0], "");
    let mut record = || {
        let value = fingerprint();
        assert!(!seen.contains(&value));
        assert_eq!(value, fingerprint(), "stable while nothing changes");
        seen.push(value);
    };
    write(&repo.join("file"), "changed");
    record();
    write(&repo.join("new"), "new");
    record();
    fs::set_permissions(repo.join("new"), fs::Permissions::from_mode(0o755)).unwrap();
    record();
    std::os::unix::fs::symlink("file", repo.join("link")).unwrap();
    record();
    fs::remove_file(repo.join("file")).unwrap();
    record();
    write(&repo.join("deep/nested/file"), "x");
    run_git(&context, repo, &["add", "deep"]);
    run_git(&context, repo, &["commit", "-qm", "nested"]);
    fs::remove_dir_all(repo.join("deep")).unwrap();
    record();
    run_git(&context, repo, &["init", "-q", "nested-repo"]);
    let nested = repo.join("nested-repo");
    write(&nested.join("file"), "x");
    run_git(&context, &nested, &["add", "."]);
    run_git(&context, &nested, &["commit", "-qm", "nested"]);
    let error = inspect_changes(&context, repo).unwrap_err().to_string();
    let want = "unsupported changed path (nested repository or special file): nested-repo/";
    assert_eq!(error, want);
}

#[test]
fn git_failures_carry_hook_output() {
    let fixture = Fixture::new();
    let hook = fixture.repo.join(".git/hooks/pre-push");
    write_executable(&hook, "#!/bin/sh\necho policy-rejected >&2\nexit 1\n");
    let context = fixture.context();
    let error = git(&context, &fixture.repo, args!["push"])
        .unwrap_err()
        .to_string();
    let want = format!("git [push] in {}: exit status 1: ", fixture.repo.display());
    assert!(error.starts_with(&want), "{error}");
    assert!(error.contains("policy-rejected"));
    let expired = context.with_timeout(Duration::ZERO);
    assert_eq!(
        git(&expired, &fixture.repo, args!["status"])
            .unwrap_err()
            .to_string(),
        format!(
            "git [status] in {}: context deadline exceeded\ncontext deadline exceeded: ",
            fixture.repo.display()
        )
    );
}

#[test]
fn slow_hooks_outlive_the_read_timeout() {
    let fixture = Fixture::new();
    let hook = fixture.repo.join(".git/hooks/pre-push");
    write_executable(&hook, "#!/bin/sh\nsleep 31\n");
    let context = fixture.context().with_timeout(Duration::from_secs(40));
    git(&context, &fixture.repo, args!["push"]).unwrap();
}

#[test]
fn commands_stop_at_their_deadline() {
    let fixture = Fixture::new();
    let context = fixture.context();
    command(&context, &fixture.repo, &["true".into()], &mut sink()).unwrap();
    let context = context.with_timeout(Duration::from_millis(20));
    let sleep = ["sleep".to_owned(), "5".to_owned()];
    let error = command(&context, &fixture.repo, &sleep, &mut sink()).unwrap_err();
    assert_eq!(
        error.to_string(),
        "command [\"sleep\" \"5\"]: signal: terminated"
    );
}
