use super::*;
use crate::{Environment, testing::Fixture};
use std::{fs, io, os::unix::ffi::OsStringExt};

const SKILL: &str = include_str!("../../skills/repo-person/SKILL.md");
const ALERT: &str = "ALERT: Agents must read `AGENT=1 repo-person skill` before using this tool.\n";

fn invoke(mode: &str, args: &[&str]) -> (u8, String, String) {
    let mut environment = Environment::inherited();
    environment.set("AGENT", mode);
    environment.set("HOME", "/home/dev");
    let args: Vec<_> = args.iter().map(OsString::from).collect();
    run_in(environment, &args)
}

fn run_in(environment: Environment, args: &[OsString]) -> (u8, String, String) {
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let context = Context::background(environment);
    let executed = execute(&context, args, &mut stdout, &mut stderr);
    assert!(!executed.broken_pipe);
    (
        executed.code,
        String::from_utf8(stdout).unwrap(),
        String::from_utf8(stderr).unwrap(),
    )
}

fn tree() -> Command {
    setup(command_tree(), Mode::Human, &options().unwrap()).unwrap()
}

fn paths(command: &Command, path: &mut Vec<String>, found: &mut Vec<Vec<String>>) {
    found.push(path.clone());
    for child in command.get_subcommands() {
        path.push(child.get_name().to_owned());
        paths(child, path, found);
        path.pop();
    }
}

#[test]
fn versions_and_skill_instructions_are_the_same_in_both_modes() {
    let instructions = "Install the repo-person skill using the Skills CLI:

  npx skills add alexgorbatchev/repo-person-cli --skill repo-person

Skill:

  https://github.com/alexgorbatchev/repo-person-cli/tree/main/skills/repo-person
";
    for mode in ["0", "1"] {
        for flag in ["--version", "-v", "--version=true"] {
            let want = format!("{}\n", env!("CARGO_PKG_VERSION"));
            assert_eq!(invoke(mode, &[flag]), (0, want, String::new()));
        }
        let shown = invoke(mode, &["skill"]);
        assert_eq!(shown, (0, instructions.into(), String::new()));
    }
}

#[test]
fn argument_errors_name_the_problem() {
    for (args, want) in [
        (
            vec!["bogus"],
            "unknown command \"bogus\" for \"repo-person\"",
        ),
        (vec![""], "unknown command \"\" for \"repo-person\""),
        (vec!["-"], "unknown command \"-\" for \"repo-person\""),
        (
            vec!["run", "bogus"],
            "unknown command \"bogus\" for \"repo-person run\"",
        ),
        (
            vec!["run", "help"],
            "unknown command \"help\" for \"repo-person run\"",
        ),
        (
            vec!["run", "--", "x"],
            "unknown command \"x\" for \"repo-person run\"",
        ),
        (
            vec!["run", "--", "--x"],
            "unknown command \"--x\" for \"repo-person run\"",
        ),
        (
            vec!["-C", "x", "--repo=y", "completion", "bash", "extra"],
            "unknown command \"extra\" for \"repo-person completion bash\"",
        ),
        (
            vec!["skill", "extra"],
            "unknown command \"extra\" for \"repo-person skill\"",
        ),
        (vec!["--bogus"], "unknown flag: --bogus"),
        (vec!["--bogus=1"], "unknown flag: --bogus"),
        (vec!["--all"], "unknown flag: --all"),
        (vec!["run", "--al"], "unknown flag: --al"),
        (vec!["status", "--version"], "unknown flag: --version"),
        (vec!["completion", "--bogus"], "unknown flag: --bogus"),
        (vec!["help", "run", "--all"], "unknown flag: --all"),
        (vec!["-x"], "unknown shorthand flag: 'x' in -x"),
        (vec!["-xyz"], "unknown shorthand flag: 'x' in -xyz"),
        (vec!["run", "-v"], "unknown shorthand flag: 'v' in -v"),
        (vec!["---"], "bad flag syntax: ---"),
        (vec!["--=x"], "bad flag syntax: --=x"),
        (vec!["--repo"], "flag needs an argument: --repo"),
        (
            vec!["run", "--repo=a", "--repo"],
            "flag needs an argument: --repo",
        ),
        (vec!["-C"], "flag needs an argument: 'C' in -C"),
        (
            vec!["run", "--all=maybe"],
            "invalid argument \"maybe\" for \"--all\" flag: strconv.ParseBool: parsing \"maybe\": invalid syntax",
        ),
        (
            vec!["--version=x"],
            "invalid argument \"x\" for \"-v, --version\" flag: strconv.ParseBool: parsing \"x\": invalid syntax",
        ),
        (
            vec!["run", "--help=x"],
            "invalid argument \"x\" for \"-h, --help\" flag: strconv.ParseBool: parsing \"x\": invalid syntax",
        ),
        // Invalid flags count before help and before unexpected words.
        (vec!["--help", "--bogus"], "unknown flag: --bogus"),
        (vec!["run", "bogus", "--bogus"], "unknown flag: --bogus"),
        (vec!["run", "x", "-C"], "flag needs an argument: 'C' in -C"),
        (
            vec!["run", "--all=0", "bogus"],
            "unknown command \"bogus\" for \"repo-person run\"",
        ),
        (
            vec!["--repo", "--all=true", "run", "x"],
            "unknown command \"x\" for \"repo-person run\"",
        ),
    ] {
        for (mode, prefix) in [("0", "[ERROR]"), ("1", "ERR:")] {
            let want = (1, String::new(), format!("{prefix} {want}\n"));
            assert_eq!(invoke(mode, &args), want, "{args:?}");
        }
    }
}

#[test]
fn the_last_value_of_a_boolean_flag_wins() {
    let resolve = |args: &[&str]| {
        let args: Vec<_> = args.iter().map(OsString::from).collect();
        let normalized = normalize(&args).args;
        normalized
            .into_iter()
            .map(|arg| arg.into_string().unwrap())
            .collect::<Vec<_>>()
    };
    for (args, want) in [
        (&["run", "--all", "--all=false"][..], &["run"][..]),
        (&["run", "--all=false", "--all"], &["run", "--all"]),
        (&["run", "--all=0", "--all=1", "--all=f"], &["run"]),
        (&["-v", "--version=false"], &[]),
        (&["-vh", "--version=false"], &["-h"]),
        (&["-hvCv", "--version=false", "--help=false"], &["-Cv"]),
        (&["-hC", "-h", "--help=false", "run"], &["-C", "-h", "run"]),
        (
            &["-C", "--all", "run", "--all=false"],
            &["-C", "--all", "run"],
        ),
        (&["--repo", "-v", "--version=false"], &["--repo", "-v"]),
        (&["run", "--", "--all=false"], &["run", "--", "--all=false"]),
    ] {
        assert_eq!(resolve(args), want, "{args:?}");
    }
    let version = format!("{}\n", env!("CARGO_PKG_VERSION"));
    assert_eq!(invoke("0", &["--version=false", "-v"]).1, version);
    assert_ne!(invoke("0", &["-v", "--version=false"]).1, version);
    assert_eq!(invoke("0", &["--help", "--help=false", "-v"]).1, version);
    let described = invoke("0", &["completion", "zsh"]).1;
    let args = [
        "completion",
        "zsh",
        "--no-descriptions",
        "--no-descriptions=false",
    ];
    assert_eq!(invoke("0", &args).1, described);
    // A flag that is turned off must still exist.
    for (args, flag) in [
        (["status", "--all=false"], "--all"),
        (["status", "--version=0"], "--version"),
    ] {
        assert_eq!(
            invoke("0", &args).2,
            format!("[ERROR] unknown flag: {flag}\n")
        );
    }
}

#[test]
fn other_parse_failures_keep_their_first_line() {
    let args = [OsString::from_vec(vec![0xff])];
    let (code, _, error) = run_in(Environment::default(), &args);
    assert_eq!(code, 1);
    assert_eq!(error.lines().count(), 1, "{error}");
    let (code, _, error) = run_in(Environment::default(), &["skill".into(), "install".into()]);
    assert_eq!(code, 1);
    assert!(error.starts_with("[ERROR] "), "{error}");
}

#[test]
fn help_is_reachable_in_every_way() {
    let (_, root, _) = invoke("0", &[]);
    assert!(root.starts_with("Synchronize repositories and finish quiet changes\n\nUsage:\n"));
    for args in [
        vec!["--help"],
        vec!["-h"],
        vec!["--help=true"],
        vec!["help"],
        vec!["help", "bogus"],
        vec!["--"],
        vec!["-vh"],
        vec!["--version=false"],
    ] {
        assert_eq!(
            invoke("0", &args),
            (0, root.clone(), String::new()),
            "{args:?}"
        );
    }
    let (_, run, _) = invoke("0", &["run", "--help"]);
    for args in [
        vec!["help", "run"],
        vec!["help", "run", "bogus"],
        vec!["run", "bogus", "--help"],
        vec!["-C", "x", "help", "run"],
        vec!["help", "--", "run"],
    ] {
        assert_eq!(
            invoke("0", &args),
            (0, run.clone(), String::new()),
            "{args:?}"
        );
    }
    let (_, completion, _) = invoke("0", &["completion"]);
    assert_eq!(invoke("0", &["completion", "bogus"]).1, completion);
    assert!(
        invoke("0", &["help", "--help"])
            .1
            .starts_with("Help provides help")
    );
}

#[test]
fn agent_help_opens_with_the_skill_alert() {
    let mut found = Vec::new();
    paths(&tree(), &mut Vec::new(), &mut found);
    assert!(found.len() > 15);
    for mode in ["0", "1", "true", "YES", " 1 "] {
        for path in &found {
            let mut args: Vec<_> = path.iter().map(String::as_str).collect();
            args.push("--help");
            let (code, text, error) = invoke(mode, &args);
            assert_eq!((code, error.as_str()), (0, ""));
            if mode == "0" {
                assert!(!text.contains(ALERT));
                continue;
            }
            assert!(text.starts_with(ALERT) && text.matches(ALERT).count() == 1);
            let command = [&["repo-person".to_owned()], &path[..]].concat().join(" ");
            assert!(text.contains(&format!("command: {command}\n")), "{text}");
        }
    }
}

#[test]
fn the_skill_documents_the_whole_interface() {
    let missing = cli_command_kit::skill_omissions(&command_tree(), &options().unwrap(), SKILL);
    assert!(missing.is_empty(), "{missing:?}");
    let mut found = Vec::new();
    paths(&tree(), &mut Vec::new(), &mut found);
    for path in found {
        let command = [&["repo-person".to_owned()], &path[..]].concat().join(" ");
        assert!(SKILL.contains(&format!("\n## `{command}")), "{command}");
    }
}

#[test]
fn completions_cover_every_shell() {
    for (shell, marker) in [
        ("bash", "COMPREPLY"),
        ("zsh", "#compdef repo-person"),
        ("fish", "complete -c repo-person"),
        ("powershell", "Register-ArgumentCompleter"),
    ] {
        let described = "Show eligibility and the latest attempt";
        let (code, script, _) = invoke("0", &["completion", shell]);
        assert_eq!(code, 0);
        assert!(script.contains(marker), "{shell}");
        assert!(script.contains("fingerprint"), "{shell}");
        let (_, bare, _) = invoke("0", &["completion", shell, "--no-descriptions"]);
        assert!(bare.contains("fingerprint"), "{shell}");
        assert!(!bare.contains(described), "{shell}");
        if shell != "bash" {
            assert!(script.contains(described), "{shell}");
        }
    }
}

#[test]
fn operations_work_from_the_command_line() {
    let fixture = Fixture::new();
    let repo = &fixture.repo;
    fs::write(repo.join("repo-person.toml"), "sync=false\nsweep=false\n").unwrap();
    let plain = fixture.directory().join("plain");
    fs::create_dir(&plain).unwrap();
    let invoke = |args: &[&str], directory: &Path| {
        let mut args: Vec<_> = args.iter().map(OsString::from).collect();
        args.extend(["--repo".into(), directory.into()]);
        run_in(fixture.environment(), &args)
    };
    for args in [
        &["enable"][..],
        &["run"],
        &["retry"],
        &["status"],
        &["fingerprint"],
        &["logs"],
        &["run", "--all"],
        &["disable"],
    ] {
        let (code, output, error) = invoke(args, repo);
        assert_eq!((code, error.as_str()), (0, ""), "{args:?}");
        let silent = ["enable", "disable"].contains(&args[0]);
        assert_eq!(output.is_empty(), silent, "{args:?}: {output}");
    }
    assert_eq!(invoke(&["fingerprint"], repo).1.len(), 65);
    for args in ["run", "fingerprint", "status", "init", "enable"] {
        let (code, _, error) = invoke(&[args], &plain);
        assert_eq!(code, 1);
        assert!(error.starts_with("[ERROR] git ["), "{error}");
    }
    let (code, _, error) = invoke(&["init"], repo);
    assert_eq!(code, 1);
    assert!(
        error.ends_with("repo-person.toml: file exists\n"),
        "{error}"
    );
}

#[test]
fn displayed_paths_are_shortened() {
    let mut fixture = Fixture::new();
    let home = fixture.repo.parent().unwrap().to_owned();
    fixture.set("HOME", home);
    let args = ["status", "-C", fixture.repo.to_str().unwrap()].map(OsString::from);
    let (code, output, _) = run_in(fixture.environment(), &args);
    assert_eq!(code, 0);
    assert!(output.starts_with("Repository: ~/repo\n"), "{output}");
    assert!(output.contains("\nOutput: ~/state/repo-person/"));
    let args = ["init", "-C", fixture.repo.to_str().unwrap()].map(OsString::from);
    let (_, _, error) = run_in(fixture.environment(), &args);
    assert_eq!(error, "[ERROR] open ~/repo/repo-person.toml: file exists\n");
}

#[test]
fn an_empty_repository_flag_means_the_current_directory() {
    // Cargo runs tests from the package root, a Git checkout.
    let args = ["status", "--repo="].map(OsString::from);
    let (code, _, error) = run_in(Fixture::new().environment(), &args);
    assert_eq!(code, 1);
    assert!(
        error.contains("repo-person.toml: no such file or directory"),
        "{error}"
    );
}

struct Failing(io::ErrorKind);

impl Write for Failing {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        Err(self.0.into())
    }

    fn flush(&mut self) -> io::Result<()> {
        Err(self.0.into())
    }
}

#[test]
fn failed_output_is_reported() {
    for (kind, broken) in [
        (io::ErrorKind::BrokenPipe, true),
        (io::ErrorKind::StorageFull, false),
    ] {
        for args in [&["skill"][..], &["--help"], &["completion", "zsh"], &["-v"]] {
            let args: Vec<_> = args.iter().map(OsString::from).collect();
            let context = Context::background(Environment::default());
            let mut stderr = Vec::new();
            let executed = execute(&context, &args, &mut Failing(kind), &mut stderr);
            assert_eq!((executed.code, executed.broken_pipe), (1, broken));
            assert_eq!(stderr.is_empty(), broken);
        }
    }
    let context = Context::background(Environment::default());
    let args = [OsString::from("bogus")];
    let mut stderr = Failing(io::ErrorKind::BrokenPipe);
    let executed = execute(&context, &args, &mut Vec::new(), &mut stderr);
    assert!(executed.broken_pipe && stderr.flush().is_err());
}
