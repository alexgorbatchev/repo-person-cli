//! Disposable repositories with local bare remotes, and stub agents.
use crate::{
    Context, Environment,
    config::{self, Config},
    git::git_value,
};
use std::{
    ffi::OsString,
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};
use tempfile::TempDir;

/// Commits the pending `file` the way the prompt asks an agent to.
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
    directory: TempDir,
    environment: Environment,
    pub repo: PathBuf,
    pub remote: PathBuf,
}

impl Fixture {
    /// A published repository with a home directory of its own.
    pub fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let base = directory.path().canonicalize().unwrap();
        let environment = isolated(&base);
        let fixture = Self {
            repo: base.join("repo"),
            remote: base.join("remote"),
            directory,
            environment,
        };
        let context = fixture.context();
        fs::create_dir_all(&fixture.remote).unwrap();
        git(
            &context,
            &fixture.remote,
            &["init", "--bare", "-q", "-b", "main"],
        );
        let remote = fixture.remote.to_str().unwrap();
        git(&context, &base, &["clone", "-q", remote, "repo"]);
        let repo = &fixture.repo;
        write(&repo.join("file"), "original\n");
        write(&repo.join(".gitignore"), ".tmp/\n");
        config::init(&context, repo).unwrap();
        git(&context, repo, &["add", "."]);
        git(&context, repo, &["commit", "-qm", "initial"]);
        git(&context, repo, &["push", "-qu", "origin", "main"]);
        fixture
    }

    pub fn directory(&self) -> &Path {
        self.directory.path()
    }

    pub fn environment(&self) -> Environment {
        self.environment.clone()
    }

    pub fn context(&self) -> Context {
        Context::background(self.environment.clone())
    }

    pub fn set(&mut self, name: &str, value: impl Into<OsString>) {
        self.environment.set(name, value);
    }

    /// The repository's configuration, with an accepting scanner and no quiet window.
    pub fn config(&self) -> Config {
        let mut config = config::load(&self.context(), &self.repo).unwrap();
        config.scanner = vec!["true".into()];
        config.agent.quiet = Duration::from_nanos(1);
        config
    }

    /// Put an executable first on `PATH`.
    pub fn executable(&mut self, name: &str, script: &str) {
        let bin = self.directory().join("bin");
        let path = bin.join(name);
        write_executable(&path, script);
        let current = self.environment.get("PATH").unwrap().to_owned();
        let mut paths = vec![bin.clone()];
        paths.extend(std::env::split_paths(&current).filter(|path| *path != bin));
        self.set("PATH", std::env::join_paths(paths).unwrap());
    }

    /// Install a stub agent that passes the startup check and then runs `body`.
    pub fn codex(&mut self, body: &str) {
        self.executable(
            "codex",
            &format!(
                "#!/bin/sh\nset -eu\nif [ \"${{1:-}}\" = \"--version\" ]; then echo codex-test; exit 0; fi\n{body}\n"
            ),
        );
    }
}

/// An environment whose Git sees no configuration or repository outside `base`.
pub fn isolated(base: &Path) -> Environment {
    let mut environment = Environment::inherited();
    for name in [
        "AGENT",
        "COLUMNS",
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_COMMON_DIR",
        "GIT_PREFIX",
        "OPENAI_API_KEY",
    ] {
        environment.remove(name);
    }
    environment.set("HOME", base.join("home"));
    for name in ["CONFIG", "CACHE", "DATA"] {
        let value = base.join(name.to_lowercase());
        environment.set(&format!("XDG_{name}_HOME"), value);
    }
    environment.set("XDG_STATE_HOME", base.join("state"));
    environment.set("GIT_CONFIG_NOSYSTEM", "1");
    environment.set("GIT_CEILING_DIRECTORIES", base.parent().unwrap());
    for role in ["AUTHOR", "COMMITTER"] {
        environment.set(&format!("GIT_{role}_NAME"), "Test");
        environment.set(&format!("GIT_{role}_EMAIL"), "test@example.com");
    }
    environment
}

pub fn git(context: &Context, repo: &Path, args: &[&str]) -> String {
    let args: Vec<_> = args.iter().map(OsString::from).collect();
    let output = git_value(context, repo, &args).unwrap();
    output.into_string().unwrap()
}

/// Write an executable from another process. A test that held it open for writing could
/// share that with a child being started by a parallel test, which would keep it from
/// being executed.
pub fn write_executable(path: &Path, script: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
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

pub fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}
