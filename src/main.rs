use repo_person::{Context, Environment, cli};
use signal_hook::{
    consts::{SIGHUP, SIGINT, SIGPIPE, SIGTERM},
    iterator::Signals,
    low_level::emulate_default_handler,
};
use std::{ffi::OsString, io, process::ExitCode, thread};

fn main() -> ExitCode {
    let (context, canceller) = Context::cancellable(Environment::inherited());
    let mut signals = match Signals::new([SIGINT, SIGTERM, SIGHUP]) {
        Ok(signals) => signals,
        Err(error) => {
            eprintln!("ERR: cannot handle signals: {error}");
            return ExitCode::FAILURE;
        }
    };
    thread::spawn(move || {
        // Later signals are ignored: the first one already started the shutdown, which
        // has its own time limits.
        signals.forever().next();
        drop(canceller);
        signals.forever().for_each(drop);
    });
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let executed = cli::execute(&context, &args, &mut io::stdout(), &mut io::stderr());
    if executed.broken_pipe {
        // Best effort: an ordinary failure status remains if the signal is blocked.
        let _ = emulate_default_handler(SIGPIPE);
    }
    ExitCode::from(executed.code)
}
