//! Child processes in their own process groups, ended as a group on cancellation.
use crate::{Context, Error, Result, describe_io, join};
use crossbeam_channel::{after, bounded, never, select};
use rustix::{
    event::{PollFd, PollFlags, poll},
    fs::{Access, AtFlags, CWD, OFlags, accessat, fcntl_getfl, fcntl_setfl},
    io::Errno,
    process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, waitid},
};
use std::{
    ffi::{OsStr, OsString},
    fs::File,
    io::{self, PipeReader, PipeWriter, Read, Write},
    os::unix::{ffi::OsStrExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::Arc,
    thread::{self, Builder, Scope},
    time::Duration,
};

/// How long a terminated group may take to release its locks before it is killed.
const GRACE: Duration = Duration::from_secs(1);
/// How long output may stay open after the process ends or is canceled.
const OUTPUT_DELAY: Duration = Duration::from_secs(2);

pub type Sink<'a> = &'a mut (dyn Write + Send);

pub enum Output<'a> {
    /// Standard output and standard error, kept apart.
    Separate(Sink<'a>, Sink<'a>),
    /// Both streams in the order they were written.
    Merged(Sink<'a>),
    Files(File, File),
}

pub struct Process<'a> {
    pub program: &'a OsStr,
    pub args: &'a [OsString],
    /// The working directory, which relative program paths also start from.
    pub directory: Option<&'a Path>,
    pub variables: &'a [(&'a str, &'a OsStr)],
    pub stdin: Option<&'a [u8]>,
}

pub struct Outcome {
    /// Absent when the process never started.
    pub status: Option<ExitStatus>,
    pub result: Result,
}

impl Outcome {
    fn not_started(error: Error) -> Self {
        Self {
            status: None,
            result: Err(error),
        }
    }
}

impl<'a> Process<'a> {
    /// Run to completion. Cancellation sends SIGTERM to the whole process group and
    /// SIGKILL a second later. The group is killed on every return, so background
    /// children never outlive the call.
    pub fn run(&self, context: &Context, output: Output<'a>) -> Outcome {
        let path = match self.resolve(context) {
            Ok(path) => path,
            Err(error) => return Outcome::not_started(error),
        };
        if let Some(error) = context.error() {
            return Outcome::not_started(error);
        }
        let mut command = Command::new(&path);
        command
            .arg0(self.program)
            .args(self.args)
            .env_clear()
            .envs(context.environment().iter().cloned())
            .envs(self.variables.iter().copied())
            .process_group(0);
        if let Some(directory) = self.directory {
            command.current_dir(directory).env("PWD", directory);
        }
        let streams = match attach(&mut command, output, self.stdin) {
            Ok(streams) => streams,
            Err(error) => return Outcome::not_started(Error::message(describe_io(&error))),
        };
        let name = if self.program.as_bytes().contains(&b'/') {
            Path::new(self.program)
        } else {
            &path
        };
        supervise(context, command, name, streams)
    }

    fn resolve(&self, context: &Context) -> Result<PathBuf> {
        if self.program.as_bytes().contains(&b'/') {
            let path = Path::new(self.program);
            return Ok(self
                .directory
                .map_or_else(|| path.to_owned(), |directory| directory.join(path)));
        }
        look_path(context, self.program)
    }
}

/// Find an executable on `PATH`, or check the named file when the name has a slash.
pub fn look_path(context: &Context, name: &OsStr) -> Result<PathBuf> {
    let failure =
        |reason: &str| Error::message(format!("exec: {:?}: {reason}", name.to_string_lossy()));
    if name.as_bytes().contains(&b'/') {
        let path = PathBuf::from(name);
        return match executable(&path) {
            Ok(()) => Ok(path),
            Err(reason) => Err(failure(&reason)),
        };
    }
    let path = context.environment().get("PATH").unwrap_or_default();
    for directory in std::env::split_paths(path) {
        let directory = if directory.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            directory
        };
        let candidate = directory.join(name);
        if executable(&candidate).is_ok() {
            if candidate.is_absolute() {
                return Ok(candidate);
            }
            return Err(failure(
                "cannot run executable found relative to current directory",
            ));
        }
    }
    Err(failure("executable file not found in $PATH"))
}

fn executable(path: &Path) -> std::result::Result<(), String> {
    let metadata =
        std::fs::metadata(path).map_err(|error| Error::file("stat", path, error).to_string())?;
    if metadata.is_dir() {
        return Err(describe_io(&Errno::ISDIR.into()));
    }
    accessat(CWD, path, Access::EXEC_OK, AtFlags::EACCESS)
        .map_err(|error| describe_io(&error.into()))
}

struct Pump<'a> {
    reader: PipeReader,
    sink: Sink<'a>,
}

/// What feeds and drains a child, and the pipe whose closing ends that work.
struct Streams<'a> {
    pumps: Vec<Pump<'a>>,
    feed: Option<(PipeWriter, &'a [u8])>,
    stop: PipeReader,
    open: PipeWriter,
}

fn attach<'a>(
    command: &mut Command,
    output: Output<'a>,
    input: Option<&'a [u8]>,
) -> io::Result<Streams<'a>> {
    let pumps = match output {
        Output::Separate(stdout, stderr) => {
            let (out, out_writer) = io::pipe()?;
            let (err, err_writer) = io::pipe()?;
            command.stdout(out_writer).stderr(err_writer);
            vec![
                Pump {
                    reader: out,
                    sink: stdout,
                },
                Pump {
                    reader: err,
                    sink: stderr,
                },
            ]
        }
        Output::Merged(sink) => {
            let (reader, writer) = io::pipe()?;
            command.stdout(writer.try_clone()?).stderr(writer);
            vec![Pump { reader, sink }]
        }
        Output::Files(stdout, stderr) => {
            command.stdout(stdout).stderr(stderr);
            Vec::new()
        }
    };
    let feed = match input {
        Some(data) => {
            let (reader, writer) = io::pipe()?;
            command.stdin(reader);
            Some((writer, data))
        }
        None => {
            command.stdin(Stdio::null());
            None
        }
    };
    let (stop, open) = io::pipe()?;
    Ok(Streams {
        pumps,
        feed,
        stop,
        open,
    })
}

impl Pump<'_> {
    /// Copy until the stream ends or `stop` is closed, which abandons a stream that a
    /// process outside the group still holds open.
    fn run(mut self, stop: &PipeReader) -> Result {
        let mut buffer = vec![0; 32 * 1024];
        while ready(&self.reader, PollFlags::IN, stop)? {
            let count = match self.reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => count,
                Err(error) => return Err(Error::message(describe_io(&error))),
            };
            self.sink
                .write_all(&buffer[..count])
                .map_err(Error::Output)?;
        }
        Ok(())
    }
}

/// Feed the process. A process that stops reading early is not a failure.
fn feed(mut writer: PipeWriter, mut data: &[u8], stop: &PipeReader) -> Result {
    let failure = |error: io::Error| Error::message(describe_io(&error));
    let flags = fcntl_getfl(&writer).map_err(|error| failure(error.into()))?;
    fcntl_setfl(&writer, flags | OFlags::NONBLOCK).map_err(|error| failure(error.into()))?;
    while !data.is_empty() && ready(&writer, PollFlags::OUT, stop)? {
        match writer.write(data) {
            Ok(count) => data = &data[count..],
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => break,
            Err(error) => return Err(failure(error)),
        }
    }
    Ok(())
}

/// Wait until `stream` is ready, or report false once `stop` is closed.
fn ready(stream: &impl std::os::fd::AsFd, flags: PollFlags, stop: &PipeReader) -> Result<bool> {
    loop {
        let mut descriptors = [PollFd::new(stream, flags), PollFd::new(stop, PollFlags::IN)];
        match poll(&mut descriptors, None) {
            Ok(_) if !descriptors[1].revents().is_empty() => return Ok(false),
            Ok(_) if !descriptors[0].revents().is_empty() => return Ok(true),
            Ok(_) | Err(Errno::INTR) => {}
            Err(error) => return Err(Error::message(describe_io(&error.into()))),
        }
    }
}

/// A started process group, killed and reaped even when its supervision panics.
struct Group {
    child: Child,
    reaped: bool,
}

impl Group {
    fn pid(&self) -> Pid {
        Pid::from_child(&self.child)
    }

    /// Kill whatever is left of the group, then reap its leader.
    fn finish(&mut self) -> (Result, io::Result<ExitStatus>) {
        let killed = signal_group(self.pid(), Signal::KILL);
        let waited = self.child.wait();
        self.reaped = true;
        (killed, waited)
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        if !self.reaped {
            // Nothing is left to report a failure to.
            let _ = self.finish();
        }
    }
}

/// Start a thread, or fail where the standard shorthand would panic.
pub fn spawn_scoped<'scope, 'env>(
    scope: &'scope Scope<'scope, 'env>,
    work: impl FnOnce() + Send + 'scope,
) -> Result {
    let spawned = Builder::new().spawn_scoped(scope, work);
    spawned
        .map(drop)
        .map_err(|error| Error::message(format!("cannot start thread: {}", describe_io(&error))))
}

fn supervise(context: &Context, command: Command, name: &Path, streams: Streams) -> Outcome {
    let mut group = None;
    let supervised =
        thread::scope(|scope| start(scope, context, command, name, streams, &mut group));
    let Some(mut group) = group else {
        let failure = supervised.err();
        return Outcome::not_started(failure.unwrap_or(Error::message("process did not start")));
    };
    let (killed, waited) = group.finish();
    let status = waited.as_ref().ok().copied();
    let failed = match waited {
        Ok(status) if status.success() => None,
        Ok(status) => Some(Error::Exit(status)),
        Err(error) => Some(Error::message(format!("wait: {}", describe_io(&error)))),
    };
    // The process's own failure explains more than the interruption or its output.
    let failure = match supervised {
        Ok((interruption, output)) => failed.or(interruption).or(output),
        Err(error) => failed.or(Some(error)),
    };
    Outcome {
        status,
        result: join([failure, killed.err()]),
    }
}

/// Start the process once every thread that looks after it exists, and follow it. A
/// failure to start either ends the threads by closing their channels and pipes.
fn start<'scope, 'env: 'scope>(
    scope: &'scope Scope<'scope, 'env>,
    context: &Context,
    mut command: Command,
    name: &Path,
    streams: Streams<'env>,
    group: &mut Option<Group>,
) -> Result<(Option<Error>, Option<Error>)> {
    let Streams {
        pumps,
        feed: input,
        stop,
        open,
    } = streams;
    let stop = Arc::new(stop);
    let (launched, launch) = bounded(1);
    let (exited, exit) = bounded(1);
    // The leader stays unreaped until the group is dead, which keeps its process group
    // ID from being reused.
    spawn_scoped(scope, move || {
        if let Ok(pid) = launch.recv() {
            wait_unreaped(pid);
            // The receiver only goes away once nobody waits for the exit.
            let _ = exited.send(());
        }
    })?;
    let (finished, streams) = bounded(pumps.len() + 1);
    for pump in pumps {
        let (finished, stop) = (finished.clone(), stop.clone());
        spawn_scoped(scope, move || {
            let _ = finished.send(pump.run(&stop));
        })?;
    }
    if let Some((writer, data)) = input {
        let (finished, stop) = (finished.clone(), stop.clone());
        spawn_scoped(scope, move || {
            let _ = finished.send(feed(writer, data, &stop));
        })?;
    }
    drop(finished);
    let child = command.spawn().map_err(|error| {
        let name = name.display();
        Error::message(format!("fork/exec {name}: {}", describe_io(&error)))
    })?;
    let pid = group
        .insert(Group {
            child,
            reaped: false,
        })
        .pid();
    // The command holds the child's ends of the pipes.
    drop(command);
    let _ = launched.send(pid);
    Ok(oversee(context, pid, &exit, &streams, open))
}

/// Follow the process until it exits and its streams end. Returns what interrupted it
/// and what went wrong with its streams.
fn oversee(
    context: &Context,
    pid: Pid,
    exit: &crossbeam_channel::Receiver<()>,
    streams: &crossbeam_channel::Receiver<Result>,
    open: PipeWriter,
) -> (Option<Error>, Option<Error>) {
    let mut open = Some(open);
    let mut interruption = None;
    let (mut cancelled, mut expired) = (context.cancelled(), context.expired());
    let (mut escalation, mut abandonment) = (never(), never());
    loop {
        select! {
            recv(exit) -> _ => break,
            recv(cancelled) -> _ => {}
            recv(expired) -> _ => {}
            recv(escalation) -> _ => {
                // Best effort: the group may already be gone.
                let _ = signal_group(pid, Signal::KILL);
                continue;
            }
            recv(abandonment) -> _ => {
                let _ = signal_group(pid, Signal::KILL);
                open = None;
                continue;
            }
        }
        (cancelled, expired) = (never(), never());
        interruption = match signal_group(pid, Signal::TERM) {
            Ok(()) => context.error(),
            Err(error) => Some(error.context("exec: canceling Cmd: ")),
        };
        escalation = after(GRACE);
        abandonment = after(OUTPUT_DELAY);
    }
    if interruption.is_none() {
        abandonment = after(OUTPUT_DELAY);
    }
    let mut failure = None;
    loop {
        select! {
            recv(streams) -> result => match result {
                Ok(result) => failure = failure.or(result.err()),
                Err(_) => break,
            },
            recv(escalation) -> _ => {
                let _ = signal_group(pid, Signal::KILL);
            }
            recv(abandonment) -> _ => if open.take().is_some() {
                failure = failure.or_else(|| {
                    Some(Error::message("exec: WaitDelay expired before I/O complete"))
                });
            },
        }
    }
    (interruption, failure)
}

fn wait_unreaped(pid: Pid) {
    let options = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT;
    while matches!(waitid(WaitId::Pid(pid), options), Err(Errno::INTR)) {}
}

/// Signal a process group that may already be gone.
fn signal_group(pid: Pid, signal: Signal) -> Result {
    match kill_process_group(pid, signal) {
        Ok(()) | Err(Errno::SRCH) => Ok(()),
        // macOS refuses to signal a group whose only member is the unreaped leader.
        Err(Errno::PERM) if cfg!(target_os = "macos") => Ok(()),
        Err(error) => Err(Error::message(describe_io(&error.into()))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Environment, testing::write_executable};
    use std::{fs, time::Instant};

    fn context() -> Context {
        Context::background(Environment::inherited())
    }

    fn shell(context: &Context, script: &str, input: Option<&[u8]>) -> (Outcome, String, String) {
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let outcome = Process {
            program: OsStr::new("sh"),
            args: &["-c".into(), script.into()],
            directory: None,
            variables: &[],
            stdin: input,
        }
        .run(context, Output::Separate(&mut stdout, &mut stderr));
        (
            outcome,
            String::from_utf8(stdout).unwrap(),
            String::from_utf8(stderr).unwrap(),
        )
    }

    fn alive(pid: &str) -> bool {
        let output = Command::new("ps").args(["-o", "stat=", "-p", pid]).output();
        let state = String::from_utf8(output.unwrap().stdout).unwrap();
        // A reparented process that has been killed may remain a zombie briefly.
        !state.trim().is_empty() && !state.trim().starts_with('Z')
    }

    fn gone(pid: &str) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while alive(pid) {
            if Instant::now() > deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(10));
        }
        true
    }

    #[test]
    fn streams_input_and_status_are_kept() {
        let input = vec![b'x'; 1 << 20];
        let (outcome, stdout, stderr) =
            shell(&context(), "wc -c; echo problem >&2; exit 3", Some(&input));
        assert_eq!(stdout.trim(), "1048576");
        assert_eq!(stderr, "problem\n");
        assert_eq!(outcome.status.unwrap().code(), Some(3));
        assert_eq!(outcome.result.unwrap_err().to_string(), "exit status 3");
    }

    #[test]
    fn unread_input_is_not_a_failure() {
        let input = vec![b'x'; 1 << 20];
        let (outcome, _, _) = shell(&context(), "exit 0", Some(&input));
        assert!(outcome.result.is_ok());
    }

    #[test]
    fn cancellation_ends_the_group_and_its_descendants() {
        for (script, limit) in [
            ("sleep 30 & echo $!; wait", 1),
            ("trap '' TERM; sleep 30 & echo $!; wait", 3),
            (
                "trap '' TERM; sleep 30 & echo $!; trap 'exit 0' TERM; wait",
                3,
            ),
        ] {
            let limited = context().with_timeout(Duration::from_millis(200));
            let started = Instant::now();
            let (outcome, stdout, _) = shell(&limited, script, None);
            assert!(outcome.result.is_err(), "{script}");
            assert!(
                started.elapsed() < Duration::from_secs(limit) + Duration::from_millis(900),
                "{script}: {:?}",
                started.elapsed()
            );
            assert!(gone(stdout.trim()), "{script} left its child running");
        }
    }

    #[test]
    fn graceful_exit_after_cancellation_reports_the_cause() {
        let limited = context().with_timeout(Duration::from_millis(200));
        let (outcome, stdout, _) = shell(
            &limited,
            "trap 'echo released; exit 0' TERM; while :; do sleep 0.05; done",
            None,
        );
        assert_eq!(stdout, "released\n");
        assert!(outcome.result.unwrap_err().is_deadline());
        let (cancellable, canceller) = Context::cancellable(Environment::inherited());
        thread::scope(|scope| {
            scope.spawn(move || {
                thread::sleep(Duration::from_millis(200));
                drop(canceller);
            });
            let (outcome, _, _) = shell(&cancellable, "exec sleep 30", None);
            let error = outcome.result.unwrap_err();
            assert_eq!(error.to_string(), "signal: terminated");
        });
        let (outcome, _, _) = shell(&cancellable, "true", None);
        assert!(outcome.status.is_none());
        assert_eq!(outcome.result.unwrap_err().to_string(), "context canceled");
    }

    #[test]
    fn background_children_are_killed_after_the_leader_exits() {
        let started = Instant::now();
        let (outcome, stdout, _) = shell(&context(), "sleep 30 & echo $!", None);
        assert_eq!(
            outcome.result.unwrap_err().to_string(),
            "exec: WaitDelay expired before I/O complete"
        );
        assert!(started.elapsed() < Duration::from_secs(4));
        assert!(gone(stdout.trim()));
        let (outcome, stdout, _) = shell(&context(), "sleep 30 >/dev/null 2>&1 & echo $!", None);
        assert!(outcome.result.is_ok());
        assert!(gone(stdout.trim()));
    }

    #[test]
    fn escaped_descendants_cannot_hold_the_runner() {
        let limited = context().with_timeout(Duration::from_secs(2));
        let started = Instant::now();
        let (outcome, stdout, _) = shell(
            &limited,
            "perl -MPOSIX -e '$|=1; POSIX::setsid(); print \"$$\\n\"; exec \"sleep\", 60' & wait",
            Some(&vec![b'x'; 1 << 20]),
        );
        assert!(outcome.result.is_err());
        assert!(started.elapsed() < Duration::from_secs(30));
        let escaped = stdout.trim().parse().unwrap();
        rustix::process::kill_process(Pid::from_raw(escaped).unwrap(), Signal::KILL).unwrap();
    }

    #[test]
    fn programs_are_found_like_a_shell_would() {
        let directory = tempfile::tempdir().unwrap();
        let script = directory.path().join("tool");
        fs::write(&script, "").unwrap();
        let mut environment = Environment::inherited();
        environment.set("PATH", "");
        let empty = Context::background(environment.clone());
        assert_eq!(
            look_path(&empty, OsStr::new("tool"))
                .unwrap_err()
                .to_string(),
            "exec: \"tool\": executable file not found in $PATH"
        );
        environment.set("PATH", format!(":{}", directory.path().display()));
        let found = Context::background(environment.clone());
        let missing = look_path(&found, OsStr::new("tool")).unwrap_err();
        assert!(missing.to_string().contains("not found"), "not executable");
        assert!(look_path(&found, script.as_os_str()).is_err());
        write_executable(&script, "#!/bin/sh\necho \"$0 $PWD\"\n");
        assert_eq!(look_path(&found, OsStr::new("tool")).unwrap(), script);
        assert_eq!(look_path(&found, script.as_os_str()).unwrap(), script);
        assert!(
            look_path(&found, directory.path().as_os_str())
                .unwrap_err()
                .to_string()
                .ends_with("is a directory")
        );
        // Cargo runs tests from the package root.
        environment.set("PATH", "tests/fixtures/bin");
        let relative = Context::background(environment);
        assert!(
            look_path(&relative, OsStr::new("relative-tool"))
                .unwrap_err()
                .to_string()
                .ends_with("cannot run executable found relative to current directory")
        );
        let mut output = Vec::new();
        let outcome = Process {
            program: OsStr::new("./tool"),
            args: &[],
            directory: Some(directory.path()),
            variables: &[],
            stdin: None,
        }
        .run(&found, Output::Merged(&mut output));
        assert!(outcome.result.is_ok());
        assert!(
            String::from_utf8(output)
                .unwrap()
                .trim()
                .ends_with(directory.path().to_str().unwrap())
        );
        let mut output = Vec::new();
        let outcome = Process {
            program: OsStr::new("./absent"),
            args: &[],
            directory: Some(directory.path()),
            variables: &[],
            stdin: None,
        }
        .run(&found, Output::Merged(&mut output));
        assert_eq!(
            outcome.result.unwrap_err().to_string(),
            "fork/exec ./absent: no such file or directory"
        );
    }

    #[test]
    fn a_failing_sink_is_reported() {
        struct Full;
        impl Write for Full {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::from_raw_os_error(28))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        assert!(Full.flush().is_ok());
        let outcome = Process {
            program: OsStr::new("echo"),
            args: &["text".into()],
            directory: None,
            variables: &[],
            stdin: None,
        }
        .run(&context(), Output::Merged(&mut Full));
        assert_eq!(
            outcome.result.unwrap_err().to_string(),
            "write /dev/stdout: no space left on device"
        );
    }

    #[test]
    fn a_panic_while_supervising_still_ends_the_group() {
        struct Panicking(std::sync::mpsc::Sender<String>);
        impl Write for Panicking {
            fn write(&mut self, text: &[u8]) -> io::Result<usize> {
                let text = String::from_utf8(text.to_vec()).unwrap();
                self.0.send(text).unwrap();
                panic!("the sink is broken");
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let (sender, receiver) = std::sync::mpsc::channel();
        let mut sink = Panicking(sender);
        sink.flush().unwrap();
        let limited = context().with_timeout(Duration::from_secs(2));
        let script = "(trap '' TERM; exec sleep 300) >/dev/null 2>&1 & echo $!; exec sleep 300";
        let run = std::panic::AssertUnwindSafe(|| {
            Process {
                program: OsStr::new("sh"),
                args: &["-c".into(), script.into()],
                directory: None,
                variables: &[],
                stdin: None,
            }
            .run(&limited, Output::Merged(&mut sink))
        });
        assert!(std::panic::catch_unwind(run).is_err());
        assert!(gone(receiver.recv().unwrap().trim()));
    }
}
