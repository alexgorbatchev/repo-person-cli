//! Disposable repositories with local bare remotes, driven through the executable.
#![allow(dead_code, reason = "each test binary uses part of this module")]
use std::{
    ffi::OsString,
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};
use tempfile::TempDir;

pub const COMMIT_SCRIPT: &str = r#"repo=''; output=''
while [ "$#" -gt 0 ]; do
 case "$1" in -C) repo="$2"; shift;; -o) output="$2"; shift;; esac
 shift
done
prompt=$(cat)
run=$(printf '%s' "$prompt" | sed -n 's/.*"run_id": "\([^"]*\)".*/\1/p')
git -C "$repo" add file
git -C "$repo" commit -qm "fix(sweep): complete fixture

Sweep-Run: $run"
printf '{"status":"committed","summary":"done","checks":["fixture"],"repairs":"none","remaining":"none"}' > "$output""#;

pub struct Fixture {
    pub base: PathBuf,
    pub repo: PathBuf,
    pub remote: PathBuf,
    _directory: TempDir,
}

impl Fixture {
    /// A published repository whose configuration accepts quiet changes at once.
    pub fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let base = directory.path().canonicalize().unwrap();
        let fixture = Self {
            repo: base.join("repo"),
            remote: base.join("remote"),
            base,
            _directory: directory,
        };
        fs::create_dir_all(fixture.base.join("bin")).unwrap();
        fs::create_dir_all(&fixture.remote).unwrap();
        fixture.git(&fixture.remote, &["init", "--bare", "-q", "-b", "main"]);
        fixture.git(&fixture.base, &["clone", "-q", "remote", "repo"]);
        fs::write(fixture.repo.join("file"), "original\n").unwrap();
        fixture.configure("");
        fixture.git(&fixture.repo, &["push", "-qu", "origin", "main"]);
        fixture
    }

    /// Commit a configuration with extra top-level settings.
    pub fn configure(&self, settings: &str) {
        let text = format!("scanner = [\"true\"]\n{settings}\n[agent]\nquiet = \"1ns\"\n");
        fs::write(self.repo.join("repo-person.toml"), text).unwrap();
        self.git(&self.repo, &["add", "."]);
        self.git(&self.repo, &["commit", "-qm", "configure"]);
    }

    /// A command that sees nothing of the caller's home, Git configuration or tokens.
    pub fn command(&self, program: impl Into<OsString>) -> Command {
        let path = std::env::var("PATH").unwrap();
        let mut command = Command::new(program.into());
        command
            .env_clear()
            .env(
                "PATH",
                format!("{}:{path}", self.base.join("bin").display()),
            )
            .env("HOME", self.base.join("home"))
            .env("XDG_CONFIG_HOME", self.base.join("config"))
            .env("XDG_STATE_HOME", self.base.join("state"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CEILING_DIRECTORIES", self.base.parent().unwrap())
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .env("TZ", "UTC")
            .current_dir(&self.repo)
            .stdin(Stdio::null());
        // Coverage runs tell the executable where to record its profile.
        for (name, value) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("LLVM_PROFILE") {
                command.env(name, value);
            }
        }
        command
    }

    pub fn repo_person(&self) -> Command {
        self.command(env!("CARGO_BIN_EXE_repo-person"))
    }

    pub fn run(&self, args: &[&str]) -> Output {
        self.repo_person().args(args).output().unwrap()
    }

    pub fn git(&self, directory: &Path, args: &[&str]) -> String {
        let output = self
            .command("git")
            .current_dir(directory)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    pub fn head(&self) -> String {
        self.git(&self.repo, &["rev-parse", "HEAD"])
    }

    pub fn published(&self) -> String {
        self.git(&self.remote, &["rev-parse", "main"])
    }

    /// The repository's state directory.
    pub fn state(&self) -> PathBuf {
        let status = self.run(&["status"]);
        let text = String::from_utf8(status.stdout).unwrap();
        let line = text.lines().find_map(|line| line.strip_prefix("Output: "));
        PathBuf::from(line.unwrap())
    }

    /// Put an executable first on `PATH`.
    pub fn executable(&self, name: &str, script: &str) {
        write_executable(&self.base.join("bin").join(name), script);
    }

    /// Install a stub agent that passes the startup check and then runs `body`.
    pub fn codex(&self, body: &str) {
        self.executable(
            "codex",
            &format!(
                "#!/bin/sh\nset -eu\nif [ \"${{1:-}}\" = \"--version\" ]; then echo codex-test; exit 0; fi\n{body}\n"
            ),
        );
    }
}

/// Write an executable from another process. A test that held it open for writing could
/// share that with a child being started by a parallel test, which would keep it from
/// being executed.
pub fn write_executable(path: &Path, script: &str) {
    let mut writer = Command::new("sh")
        .args(["-c", "cat > \"$1\" && chmod 700 \"$1\"", "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = writer.stdin.take().unwrap();
    input.write_all(script.as_bytes()).unwrap();
    drop(input);
    assert!(writer.wait().unwrap().success());
}

/// Wait for a condition that the program under test brings about.
pub fn wait_for(what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(10));
    }
}
