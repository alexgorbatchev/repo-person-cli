//! Comparison with the last Go revision. Build it from the `go-legacy` branch with
//! `go build -ldflags "-X main.version=<package version>"` and name the executable in
//! `REPO_PERSON_GO`; without it, these tests do nothing.
mod common;

use common::{COMMIT_SCRIPT, Fixture};
use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Output,
};

/// Both implementations, or nothing to compare.
fn implementations() -> Option<[PathBuf; 2]> {
    let go = std::env::var_os("REPO_PERSON_GO")?;
    Some([go.into(), env!("CARGO_BIN_EXE_repo-person").into()])
}

/// What a run did, without the values that differ between any two runs.
#[derive(Debug, Eq, PartialEq)]
struct Observed {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    files: BTreeMap<String, (u32, String)>,
    remote: String,
    local: String,
}

fn run(fixture: &Fixture, binary: &Path, args: &[&str]) -> Output {
    let mut command = fixture.command(binary);
    command.args(args).output().unwrap()
}

fn observe(fixture: &Fixture, binary: &Path, output: &Output) -> Observed {
    let clean = |text: &str| normalize(fixture, binary, text);
    let mut files = BTreeMap::new();
    collect(fixture, binary, &fixture.base.join("state"), &mut files);
    let log = ["log", "--all", "--topo-order", "--format=%s|%b|%D"];
    Observed {
        code: output.status.code(),
        stdout: clean(&String::from_utf8_lossy(&output.stdout)),
        stderr: clean(&String::from_utf8_lossy(&output.stderr)),
        files,
        remote: clean(&fixture.git(&fixture.remote, &log)),
        local: clean(&fixture.git(&fixture.repo, &log)),
    }
}

fn collect(
    fixture: &Fixture,
    binary: &Path,
    directory: &Path,
    files: &mut BTreeMap<String, (u32, String)>,
) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries {
        let path = entry.unwrap().path();
        let metadata = fs::symlink_metadata(&path).unwrap();
        let mode = metadata.permissions().mode() & 0o7777;
        let mut text = String::new();
        if metadata.is_dir() {
            collect(fixture, binary, &path, files);
        } else {
            text = normalize(fixture, binary, &fs::read_to_string(&path).unwrap());
        }
        let name = normalize(fixture, binary, path.to_str().unwrap());
        files.insert(name, (mode, text));
    }
}

/// Replace temporary paths, hashes, identifiers and times with fixed words.
fn normalize(fixture: &Fixture, binary: &Path, text: &str) -> String {
    let text = text
        .replace(binary.to_str().unwrap(), "BINARY")
        .replace(fixture.base.to_str().unwrap(), "BASE");
    let text = replace_hashes(&text);
    let text: Vec<_> = text.split('\n').map(normalize_line).collect();
    text.join("\n")
}

fn replace_hashes(text: &str) -> String {
    let mut replaced = String::new();
    let mut run = String::new();
    for character in text.chars().chain(['\0']) {
        if character.is_ascii_hexdigit() {
            run.push(character);
            continue;
        }
        replaced.push_str(if run.len() >= 40 { "HASH" } else { &run });
        run.clear();
        replaced.push(character);
    }
    replaced.trim_end_matches('\0').to_owned()
}

fn normalize_line(line: &str) -> String {
    let mut words = String::new();
    let mut word = String::new();
    for character in line.chars().chain(['\n']) {
        if character.is_ascii_alphanumeric() || "-:.+".contains(character) {
            word.push(character);
            continue;
        }
        words.push_str(&normalize_word(&word));
        word.clear();
        words.push(character);
    }
    words.trim_end_matches('\n').to_owned()
}

fn normalize_word(word: &str) -> String {
    let core = word.trim_matches(|c: char| ":.-+".contains(c));
    let hexadecimal = |text: &str| text.chars().all(|c| c.is_ascii_hexdigit());
    let digits = core.chars().filter(char::is_ascii_digit).count();
    let dated = core.starts_with("20") && core.len() >= 10 && digits >= 8;
    let timed = core.len() == 5 && core.as_bytes()[2] == b':' && digits == 4;
    // Abbreviated hashes appear in pairs and ranges.
    let hashes = core
        .split("..")
        .all(|part| part.len() >= 7 && hexadecimal(part));
    if dated || timed || hashes && core.len() >= 7 {
        return word.replace(core, "VALUE");
    }
    if core.starts_with("--log-opts") {
        return "RANGE".into();
    }
    word.to_owned()
}

/// Run one scenario with each implementation on its own fixture and compare.
fn compare(name: &str, scenario: impl Fn(&Fixture, &Path) -> Output) {
    let Some(binaries) = implementations() else {
        return;
    };
    let [go, rust] = binaries.map(|binary| {
        let fixture = Fixture::new();
        let output = scenario(&fixture, &binary);
        observe(&fixture, &binary, &output)
    });
    assert!(
        !go.files.is_empty() || go.code.is_some(),
        "{name}: nothing was observed"
    );
    for (path, file) in go.files.iter().chain(&rust.files) {
        let both = [go.files.get(path), rust.files.get(path)];
        assert_eq!(both, [Some(file); 2], "{name}: {path}");
    }
    assert_eq!(go.local, rust.local, "{name}");
    assert_eq!(go.remote, rust.remote, "{name}");
    assert_eq!(go, rust, "{name}");
}

fn edit(fixture: &Fixture, text: &str) {
    fs::write(fixture.repo.join("file"), text).unwrap();
}

fn commit(fixture: &Fixture, repo: &Path, name: &str, text: &str) {
    fs::write(repo.join(name), text).unwrap();
    fixture.git(repo, &["add", "."]);
    fixture.git(repo, &["commit", "-qm", text]);
}

fn remote_commit(fixture: &Fixture, name: &str) {
    let other = fixture.base.join("other");
    fixture.git(&fixture.base, &["clone", "-q", "remote", "other"]);
    commit(fixture, &other, name, "remote");
    fixture.git(&other, &["push", "-q"]);
}

#[test]
fn cycles_leave_the_same_output_files_and_history() {
    let scripts = [
        ("success", COMMIT_SCRIPT.to_owned()),
        (
            "agent failure",
            "cat >/dev/null; echo broken >&2; exit 2".into(),
        ),
        ("agent missing interpreter", "exit 127".into()),
        (
            "untraced commit",
            COMMIT_SCRIPT.replace("fix(sweep):", "fix:"),
        ),
        ("missing result", "cat >/dev/null".into()),
        (
            "reported failure",
            COMMIT_SCRIPT.replace("\"status\":\"committed\"", "\"status\":\"failed\""),
        ),
        ("killed agent", "kill -KILL $$".into()),
    ];
    for (name, script) in scripts {
        for repeat in [1, 2] {
            compare(name, |fixture, binary| {
                fixture.codex(&script);
                edit(fixture, "pending <&>\n");
                for _ in 1..repeat {
                    run(fixture, binary, &["run"]);
                }
                run(fixture, binary, &["run"])
            });
        }
        compare(name, |fixture, binary| {
            fixture.codex(&script);
            edit(fixture, "pending\n");
            run(fixture, binary, &["run"]);
            run(fixture, binary, &["retry"]);
            run(fixture, binary, &["status"])
        });
    }
    compare("agent timeout", |fixture, binary| {
        fixture.codex("sleep 300");
        let text = "scanner = [\"true\"]\n[agent]\nquiet = \"1ns\"\ntimeout = \"100ms\"\n";
        commit(fixture, &fixture.repo, "repo-person.toml", text);
        edit(fixture, "pending\n");
        run(fixture, binary, &["run"])
    });
    compare("startup failure", |fixture, binary| {
        fixture.executable("codex", "#!/bin/sh\nexit 127\n");
        edit(fixture, "pending\n");
        run(fixture, binary, &["run"])
    });
    compare("failing command", |fixture, binary| {
        fixture.configure("after_sync = [\"sh\", \"-c\", \"printf out; printf err >&2; exit 3\"]");
        run(fixture, binary, &["run"])
    });
    compare("rejected scan", |fixture, binary| {
        let script = "[\"sh\", \"-c\", \"echo finding; exit 1\"]";
        let text = format!("scanner = {script}\n[agent]\nquiet = \"1ns\"\n");
        commit(fixture, &fixture.repo, "repo-person.toml", &text);
        fixture.codex(COMMIT_SCRIPT);
        edit(fixture, "pending\n");
        run(fixture, binary, &["run"])
    });
    compare("default scanner", |fixture, binary| {
        fixture.executable("gitleaks", "#!/bin/sh\nprintf '%s\\n' \"$@\" \"$PWD\"\n");
        commit(
            fixture,
            &fixture.repo,
            "repo-person.toml",
            "sweep = false\n",
        );
        run(fixture, binary, &["run"])
    });
}

#[test]
fn synchronization_decides_the_same() {
    compare("behind", |fixture, binary| {
        remote_commit(fixture, "remote-file");
        run(fixture, binary, &["run"])
    });
    compare("diverged", |fixture, binary| {
        remote_commit(fixture, "remote-file");
        commit(fixture, &fixture.repo, "file", "local");
        run(fixture, binary, &["run"])
    });
    compare("conflict", |fixture, binary| {
        remote_commit(fixture, "file");
        commit(fixture, &fixture.repo, "file", "local");
        run(fixture, binary, &["run"])
    });
    compare("ahead", |fixture, binary| {
        commit(fixture, &fixture.repo, "file", "local");
        run(fixture, binary, &["run"])
    });
    compare("rewound", |fixture, binary| {
        commit(fixture, &fixture.repo, "file", "local");
        fixture.git(&fixture.repo, &["push", "-q"]);
        fixture.git(&fixture.remote, &["update-ref", "refs/heads/main", "main^"]);
        run(fixture, binary, &["run"]);
        run(fixture, binary, &["run"])
    });
    compare("two destinations", |fixture, binary| {
        let set_url = ["remote", "set-url", "--push", "origin", "/different"];
        fixture.git(&fixture.repo, &set_url);
        run(fixture, binary, &["run"])
    });
    compare("rejecting hook", |fixture, binary| {
        commit(fixture, &fixture.repo, "file", "local");
        let hook = fixture.repo.join(".git/hooks/pre-push");
        common::write_executable(&hook, "#!/bin/sh\necho policy-rejected >&2\nexit 1\n");
        run(fixture, binary, &["run"])
    });
    for setup in [
        &["switch", "-q", "--detach"][..],
        &["switch", "-q", "-c", "topic"],
        &["add", "file"],
        &["config", "branch.main.remote", "."],
        &["config", "--unset", "branch.main.merge"],
    ] {
        compare(&setup.join(" "), |fixture, binary| {
            edit(fixture, "pending\n");
            fixture.git(&fixture.repo, setup);
            run(fixture, binary, &["run"])
        });
    }
    compare("unreachable remote", |fixture, binary| {
        fixture.git(
            &fixture.repo,
            &["remote", "set-url", "origin", "/nonexistent"],
        );
        run(fixture, binary, &["run"])
    });
}

#[test]
fn commands_and_errors_read_the_same() {
    let commands: &[&[&str]] = &[
        &["status"],
        &["fingerprint"],
        &["logs"],
        &["init"],
        &["enable"],
        &["disable"],
        &["run", "--all"],
        &["status", "-C", "/"],
        &["init", "-C", "/"],
        &["enable", "-C", "/nonexistent"],
        &["skill"],
        &["--version"],
        &["bogus"],
        &["run", "bogus"],
        &["--bogus"],
        &["-xyz"],
        &["--repo"],
        &["run", "--all=maybe"],
        &["run", "bogus", "--bogus"],
        &["--help", "--bogus"],
    ];
    for args in commands {
        compare(&args.join(" "), |fixture, binary| {
            run(fixture, binary, args)
        });
        compare(&args.join(" "), |fixture, binary| {
            run(fixture, binary, &["enable"]);
            run(fixture, binary, &["run"]);
            let mut command = fixture.command(binary);
            command.env("AGENT", "1").env("HOME", &fixture.base);
            command.args(*args).output().unwrap()
        });
    }
    for text in [
        "bogus = true",
        "sync = 1",
        "state_dir = 5",
        "checks = [\"a\"]",
        "checks = [[1]]",
        "checks = [[]]",
        "scanner = [\"\"]",
        "SYNC = false\nsweep = false\n[agent]\nquiet = \"1ns\"",
        "state_dir = \"state\"",
        "state_dir = \".git/person\"\nsweep = false\n[agent]\nquiet = \"1ns\"",
        "state_dir = \"../state/custom\"\nsweep = false\n[agent]\nquiet = \"1ns\"",
        "agent = 5",
        "[agent]\nquiet = 15",
        "[agent]\nquiet = \"1x\"",
        "[agent]\neffort = \"x\"",
        "[agent]\nmodel = \"\"",
    ] {
        compare(text, |fixture, binary| {
            fs::write(fixture.repo.join("repo-person.toml"), text).unwrap();
            run(fixture, binary, &["status"])
        });
    }
}

/// State written by either implementation means the same to the other, including the
/// fingerprint that a failure's cooldown depends on.
#[test]
fn state_is_interchangeable() {
    let Some([go, rust]) = implementations() else {
        return;
    };
    let fixture = Fixture::new();
    let launches = fixture.base.join("launches");
    fixture.codex(&format!(
        "echo x >> '{}'; cat >/dev/null; exit 2",
        launches.display()
    ));
    edit(&fixture, "pending\n");
    let deep = fixture.repo.join("deep/nested");
    fs::create_dir_all(&deep).unwrap();
    commit(&fixture, &fixture.repo, "deep/nested/file", "nested");
    fs::remove_dir_all(fixture.repo.join("deep")).unwrap();
    edit(&fixture, "pending again\n");
    std::os::unix::fs::symlink("file", fixture.repo.join("link")).unwrap();
    for (name, mode) in [("program", 0o755), ("set-id", 0o6711), ("sticky", 0o1600)] {
        let path = fixture.repo.join(name);
        fs::write(&path, name).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }
    fs::write(fixture.repo.join("naïve name"), "x").unwrap();
    let fingerprints = [&go, &rust].map(|binary| run(&fixture, binary, &["fingerprint"]).stdout);
    assert_eq!(fingerprints[0], fingerprints[1]);
    assert_eq!(fingerprints[0].len(), 65);
    let subdirectory = ["fingerprint", "-C", ".git/.."];
    let fingerprints = [&go, &rust].map(|binary| run(&fixture, binary, &subdirectory).stdout);
    assert_eq!(fingerprints[0], fingerprints[1]);
    for (first, second) in [(&go, &rust), (&rust, &go)] {
        edit(&fixture, &format!("pending {}\n", first.display()));
        let _ = fs::remove_file(&launches);
        assert_eq!(run(&fixture, first, &["run"]).status.code(), Some(1));
        let output = run(&fixture, second, &["run"]);
        assert!(output.status.success(), "{output:?}");
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.contains("waiting: failure cooldown until "), "{text}");
        assert_eq!(fs::read_to_string(&launches).unwrap(), "x\n");
        let statuses = [&go, &rust].map(|binary| run(&fixture, binary, &["status"]).stdout);
        assert_eq!(statuses[0], statuses[1]);
        assert!(run(&fixture, first, &["enable"]).status.success());
        let registry = fixture.base.join("state/repo-person/repositories.json");
        let stored = fs::read(&registry).unwrap();
        assert!(run(&fixture, second, &["enable"]).status.success());
        assert_eq!(fs::read(&registry).unwrap(), stored);
        assert!(run(&fixture, second, &["disable"]).status.success());
        let marker = fixture.state().join("incomplete.json");
        fs::write(&marker, "{}").unwrap();
        let blocked = [&go, &rust].map(|binary| run(&fixture, binary, &["retry"]));
        assert_eq!(blocked[0].stderr, blocked[1].stderr);
        assert_eq!(blocked[0].status.code(), Some(1));
        fs::remove_file(marker).unwrap();
    }
}
