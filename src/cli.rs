//! The command tree, argument diagnostics and dispatch.
use crate::{Context, Error, FoldWriter, Result, config, git::inspect_changes, output, registry};
use crate::{display::fold, run};
use clap::{
    Arg, ArgAction, ArgMatches, Command,
    builder::{OsStringValueParser, TypedValueParser},
    error::{ContextKind, ContextValue, ErrorKind},
};
use clap_complete::Shell;
use cli_command_kit::{HelpOptions, Mode, SkillSource, TechInfo, setup, write_skill};
use std::{ffi::OsString, io::Write, path::Path};

const NAME: &str = "repo-person";
const COMPLETION: &str = "completion";
const SUMMARY: &str =
    "Synchronize repositories and finish quiet changes with bounded agent assistance";
const BOOLEANS: [&str; 4] = ["--all", "--help", "--no-descriptions", "--version"];
const OPERATIONS: [(&str, &str); 8] = [
    ("init", "Create repo-person.toml"),
    ("enable", "Register this repository on this machine"),
    (
        "disable",
        "Remove this repository from the machine registry",
    ),
    (
        "run",
        "Synchronize, sweep quiet changes, and synchronize again",
    ),
    ("retry", "Run again without the failure cooldown"),
    ("status", "Show eligibility and the latest attempt"),
    ("logs", "Print the latest maintenance log"),
    ("fingerprint", "Print a fingerprint of pending changes"),
];
const COMPLETION_ABOUT: &str = "Generate the autocompletion script for the specified shell";
const COMPLETION_LONG: &str =
    "Generate the autocompletion script for repo-person for the specified shell.
See each sub-command's help for details on how to use the generated script.";
const HELP_LONG: &str = "Help provides help for any command in the application.
Simply type repo-person help [path to command] for full details.";
const BASH_LONG: &str = "Generate the autocompletion script for the bash shell.

This script depends on the 'bash-completion' package.
If it is not installed already, you can install it via your OS's package manager.

To load completions in your current shell session:

\tsource <(repo-person completion bash)

To load completions for every new session, execute once:

#### Linux:

\trepo-person completion bash > /etc/bash_completion.d/repo-person

#### macOS:

\trepo-person completion bash > $(brew --prefix)/etc/bash_completion.d/repo-person

You will need to start a new shell for this setup to take effect.";
const ZSH_LONG: &str = "Generate the autocompletion script for the zsh shell.

If shell completion is not already enabled in your environment you will need
to enable it.  You can execute the following once:

\techo \"autoload -U compinit; compinit\" >> ~/.zshrc

To load completions in your current shell session:

\tsource <(repo-person completion zsh)

To load completions for every new session, execute once:

#### Linux:

\trepo-person completion zsh > \"${fpath[1]}/_repo-person\"

#### macOS:

\trepo-person completion zsh > $(brew --prefix)/share/zsh/site-functions/_repo-person

You will need to start a new shell for this setup to take effect.";
const FISH_LONG: &str = "Generate the autocompletion script for the fish shell.

To load completions in your current shell session:

\trepo-person completion fish | source

To load completions for every new session, execute once:

\trepo-person completion fish > ~/.config/fish/completions/repo-person.fish

You will need to start a new shell for this setup to take effect.";
const POWERSHELL_LONG: &str = "Generate the autocompletion script for powershell.

To load completions in your current shell session:

\trepo-person completion powershell | Out-String | Invoke-Expression

To load completions for every new session, add the output of the above command
to your powershell profile.";

const SHELLS: [(&str, &str, Shell); 4] = [
    ("bash", BASH_LONG, Shell::Bash),
    ("fish", FISH_LONG, Shell::Fish),
    ("powershell", POWERSHELL_LONG, Shell::PowerShell),
    ("zsh", ZSH_LONG, Shell::Zsh),
];

/// Run the command line and return its exit status.
pub fn execute(
    context: &Context,
    args: &[OsString],
    stdout: &mut (dyn Write + Send),
    stderr: &mut (dyn Write + Send),
) -> Executed {
    let environment = context.environment();
    let home = environment.get("HOME");
    let mode = environment
        .get("AGENT")
        .and_then(|value| value.to_str())
        .map_or(Mode::Human, Mode::from_value);
    let mut stdout = FoldWriter::new(stdout, home);
    let mut stderr = FoldWriter::new(stderr, home);
    let result = dispatch(context, mode, args, &mut stdout)
        .and_then(|()| stdout.flush().map_err(Error::Output));
    let code = match result {
        Ok(()) => 0,
        Err(error) => {
            let prefix = match mode {
                Mode::Agent => "ERR:",
                Mode::Human => "[ERROR]",
            };
            let message = fold(error.to_string().as_bytes(), home);
            let text = [prefix.as_bytes(), b" ", &message, b"\n"].concat();
            if !stdout.is_broken() {
                // Nothing remains to report a failed diagnostic to.
                let _ = stderr.write_all(&text);
            }
            1
        }
    };
    Executed {
        code,
        broken_pipe: stdout.is_broken() || stderr.is_broken(),
    }
}

pub struct Executed {
    pub code: u8,
    /// The reader of the output went away, so the process should end the way a
    /// command in a closed pipeline does.
    pub broken_pipe: bool,
}

fn options() -> Result<HelpOptions> {
    let skill = SkillSource::new("alexgorbatchev/repo-person-cli", "main")
        .map_err(|error| Error::message(error.to_string()))?;
    let info = TechInfo {
        summary: SUMMARY.into(),
        description: format!("{SUMMARY} - command-line interface."),
        ..TechInfo::default()
    };
    Ok(HelpOptions {
        catalog: [(NAME.to_owned(), info)].into(),
        disable_completion: true,
        skill: Some(skill),
        ..HelpOptions::default()
    })
}

fn base(name: &'static str, about: &'static str, usage: &str) -> Command {
    Command::new(name)
        .about(about)
        .override_usage(usage.to_owned())
        .next_display_order(None)
        .args_override_self(true)
        .disable_help_subcommand(true)
}

fn boolean(name: &'static str, help: &'static str) -> Arg {
    Arg::new(name)
        .long(name)
        .action(ArgAction::SetTrue)
        .help(help)
}

/// The boolean spellings that `--flag=value` accepts.
fn parse_boolean(text: &str) -> Option<bool> {
    match text {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
        _ => None,
    }
}

fn command_tree() -> Command {
    let about = "Synchronize repositories and finish quiet changes";
    let mut root = base(NAME, about, "repo-person [flags] [command]")
        .arg(boolean("version", "version for repo-person").short('v'))
        .arg(
            Arg::new("repo")
                .short('C')
                .long("repo")
                .global(true)
                .allow_hyphen_values(true)
                .value_name("string")
                // The raw value names the path, which need not be valid text.
                .value_parser(
                    OsStringValueParser::new().map(|path| path.to_string_lossy().into_owned()),
                )
                .default_value(".")
                .help("Repository directory"),
        );
    for (name, about) in OPERATIONS {
        let mut command = base(name, about, &format!("{NAME} {name} [flags]"));
        if name == "run" {
            let help = "Maintain registered repositories with up to three workers";
            command = command.arg(boolean("all", help));
        }
        root = root.subcommand(command);
    }
    let usage = format!("{NAME} {COMPLETION} [flags] [command]");
    let mut completion = base(COMPLETION, COMPLETION_ABOUT, &usage).long_about(COMPLETION_LONG);
    for (name, long, _) in SHELLS {
        let about = format!("Generate the autocompletion script for {name}");
        let flags = if name == "bash" { "" } else { " [flags]" };
        let usage = format!("{NAME} {COMPLETION} {name}{flags}");
        let help = "disable completion descriptions";
        let shell = base(name, "", &usage).about(about).long_about(long);
        completion = completion.subcommand(shell.arg(boolean("no-descriptions", help)));
    }
    let usage = "repo-person help [command] [flags]";
    let help = base("help", "Help about any command", usage)
        .long_about(HELP_LONG)
        .hide(true)
        .arg(
            Arg::new("command")
                .num_args(0..)
                .hide(true)
                .value_parser(OsStringValueParser::new()),
        );
    root.subcommand(completion).subcommand(help)
}

/// Arguments whose boolean flags are either present or absent.
struct Normalized {
    /// The arguments with the last value of each boolean flag.
    args: Vec<OsString>,
    /// The same with the flags that were turned off still present, when there are any,
    /// so that a flag the command does not have is noticed.
    given: Option<Vec<OsString>>,
}

/// Resolve `--flag=true` and `--flag=false` for the boolean flags.
fn normalize(args: &[OsString]) -> Normalized {
    // Each argument, and whether it is a flag rather than a word or a value.
    let mut kept: Vec<(OsString, bool)> = Vec::with_capacity(args.len());
    let mut given = Vec::with_capacity(args.len());
    let mut turned_off = false;
    let mut remaining = args.iter();
    while let Some(arg) = remaining.next() {
        if arg == "--" {
            kept.push((arg.clone(), false));
            given.push(arg.clone());
            break;
        }
        let flag = arg.to_str().and_then(|arg| arg.split_once('='));
        let value = flag.filter(|(name, _)| BOOLEANS.contains(name));
        match value.and_then(|(name, value)| Some((name, parse_boolean(value)?))) {
            Some((name, true)) => {
                kept.push((name.into(), true));
                given.push(name.into());
            }
            Some((name, false)) => {
                kept = kept
                    .into_iter()
                    .filter_map(|arg| without(arg, name))
                    .collect();
                turned_off = true;
                if name != "--help" {
                    given.push(name.into());
                }
            }
            None => {
                kept.push((arg.clone(), true));
                given.push(arg.clone());
            }
        }
        if takes_value(&arg.to_string_lossy())
            && let Some(value) = remaining.next()
        {
            kept.push((value.clone(), false));
            given.push(value.clone());
        }
    }
    let mut args: Vec<_> = kept.into_iter().map(|(arg, _)| arg).collect();
    args.extend(remaining.clone().cloned());
    given.extend(remaining.cloned());
    Normalized {
        args,
        given: turned_off.then_some(given),
    }
}

/// Whether the next argument is this one's value, as after `-C`, `-hC` and `--repo`.
fn takes_value(arg: &str) -> bool {
    let grouped = arg
        .strip_prefix('-')
        .filter(|group| !group.starts_with('-'));
    arg == "--repo"
        || grouped.is_some_and(|group| {
            group
                .find('C')
                .is_some_and(|start| start + 1 == group.len())
        })
}

/// Take a boolean flag out of an earlier argument, which may group several short flags.
fn without((arg, is_flag): (OsString, bool), name: &str) -> Option<(OsString, bool)> {
    if !is_flag {
        return Some((arg, is_flag));
    }
    if arg == name {
        return None;
    }
    let short = match name {
        "--help" => 'h',
        "--version" => 'v',
        _ => return Some((arg, is_flag)),
    };
    let group = arg.to_str().and_then(|arg| arg.strip_prefix('-'));
    let Some(group) = group.filter(|group| !group.starts_with('-')) else {
        return Some((arg, is_flag));
    };
    let (flags, value) = group.split_at(group.find('C').unwrap_or(group.len()));
    if !flags.contains(short) {
        return Some((arg, is_flag));
    }
    let rest = format!("{}{value}", flags.replace(short, ""));
    (!rest.is_empty()).then(|| (format!("-{rest}").into(), is_flag))
}

fn parse(root: &mut Command, args: &[OsString]) -> std::result::Result<ArgMatches, clap::Error> {
    let name = [OsString::from(NAME)];
    root.try_get_matches_from_mut(name.iter().chain(args))
}

fn dispatch(
    context: &Context,
    mode: Mode,
    args: &[OsString],
    stdout: &mut (dyn Write + Send),
) -> Result {
    let options = options()?;
    let mut root =
        setup(command_tree(), mode, &options).map_err(|error| Error::message(error.to_string()))?;
    let Normalized { args, given } = normalize(args);
    let args = &args;
    if let Some(given) = given
        && let Err(error) = parse(&mut root, &given)
        && let Some(message) = flag_problem(&mut root, &error, &given)
    {
        return Err(Error::message(message));
    }
    let matches = match parse(&mut root, args) {
        Ok(matches) => matches,
        Err(error) => {
            if let Some(message) = flag_problem(&mut root, &error, args) {
                return Err(Error::message(message));
            }
            if error.kind() == ErrorKind::DisplayHelp {
                return write(stdout, error.render().to_string().as_bytes());
            }
            let path = command_path(&root, args);
            return match unknown_command(&error, args, &path) {
                Some(message) => Err(Error::message(message)),
                None => write_help(&root, &path, stdout),
            };
        }
    };
    if matches.get_flag("version") {
        return output::line(stdout, env!("CARGO_PKG_VERSION"));
    }
    let Some((name, operation)) = matches.subcommand() else {
        return write_help(&root, &[], stdout);
    };
    match name {
        "skill" => {
            let mut text = Vec::new();
            write_skill(&root, &matches, &options, &mut text)
                .map_err(|error| Error::message(error.to_string()))?;
            write(stdout, &text)
        }
        "help" => {
            let words = operation.get_many::<OsString>("command");
            let words: Vec<_> = words.unwrap_or_default().cloned().collect();
            write_help(&root, &command_path(&root, &words), stdout)
        }
        COMPLETION => complete(&root, operation, stdout),
        _ => operate(context, name, operation, stdout),
    }
}

fn operate(
    context: &Context,
    name: &str,
    matches: &ArgMatches,
    stdout: &mut (dyn Write + Send),
) -> Result {
    let repo = matches.get_raw("repo").and_then(Iterator::last);
    let repo = repo
        .filter(|repo| !repo.is_empty())
        .map_or(Path::new("."), Path::new);
    match name {
        "init" => return config::init(context, repo),
        "enable" | "disable" => return registry::register(context, repo, name == "enable"),
        "fingerprint" => {
            let changes = inspect_changes(context, repo)?;
            return output::line(stdout, &changes.fingerprint);
        }
        "run" if matches.get_flag("all") => {
            return registry::run_all(context, stdout);
        }
        _ => {}
    }
    let config = config::load(context, repo)?;
    match name {
        "status" => run::status(context, &config, stdout),
        "logs" => run::logs(&config, stdout),
        _ => run::run(context, &config, name == "retry", stdout),
    }
}

fn write(output: &mut (dyn Write + Send), text: &[u8]) -> Result {
    output.write_all(text).map_err(Error::Output)
}

fn write_help(root: &Command, path: &[String], output: &mut (dyn Write + Send)) -> Result {
    let mut command = root;
    for name in path {
        let Some(child) = command.find_subcommand(name) else {
            break;
        };
        command = child;
    }
    let text = command.clone().render_help().to_string();
    write(output, text.as_bytes())
}

fn complete(root: &Command, matches: &ArgMatches, output: &mut (dyn Write + Send)) -> Result {
    let Some((name, matches)) = matches.subcommand() else {
        return write_help(root, &[COMPLETION.into()], output);
    };
    let mut command = root.clone();
    if matches.get_flag("no-descriptions") {
        command = without_descriptions(command);
    }
    let mut script = Vec::new();
    for (shell_name, _, shell) in SHELLS {
        if shell_name == name {
            clap_complete::generate(shell, &mut command, NAME, &mut script);
        }
    }
    write(output, &script)
}

fn without_descriptions(command: Command) -> Command {
    let command = command
        .about(None::<&str>)
        .mut_args(|arg| arg.help(None::<&str>));
    command.mut_subcommands(without_descriptions)
}

/// The names of the commands that `args` select, without flags and their values.
fn command_path(root: &Command, args: &[OsString]) -> Vec<String> {
    let mut command = root;
    let mut path = Vec::new();
    let mut words = args.iter().filter_map(|word| word.to_str());
    while let Some(word) = words.next() {
        match word {
            "--" => break,
            _ if takes_value(word) => {
                words.next();
            }
            _ if word.starts_with('-') && word.len() > 1 => {}
            _ => {
                let Some(child) = command.find_subcommand(word) else {
                    break;
                };
                command = child;
                path.push(word.to_owned());
            }
        }
    }
    path
}

fn detail(error: &clap::Error, kind: ContextKind) -> String {
    match error.get(kind) {
        Some(ContextValue::String(text)) => text.clone(),
        _ => String::new(),
    }
}

/// Explain the first invalid flag, which counts before a help request and before
/// unexpected words.
fn flag_problem(root: &mut Command, error: &clap::Error, args: &[OsString]) -> Option<String> {
    let invalid = detail(error, ContextKind::InvalidArg);
    match error.kind() {
        ErrorKind::UnknownArgument if is_flag(&invalid, args) => Some(unknown_flag(&invalid, args)),
        // Without a usable value, the last argument is the flag that needs one.
        ErrorKind::InvalidValue => {
            let flag = args.last()?.to_string_lossy();
            Some(if flag.starts_with("--") {
                format!("flag needs an argument: {flag}")
            } else {
                format!("flag needs an argument: 'C' in {flag}")
            })
        }
        ErrorKind::TooManyValues => {
            let value = detail(error, ContextKind::InvalidValue);
            let flag = match invalid.as_str() {
                "--help" => "-h, --help",
                "--version" => "-v, --version",
                flag => flag,
            };
            Some(format!(
                "invalid argument {value:?} for {flag:?} flag: strconv.ParseBool: parsing {value:?}: invalid syntax"
            ))
        }
        ErrorKind::DisplayHelp => {
            let without_help = |arg: &&OsString| !["-h", "--help"].iter().any(|help| arg == help);
            let rest: Vec<_> = args.iter().filter(without_help).cloned().collect();
            recheck(root, &rest, args)
        }
        ErrorKind::UnknownArgument | ErrorKind::InvalidSubcommand => {
            let word = unexpected_word(error);
            let start = args.iter().position(|arg| *arg == *word)?;
            let rest = [&args[..start], &args[start + 1..]].concat();
            recheck(root, &rest, args)
        }
        _ => None,
    }
}

/// Look for an invalid flag among fewer arguments.
fn recheck(root: &mut Command, rest: &[OsString], args: &[OsString]) -> Option<String> {
    if rest.len() == args.len() {
        return None;
    }
    let error = parse(root, rest).err()?;
    flag_problem(root, &error, rest)
}

fn unexpected_word(error: &clap::Error) -> String {
    detail(
        error,
        match error.kind() {
            ErrorKind::InvalidSubcommand => ContextKind::InvalidSubcommand,
            _ => ContextKind::InvalidArg,
        },
    )
}

/// Explain an unexpected word, or return `None` when it should show help instead.
fn unknown_command(error: &clap::Error, args: &[OsString], path: &[String]) -> Option<String> {
    if !matches!(
        error.kind(),
        ErrorKind::UnknownArgument | ErrorKind::InvalidSubcommand
    ) {
        let message = error.render().to_string();
        let line = message.lines().next().unwrap_or_default();
        return Some(line.trim_start_matches("error: ").to_owned());
    }
    let wants_help = args.iter().any(|arg| arg == "-h" || arg == "--help");
    if wants_help || path.last().is_some_and(|name| name == COMPLETION) {
        return None;
    }
    let words = [&[NAME.to_owned()], path].concat().join(" ");
    let word = unexpected_word(error);
    Some(format!("unknown command {word:?} for {words:?}"))
}

/// Whether the rejected word was given as a flag, not after `--`.
fn is_flag(word: &str, args: &[OsString]) -> bool {
    let mut given = args.iter().take_while(|arg| *arg != "--");
    word.len() > 1 && word.starts_with('-') && given.any(|arg| matches_flag(arg, word))
}

fn matches_flag(arg: &OsString, word: &str) -> bool {
    let arg = arg.to_string_lossy();
    if word.starts_with("--") {
        arg.split('=').next() == Some(word) || arg == word
    } else {
        arg.starts_with('-') && !arg.starts_with("--") && arg.contains(&word[1..])
    }
}

fn unknown_flag(word: &str, args: &[OsString]) -> String {
    let given = args.iter().find(|arg| matches_flag(arg, word));
    let given = given.map_or_else(|| word.into(), |arg| arg.to_string_lossy());
    if let Some(name) = word.strip_prefix("--") {
        return if name.is_empty() || name.starts_with(['-', '=']) {
            format!("bad flag syntax: {given}")
        } else {
            format!("unknown flag: {word}")
        };
    }
    let letter = &word[1..];
    let group = given.find(letter).map_or(letter, |start| &given[start..]);
    format!("unknown shorthand flag: '{letter}' in -{group}")
}

#[cfg(test)]
mod tests;
