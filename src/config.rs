//! `repo-person.toml`, read from the repository root.
use crate::{
    Context, Error, Result, args, duration, files,
    git::{git, git_value},
};
use path_clean::PathClean;
use sha2::{Digest, Sha256};
use std::{
    fs::OpenOptions,
    io::Write,
    os::unix::{ffi::OsStrExt, fs::OpenOptionsExt},
    path::{Path, PathBuf},
    time::Duration,
};
use toml::{Table, Value, value::Datetime};

pub const CONFIG_NAME: &str = "repo-person.toml";

pub const TEMPLATE: &str = r#"# Synchronize clean checkouts and finish quiet changes with Codex.
sync = true
sweep = true
# Optional argv commands; run without a shell from the repository root.
# after_sync = ["just", "setup"]
# checks = [["just", "check"], ["just", "test"]]
# Scanner receives REPOSITORY BASE HEAD appended to these arguments.
# scanner = ["bash", "/path/to/shared/gitleaks/check.sh", "outgoing"]

[agent]
model = "gpt-6.1-sol"
effort = "low"
quiet = "15m"
cooldown = "24h"
timeout = "10m"
# prompt = "prompts/maintenance.md"
"#;

const DEFAULT_PROMPT: &[u8] = include_bytes!("../prompts/commit-sweep.md");

/// Commands are argv arrays, executed without a shell in the repository root.
#[derive(Clone, Debug)]
pub struct Config {
    pub sync: bool,
    pub sweep: bool,
    pub state_dir: PathBuf,
    pub after_sync: Vec<String>,
    /// `None` when the file does not mention checks, which the agent sees as null.
    pub checks: Option<Vec<Vec<String>>>,
    pub scanner: Vec<String>,
    pub agent: AgentConfig,
    pub repo: PathBuf,
}

#[derive(Clone, Debug)]
pub struct AgentConfig {
    pub model: String,
    pub effort: String,
    pub quiet: Duration,
    pub cooldown: Duration,
    pub timeout: Duration,
    pub prompt: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            sync: true,
            sweep: true,
            state_dir: PathBuf::new(),
            after_sync: Vec::new(),
            checks: None,
            scanner: Vec::new(),
            agent: AgentConfig {
                model: "gpt-6.1-sol".into(),
                effort: "low".into(),
                quiet: Duration::from_secs(15 * 60),
                cooldown: Duration::from_secs(24 * 60 * 60),
                timeout: Duration::from_secs(10 * 60),
                prompt: String::new(),
            },
            repo: PathBuf::new(),
        }
    }
}

/// The canonical top directory of the checkout that contains `path`.
pub fn root(context: &Context, path: &Path) -> Result<PathBuf> {
    let root = git_value(context, path, args!["rev-parse", "--show-toplevel"])?;
    let root = PathBuf::from(root);
    root.canonicalize()
        .map_err(|error| Error::file("lstat", &root, error))
}

pub fn load(context: &Context, path: &Path) -> Result<Config> {
    let mut config = Config {
        repo: root(context, path)?,
        ..Config::default()
    };
    let data = files::read(&config.repo.join(CONFIG_NAME))?;
    decode(&mut config, &data)?;
    if config.agent.model.is_empty() {
        return Err(Error::message("agent.model must not be empty"));
    }
    if !["minimal", "low", "medium", "high", "xhigh"].contains(&config.agent.effort.as_str()) {
        return Err(Error::message("invalid agent.effort"));
    }
    let checks = config.checks.as_deref().unwrap_or_default();
    let unnamed = |command: &Vec<String>| command.first().is_some_and(String::is_empty);
    if checks.iter().any(unnamed) || unnamed(&config.after_sync) || unnamed(&config.scanner) {
        return Err(Error::message("command executable must not be empty"));
    }
    if checks.iter().any(Vec::is_empty) {
        return Err(Error::message("check command must not be empty"));
    }
    if config.state_dir.as_os_str().is_empty() {
        let digest = Sha256::digest(config.repo.as_os_str().as_bytes());
        config.state_dir = context.environment().state_home()?.join(hex(&digest));
    } else if !config.state_dir.is_absolute() {
        config.state_dir = config.repo.join(&config.state_dir).clean();
    }
    // State must not turn into work for the next sweep.
    if config.state_dir.clean().starts_with(&config.repo) {
        let state = config.state_dir.join("state.json").clean();
        if git(context, &config.repo, args!["check-ignore", "-q", state]).is_err() {
            return Err(Error::message(
                "state_dir inside repository must be Git-ignored",
            ));
        }
    }
    Ok(config)
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Create the configuration file in the repository root, refusing to replace one.
pub fn init(context: &Context, path: &Path) -> Result {
    let path = root(context, path)?.join(CONFIG_NAME);
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(&path)
        .map_err(|error| Error::file("open", &path, error))?
        .write_all(TEMPLATE.as_bytes())
        .map_err(|error| Error::file("write", &path, error))
}

impl Config {
    pub fn prompt(&self) -> Result<Vec<u8>> {
        if self.agent.prompt.is_empty() {
            return Ok(DEFAULT_PROMPT.to_vec());
        }
        files::read(&self.repo.join(&self.agent.prompt))
    }

    pub fn state_path(&self) -> PathBuf {
        self.state_dir.join("state.json")
    }
}

fn decode(config: &mut Config, data: &[u8]) -> Result {
    let failure = |text: String| Error::message(format!("{CONFIG_NAME}: {text}"));
    let text =
        std::str::from_utf8(data).map_err(|_| failure("toml: invalid UTF-8 character".into()))?;
    let table: Table = text
        .parse()
        .map_err(|error: toml::de::Error| failure(format!("toml: {}", error.message())))?;
    // Unknown keys are reported last, after values of the wrong type.
    let mut unknown = false;
    let mut durations = [("quiet", None), ("cooldown", None), ("timeout", None)];
    for (key, value) in &table {
        // Keys match without regard to case, as they always have.
        match key.to_lowercase().as_str() {
            "sync" => config.sync = boolean(value, "Sync").map_err(failure)?,
            "sweep" => config.sweep = boolean(value, "Sweep").map_err(failure)?,
            "state_dir" => {
                config.state_dir = string(value, "Config.StateDir").map_err(failure)?.into();
            }
            "after_sync" => config.after_sync = command(value, "AfterSync").map_err(failure)?,
            "scanner" => config.scanner = command(value, "Scanner").map_err(failure)?,
            "checks" => {
                let checks = array(value, "Checks", "[][]string").map_err(failure)?;
                let checks = checks.iter().map(|check| command(check, "Checks"));
                config.checks = Some(checks.collect::<Decoded<_>>().map_err(failure)?);
            }
            "agent" => {
                let Value::Table(table) = value else {
                    return Err(failure(mismatch(
                        value,
                        "Config.Agent",
                        "maintenance.AgentConfig",
                    )));
                };
                for (key, value) in table {
                    let agent = &mut config.agent;
                    let (target, field) = match key.to_lowercase().as_str() {
                        "model" => (&mut agent.model, "Model"),
                        "effort" => (&mut agent.effort, "Effort"),
                        "prompt" => (&mut agent.prompt, "Prompt"),
                        "quiet" => (durations[0].1.insert(String::new()), "Quiet"),
                        "cooldown" => (durations[1].1.insert(String::new()), "Cooldown"),
                        "timeout" => (durations[2].1.insert(String::new()), "Timeout"),
                        _ => {
                            unknown = true;
                            continue;
                        }
                    };
                    *target = string(value, &format!("AgentConfig.{field}")).map_err(failure)?;
                }
            }
            _ => unknown = true,
        }
    }
    if unknown {
        return Err(failure(
            "strict mode: fields in the document are missing in the target struct".into(),
        ));
    }
    let agent = &mut config.agent;
    for ((name, text), target) in
        durations
            .into_iter()
            .zip([&mut agent.quiet, &mut agent.cooldown, &mut agent.timeout])
    {
        if let Some(text) = text {
            *target = duration::parse_positive(&text).ok_or_else(|| {
                Error::message(format!("agent.{name} must be a positive duration"))
            })?;
        }
    }
    Ok(())
}

type Decoded<T> = std::result::Result<T, String>;

fn boolean(value: &Value, field: &str) -> Decoded<bool> {
    value
        .as_bool()
        .ok_or_else(|| mismatch(value, &format!("Config.{field}"), "bool"))
}

fn string(value: &Value, field: &str) -> Decoded<String> {
    value
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| mismatch(value, field, "string"))
}

fn array<'a>(value: &'a Value, field: &str, kind: &str) -> Decoded<&'a Vec<Value>> {
    value
        .as_array()
        .ok_or_else(|| mismatch(value, &format!("Config.{field}"), kind))
}

fn command(value: &Value, field: &str) -> Decoded<Vec<String>> {
    array(value, field, "[]string")?
        .iter()
        .map(|word| string(word, &format!("Config.{field}")))
        .collect()
}

fn mismatch(value: &Value, field: &str, kind: &str) -> String {
    let found = match value {
        Value::String(_) => "string",
        Value::Integer(_) => "integer",
        Value::Float(_) => "float",
        Value::Boolean(_) => "boolean",
        Value::Array(_) => "array",
        Value::Table(_) => "inline table",
        Value::Datetime(Datetime {
            date: Some(_),
            time: Some(_),
            offset: Some(_),
        }) => "datetime",
        Value::Datetime(Datetime {
            date: Some(_),
            time: Some(_),
            ..
        }) => "local datetime",
        Value::Datetime(Datetime { date: Some(_), .. }) => "local date",
        Value::Datetime(_) => "local time",
    };
    format!("toml: cannot decode TOML {found} into struct field maintenance.{field} of type {kind}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decoded(text: &str) -> std::result::Result<Config, String> {
        let mut config = Config::default();
        decode(&mut config, text.as_bytes()).map_err(|error| error.to_string())?;
        Ok(config)
    }

    #[test]
    fn reads_every_setting_in_any_case() {
        let config = decoded(
            "SYNC=false\nsweep=false\nstate_dir=\"/s\"\nafter_sync=[\"a\",\"b\"]\nchecks=[[\"c\"]]\n\
             scanner=[\"d\"]\n[Agent]\nmodel=\"m\"\neffort=\"high\"\nQuiet=\"1s\"\ncooldown=\"2s\"\n\
             timeout=\"3s\"\nprompt=\"p\"\n",
        )
        .unwrap();
        assert!(!config.sync && !config.sweep);
        assert_eq!(config.state_dir, Path::new("/s"));
        assert_eq!(config.after_sync, ["a", "b"]);
        assert_eq!(config.checks, Some(vec![vec!["c".to_owned()]]));
        assert_eq!(config.scanner, ["d"]);
        assert_eq!(config.agent.model, "m");
        assert_eq!(config.agent.effort, "high");
        assert_eq!(config.agent.quiet, Duration::from_secs(1));
        assert_eq!(config.agent.cooldown, Duration::from_secs(2));
        assert_eq!(config.agent.timeout, Duration::from_secs(3));
        assert_eq!(config.agent.prompt, "p");
        assert!(decoded("").unwrap().checks.is_none());
        assert!(decoded(TEMPLATE).unwrap().sync);
        // The last of two spellings wins.
        assert!(decoded("Sync=false\nsync=true").unwrap().sync);
    }

    #[test]
    fn rejects_unknown_keys_and_wrong_types() {
        let field = |found: &str, field: &str, kind: &str| {
            format!(
                "repo-person.toml: toml: cannot decode TOML {found} into struct field maintenance.{field} of type {kind}"
            )
        };
        let strict =
            "repo-person.toml: strict mode: fields in the document are missing in the target struct"
                .to_owned();
        for (text, want) in [
            ("bogus=true", strict.clone()),
            ("repo=\"x\"", strict.clone()),
            ("[agent]\nbogus=1\n[x]\ny=1", strict),
            ("bogus=1\nsync=1", field("integer", "Config.Sync", "bool")),
            ("sweep=\"x\"", field("string", "Config.Sweep", "bool")),
            ("state_dir=1.5", field("float", "Config.StateDir", "string")),
            (
                "state_dir=true",
                field("boolean", "Config.StateDir", "string"),
            ),
            (
                "state_dir={a=1}",
                field("inline table", "Config.StateDir", "string"),
            ),
            (
                "state_dir=2020-01-01",
                field("local date", "Config.StateDir", "string"),
            ),
            ("sync=07:32:00", field("local time", "Config.Sync", "bool")),
            (
                "sync=1979-05-27T07:32:00",
                field("local datetime", "Config.Sync", "bool"),
            ),
            (
                "sync=1979-05-27T07:32:00Z",
                field("datetime", "Config.Sync", "bool"),
            ),
            (
                "after_sync=[1]",
                field("integer", "Config.AfterSync", "string"),
            ),
            (
                "scanner=\"x\"",
                field("string", "Config.Scanner", "[]string"),
            ),
            (
                "checks=\"a\"",
                field("string", "Config.Checks", "[][]string"),
            ),
            (
                "checks=[\"a\"]",
                field("string", "Config.Checks", "[]string"),
            ),
            ("checks=[[1]]", field("integer", "Config.Checks", "string")),
            (
                "agent=[]",
                field("array", "Config.Agent", "maintenance.AgentConfig"),
            ),
            (
                "[agent]\nquiet=15",
                field("integer", "AgentConfig.Quiet", "string"),
            ),
            (
                "[agent]\nquiet=\"1x\"",
                "agent.quiet must be a positive duration".into(),
            ),
            (
                "[agent]\ncooldown=\"0s\"",
                "agent.cooldown must be a positive duration".into(),
            ),
            (
                "[agent]\ntimeout=\"-1s\"",
                "agent.timeout must be a positive duration".into(),
            ),
        ] {
            assert_eq!(decoded(text).unwrap_err(), want, "{text}");
        }
        assert!(
            decoded("sync=")
                .unwrap_err()
                .starts_with("repo-person.toml: toml: ")
        );
        let mut config = Config::default();
        assert!(decode(&mut config, b"\xff=1").is_err());
    }
}
