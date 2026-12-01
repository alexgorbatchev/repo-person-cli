//! The repositories registered on this machine, and cycles over all of them.
use crate::{
    Context, Error, Result, config, files, join,
    output::{SharedWriter, line},
    process::spawn_scoped,
    run::{CYCLE_BUDGET, run},
    state,
};
use std::{
    collections::VecDeque,
    ffi::OsString,
    io::Write,
    panic::{self, AssertUnwindSafe},
    path::{Path, PathBuf},
    sync::{Mutex, PoisonError},
    thread,
};

const WORKERS: usize = 3;

pub fn registered(context: &Context) -> Result<Vec<String>> {
    let path = context
        .environment()
        .state_home()?
        .join("repositories.json");
    let Some(data) = files::read_if_exists(&path)? else {
        return Ok(Vec::new());
    };
    state::parse(&data).map_err(|error| Error::message(error.to_string()))
}

pub fn register(context: &Context, path: &Path, enable: bool) -> Result {
    let root = config::root(context, path)?;
    if enable {
        config::load(context, &root)?;
    }
    let home = context.environment().state_home()?;
    let _guard = files::lock(&home.join("registry.lock"))?;
    let root = root.to_string_lossy().into_owned();
    let mut paths = registered(context)?;
    paths.retain(|path| *path != root);
    if enable {
        paths.push(root);
    }
    paths.sort();
    files::write_json(&home.join("repositories.json"), &paths)
}

/// Run a cycle in every registered repository. Agent slots also limit separate
/// invocations on this machine.
pub fn run_all(context: &Context, output: &mut (dyn Write + Send)) -> Result {
    let context = context.with_timeout(CYCLE_BUDGET);
    let queue = Mutex::new(VecDeque::from(registered(&context)?));
    let failures = Mutex::new(Vec::new());
    let output = Mutex::new(output);
    let work = || {
        let next = || {
            let mut queue = queue.lock().unwrap_or_else(PoisonError::into_inner);
            queue.pop_front()
        };
        while let Some(path) = next() {
            if let Err(error) = run_one(&context, &path, &output) {
                let mut failures = failures.lock().unwrap_or_else(PoisonError::into_inner);
                failures.push(Some(error.context(format!("{path}: "))));
            }
        }
    };
    thread::scope(|scope| {
        // This thread is a worker too, so fewer threads only mean less concurrency.
        for _ in 1..WORKERS {
            let _ = spawn_scoped(scope, work);
        }
        work();
    });
    join(
        failures
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner),
    )
}

fn run_one(context: &Context, path: &str, output: &Mutex<&mut (dyn Write + Send)>) -> Result {
    let mut writer = SharedWriter(output);
    if context.is_done() {
        let text = format!("[{path}] deferred: batch budget exhausted or canceled");
        // A deferral is not a failure, even when its notice cannot be shown.
        let _ = line(&mut writer, &text);
        return Ok(());
    }
    let cycle = || {
        let config = config::load(context, &PathBuf::from(OsString::from(path)))?;
        run(context, &config, false, &mut writer)
    };
    // A defect in one repository's cycle must not take down the others.
    panic::catch_unwind(AssertUnwindSafe(cycle))
        .unwrap_or_else(|_| Err(Error::message("maintenance panicked")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Environment,
        config::{CONFIG_NAME, TEMPLATE, load},
        testing::{Fixture, write},
    };
    use std::io::sink;

    #[test]
    fn registration_is_idempotent_and_reversible() {
        let fixture = Fixture::new();
        let context = fixture.context();
        let repo = &fixture.repo;
        write(&repo.join(CONFIG_NAME), &format!("{TEMPLATE}\n"));
        register(&context, repo, true).unwrap();
        register(&context, repo, true).unwrap();
        let home = context.environment().state_home().unwrap();
        let stored = std::fs::read_to_string(home.join("repositories.json")).unwrap();
        assert_eq!(stored, format!("[\n  \"{}\"\n]\n", repo.display()));
        run_all(&context, &mut sink()).unwrap();
        register(&context, repo, false).unwrap();
        assert!(registered(&context).unwrap().is_empty());
        run_all(&context, &mut sink()).unwrap();
        let stored = std::fs::read_to_string(home.join("repositories.json")).unwrap();
        assert_eq!(stored, "[]\n");
    }

    #[test]
    fn invalid_registrations_are_refused_and_preserved() {
        let fixture = Fixture::new();
        let context = fixture.context();
        let repo = &fixture.repo;
        let home = context.environment().state_home().unwrap();
        write(&repo.join(CONFIG_NAME), "unknown=true");
        assert!(register(&context, repo, true).is_err());
        write(&repo.join(CONFIG_NAME), TEMPLATE);
        let registry = home.join("repositories.json");
        write(&registry, "broken");
        assert!(registered(&context).is_err());
        assert!(run_all(&context, &mut sink()).is_err());
        assert!(register(&context, repo, true).is_err());
        assert_eq!(std::fs::read_to_string(&registry).unwrap(), "broken");
        write(&registry, "null");
        assert!(registered(&context).unwrap().is_empty());
        let missing = fixture.directory().join("missing");
        files::write_json(&registry, &[missing.to_str().unwrap()]).unwrap();
        let error = run_all(&context, &mut sink()).unwrap_err().to_string();
        assert!(error.starts_with(&format!("{}: git [", missing.display())));
        let _guard = files::lock(&home.join("registry.lock")).unwrap();
        assert!(register(&context, repo, true).unwrap_err().is_locked());
    }

    #[test]
    fn a_relative_state_home_is_refused_everywhere() {
        let mut fixture = Fixture::new();
        let repo = fixture.repo.clone();
        fixture.set("XDG_STATE_HOME", "relative");
        let context = fixture.context();
        assert!(registered(&context).is_err());
        assert!(register(&context, &repo, false).is_err());
        assert!(load(&context, &repo).is_err());
    }

    #[test]
    fn an_interrupted_batch_defers_the_rest() {
        let mut environment = Environment::inherited();
        let directory = tempfile::tempdir().unwrap();
        environment.set("XDG_STATE_HOME", directory.path());
        files::write_json(
            &environment.state_home().unwrap().join("repositories.json"),
            &["/a"],
        )
        .unwrap();
        let (context, canceller) = Context::cancellable(environment);
        drop(canceller);
        let mut output = Vec::new();
        run_all(&context, &mut output).unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            "[/a] deferred: batch budget exhausted or canceled\n"
        );
    }

    #[test]
    fn a_panic_in_one_repository_spares_the_others() {
        struct Panicking(String, Vec<u8>);
        impl Write for Panicking {
            fn write(&mut self, text: &[u8]) -> std::io::Result<usize> {
                assert!(!text.starts_with(self.0.as_bytes()), "the output is broken");
                self.1.write(text)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let fixture = Fixture::new();
        let context = fixture.context();
        let other = fixture.repo.with_file_name("other");
        let clone = ["clone", "-q", fixture.remote.to_str().unwrap(), "other"];
        crate::testing::git(&context, fixture.repo.parent().unwrap(), &clone);
        let home = context.environment().state_home().unwrap();
        let paths = [&other, &fixture.repo].map(|path| path.to_str().unwrap());
        files::write_json(&home.join("repositories.json"), &paths).unwrap();
        let mut output = Panicking(format!("[{}]", other.display()), Vec::new());
        output.flush().unwrap();
        let error = run_all(&context, &mut output).unwrap_err().to_string();
        assert_eq!(error, format!("{}: maintenance panicked", other.display()));
        let text = String::from_utf8(output.1).unwrap();
        assert!(text.contains("] Output: "), "{text}");
    }
}
