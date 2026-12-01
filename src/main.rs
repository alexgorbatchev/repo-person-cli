use nix::sys::signal::{SigHandler, SigSet, Signal, signal};
use repo_person::{Context, Environment, cli, describe_io};
use signal_hook::{
    consts::{SIGHUP, SIGINT, SIGPIPE, SIGTERM},
    iterator::Signals,
    low_level::emulate_default_handler,
};
use std::{
    ffi::OsString,
    io,
    process::ExitCode,
    thread::{self, Builder},
};

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(error) => {
            eprintln!("ERR: cannot handle signals: {}", describe_io(&error));
            ExitCode::FAILURE
        }
    }
}

fn run() -> io::Result<ExitCode> {
    adopt_signals()?;
    let (context, canceller) = Context::cancellable(Environment::inherited());
    let mut signals = Signals::new([SIGINT, SIGTERM, SIGHUP])?;
    let watcher: io::Result<thread::JoinHandle<()>> = Builder::new().spawn(move || {
        // Later signals are ignored: the first one already started the shutdown, which
        // has its own time limits.
        signals.forever().next();
        drop(canceller);
        signals.forever().for_each(drop);
    });
    watcher?;
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let executed = cli::execute(&context, &args, &mut io::stdout(), &mut io::stderr());
    if executed.broken_pipe {
        // Best effort: an ordinary failure status remains if the signal is blocked.
        let _ = emulate_default_handler(SIGPIPE);
    }
    Ok(ExitCode::from(executed.code))
}

/// Undo what a parent may have left behind: ignored SIGCHLD discards the exit status of
/// every child, and blocked signals could not interrupt a run.
fn adopt_signals() -> io::Result<()> {
    // SAFETY: the default disposition runs no handler.
    unsafe { signal(Signal::SIGCHLD, SigHandler::SigDfl) }?;
    let mut signals = SigSet::empty();
    for signal in [
        Signal::SIGCHLD,
        Signal::SIGHUP,
        Signal::SIGINT,
        Signal::SIGPIPE,
        Signal::SIGTERM,
    ] {
        signals.add(signal);
    }
    signals.thread_unblock()?;
    Ok(())
}
