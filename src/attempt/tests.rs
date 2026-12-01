use super::*;
use crate::{
    output::incomplete,
    testing::{COMMIT_SCRIPT, Fixture, git as run_git, write},
};
use std::{fs, io::sink, os::unix::process::ExitStatusExt, process::ExitStatus, time::Instant};

const MAIN: &str = "main";

/// A fixture with a pending change and the state that describes it.
fn pending() -> (Fixture, State) {
    let fixture = Fixture::new();
    write(&fixture.repo.join("file"), "pending\n");
    let current = inspect_changes(&fixture.context(), &fixture.repo).unwrap();
    let state = State {
        fingerprint: current.fingerprint,
        since: current.modified,
        ..State::default()
    };
    (fixture, state)
}

fn attempt<'a>(config: &'a Config, state: State) -> Attempt<'a> {
    Attempt::new(config, OsStr::new(MAIN), state, Duration::from_secs(60))
}

fn stored(config: &Config) -> State {
    state::load(&config.state_path()).unwrap()
}

fn outcome(attempt: &Attempt) -> serde_json::Value {
    let path = attempt.run_directory.join("outcome.json");
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

#[test]
fn a_validated_commit_resolves_the_failure_log() {
    let (mut fixture, state) = pending();
    fixture.codex(COMMIT_SCRIPT);
    let config = fixture.config();
    write(&config.state_dir.join("LOG.md"), "earlier failure");
    let mut output = Vec::new();
    let mut attempt = attempt(&config, state);
    attempt.run(&fixture.context(), &mut output).unwrap();
    assert_eq!(
        String::from_utf8(output).unwrap(),
        format!("Codex sweep {}\nCommitted successfully\n", attempt.run_id)
    );
    assert!(!config.state_dir.join("LOG.md").exists());
    assert!(!config.state_dir.join("incomplete.json").exists());
    assert!(!config.state_dir.join("blocked-head").exists());
    let state = stored(&config);
    assert!(state.fingerprint.is_empty() && state.failed_at.is_none());
    assert_eq!(state.last_run, attempt.run_id);
    assert_eq!(outcome(&attempt)["success"], true);
    assert_eq!(outcome(&attempt)["exit_code"], 0);
    for file in [
        "prompt.md",
        "schema.json",
        "events.jsonl",
        "stderr.log",
        "result.json",
        "active.lock",
        "gitleaks.log",
    ] {
        assert!(attempt.run_directory.join(file).exists(), "{file}");
    }
    assert!(attempt.run_id.len() == "20060102T150405Z-01234567".len());
}

#[test]
fn the_agent_receives_its_arguments_and_context() {
    let (mut fixture, state) = pending();
    let arguments = fixture.directory().join("arguments");
    fixture.codex(&format!(
        "printf '%s\\n' \"$@\" > '{}'\necho event; echo warning >&2; exit 2",
        arguments.display()
    ));
    let mut config = fixture.config();
    config.checks = Some(vec![vec!["just".into(), "a<b".into()]]);
    let mut attempt = attempt(&config, state.clone());
    attempt.timeout = Duration::from_millis(60_500);
    attempt.run(&fixture.context(), &mut sink()).unwrap_err();
    let directory = attempt.run_directory.display();
    let repo = fixture.repo.display();
    assert_eq!(
        fs::read_to_string(arguments).unwrap(),
        format!(
            "exec\n-C\n{repo}\n-m\ngpt-6.1-sol\n-c\nmodel_reasoning_effort=\"low\"\n-c\napproval_policy=\"never\"\n--sandbox\ndanger-full-access\n--ephemeral\n--json\n--output-schema\n{directory}/schema.json\n-o\n{directory}/result.json\n-\n"
        )
    );
    let read = |name| fs::read_to_string(attempt.run_directory.join(name)).unwrap();
    assert_eq!(read("events.jsonl"), "event\n");
    assert_eq!(read("stderr.log"), "warning\n");
    let prompt = read("prompt.md");
    let (instructions, runner) = prompt.split_once("\n\nRunner context:\n").unwrap();
    assert!(instructions.starts_with("# Unattended repository commit sweep\n"));
    let binary = std::env::current_exe().unwrap();
    assert_eq!(
        runner,
        format!(
            "{{\n  \"branch\": \"main\",\n  \"budget_seconds\": 60.5,\n  \"checks\": [\n    [\n      \"just\",\n      \"a\\u003cb\"\n    ]\n  ],\n  \"fingerprint\": \"{}\",\n  \"log_directory\": \"{}\",\n  \"observation_command_argv\": [\n    \"{}\",\n    \"fingerprint\",\n    \"--repo\",\n    \"{repo}\"\n  ],\n  \"repository\": \"{repo}\",\n  \"run_id\": \"{}\",\n  \"starting_head\": \"{}\"\n}}\n",
            state.fingerprint,
            config.state_dir.display(),
            binary.display(),
            attempt.run_id,
            attempt.baseline,
        )
    );
}

#[test]
fn failed_attempts_leave_their_reason() {
    let commit = COMMIT_SCRIPT;
    for (script, want) in [
        ("cat >/dev/null; exit 0", "missing agent result: open "),
        ("cat >/dev/null; exit 2", "Codex execution: exit status 2"),
        (
            &commit.replace("\"status\":\"committed\"", "\"status\":"),
            "invalid agent result: ",
        ),
        (
            &commit.replace("\"status\":\"committed\"", "\"status\":\"failed\""),
            "Codex did not complete: done",
        ),
        (
            &commit.replace("fix(sweep):", "fix:"),
            "commit validation failed; ",
        ),
        (
            &commit.replace("Sweep-Run: $run", "Sweep-Run: other"),
            "commit validation failed; ",
        ),
        (
            &format!(
                "{commit}\ngit -C \"$repo\" commit -q --amend -m \"fix(sweep): x\n\nSweep-Run: $run\" && git -C \"$repo\" commit -q --allow-empty -m \"fix(sweep): x\n\nSweep-Run: $run\""
            ),
            "commit validation failed; ",
        ),
        (
            &format!("{commit}\necho left > \"$repo/left\""),
            "commit validation failed; ",
        ),
        (
            &format!("{commit}\ngit -C \"$repo\" switch -qc topic"),
            "commit validation failed; ",
        ),
    ] {
        let (mut fixture, state) = pending();
        fixture.codex(script);
        let config = fixture.config();
        let mut attempt = attempt(&config, state);
        let error = attempt.run(&fixture.context(), &mut sink()).unwrap_err();
        assert!(error.to_string().starts_with(want), "{script}: {error}");
        let log = fs::read_to_string(config.state_dir.join("LOG.md")).unwrap();
        assert!(log.contains(want) && log.contains(&attempt.run_id));
        assert!(attempt.run_directory.join("LOG.md").exists());
        assert_eq!(outcome(&attempt)["success"], false);
        assert!(
            stored(&config).failed_at.is_some(),
            "{script} must cool down"
        );
        assert!(incomplete(&config.state_dir).is_ok(), "{script}");
        let head = attempt.head(&fixture.context()).unwrap();
        let blocked = fs::read_to_string(config.state_dir.join("blocked-head"));
        if head == attempt.baseline {
            assert!(blocked.is_err(), "{script}");
        } else {
            assert_eq!(blocked.unwrap(), format!("{head}\n"), "{script}");
        }
    }
}

#[test]
fn results_tolerate_missing_and_null_fields() {
    let parsed: AgentResult = state::parse(b"{\"status\":null,\"checks\":null}").unwrap();
    assert!(parsed.status.is_empty() && parsed.checks.is_none());
    assert!(state::parse::<AgentResult>(b"{\"status\":1}").is_err());
}

#[test]
fn changed_repositories_are_not_handed_to_an_agent() {
    let (mut fixture, mut state) = pending();
    let launched = fixture.directory().join("launched");
    fixture.codex(&format!("touch '{}'", launched.display()));
    let config = fixture.config();
    state.fingerprint = "old".into();
    let error = attempt(&config, state.clone())
        .execute(&fixture.context(), &mut sink())
        .unwrap_err();
    assert!(error.is_changed());
    assert!(stored(&config).failed_at.is_none());
    let current = inspect_changes(&fixture.context(), &fixture.repo).unwrap();
    state.fingerprint = current.fingerprint;
    run_git(&fixture.context(), &fixture.repo, &["add", "file"]);
    let error = attempt(&config, state)
        .execute(&fixture.context(), &mut sink())
        .unwrap_err();
    assert!(error.is_changed(), "staged work is refused");
    assert!(!launched.exists());
}

#[test]
fn unusable_prompts_and_directories_prevent_the_launch() {
    for mode in ["prompt", "run-directory", "state-write", "log"] {
        let (mut fixture, state) = pending();
        let launched = fixture.directory().join("launched");
        fixture.codex(&format!("touch '{}'", launched.display()));
        let mut config = fixture.config();
        match mode {
            "prompt" => config.agent.prompt = "missing-prompt.md".into(),
            "run-directory" => write(&config.state_dir.join("runs"), "file"),
            "state-write" => write(&config.state_dir.join("state.json.new/child"), "x"),
            _ => fs::create_dir_all(config.state_dir.join("LOG.md")).unwrap(),
        }
        let result = attempt(&config, state).execute(&fixture.context(), &mut sink());
        assert!(result.is_err(), "{mode}");
        assert!(!launched.exists(), "{mode}");
    }
}

#[test]
fn agent_logs_are_kept_with_the_run() {
    let (mut fixture, state) = pending();
    let log = fixture.config().state_dir.join("LOG.md");
    fixture.codex(&format!(
        "cat >/dev/null; printf 'Check missing' > '{}'; exit 1",
        log.display()
    ));
    let config = fixture.config();
    let mut attempt = attempt(&config, state);
    assert!(attempt.run(&fixture.context(), &mut sink()).is_err());
    let kept = attempt.run_directory.join("agent-LOG.md");
    assert_eq!(fs::read_to_string(kept).unwrap(), "Check missing");
    assert!(
        fs::read_to_string(log)
            .unwrap()
            .contains("\"agent_log\": \"Check missing\"")
    );
}

#[test]
fn custom_prompts_replace_the_bundled_one() {
    let (fixture, state) = pending();
    let mut config = fixture.config();
    write(&fixture.repo.join("custom.md"), "custom instructions");
    let absolute = fixture.repo.join("custom.md");
    for path in ["custom.md", absolute.to_str().unwrap()] {
        config.agent.prompt = path.into();
        let prompt = attempt(&config, state.clone())
            .prompt(&fixture.context())
            .unwrap();
        assert!(prompt.starts_with(b"custom instructions\n\nRunner context:\n"));
    }
}

#[test]
fn only_failures_of_the_changes_cool_down() {
    let exit = |code: i32| Error::Exit(ExitStatus::from_raw(code << 8));
    for (name, interrupted, start_failed, error, cools) in [
        ("parent canceled", true, false, Error::Canceled, false),
        ("agent timeout", false, false, Error::DeadlineExceeded, true),
        ("agent killed", false, false, exit(137), true),
        ("missing interpreter", false, false, exit(127), false),
        ("not executable", false, false, exit(126), false),
        ("temporary failure", false, false, exit(75), false),
        ("never started", false, true, exit(1), false),
        ("changed", false, false, Error::Changed, false),
    ] {
        let (fixture, state) = pending();
        let config = fixture.config();
        let mut attempt = attempt(&config, state);
        attempt.run_id = "test".into();
        attempt.run_directory = config.state_dir.join("runs/test");
        attempt.baseline = attempt.head(&fixture.context()).unwrap();
        attempt.interrupted = interrupted;
        attempt.start_failed = start_failed;
        let recorded = attempt.record(&fixture.context(), Err(error), &[], &mut sink());
        assert!(recorded.is_err(), "{name}: the attempt's failure is kept");
        assert_eq!(stored(&config).failed_at.is_some(), cools, "{name}");
    }
}

#[test]
fn a_lost_repository_is_reported() {
    let (fixture, state) = pending();
    let config = fixture.config();
    let mut attempt = attempt(&config, state);
    attempt.run_directory = config.state_dir.join("runs/test");
    attempt.baseline = attempt.head(&fixture.context()).unwrap();
    assert!(attempt.validate(&fixture.context()).is_err(), "root commit");
    fs::remove_dir_all(fixture.repo.join(".git")).unwrap();
    let error = attempt
        .record(
            &fixture.context(),
            Err(Error::message("failed")),
            &[],
            &mut sink(),
        )
        .unwrap_err()
        .to_string();
    assert!(error.starts_with("failed\ngit ["), "{error}");
    assert!(attempt.block_publication(&fixture.context()).is_err());
}

#[test]
fn a_timed_out_agent_blocks_until_reviewed() {
    let (mut fixture, state) = pending();
    let pid = fixture.directory().join("pid");
    fixture.codex(&format!(
        "trap '' TERM; sleep 300 & echo $! > '{}'; wait; wait",
        pid.display()
    ));
    let config = fixture.config();
    let mut attempt = attempt(&config, state);
    attempt.timeout = Duration::from_secs(2);
    let started = Instant::now();
    let error = attempt.run(&fixture.context(), &mut sink()).unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(20));
    assert_eq!(
        error.to_string(),
        "time budget exhausted or canceled; process group terminated: context deadline exceeded"
    );
    assert!(incomplete(&config.state_dir).is_err());
    assert!(attempt.terminated && !attempt.interrupted);
    assert!(stored(&config).failed_at.is_some());
    let marker = fs::read_to_string(config.state_dir.join("incomplete.json")).unwrap();
    assert_eq!(
        marker,
        format!(
            "{{\n  \"baseline\": \"{}\",\n  \"run_id\": \"{}\"\n}}\n",
            attempt.baseline, attempt.run_id
        )
    );
    // The descendant was killed with its group.
    let pid = fs::read_to_string(pid).unwrap();
    let args = ["-o", "stat=", "-p", pid.trim()];
    let ps = std::process::Command::new("ps")
        .args(args)
        .output()
        .unwrap();
    let state = String::from_utf8(ps.stdout).unwrap();
    assert!(
        state.trim().is_empty() || state.trim().starts_with('Z'),
        "{state}"
    );
}

#[test]
fn a_killed_agent_blocks_until_reviewed() {
    let (mut fixture, state) = pending();
    fixture.codex("kill -KILL $$");
    let config = fixture.config();
    let mut attempt = attempt(&config, state);
    let error = attempt.run(&fixture.context(), &mut sink()).unwrap_err();
    assert_eq!(error.to_string(), "Codex execution: signal: killed");
    assert!(incomplete(&config.state_dir).is_err());
    assert_eq!(outcome(&attempt)["exit_code"], -1);
}

#[test]
fn cancellation_before_launch_leaves_no_cooldown() {
    let (mut fixture, state) = pending();
    let launched = fixture.directory().join("launched");
    fixture.codex(&format!("touch '{}'", launched.display()));
    let config = fixture.config();
    let (context, canceller) = Context::cancellable(fixture.environment());
    drop(canceller);
    let error = attempt(&config, state)
        .execute(&context, &mut sink())
        .unwrap_err();
    assert!(error.to_string().contains("context canceled"));
    assert!(stored(&config).failed_at.is_none());
    let job = CodexJob {
        repo: &fixture.repo,
        directory: fixture.directory(),
        schema: Path::new("schema"),
        model: "model",
        effort: "low",
        timeout: Duration::from_secs(60),
    };
    let ended = job.execute(&context, b"");
    assert!(ended.result.is_err() && ended.start_failed && !ended.terminated);
    let job = CodexJob {
        directory: Path::new("/nonexistent"),
        ..job
    };
    assert!(job.execute(&fixture.context(), b"").result.is_err());
    assert!(!launched.exists());
}
