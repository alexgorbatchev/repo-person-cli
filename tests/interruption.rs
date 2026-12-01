//! Signals, locks and closed pipes, observed from outside the process.
mod common;

use common::{COMMIT_SCRIPT, Fixture, wait_for};
use std::{
    fs,
    io::Read,
    os::unix::process::ExitStatusExt,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

const SIGPIPE: i32 = 13;

fn signal(child: &Child, name: &str) {
    let pid = child.id().to_string();
    let status = Command::new("kill").args(["-s", name, &pid]).status();
    assert!(status.unwrap().success());
}

/// Whether a process is gone, or dead and not yet reaped by whoever adopted it.
fn ended(pid: &str) -> bool {
    let output = Command::new("ps").args(["-o", "stat=", "-p", pid]).output();
    let state = String::from_utf8(output.unwrap().stdout).unwrap();
    state.trim().is_empty() || state.trim().starts_with('Z')
}

fn stored(fixture: &Fixture) -> serde_json::Value {
    let state = fs::read(fixture.state().join("state.json")).unwrap();
    serde_json::from_slice(&state).unwrap()
}

#[test]
fn signals_end_the_agent_group_and_leave_the_review_marker() {
    for name in ["TERM", "INT", "HUP"] {
        let fixture = Fixture::new();
        let pids = fixture.base.join("pids");
        // The agent ignores termination, so that only escalation can end it.
        fixture.codex(&format!(
            "trap '' TERM\nsleep 300 &\necho \"$$ $!\" > '{0}.new'\nmv '{0}.new' '{0}'\nwait; wait",
            pids.display()
        ));
        fs::write(fixture.repo.join("file"), "pending\n").unwrap();
        let state = fixture.state();
        let before = fixture.published();
        let mut child = fixture
            .repo_person()
            .arg("run")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        wait_for("the agent to start", || pids.exists());
        let status = fixture.run(&["status"]);
        let status = String::from_utf8(status.stdout).unwrap();
        assert!(status.contains("Activity: running\n"), "{status}");
        assert!(state.join("incomplete.json").exists());
        let interrupted = Instant::now();
        signal(&child, name);
        // Further signals do not cut the shutdown short.
        signal(&child, name);
        let mut error = String::new();
        let mut stderr = child.stderr.take().unwrap();
        stderr.read_to_string(&mut error).unwrap();
        let status = child.wait().unwrap();
        assert_eq!(status.code(), Some(1), "{name}: {error}");
        assert!(interrupted.elapsed() < Duration::from_secs(30));
        assert!(
            error.starts_with("[ERROR] time budget exhausted or canceled; "),
            "{error}"
        );
        assert!(error.contains("context canceled"), "{error}");
        for pid in fs::read_to_string(&pids).unwrap().split_whitespace() {
            wait_for("the agent to end", || ended(pid));
        }
        // An interruption is not the changes' fault.
        assert_eq!(stored(&fixture)["failed_at"], "0001-01-01T00:00:00Z");
        assert!(state.join("incomplete.json").exists());
        assert_eq!(fixture.published(), before);
        fixture.codex(COMMIT_SCRIPT);
        for command in ["run", "retry"] {
            let output = fixture.run(&[command]);
            assert_eq!(output.status.code(), Some(1));
            let error = String::from_utf8(output.stderr).unwrap();
            assert!(
                error.starts_with("[ERROR] incomplete agent attempt: "),
                "{error}"
            );
        }
        fs::remove_file(state.join("incomplete.json")).unwrap();
        assert!(fixture.run(&["run"]).status.success());
        assert_eq!(fixture.published(), fixture.head());
        assert_ne!(fixture.published(), before);
    }
}

#[test]
fn a_killed_runner_leaves_the_review_marker_and_no_lock() {
    let fixture = Fixture::new();
    let pid = fixture.base.join("pid");
    fixture.codex(&format!("echo $$ > '{}'\nexec sleep 300", pid.display()));
    fs::write(fixture.repo.join("file"), "pending\n").unwrap();
    let mut child = fixture
        .repo_person()
        .arg("run")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let agent = || {
        fs::read_to_string(&pid)
            .unwrap_or_default()
            .trim()
            .to_owned()
    };
    wait_for("the agent to start", || !agent().is_empty());
    signal(&child, "KILL");
    assert_eq!(child.wait().unwrap().signal(), Some(9));
    // The agent outlives a runner that cannot clean up, which the marker is for.
    let output = fixture.run(&["run"]);
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(
        error.starts_with("[ERROR] incomplete agent attempt: "),
        "{error}"
    );
    let status = fixture.run(&["status"]);
    let status = String::from_utf8(status.stdout).unwrap();
    assert!(
        status.contains("Activity: idle\nState: blocked: "),
        "{status}"
    );
    let killed = Command::new("kill").args(["-s", "KILL", &agent()]).status();
    assert!(killed.unwrap().success());
}

#[test]
fn an_interrupted_command_still_gets_the_final_synchronization() {
    let fixture = Fixture::new();
    let marker = fixture.base.join("committed");
    let script = format!(
        "git add file && git commit -qm finished && touch '{}' && sleep 300",
        marker.display()
    );
    fixture.configure(&format!(
        "sweep = false\nafter_sync = [\"sh\", \"-c\", {script:?}]"
    ));
    fs::write(fixture.repo.join("file"), "pending\n").unwrap();
    let before = fixture.published();
    let mut child = fixture
        .repo_person()
        .args(["run"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_for("the commit", || marker.exists());
    signal(&child, "TERM");
    assert_eq!(child.wait().unwrap().code(), Some(1));
    assert_ne!(fixture.published(), before);
    assert_eq!(fixture.published(), fixture.head());
}

#[test]
fn locks_are_shared_with_other_programs() {
    let fixture = Fixture::new();
    let lock = fixture.repo.join(".git/repo-person.lock");
    assert!(fixture.run(&["run"]).status.success());
    assert!(lock.exists());
    let mut holder = Command::new("perl")
        .args(["-MFcntl=:flock", "-e"])
        .arg("open my $f, '+<', shift or die; flock $f, LOCK_EX or die; $| = 1; print 'held.'; <STDIN>")
        .arg(&lock)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut held = [0; 5];
    let mut stdout = holder.stdout.take().unwrap();
    stdout.read_exact(&mut held).unwrap();
    for (mode, want) in [
        ("0", "[ERROR] maintenance already running\n"),
        ("1", "ERR: maintenance already running\n"),
    ] {
        let output = fixture.repo_person().env("AGENT", mode).arg("run").output();
        let output = output.unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(String::from_utf8(output.stderr).unwrap(), want);
    }
    drop(holder.stdin.take());
    holder.wait().unwrap();
    assert!(fixture.run(&["run"]).status.success());
}

#[test]
fn registered_repositories_run_together_and_fail_apart() {
    let fixture = Fixture::new();
    assert!(fixture.run(&["enable"]).status.success());
    let registry = fixture.base.join("state/repo-person/repositories.json");
    let broken = fixture.base.join("broken");
    let paths = serde_json::to_string(&[&broken, &fixture.repo]).unwrap();
    fs::write(registry, paths).unwrap();
    let output = fixture.run(&["run", "--all"]);
    assert_eq!(output.status.code(), Some(1));
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(
        error.starts_with(&format!("[ERROR] {}: git [", broken.display())),
        "{error}"
    );
    let text = String::from_utf8(output.stdout).unwrap();
    let prefix = format!("[{}] ", fixture.repo.display());
    assert!(text.lines().count() == 4 && text.lines().all(|line| line.starts_with(&prefix)));
}

/// Run through a Perl program that prepares the process before it becomes the tool.
fn run_after(fixture: &Fixture, preparation: &str) -> Command {
    let mut command = fixture.command("perl");
    let program = format!("{preparation}; exec @ARGV or die");
    command.args(["-MPOSIX", "-e", &program, env!("CARGO_BIN_EXE_repo-person")]);
    command
}

#[test]
fn an_inherited_ignored_child_signal_does_not_hide_exit_statuses() {
    let fixture = Fixture::new();
    fixture.codex(COMMIT_SCRIPT);
    fs::write(fixture.repo.join("file"), "pending\n").unwrap();
    let output = run_after(&fixture, "$SIG{CHLD} = 'IGNORE'")
        .arg("run")
        .output();
    let output = output.unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(fixture.published(), fixture.head());
}

#[test]
fn inherited_blocked_signals_still_interrupt() {
    let fixture = Fixture::new();
    let started = fixture.base.join("started");
    let script = format!("touch '{}' && sleep 300", started.display());
    fixture.configure(&format!(
        "sweep = false\nafter_sync = [\"sh\", \"-c\", {script:?}]"
    ));
    let block = "sigprocmask(SIG_BLOCK, POSIX::SigSet->new(SIGTERM, SIGINT, SIGHUP))";
    let mut child = run_after(&fixture, block)
        .arg("run")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_for("the command to start", || started.exists());
    let interrupted = Instant::now();
    signal(&child, "TERM");
    while child.try_wait().unwrap().is_none() {
        if interrupted.elapsed() > Duration::from_secs(60) {
            signal(&child, "KILL");
            panic!("the signal was not delivered");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(child.wait().unwrap().code(), Some(1));
}

#[test]
fn replacing_the_executable_keeps_the_agent_pointed_at_it() {
    let fixture = Fixture::new();
    let binary = fixture.base.join("installed");
    fs::copy(env!("CARGO_BIN_EXE_repo-person"), &binary).unwrap();
    let path = binary.to_str().unwrap();
    let script = format!("cp '{path}' '{path}.new' && mv '{path}.new' '{path}'");
    fixture.configure(&format!("after_sync = [\"sh\", \"-c\", {script:?}]"));
    let prompt = fixture.base.join("prompt");
    fixture.codex(&format!("cat > '{}'; exit 2", prompt.display()));
    fs::write(fixture.repo.join("file"), "pending\n").unwrap();
    let output = fixture.command(&binary).arg("run").output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let prompt = fs::read_to_string(prompt).unwrap();
    assert!(prompt.contains(&format!("\n    \"{path}\",\n")), "{prompt}");
}

#[test]
fn a_closed_pipe_ends_the_command_quietly() {
    let fixture = Fixture::new();
    let mut child = fixture
        .repo_person()
        .args(["completion", "zsh"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let mut error = String::new();
    let mut stderr = child.stderr.take().unwrap();
    stderr.read_to_string(&mut error).unwrap();
    assert_eq!(error, "");
    assert_eq!(child.wait().unwrap().signal(), Some(SIGPIPE));
}
