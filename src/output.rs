//! Cycle output: repository prefixes, the cycle log and the unresolved failure report.
use crate::{
    Context, Error, Result,
    config::Config,
    describe_io, files, git, join,
    state::{self, State},
};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, Write},
    path::Path,
    sync::{Mutex, PoisonError},
};

/// Identifies each complete line of a repository's output.
pub struct PrefixWriter<'a> {
    output: &'a mut (dyn Write + Send),
    prefix: Vec<u8>,
    pending: Vec<u8>,
}

impl<'a> PrefixWriter<'a> {
    pub fn new(output: &'a mut (dyn Write + Send), prefix: String) -> Self {
        Self {
            output,
            prefix: prefix.into_bytes(),
            pending: Vec::new(),
        }
    }

    /// Write out an unfinished last line.
    pub fn finish(&mut self) -> Result {
        if self.pending.is_empty() {
            return Ok(());
        }
        self.pending.push(b'\n');
        let line = [&self.prefix[..], &self.pending].concat();
        self.pending.clear();
        self.output.write_all(&line).map_err(Error::Output)
    }
}

impl Write for PrefixWriter<'_> {
    fn write(&mut self, text: &[u8]) -> io::Result<usize> {
        self.pending.extend_from_slice(text);
        while let Some(end) = self.pending.iter().position(|byte| *byte == b'\n') {
            let line = [&self.prefix[..], &self.pending[..=end]].concat();
            self.output.write_all(&line)?;
            self.pending.drain(..=end);
        }
        Ok(text.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.output.flush()
    }
}

/// Copies output to the cycle log.
pub struct Tee<'a> {
    pub output: &'a mut (dyn Write + Send),
    pub log: &'a File,
    pub path: &'a Path,
}

impl Write for Tee<'_> {
    fn write(&mut self, text: &[u8]) -> io::Result<usize> {
        self.output.write_all(text)?;
        self.log.write_all(text).map_err(|error| {
            let text = format!("write {}: {}", self.path.display(), describe_io(&error));
            io::Error::new(error.kind(), text)
        })?;
        Ok(text.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.output.flush()
    }
}

/// Lets concurrent repositories share one output.
pub struct SharedWriter<'a, 'b>(pub &'a Mutex<&'b mut (dyn Write + Send)>);

impl Write for SharedWriter<'_, '_> {
    fn write(&mut self, text: &[u8]) -> io::Result<usize> {
        let mut output = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        output.write_all(text)?;
        Ok(text.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut output = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        output.flush()
    }
}

/// Write one line of output as a single write.
pub fn line(output: &mut (dyn Write + Send), text: &str) -> Result {
    let text = format!("{text}\n");
    output.write_all(text.as_bytes()).map_err(Error::Output)
}

/// Fail while an agent attempt that was forced to end awaits review.
pub fn incomplete(directory: &Path) -> Result {
    let marker = directory.join("incomplete.json");
    match marker.metadata() {
        Ok(_) => Err(Error::message(format!(
            "incomplete agent attempt: stop any surviving agent, review its changes and {}, then remove incomplete.json before retrying",
            directory.display()
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(Error::file("stat", &marker, error)),
    }
}

pub fn status_readiness(config: &Config, state: &State) -> String {
    match incomplete(&config.state_dir) {
        Ok(()) => state.readiness(config.windows(), state::now(), false),
        Err(error) => format!("blocked: {error}"),
    }
}

/// Refresh the failure report from this cycle and the current checkout. The report of a
/// failed attempt stays while the changes it describes remain pending.
pub fn update_cycle_log(context: &Context, config: &Config, failure: Option<&Error>) -> Result {
    let (agent_log, inspection) = match unresolved_report(context, config) {
        Ok(report) => (report, None),
        Err(error) => (None, Some(error)),
    };
    let causes = failure.into_iter().chain(inspection.as_ref());
    let causes: Vec<_> = causes.map(ToString::to_string).collect();
    if !causes.is_empty() {
        let mut details = BTreeMap::new();
        if let Some(log) = agent_log {
            details.insert("agent_failure", String::from_utf8_lossy(&log).into_owned());
        }
        let message = causes.join("\n");
        let logged = state::failure_log(&config.state_dir, "cycle", "", &message, &details);
        return join([inspection, logged.err()]);
    }
    let path = config.state_dir.join("LOG.md");
    match agent_log {
        Some(log) => files::write(&path, &log),
        None => files::remove_if_exists(&path),
    }
}

fn unresolved_report(context: &Context, config: &Config) -> Result<Option<Vec<u8>>> {
    let state = state::load(&config.state_path())?;
    if state.last_run.is_empty() || state.failed_fingerprint.is_empty() {
        return Ok(None);
    }
    let context = context.detached().with_timeout(git::GIT_TIMEOUT);
    let current = git::inspect_changes(&context, &config.repo)?;
    if current.fingerprint != state.failed_fingerprint {
        return Ok(None);
    }
    let runs = config.state_dir.join("runs");
    let report = files::read_if_exists(&runs.join(&state.last_run).join("LOG.md"))?;
    Ok(report.filter(|report| !report.is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Fixture, git as run_git, write};
    use std::{fs, thread};

    #[test]
    fn partial_lines_from_repositories_do_not_mix() {
        let mut bytes = Vec::new();
        {
            let shared = Mutex::new(&mut bytes as &mut (dyn Write + Send));
            let (mut left, mut right) = (SharedWriter(&shared), SharedWriter(&shared));
            let mut a = PrefixWriter::new(&mut left, "[A] ".into());
            let mut b = PrefixWriter::new(&mut right, "[B] ".into());
            a.write_all(b"Build").unwrap();
            b.write_all(b"other\n").unwrap();
            a.write_all(b"ing\nnext").unwrap();
            b.write_all(b"tail").unwrap();
            a.flush().unwrap();
            b.flush().unwrap();
            a.finish().unwrap();
            b.finish().unwrap();
            a.finish().unwrap();
        }
        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            "[B] other\n[A] Building\n[A] next\n[B] tail\n"
        );
    }

    #[test]
    fn a_poisoned_output_stays_usable() {
        let mut bytes = Vec::new();
        {
            let shared = Mutex::new(&mut bytes as &mut (dyn Write + Send));
            thread::scope(|scope| {
                let poisoned = scope.spawn(|| {
                    let _held = shared.lock().unwrap();
                    panic!("poison the output");
                });
                assert!(poisoned.join().is_err());
            });
            let mut writer = SharedWriter(&shared);
            writer.write_all(b"kept").unwrap();
            writer.flush().unwrap();
        }
        assert_eq!(bytes, b"kept");
    }

    #[test]
    fn the_cycle_log_receives_output_and_names_its_failures() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("latest.log");
        let mut bytes = Vec::new();
        let log = files::truncate(&path).unwrap();
        let mut tee = Tee {
            output: &mut bytes,
            log: &log,
            path: &path,
        };
        line(&mut tee, "text").unwrap();
        tee.flush().unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "text\n");
        let read_only = File::open(&path).unwrap();
        let mut tee = Tee {
            output: &mut bytes,
            log: &read_only,
            path: &path,
        };
        let error = line(&mut tee, "more").unwrap_err().to_string();
        assert!(error.starts_with("write ") && error.contains("latest.log: "));
        assert_eq!(bytes, b"text\nmore\n");
    }

    #[test]
    fn agent_reports_outlive_cycle_failures_until_resolved() {
        let fixture = Fixture::new();
        let (context, config) = (fixture.context(), fixture.config());
        write(&config.repo.join("file"), "pending");
        let current = git::inspect_changes(&context, &config.repo).unwrap();
        let state = State {
            last_run: "old".into(),
            fingerprint: current.fingerprint.clone(),
            failed_fingerprint: current.fingerprint,
            ..State::default()
        };
        files::write_json(&config.state_path(), &state).unwrap();
        write(
            &config.state_dir.join("runs/old/LOG.md"),
            "agent unresolved",
        );
        let log = || fs::read_to_string(config.state_dir.join("LOG.md"));
        let failure = Error::message("fetch failed");
        update_cycle_log(&context, &config, Some(&failure)).unwrap();
        assert!(log().unwrap().contains("agent unresolved"));
        assert!(log().unwrap().contains("fetch failed"));
        update_cycle_log(&context, &config, None).unwrap();
        assert_eq!(log().unwrap(), "agent unresolved");
        run_git(&context, &config.repo, &["restore", "file"]);
        let failure = Error::message("another fetch error");
        update_cycle_log(&context, &config, Some(&failure)).unwrap();
        assert!(!log().unwrap().contains("agent unresolved"));
        update_cycle_log(&context, &config, None).unwrap();
        assert!(log().is_err());
    }

    #[test]
    fn inspection_failures_still_update_the_log() {
        let fixture = Fixture::new();
        let (context, config) = (fixture.context(), fixture.config());
        let state = State {
            last_run: "old".into(),
            failed_fingerprint: "pending".into(),
            ..State::default()
        };
        files::write_json(&config.state_path(), &state).unwrap();
        write(&config.repo.join(".git/index"), "broken index");
        let failure = Error::message("current failure");
        assert!(update_cycle_log(&context, &config, Some(&failure)).is_err());
        let log = fs::read_to_string(config.state_dir.join("LOG.md")).unwrap();
        assert!(log.contains("current failure") && log.contains("index"));
    }
}
