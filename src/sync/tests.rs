use super::*;
use crate::testing::{Fixture, git as run_git, write, write_executable};
use std::{fs, path::PathBuf, time::Duration};

const MAIN: &str = "main";

fn sync(fixture: &Fixture, config: &Config) -> Result {
    let log = config.state_dir.join("scan.log");
    synchronize(&fixture.context(), config, OsStr::new(MAIN), &log)
}

/// Another machine's checkout of the same remote.
fn other(fixture: &Fixture) -> PathBuf {
    let path = fixture.repo.with_file_name("other");
    let remote = fixture.remote.to_str().unwrap();
    let target = path.to_str().unwrap();
    run_git(
        &fixture.context(),
        &fixture.remote,
        &["clone", "-q", remote, target],
    );
    path
}

fn commit(fixture: &Fixture, repo: &Path, name: &str, text: &str) -> String {
    let context = fixture.context();
    write(&repo.join(name), text);
    run_git(&context, repo, &["add", "."]);
    run_git(&context, repo, &["commit", "-qm", text]);
    head(fixture, repo)
}

fn head(fixture: &Fixture, repo: &Path) -> String {
    run_git(&fixture.context(), repo, &["rev-parse", "HEAD"])
}

fn published(fixture: &Fixture) -> String {
    run_git(&fixture.context(), &fixture.remote, &["rev-parse", MAIN])
}

#[test]
fn a_synchronized_checkout_stays_as_it_is() {
    let fixture = Fixture::new();
    let mut config = fixture.config();
    // Nothing is outgoing, so the scanner does not run.
    config.scanner = vec!["false".into()];
    sync(&fixture, &config).unwrap();
}

#[test]
fn local_commits_are_scanned_and_pushed() {
    let fixture = Fixture::new();
    let config = fixture.config();
    let local = commit(&fixture, &fixture.repo, "file", "local");
    sync(&fixture, &config).unwrap();
    assert_eq!(published(&fixture), local);
}

#[test]
fn remote_commits_are_fast_forwarded() {
    let fixture = Fixture::new();
    let config = fixture.config();
    let other = other(&fixture);
    let remote = commit(&fixture, &other, "remote-file", "remote");
    run_git(&fixture.context(), &other, &["push", "-q"]);
    sync(&fixture, &config).unwrap();
    assert_eq!(head(&fixture, &fixture.repo), remote);
}

#[test]
fn divergence_is_rebased_scanned_again_and_pushed_without_force() {
    let mut fixture = Fixture::new();
    let mut config = fixture.config();
    let scans = fixture.directory().join("scans");
    fixture.executable(
        "scanner",
        &format!("#!/bin/sh\necho \"$@\" >> '{}'\n", scans.display()),
    );
    config.scanner = vec!["scanner".into(), "outgoing".into()];
    let other = other(&fixture);
    let remote = commit(&fixture, &other, "remote-file", "remote");
    run_git(&fixture.context(), &other, &["push", "-q"]);
    let local = commit(&fixture, &fixture.repo, "file", "local");
    sync(&fixture, &config).unwrap();
    let rebased = head(&fixture, &fixture.repo);
    assert_ne!(rebased, local);
    assert_eq!(published(&fixture), rebased);
    let parent = run_git(&fixture.context(), &fixture.repo, &["rev-parse", "HEAD^"]);
    assert_eq!(parent, remote, "the remote commit survives");
    let repo = fixture.repo.display();
    assert_eq!(
        fs::read_to_string(scans).unwrap(),
        format!("outgoing {repo} {remote} {local}\noutgoing {repo} {remote} {rebased}\n")
    );
}

#[test]
fn conflicts_abort_the_rebase_and_keep_the_checkout() {
    let fixture = Fixture::new();
    let config = fixture.config();
    let other = other(&fixture);
    let remote = commit(&fixture, &other, "file", "remote");
    run_git(&fixture.context(), &other, &["push", "-q"]);
    let local = commit(&fixture, &fixture.repo, "file", "local");
    let error = sync(&fixture, &config).unwrap_err().to_string();
    assert!(error.contains("rebase --no-autostash"), "{error}");
    assert_eq!(head(&fixture, &fixture.repo), local);
    assert_eq!(published(&fixture), remote);
    assert!(!fixture.repo.join(".git/rebase-merge").exists());
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file")).unwrap(),
        "local"
    );
}

#[test]
fn an_interrupted_rebase_is_aborted() {
    let fixture = Fixture::new();
    let mut config = fixture.config();
    config.scanner = vec!["true".into()];
    let other = other(&fixture);
    commit(&fixture, &other, "remote-file", "remote");
    run_git(&fixture.context(), &other, &["push", "-q"]);
    let local = commit(&fixture, &fixture.repo, "file", "local");
    let marker = fixture.directory().join("rebasing");
    let hook = fixture.repo.join(".git/hooks/pre-rebase");
    write_executable(
        &hook,
        &format!("#!/bin/sh\ntouch '{}'\nsleep 30\n", marker.display()),
    );
    let (context, canceller) = Context::cancellable(fixture.environment());
    std::thread::scope(|scope| {
        scope.spawn(move || {
            while !marker.exists() {
                std::thread::sleep(Duration::from_millis(10));
            }
            drop(canceller);
        });
        let log = config.state_dir.join("scan.log");
        let result = synchronize(&context, &config, OsStr::new(MAIN), &log);
        assert!(result.is_err());
    });
    assert_eq!(head(&fixture, &fixture.repo), local);
    assert!(!fixture.repo.join(".git/rebase-merge").exists());
    assert!(!fixture.repo.join(".git/index.lock").exists());
    fs::remove_file(hook).unwrap();
    sync(&fixture, &config).unwrap();
    assert_eq!(published(&fixture), head(&fixture, &fixture.repo));
}

#[test]
fn unclean_checkouts_are_left_alone() {
    let fixture = Fixture::new();
    let mut config = fixture.config();
    config.scanner = vec!["false".into()];
    let context = fixture.context();
    let repo = &fixture.repo;
    let local = commit(&fixture, repo, "file", "local");
    let before = published(&fixture);
    write(&repo.join("file"), "dirty");
    sync(&fixture, &config).unwrap();
    run_git(&context, repo, &["add", "file"]);
    sync(&fixture, &config).unwrap();
    run_git(&context, repo, &["restore", "--staged", "file"]);
    run_git(&context, repo, &["restore", "file"]);
    write(&repo.join("untracked"), "new");
    sync(&fixture, &config).unwrap();
    fs::remove_file(repo.join("untracked")).unwrap();
    run_git(&context, repo, &["switch", "-q", "--detach"]);
    sync(&fixture, &config).unwrap();
    run_git(&context, repo, &["switch", "-q", "-c", "topic"]);
    sync(&fixture, &config).unwrap();
    assert_eq!(head(&fixture, repo), local);
    assert_eq!(published(&fixture), before);
}

#[test]
fn checkouts_that_move_during_synchronization_are_not_published() {
    for (stage, want) in [
        ("fetch", "checkout changed during fetch"),
        ("rebase", "checkout changed during scan"),
        ("push", "checkout changed before push"),
    ] {
        let mut fixture = Fixture::new();
        let mut config = fixture.config();
        let other = other(&fixture);
        if stage == "rebase" {
            commit(&fixture, &other, "remote-file", "remote");
            run_git(&fixture.context(), &other, &["push", "-q"]);
        }
        let local = commit(&fixture, &fixture.repo, "file", "local");
        let before = published(&fixture);
        let edit = format!("echo edit > '{}/file'", fixture.repo.display());
        if stage == "fetch" {
            // The transport program runs for the fetch.
            fixture.executable(
                "upload",
                &format!("#!/bin/sh\n{edit}\nexec git-upload-pack \"$@\"\n"),
            );
            let upload = fixture.directory().join("bin/upload");
            let upload = upload.to_str().unwrap();
            let setting = ["config", "remote.origin.uploadpack", upload];
            run_git(&fixture.context(), &fixture.repo, &setting);
        } else {
            config.scanner = vec!["sh".into(), "-c".into(), edit];
        }
        let error = sync(&fixture, &config).unwrap_err().to_string();
        assert_eq!(error, want);
        assert_eq!(head(&fixture, &fixture.repo), local);
        assert_eq!(published(&fixture), before);
    }
}

#[test]
fn rejected_scans_withhold_publication() {
    let fixture = Fixture::new();
    let mut config = fixture.config();
    let before = published(&fixture);
    let local = commit(&fixture, &fixture.repo, "file", "local");
    config.scanner = vec!["sh".into(), "-c".into(), "echo finding; exit 1".into()];
    let error = sync(&fixture, &config).unwrap_err().to_string();
    let log = config.state_dir.join("scan.log");
    let want = format!(
        "outgoing scanner failed: exit status 1; see {}",
        log.display()
    );
    assert_eq!(error, want);
    assert_eq!(fs::read_to_string(log).unwrap(), "finding\n");
    config.scanner = vec!["repo-person-missing-scanner".into()];
    assert!(sync(&fixture, &config).is_err());
    assert_eq!(head(&fixture, &fixture.repo), local);
    assert_eq!(published(&fixture), before);
}

#[test]
fn the_default_scanner_is_redacted_gitleaks_over_outgoing_commits() {
    let mut fixture = Fixture::new();
    let mut config = fixture.config();
    config.scanner.clear();
    fixture.executable("gitleaks", "#!/bin/sh\nprintf '%s\\n' \"$@\"\n");
    let base = head(&fixture, &fixture.repo);
    let local = commit(&fixture, &fixture.repo, "file", "local");
    sync(&fixture, &config).unwrap();
    assert_eq!(
        fs::read_to_string(config.state_dir.join("scan.log")).unwrap(),
        format!(
            "git\n--redact\n--no-banner\n--log-opts={base}..{local}\n{}\n",
            fixture.repo.display()
        )
    );
}

#[test]
fn scanner_logs_must_be_writable() {
    let fixture = Fixture::new();
    let file = fixture.directory().join("occupied");
    write(&file, "x");
    let (base, head) = (OsStr::new("base"), OsStr::new("head"));
    let scanner = ["true".to_owned()];
    let log = file.join("log");
    let context = fixture.context();
    assert!(scan(&context, &fixture.repo, &scanner, base, head, &log).is_err());
}

#[test]
fn push_and_fetch_must_share_one_destination() {
    let fixture = Fixture::new();
    let config = fixture.config();
    let context = fixture.context();
    let set_url = ["remote", "set-url", "--push", "origin", "/different"];
    run_git(&context, &fixture.repo, &set_url);
    let want = "fetch and push must use the same single destination";
    assert_eq!(sync(&fixture, &config).unwrap_err().to_string(), want);
    let remote = fixture.remote.to_str().unwrap();
    run_git(
        &context,
        &fixture.repo,
        &["remote", "set-url", "--push", "origin", remote],
    );
    let add_url = ["remote", "set-url", "--add", "origin", "/second"];
    run_git(&context, &fixture.repo, &add_url);
    assert_eq!(sync(&fixture, &config).unwrap_err().to_string(), want);
}

#[test]
fn rewound_upstreams_are_refused_every_time() {
    let fixture = Fixture::new();
    let config = fixture.config();
    let base = head(&fixture, &fixture.repo);
    let next = commit(&fixture, &fixture.repo, "file", "next");
    run_git(&fixture.context(), &fixture.repo, &["push", "-q"]);
    let rewind = ["update-ref", "refs/heads/main", &base];
    run_git(&fixture.context(), &fixture.remote, &rewind);
    for _ in 0..2 {
        let error = sync(&fixture, &config).unwrap_err().to_string();
        assert!(error.contains("rewound"), "{error}");
    }
    assert_eq!(head(&fixture, &fixture.repo), next);
    assert_eq!(published(&fixture), base);
}

#[test]
fn a_first_fetch_needs_no_remote_tracking_reference() {
    let fixture = Fixture::new();
    let config = fixture.config();
    let delete = ["update-ref", "-d", "refs/remotes/origin/main"];
    run_git(&fixture.context(), &fixture.repo, &delete);
    let local = commit(&fixture, &fixture.repo, "file", "local");
    sync(&fixture, &config).unwrap();
    assert_eq!(published(&fixture), local);
}

#[test]
fn a_competing_push_is_rejected_by_the_remote() {
    let mut fixture = Fixture::new();
    let mut config = fixture.config();
    let other = other(&fixture);
    let local = commit(&fixture, &fixture.repo, "file", "local");
    let remote = commit(&fixture, &other, "remote-file", "remote");
    fixture.executable(
        "scanner",
        &format!("#!/bin/sh\ngit -C '{}' push -q\n", other.display()),
    );
    config.scanner = vec!["scanner".into()];
    let error = sync(&fixture, &config).unwrap_err().to_string();
    assert!(error.contains("[rejected]"), "{error}");
    assert_eq!(published(&fixture), remote);
    assert_eq!(head(&fixture, &fixture.repo), local);
}

#[test]
fn unreviewed_agent_work_is_never_published() {
    let fixture = Fixture::new();
    let config = fixture.config();
    let before = published(&fixture);
    let orphan = commit(&fixture, &fixture.repo, "file", "orphan");
    let blocked = config.state_dir.join("blocked-head");
    write(&blocked, &format!("{orphan}\n"));
    let error = sync(&fixture, &config).unwrap_err().to_string();
    assert!(error.starts_with("publication blocked by an unvalidated agent commit; review "));
    write(&blocked, "unknown\n");
    assert!(sync(&fixture, &config).is_err());
    fs::remove_file(&blocked).unwrap();
    fs::create_dir(&blocked).unwrap();
    assert!(sync(&fixture, &config).is_err());
    fs::remove_dir(&blocked).unwrap();
    let marker = config.state_dir.join("incomplete.json");
    write(&marker, "{}");
    assert!(
        sync(&fixture, &config)
            .unwrap_err()
            .to_string()
            .starts_with("incomplete agent attempt: ")
    );
    assert_eq!(published(&fixture), before);
    fs::remove_file(marker).unwrap();
    // A commit that is no longer in the history blocks nothing.
    run_git(
        &fixture.context(),
        &fixture.repo,
        &["reset", "-q", "--hard", "HEAD^"],
    );
    write(&blocked, &format!("{orphan}\n"));
    let local = commit(&fixture, &fixture.repo, "file", "reviewed");
    sync(&fixture, &config).unwrap();
    assert_eq!(published(&fixture), local);
}

#[test]
fn unreachable_remotes_are_reported() {
    let fixture = Fixture::new();
    let config = fixture.config();
    fs::remove_dir_all(&fixture.remote).unwrap();
    let error = sync(&fixture, &config).unwrap_err().to_string();
    assert!(error.contains("git [fetch "), "{error}");
}
