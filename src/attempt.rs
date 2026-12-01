//! One agent attempt: launch, validation of its commit, and the record it leaves.
use crate::{
    Context, Error, Result, args,
    config::{Config, hex},
    describe_io, files,
    git::{Changes, GIT_TIMEOUT, eligible, git_value, inspect_changes},
    join, merge,
    output::line,
    process::{Output, Process},
    state::{self, State, failure_log, null_default},
    sync::scan,
};
use regex_lite::Regex;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    ffi::{OsStr, OsString},
    io::Write,
    path::{Path, PathBuf},
    time::Duration,
};

const SCHEMA: &[u8] = include_bytes!("../prompts/commit-sweep.schema.json");
const COMMIT_SUBJECT: &str = r"^[a-z]+\(sweep\): .+";
/// Exit codes of an agent that could not start: temporary failure, not executable and
/// not found.
const STARTUP_EXIT_CODES: [i32; 3] = [75, 126, 127];

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
struct AgentResult {
    #[serde(deserialize_with = "null_default")]
    status: String,
    #[serde(deserialize_with = "null_default")]
    summary: String,
    checks: Option<Vec<String>>,
    #[serde(deserialize_with = "null_default")]
    repairs: String,
    #[serde(deserialize_with = "null_default")]
    remaining: String,
}

/// What a failure log reports beside the message.
#[derive(Serialize)]
struct Details {
    #[serde(skip_serializing_if = "Option::is_none")]
    agent_log: Option<String>,
    result: AgentResult,
}

pub struct Attempt<'a> {
    config: &'a Config,
    branch: &'a OsStr,
    state: State,
    timeout: Duration,
    run_id: String,
    run_directory: PathBuf,
    /// The commit the attempt started from, empty until it is known.
    baseline: String,
    exit: i32,
    start_failed: bool,
    terminated: bool,
    interrupted: bool,
    result: AgentResult,
}

impl<'a> Attempt<'a> {
    pub fn new(config: &'a Config, branch: &'a OsStr, state: State, timeout: Duration) -> Self {
        Self {
            config,
            branch,
            state,
            timeout,
            run_id: String::new(),
            run_directory: PathBuf::new(),
            baseline: String::new(),
            exit: -1,
            start_failed: true,
            terminated: false,
            interrupted: false,
            result: AgentResult::default(),
        }
    }

    pub fn execute(mut self, context: &Context, output: &mut (dyn Write + Send)) -> Result {
        self.run(context, output)
    }

    fn run(&mut self, context: &Context, output: &mut (dyn Write + Send)) -> Result {
        let mut random = [0; 4];
        getrandom::fill(&mut random).map_err(|error| Error::message(error.to_string()))?;
        let time = state::now().to_utc().format("%Y%m%dT%H%M%SZ");
        self.run_id = format!("{time}-{}", hex(&random));
        self.run_directory = self.config.state_dir.join("runs").join(&self.run_id);
        files::create_directory(&self.run_directory)?;
        let _active = files::lock(&self.run_directory.join("active.lock"))?;
        let previous = files::read_if_exists(&self.log_path());
        let (previous, attempted) = match previous {
            Ok(log) => {
                let attempted = self.attempt(context, output);
                (log.unwrap_or_default(), attempted)
            }
            Err(error) => (Vec::new(), Err(error)),
        };
        self.interrupted |= context.is_done();
        self.record(context, attempted, &previous, output)
    }

    fn log_path(&self) -> PathBuf {
        self.config.state_dir.join("LOG.md")
    }

    fn incomplete_path(&self) -> PathBuf {
        self.config.state_dir.join("incomplete.json")
    }

    fn head(&self, context: &Context) -> Result<String> {
        let head = git_value(context, &self.config.repo, args!["rev-parse", "HEAD"])?;
        Ok(head.to_string_lossy().into_owned())
    }

    fn attempt(&mut self, context: &Context, output: &mut (dyn Write + Send)) -> Result {
        let repo = &self.config.repo;
        self.baseline = self.head(context)?;
        self.state.last_attempt = Some(state::now());
        self.state.last_run.clone_from(&self.run_id);
        // Persist before launch: interruption must not cause an immediate repeated
        // attempt.
        self.state
            .failed_fingerprint
            .clone_from(&self.state.fingerprint);
        self.state.failed_at = Some(state::now());
        files::write_json(&self.config.state_path(), &self.state)?;

        let eligible = eligible(context, repo, self.branch)?;
        let current = inspect_changes(context, repo)?;
        if !eligible || current.fingerprint != self.state.fingerprint {
            return Err(Error::Changed);
        }
        let prompt = self.prompt()?;
        files::write(&self.run_directory.join("prompt.md"), &prompt)?;
        // The run's directory identifies the attempt when its notice cannot be shown.
        let _ = line(output, &format!("Codex sweep {}", self.run_id));
        let marker = json!({"run_id": self.run_id, "baseline": self.baseline});
        files::write_json(&self.incomplete_path(), &marker)?;
        self.run_codex(context, &prompt)?;
        let data = files::read(&self.run_directory.join("result.json"))
            .map_err(|error| error.context("missing agent result: "))?;
        self.result = state::parse_object(&data)
            .map_err(|error| Error::message(format!("invalid agent result: {error}")))?;
        if self.result.status != "committed" {
            return Err(Error::message(format!(
                "Codex did not complete: {}",
                self.result.summary
            )));
        }
        match self.validate(context) {
            Ok(()) => Ok(()),
            invalid => merge(invalid, self.block_publication(context)),
        }
    }

    fn prompt(&self) -> Result<Vec<u8>> {
        let mut prompt = self.config.prompt()?;
        let binary =
            std::env::current_exe().map_err(|error| Error::message(describe_io(&error)))?;
        let repo = &self.config.repo;
        let seconds = self.timeout.as_secs_f64();
        // Whole seconds are written as integers.
        let budget = if self.timeout.subsec_nanos() == 0 {
            json!(self.timeout.as_secs())
        } else {
            json!(seconds)
        };
        let runner = json!({
            "repository": repo.to_string_lossy(),
            "branch": self.branch.to_string_lossy(),
            "starting_head": self.baseline,
            "run_id": self.run_id,
            "fingerprint": self.state.fingerprint,
            "log_directory": self.config.state_dir.to_string_lossy(),
            "budget_seconds": budget,
            "checks": self.config.checks,
            "observation_command_argv":
                [&binary.to_string_lossy(), "fingerprint", "--repo", &repo.to_string_lossy()],
        });
        let runner = files::to_json(&runner)?;
        prompt.extend_from_slice(format!("\n\nRunner context:\n{runner}\n").as_bytes());
        Ok(prompt)
    }

    fn run_codex(&mut self, context: &Context, prompt: &[u8]) -> Result {
        let schema = self.run_directory.join("schema.json");
        files::write(&schema, SCHEMA)?;
        let job = CodexJob {
            repo: &self.config.repo,
            directory: &self.run_directory,
            schema: &schema,
            model: &self.config.agent.model,
            effort: &self.config.agent.effort,
            timeout: self.timeout,
        };
        let ended = job.execute(context, prompt);
        self.exit = ended.exit;
        self.interrupted = context.is_done();
        self.start_failed = ended.start_failed;
        self.terminated = ended.terminated;
        ended.result
    }

    /// Accept exactly one traced commit on top of the baseline in a clean checkout.
    fn validate(&self, context: &Context) -> Result {
        let repo = &self.config.repo;
        let parent = git_value(context, repo, args!["rev-parse", "HEAD^"])?;
        let message = git_value(context, repo, args!["log", "-1", "--format=%B"])?;
        let message = message.to_string_lossy();
        let footer = format!("Sweep-Run: {}", self.run_id);
        let subject =
            Regex::new(COMMIT_SUBJECT).map_err(|error| Error::message(error.to_string()))?;
        let traced = subject.is_match(&message) && message.split('\n').any(|line| line == footer);
        let eligible = eligible(context, repo, self.branch)?;
        let pending = inspect_changes(context, repo)?;
        if parent != OsStr::new(&self.baseline)
            || !traced
            || !eligible
            || !pending.fingerprint.is_empty()
        {
            return Err(Error::message(
                "commit validation failed; expected one traced commit and a clean tracking checkout",
            ));
        }
        scan(
            context,
            repo,
            &self.config.scanner,
            OsStr::new(&self.baseline),
            OsStr::new("HEAD"),
            &self.run_directory.join("gitleaks.log"),
        )
    }

    /// Withhold a commit the attempt left behind from publication.
    fn block_publication(&self, context: &Context) -> Result {
        let head = self.head(context)?;
        if head == self.baseline {
            return Ok(());
        }
        let path = self.config.state_dir.join("blocked-head");
        files::write(&path, format!("{head}\n").as_bytes())
    }

    /// Leave the outcome behind, whatever happened. Returns the attempt's failure
    /// together with any failure to record it.
    fn record(
        &mut self,
        context: &Context,
        attempted: Result,
        previous_log: &[u8],
        output: &mut (dyn Write + Send),
    ) -> Result {
        let context = context.detached();
        let directory = &self.config.state_dir;
        let log_path = self.log_path();
        let mut problems = Vec::new();
        let mut failure = attempted.as_ref().err().map(ToString::to_string);
        if let Some(text) = &mut failure
            && !self.baseline.is_empty()
            && let Err(error) = self.block_publication(&context.with_timeout(GIT_TIMEOUT))
        {
            *text = format!("{text}\n{error}");
            problems.push(Some(error));
        }
        let now = state::now();
        let message = failure.clone().unwrap_or("Committed successfully".into());
        if failure.is_some() {
            let mut details = Details {
                agent_log: None,
                result: self.result.clone(),
            };
            match files::read_if_exists(&log_path) {
                Ok(Some(log)) if log != previous_log => {
                    details.agent_log = Some(String::from_utf8_lossy(&log).into_owned());
                    let copy = self.run_directory.join("agent-LOG.md");
                    problems.push(files::write(&copy, &log).err());
                }
                Ok(_) => {}
                Err(error) => problems.push(Some(error)),
            }
            for directory in [&self.run_directory, directory] {
                let logged =
                    failure_log(directory, &self.run_id, &self.baseline, &message, &details);
                problems.push(logged.err());
            }
        } else {
            let _ = line(output, &message);
            problems.push(files::remove_if_exists(&log_path).err());
        }
        // A timeout may have left repairs. Cool down that resulting diff, not the old
        // one.
        let inspection = context.with_timeout(GIT_TIMEOUT);
        let after = match inspect_changes(&inspection, &self.config.repo) {
            Ok(after) => after,
            Err(error) => {
                problems.push(Some(error));
                Changes {
                    fingerprint: self.state.fingerprint.clone(),
                    modified: self.state.since,
                }
            }
        };
        self.state.fingerprint.clone_from(&after.fingerprint);
        self.state.since = after.modified;
        if attempted
            .as_ref()
            .is_err_and(|error| self.cools_down(error))
        {
            self.state.failed_fingerprint = after.fingerprint.clone();
            self.state.failed_at = Some(now);
        } else {
            self.state.failed_fingerprint.clear();
            self.state.failed_at = None;
        }
        problems.push(files::write_json(&self.config.state_path(), &self.state).err());
        let outcome = json!({
            "success": failure.is_none(),
            "message": message,
            "exit_code": self.exit,
            "baseline": self.baseline,
            "fingerprint": after.fingerprint,
        });
        let path = self.run_directory.join("outcome.json");
        problems.push(files::write_json(&path, &outcome).err());
        let mut recorded = join(problems);
        if recorded.is_ok() && !self.terminated {
            recorded = files::remove_if_exists(&self.incomplete_path());
        }
        merge(attempted, recorded)
    }

    /// Whether a failure says something about the changes themselves, rather than about
    /// the checkout, the machine or an interruption.
    fn cools_down(&self, error: &Error) -> bool {
        !error.is_changed()
            && !self.interrupted
            && !self.start_failed
            && !error
                .exit_code()
                .is_some_and(|code| STARTUP_EXIT_CODES.contains(&code))
    }
}

struct CodexJob<'a> {
    repo: &'a Path,
    directory: &'a Path,
    schema: &'a Path,
    model: &'a str,
    effort: &'a str,
    timeout: Duration,
}

struct Ended {
    exit: i32,
    start_failed: bool,
    /// Forced to end, so that a descendant may still be working.
    terminated: bool,
    result: Result,
}

impl CodexJob<'_> {
    fn execute(&self, context: &Context, prompt: &[u8]) -> Ended {
        let context = context.with_timeout(self.timeout);
        let mut ended = Ended {
            exit: -1,
            start_failed: true,
            terminated: false,
            result: Ok(()),
        };
        let streams =
            files::create_stream(&self.directory.join("events.jsonl")).and_then(|events| {
                Ok((
                    events,
                    files::create_stream(&self.directory.join("stderr.log"))?,
                ))
            });
        let (events, stderr) = match streams {
            Ok(streams) => streams,
            Err(error) => {
                ended.result = Err(error);
                return ended;
            }
        };
        let effort = format!("model_reasoning_effort={:?}", self.effort);
        let result = self.directory.join("result.json");
        let args: &[OsString] = args![
            "exec",
            "-C",
            self.repo,
            "-m",
            self.model,
            "-c",
            effort,
            "-c",
            "approval_policy=\"never\"",
            "--sandbox",
            "danger-full-access",
            "--ephemeral",
            "--json",
            "--output-schema",
            self.schema,
            "-o",
            result,
            "-",
        ];
        let outcome = Process {
            program: OsStr::new("codex"),
            args,
            directory: None,
            variables: &[],
            stdin: Some(prompt),
        }
        .run(&context, Output::Files(events, stderr));
        if let Some(status) = outcome.status {
            ended.start_failed = false;
            ended.exit = status.code().unwrap_or(-1);
            ended.terminated = context.is_done() || ended.exit == -1;
        }
        ended.result = match context.error() {
            Some(error) => {
                Err(error.context("time budget exhausted or canceled; process group terminated: "))
            }
            None => outcome
                .result
                .map_err(|error| error.context("Codex execution: ")),
        };
        ended
    }
}

#[cfg(test)]
mod tests;
