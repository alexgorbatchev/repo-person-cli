//! Thread creation failing at every point where the program starts a thread.
#![cfg(target_os = "linux")]
mod common;

use common::{COMMIT_SCRIPT, Fixture};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

fn library(fixture: &Fixture) -> PathBuf {
    let library = fixture.base.join("threads.so");
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/threads.c");
    let status = Command::new("cc")
        .args(["-shared", "-fPIC", "-o"])
        .args([&library, &source])
        .arg("-ldl")
        .status();
    assert!(status.unwrap().success());
    library
}

/// Run with thread creations `first..=last` failing once a file matches `pattern`.
fn run(fixture: &Fixture, args: &[&str], pattern: &str, first: usize, last: usize) -> Output {
    fixture
        .repo_person()
        .args(args)
        .env("LD_PRELOAD", library(fixture))
        .env("FAIL_GLOB", pattern)
        .env("FAIL_FIRST", first.to_string())
        .env("FAIL_LAST", last.to_string())
        .output()
        .unwrap()
}

fn error(output: &Output) -> String {
    let error = String::from_utf8(output.stderr.clone()).unwrap();
    assert_eq!(output.status.code(), Some(1), "{error}");
    assert!(
        error.contains("resource temporarily unavailable"),
        "{error}"
    );
    assert!(!error.contains("panicked"), "{error}");
    error
}

#[test]
fn an_agent_that_cannot_be_supervised_is_never_started() {
    // The agent's threads are the first ones after its schema is written.
    for number in [1, 2] {
        let fixture = Fixture::new();
        let started = fixture.base.join("started");
        fixture.codex(&format!("touch '{}'\n{COMMIT_SCRIPT}", started.display()));
        fs::write(fixture.repo.join("file"), "pending\n").unwrap();
        let state = fixture.state();
        let schema = state.join("runs/*/schema.json");
        let before = fixture.head();
        let output = run(&fixture, &["run"], schema.to_str().unwrap(), number, number);
        error(&output);
        assert!(!started.exists(), "thread {number}");
        assert_eq!(fixture.head(), before);
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.contains("] Output: "), "the cycle went on: {text}");
        let latest = fs::read(state.join("latest.json")).unwrap();
        let latest: serde_json::Value = serde_json::from_slice(&latest).unwrap();
        assert_eq!(latest["success"], false);
        assert!(
            !state.join("incomplete.json").exists(),
            "nothing was started"
        );
        assert!(fixture.run(&["run"]).status.success(), "no cooldown");
        assert_eq!(fixture.published(), fixture.head());
        assert_ne!(fixture.head(), before);
    }
}

#[test]
fn git_commands_that_cannot_be_supervised_fail_the_cycle() {
    for number in [1, 2, 3, 10, 20] {
        let fixture = Fixture::new();
        let log = fixture.state().join("latest.log");
        error(&run(
            &fixture,
            &["run"],
            log.to_str().unwrap(),
            number,
            number,
        ));
        let latest = fs::read(fixture.state().join("latest.json")).unwrap();
        let latest: serde_json::Value = serde_json::from_slice(&latest).unwrap();
        assert_eq!(latest["success"], false);
        assert!(fixture.run(&["run"]).status.success());
    }
}

#[test]
fn a_process_without_threads_stops_at_startup() {
    let fixture = Fixture::new();
    let output = run(&fixture, &["status"], "/", 1, 1);
    let error = error(&output);
    assert!(error.starts_with("ERR: cannot handle signals: "), "{error}");
}

#[test]
fn a_batch_needs_no_extra_workers() {
    let fixture = Fixture::new();
    assert!(fixture.run(&["enable"]).status.success());
    // The first thread watches for signals, and the next two would be workers.
    let output = run(&fixture, &["run", "--all"], "/", 2, 3);
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("] Output: "), "{text}");
}
