//! The environment, cancellation and deadline that every operation runs under.
use crate::{Error, Result};
use crossbeam_channel::{Receiver, Sender, TryRecvError, at, bounded, never};
use std::{
    ffi::{OsStr, OsString},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

/// Environment variables and the executable's own path, captured once so that lookups
/// and children agree, and so that replacing the executable changes neither.
#[derive(Clone, Debug, Default)]
pub struct Environment {
    variables: Vec<(OsString, OsString)>,
    executable: Option<PathBuf>,
}

impl Environment {
    pub fn inherited() -> Self {
        Self {
            variables: std::env::vars_os().collect(),
            executable: std::env::current_exe().ok().map(without_deleted),
        }
    }

    /// Where the running executable was started from.
    pub fn executable(&self) -> Result<&Path> {
        let path = self.executable.as_deref();
        path.ok_or_else(|| Error::message("cannot find the running executable"))
    }

    pub fn get(&self, name: &str) -> Option<&OsStr> {
        let (_, value) = self.variables.iter().find(|(key, _)| key == name)?;
        Some(value)
    }

    /// An empty variable counts as unset.
    pub fn non_empty(&self, name: &str) -> Option<&OsStr> {
        self.get(name).filter(|value| !value.is_empty())
    }

    pub fn set(&mut self, name: &str, value: impl Into<OsString>) {
        self.variables.retain(|(key, _)| key != name);
        self.variables.push((name.into(), value.into()));
    }

    pub fn remove(&mut self, name: &str) {
        self.variables.retain(|(key, _)| key != name);
    }

    pub fn iter(&self) -> impl Iterator<Item = &(OsString, OsString)> {
        self.variables.iter()
    }

    /// `$XDG_STATE_HOME/repo-person`, or the same directory under `~/.local/state`.
    pub fn state_home(&self) -> Result<PathBuf> {
        if let Some(directory) = self.non_empty("XDG_STATE_HOME") {
            let directory = PathBuf::from(directory);
            if !directory.is_absolute() {
                return Err(Error::message("XDG_STATE_HOME must be absolute"));
            }
            return Ok(directory.join("repo-person"));
        }
        let home = self
            .non_empty("HOME")
            .ok_or_else(|| Error::message("$HOME is not defined"))?;
        Ok(PathBuf::from(home).join(".local/state/repo-person"))
    }
}

/// Linux marks the path of an executable that was replaced while it runs.
fn without_deleted(path: PathBuf) -> PathBuf {
    match path.as_os_str().as_bytes().strip_suffix(b" (deleted)") {
        Some(original) => PathBuf::from(OsStr::from_bytes(original)),
        None => path,
    }
}

/// Cancels its context when dropped.
pub struct Canceller {
    _open: Sender<()>,
}

#[derive(Clone)]
pub struct Context {
    environment: Arc<Environment>,
    done: Receiver<()>,
    deadline: Option<Instant>,
}

impl Context {
    /// A context that ends when its canceller is dropped.
    pub fn cancellable(environment: Environment) -> (Self, Canceller) {
        let (open, done) = bounded(0);
        let context = Self {
            environment: Arc::new(environment),
            done,
            deadline: None,
        };
        (context, Canceller { _open: open })
    }

    pub fn background(environment: Environment) -> Self {
        Self {
            environment: Arc::new(environment),
            done: never(),
            deadline: None,
        }
    }

    pub fn environment(&self) -> &Environment {
        &self.environment
    }

    /// The same context, ending no later than `timeout` from now.
    pub fn with_timeout(&self, timeout: Duration) -> Self {
        let mut context = self.clone();
        // A deadline beyond the clock's range never arrives.
        if let Some(deadline) = Instant::now().checked_add(timeout) {
            context.deadline = Some(self.deadline.map_or(deadline, |own| own.min(deadline)));
        }
        context
    }

    /// The same environment without this context's cancellation or deadline, for
    /// work that must finish after an interruption.
    pub fn detached(&self) -> Self {
        Self {
            environment: self.environment.clone(),
            done: never(),
            deadline: None,
        }
    }

    /// Time left, or `None` without a deadline.
    pub fn remaining(&self) -> Option<Duration> {
        self.deadline
            .map(|deadline| deadline.saturating_duration_since(Instant::now()))
    }

    pub fn error(&self) -> Option<Error> {
        if self.done.try_recv() == Err(TryRecvError::Disconnected) {
            return Some(Error::Canceled);
        }
        self.deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
            .then_some(Error::DeadlineExceeded)
    }

    pub fn is_done(&self) -> bool {
        self.error().is_some()
    }

    pub fn check(&self) -> Result {
        self.error().map_or(Ok(()), Err)
    }

    /// Disconnects on cancellation.
    pub(crate) fn cancelled(&self) -> Receiver<()> {
        self.done.clone()
    }

    /// Delivers one message at the deadline.
    pub(crate) fn expired(&self) -> Receiver<Instant> {
        self.deadline.map_or_else(never, at)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellation_and_deadlines_reach_children_but_not_detached_work() {
        let (parent, canceller) = Context::cancellable(Environment::default());
        let child = parent.with_timeout(Duration::from_secs(60));
        assert!(!child.is_done() && child.remaining().is_some());
        let earlier = child.with_timeout(Duration::from_secs(3600));
        assert!(earlier.remaining() <= Some(Duration::from_secs(60)));
        drop(canceller);
        assert!(matches!(child.check(), Err(Error::Canceled)));
        assert!(!child.detached().is_done());
        let expired =
            Context::background(Environment::default()).with_timeout(Duration::from_secs(0));
        assert!(matches!(expired.check(), Err(Error::DeadlineExceeded)));
        let endless = Context::background(Environment::default()).with_timeout(Duration::MAX);
        assert!(endless.remaining().is_none() && endless.check().is_ok());
    }

    #[test]
    fn a_replaced_executable_keeps_its_path() {
        for (path, want) in [
            ("/bin/tool (deleted)", "/bin/tool"),
            ("/bin/tool", "/bin/tool"),
        ] {
            assert_eq!(without_deleted(path.into()), Path::new(want));
        }
        assert_eq!(
            Environment::inherited().executable().unwrap(),
            std::env::current_exe().unwrap()
        );
        assert!(Environment::default().executable().is_err());
    }

    #[test]
    fn state_home_prefers_xdg() {
        let mut environment = Environment::default();
        assert_eq!(
            environment.state_home().unwrap_err().to_string(),
            "$HOME is not defined"
        );
        environment.set("HOME", "/home/dev");
        environment.set("XDG_STATE_HOME", "");
        assert_eq!(
            environment.state_home().unwrap(),
            PathBuf::from("/home/dev/.local/state/repo-person")
        );
        environment.set("XDG_STATE_HOME", "relative");
        assert_eq!(
            environment.state_home().unwrap_err().to_string(),
            "XDG_STATE_HOME must be absolute"
        );
        environment.set("XDG_STATE_HOME", "/state");
        assert_eq!(
            environment.state_home().unwrap(),
            PathBuf::from("/state/repo-person")
        );
        environment.remove("XDG_STATE_HOME");
        assert!(environment.get("XDG_STATE_HOME").is_none());
        assert_eq!(environment.iter().count(), 1);
    }
}
