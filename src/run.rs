//! The maintenance cycle: synchronize, sweep quiet changes, and synchronize again.
use crate::{
    Context, Error, Result, args,
    attempt::Attempt,
    config::Config,
    files,
    git::{eligible, git_value, inspect_changes},
    join, merge,
    output::{PrefixWriter, Tee, incomplete, line, status_readiness, update_cycle_log},
    process::{Output, Process, look_path},
    state::{self, Windows, display_time},
    sync::synchronize,
};
use chrono::{DateTime, FixedOffset};
use serde_json::json;
use std::{
    ffi::{OsStr, OsString},
    fs::File,
    io::{self, Write},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

pub const CYCLE_BUDGET: Duration = Duration::from_secs(20 * 60);
const FINAL_SYNC_BUDGET: Duration = Duration::from_secs(2 * 60);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const AGENT_SLOTS: usize = 3;

impl Config {
    pub fn windows(&self) -> Windows {
        Windows {
            quiet: self.agent.quiet,
            cooldown: self.agent.cooldown,
        }
    }
}

/// Take one of the agent slots that all invocations on this machine share.
pub fn slot(context: &Context) -> Result<files::Lock> {
    let home = context.environment().state_home()?;
    for number in 0..AGENT_SLOTS {
        match files::lock(&home.join(format!("agent-{number}.lock"))) {
            Err(Error::Locked) => {}
            result => return result,
        }
    }
    Err(Error::Locked)
}

/// The lock shared by every worktree of a repository.
fn lock_path(context: &Context, repo: &Path) -> Result<PathBuf> {
    let args = args!["rev-parse", "--path-format=absolute", "--git-common-dir"];
    let common = git_value(context, repo, args)?;
    Ok(Path::new(&common).join("repo-person.lock"))
}

pub fn run(
    context: &Context,
    config: &Config,
    retry: bool,
    output: &mut (dyn Write + Send),
) -> Result {
    let prefix = format!("[{}] ", config.repo.display());
    let mut output = PrefixWriter::new(output, prefix);
    let result = locked_cycle(context, config, retry, &mut output);
    merge(result, output.finish())
}

fn locked_cycle(
    context: &Context,
    config: &Config,
    retry: bool,
    output: &mut PrefixWriter,
) -> Result {
    let context = context.with_timeout(CYCLE_BUDGET);
    let _guard = files::lock(&lock_path(&context, &config.repo)?)?;
    files::create_directory(&config.state_dir)?;
    let path = config.state_dir.join("latest.log");
    let log = files::truncate(&path)?;
    let started = state::now();
    let mut tee = Tee {
        output,
        log: &log,
        path: &path,
    };
    let result = cycle(&context, config, retry, started, &mut tee);
    let logged = update_cycle_log(&context, config, result.as_ref().err());
    let result = merge(result, logged);
    let error = result
        .as_ref()
        .err()
        .map_or_else(String::new, ToString::to_string);
    let summary = json!({
        "started": state::rfc3339(started)?,
        "finished": state::rfc3339(state::now())?,
        "success": result.is_ok(),
        "error": error,
    });
    let recorded = files::write_json(&config.state_dir.join("latest.json"), &summary);
    let result = merge(result, recorded);
    if let Err(error) = &result {
        // The failure itself is already being returned.
        let _ = writeln!(&log, "Failed: {error}");
    }
    result
}

fn cycle(
    context: &Context,
    config: &Config,
    retry: bool,
    started: DateTime<FixedOffset>,
    output: &mut Tee,
) -> Result {
    let repo = &config.repo;
    let heading = format!(
        "Repository: {}\nStarted: {}",
        repo.display(),
        display_time(started)
    );
    line(output, &heading)?;
    incomplete(&config.state_dir)?;
    state::prune(&config.state_dir, SystemTime::now())?;
    let branch = git_value(context, repo, args!["branch", "--show-current"])?;
    if !eligible(context, repo, &branch)? {
        return line(
            output,
            "skipped: staged changes, active Git operation, or detached checkout",
        );
    }
    let mut failures = Vec::new();
    if config.sync {
        let log = config.state_dir.join("sync-before.log");
        failures.push(synchronize(context, config, &branch, &log).err());
    }
    if !context.is_done() && !config.after_sync.is_empty() {
        failures.push(command(context, repo, &config.after_sync, output).err());
    }
    if config.sweep && !context.is_done() {
        failures.push(sweep(context, config, &branch, retry, output).err());
    }
    if config.sync {
        // Commits that are ready must still be published after an interruption.
        let context = context.detached().with_timeout(FINAL_SYNC_BUDGET);
        let log = config.state_dir.join("sync-after.log");
        failures.push(synchronize(&context, config, &branch, &log).err());
    }
    let printed = line(output, &format!("Output: {}", config.state_dir.display()));
    failures.push(context.error());
    failures.push(printed.err());
    join(failures)
}

/// Run a configured command from the repository, keeping its output in order.
pub fn command(
    context: &Context,
    repo: &Path,
    words: &[String],
    output: &mut (dyn Write + Send),
) -> Result {
    let context = context.with_timeout(COMMAND_TIMEOUT);
    let args: Vec<_> = words[1..].iter().map(OsString::from).collect();
    let outcome = Process {
        program: OsStr::new(&words[0]),
        args: &args,
        directory: Some(repo),
        variables: &[],
        stdin: None,
    }
    .run(&context, Output::Merged(output));
    outcome.result.map_err(|error| {
        let words: Vec<_> = words.iter().map(|word| format!("{word:?}")).collect();
        error.context(format!("command [{}]: ", words.join(" ")))
    })
}

pub fn sweep(
    context: &Context,
    config: &Config,
    branch: &OsStr,
    retry: bool,
    output: &mut (dyn Write + Send),
) -> Result {
    let path = config.state_path();
    let mut state = state::load(&path)?;
    if !eligible(context, &config.repo, branch)? {
        return Ok(());
    }
    let current = inspect_changes(context, &config.repo)?;
    let ready = state.observe(current, config.windows(), state::now(), retry);
    files::write_json(&path, &state)?;
    let readiness = state.readiness(config.windows(), state::now(), retry);
    line(output, &readiness)?;
    if !ready {
        return Ok(());
    }
    let needed = config.agent.timeout + FINAL_SYNC_BUDGET;
    if context.remaining().is_some_and(|left| left < needed) {
        return line(
            output,
            "deferred: insufficient time for agent and final sync",
        );
    }
    let _guard = match slot(context) {
        Err(Error::Locked) => return line(output, "waiting: three agent jobs already running"),
        result => result?,
    };
    let scanner = config.scanner.first().map_or("gitleaks", String::as_str);
    look_path(context, OsStr::new(scanner))?;
    look_path(context, OsStr::new("codex"))?;
    let version = ["codex".to_owned(), "--version".to_owned()];
    command(context, &config.repo, &version, &mut io::sink())
        .map_err(|error| error.context("Codex startup check: "))?;
    Attempt::new(config, branch, state, config.agent.timeout).execute(context, output)
}

pub fn status(context: &Context, config: &Config, output: &mut (dyn Write + Send)) -> Result {
    let mut state = state::load(&config.state_path())?;
    let current = inspect_changes(context, &config.repo)?;
    state.observe(current, config.windows(), state::now(), false);
    let active = activity(context, &config.repo)?;
    let events = if state.last_run.is_empty() {
        "none".into()
    } else {
        let runs = config.state_dir.join("runs");
        let events = runs.join(&state.last_run).join("events.jsonl");
        events.display().to_string()
    };
    let latest = state.last_attempt.map_or("never".into(), display_time);
    let text = format!(
        "Repository: {}\nActivity: {active}\nState: {}\nLatest attempt: {latest}\nOutput: {}\nEvents: {events}",
        config.repo.display(),
        status_readiness(config, &state),
        config.state_dir.display(),
    );
    line(output, &text)
}

pub fn logs(config: &Config, output: &mut (dyn Write + Send)) -> Result {
    let path = config.state_dir.join("latest.log");
    let mut file = File::open(&path).map_err(|error| Error::file("open", &path, error))?;
    let mut text = Vec::new();
    io::copy(&mut file, &mut text).map_err(|error| Error::file("read", &path, error))?;
    output.write_all(&text).map_err(Error::Output)
}

fn activity(context: &Context, repo: &Path) -> Result<&'static str> {
    let locked = files::is_locked(&lock_path(context, repo)?)?;
    Ok(if locked { "running" } else { "idle" })
}

#[cfg(test)]
mod tests;
