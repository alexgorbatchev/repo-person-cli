//! Errors, kept as a tree so that callers can inspect the causes that were joined.
use std::{
    io,
    os::unix::process::ExitStatusExt,
    path::{Path, PathBuf},
    process::ExitStatus,
};

pub type Result<T = ()> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Message(String),
    #[error("{before}{source}{after}")]
    Context {
        before: String,
        source: Box<Error>,
        after: String,
    },
    /// Several failures of one operation, one per line.
    #[error("{}", lines(.0))]
    Joined(Vec<Error>),
    #[error("{}", describe_status(.0))]
    Exit(ExitStatus),
    #[error("{operation} {}: {}", .path.display(), describe_io(.source))]
    File {
        operation: &'static str,
        path: PathBuf,
        source: io::Error,
    },
    /// A failed write to the command's own output.
    #[error("{}", describe_output(.0))]
    Output(io::Error),
    #[error("maintenance already running")]
    Locked,
    #[error("repository changed before launch; no agent started")]
    Changed,
    #[error("context canceled")]
    Canceled,
    #[error("context deadline exceeded")]
    DeadlineExceeded,
}

impl Error {
    pub fn message(text: impl Into<String>) -> Self {
        Self::Message(text.into())
    }

    pub fn file(operation: &'static str, path: &Path, source: io::Error) -> Self {
        Self::File {
            operation,
            path: path.to_owned(),
            source,
        }
    }

    /// Prefix a failure with what was being done.
    pub fn context(self, before: impl Into<String>) -> Self {
        Self::Context {
            before: before.into(),
            source: Box::new(self),
            after: String::new(),
        }
    }

    /// The first match in the tree, depth first.
    fn find<T>(&self, pick: &impl Fn(&Self) -> Option<T>) -> Option<T> {
        if let Some(found) = pick(self) {
            return Some(found);
        }
        match self {
            Self::Context { source, .. } => source.find(pick),
            Self::Joined(errors) => errors.iter().find_map(|error| error.find(pick)),
            _ => None,
        }
    }

    /// The exit code of the first failed process, or -1 when a signal ended it.
    pub fn exit_code(&self) -> Option<i32> {
        self.find(&|error| match error {
            Self::Exit(status) => Some(status.code().unwrap_or(-1)),
            _ => None,
        })
    }

    pub fn is_locked(&self) -> bool {
        self.has(&|error| matches!(error, Self::Locked))
    }

    pub fn is_changed(&self) -> bool {
        self.has(&|error| matches!(error, Self::Changed))
    }

    pub fn is_deadline(&self) -> bool {
        self.has(&|error| matches!(error, Self::DeadlineExceeded))
    }

    fn has(&self, matches: &impl Fn(&Self) -> bool) -> bool {
        self.find(&|error| matches(error).then_some(())).is_some()
    }
}

/// Combine the failures of steps that all ran.
pub fn join(errors: impl IntoIterator<Item = Option<Error>>) -> Result {
    let mut errors: Vec<_> = errors.into_iter().flatten().collect();
    match errors.len() {
        0 => Ok(()),
        1 => Err(errors.remove(0)),
        _ => Err(Error::Joined(errors)),
    }
}

/// Combine two results, keeping both failures.
pub fn merge(first: Result, second: Result) -> Result {
    join([first.err(), second.err()])
}

fn lines(errors: &[Error]) -> String {
    let lines: Vec<_> = errors.iter().map(ToString::to_string).collect();
    lines.join("\n")
}

fn describe_output(error: &io::Error) -> String {
    if error.get_ref().is_some() {
        return error.to_string();
    }
    format!("write /dev/stdout: {}", describe_io(error))
}

/// The operating system's description without Rust's error number suffix.
pub fn describe_io(error: &io::Error) -> String {
    let text = error.to_string();
    match (error.raw_os_error(), text.rfind(" (os error ")) {
        (Some(_), Some(end)) => text[..end].to_lowercase(),
        _ => text,
    }
}

fn describe_status(status: &ExitStatus) -> String {
    if let Some(code) = status.code() {
        return format!("exit status {code}");
    }
    let Some(signal) = status.signal() else {
        return status.to_string();
    };
    let name = signal_name(signal);
    let dumped = if status.core_dumped() {
        " (core dumped)"
    } else {
        ""
    };
    format!("signal: {name}{dumped}")
}

fn signal_name(signal: i32) -> String {
    let name = match signal {
        1 => "hangup",
        2 => "interrupt",
        3 => "quit",
        4 => "illegal instruction",
        5 => "trace/breakpoint trap",
        6 => "aborted",
        8 => "floating point exception",
        9 => "killed",
        11 => "segmentation fault",
        13 => "broken pipe",
        14 => "alarm clock",
        15 => "terminated",
        _ => return format!("signal {signal}"),
    };
    name.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_text_names_codes_and_signals() {
        for (raw, want) in [
            (0x0100, "exit status 1"),
            (1, "signal: hangup"),
            (2, "signal: interrupt"),
            (3 | 0x80, "signal: quit (core dumped)"),
            (4, "signal: illegal instruction"),
            (5, "signal: trace/breakpoint trap"),
            (6, "signal: aborted"),
            (8, "signal: floating point exception"),
            (9, "signal: killed"),
            (11, "signal: segmentation fault"),
            (13, "signal: broken pipe"),
            (14, "signal: alarm clock"),
            (15, "signal: terminated"),
            (40, "signal: signal 40"),
        ] {
            let error = Error::Exit(ExitStatus::from_raw(raw));
            assert_eq!(error.to_string(), want);
        }
        assert_eq!(
            Error::Exit(ExitStatus::from_raw(9)).exit_code(),
            Some(-1),
            "a signal has no exit code"
        );
    }

    #[test]
    fn joined_failures_keep_every_cause() {
        assert!(join([None, None]).is_ok());
        let single = join([None, Some(Error::Locked)]).unwrap_err();
        assert!(matches!(single, Error::Locked));
        let nested = merge(
            Err(Error::Changed.context("outer: ")),
            Err(Error::Joined(vec![
                Error::DeadlineExceeded,
                Error::Exit(ExitStatus::from_raw(75 << 8)),
            ])),
        )
        .unwrap_err();
        assert_eq!(
            nested.to_string(),
            "outer: repository changed before launch; no agent started\ncontext deadline exceeded\nexit status 75"
        );
        assert!(nested.is_changed() && nested.is_deadline() && !nested.is_locked());
        assert_eq!(nested.exit_code(), Some(75));
        assert_eq!(Error::Canceled.exit_code(), None);
    }

    #[test]
    fn system_errors_omit_the_error_number() {
        let error = io::Error::from_raw_os_error(2);
        assert_eq!(
            Error::file("open", Path::new("/x"), error).to_string(),
            "open /x: no such file or directory"
        );
        let full = Error::Output(io::Error::from_raw_os_error(28));
        assert_eq!(
            full.to_string(),
            "write /dev/stdout: no space left on device"
        );
        let nested = Error::Output(io::Error::other("write /log: full"));
        assert_eq!(nested.to_string(), "write /log: full");
    }
}
