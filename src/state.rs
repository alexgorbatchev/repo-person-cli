//! What earlier runs left behind: attempt state, readiness and expiring run directories.
use crate::{Error, Result, duration::format_seconds, files, git::Changes};
use chrono::{DateTime, Datelike, FixedOffset, Local, SecondsFormat, TimeDelta};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::DeserializeOwned};
use std::{
    fs, io,
    path::Path,
    time::{Duration, SystemTime},
};

const LOG_RETENTION: Duration = Duration::from_secs(14 * 24 * 60 * 60);
/// About the year 200000 in either direction: file systems store more than the calendar
/// library can represent.
const LATEST_SECONDS: i64 = 6_249_000_000_000;
const ZERO_TIME: &str = "0001-01-01T00:00:00Z";
const NANOSECONDS: i128 = 1_000_000_000;

/// A moment with its offset, or none.
pub type Timestamp = Option<DateTime<FixedOffset>>;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct State {
    #[serde(
        deserialize_with = "null_default",
        skip_serializing_if = "String::is_empty"
    )]
    pub last_run: String,
    #[serde(deserialize_with = "null_default")]
    pub fingerprint: String,
    #[serde(with = "timestamp")]
    pub since: Timestamp,
    #[serde(with = "timestamp")]
    pub last_attempt: Timestamp,
    #[serde(
        deserialize_with = "null_default",
        skip_serializing_if = "String::is_empty"
    )]
    pub failed_fingerprint: String,
    #[serde(with = "timestamp")]
    pub failed_at: Timestamp,
}

/// How long changes must stay quiet, and how long a failed change waits.
#[derive(Clone, Copy, Debug)]
pub struct Windows {
    pub quiet: Duration,
    pub cooldown: Duration,
}

impl State {
    /// Record the current changes and report whether an attempt may start.
    pub fn observe(
        &mut self,
        current: Changes,
        windows: Windows,
        now: DateTime<FixedOffset>,
        retry: bool,
    ) -> bool {
        self.fingerprint = current.fingerprint;
        self.since = current.modified;
        self.readiness(windows, now, retry) == "ready"
    }

    pub fn readiness(&self, windows: Windows, now: DateTime<FixedOffset>, retry: bool) -> String {
        if self.fingerprint.is_empty() {
            return "clean".into();
        }
        let Some(since) = self.since else {
            return "waiting: filesystem change time unavailable".into();
        };
        let remaining = windows.quiet.as_nanos().cast_signed() - elapsed(since, now);
        if remaining > 0 {
            let seconds = (remaining + NANOSECONDS / 2) / NANOSECONDS;
            return format!(
                "waiting: quiet window remaining {} (last change {})",
                format_seconds(u64::try_from(seconds).unwrap_or(u64::MAX)),
                display_time(since)
            );
        }
        if !retry
            && self.failed_fingerprint == self.fingerprint
            && let Some(failed_at) = self.failed_at
            && elapsed(failed_at, now) < windows.cooldown.as_nanos().cast_signed()
        {
            let end = TimeDelta::from_std(windows.cooldown)
                .ok()
                .and_then(|cooldown| failed_at.checked_add_signed(cooldown))
                .unwrap_or_else(|| representable(LATEST_SECONDS, 0));
            return format!("waiting: failure cooldown until {}", display_time(end));
        }
        "ready".into()
    }
}

fn elapsed(from: DateTime<FixedOffset>, to: DateTime<FixedOffset>) -> i128 {
    let difference = to.signed_duration_since(from);
    i128::from(difference.num_seconds()) * NANOSECONDS + i128::from(difference.subsec_nanos())
}

pub fn now() -> DateTime<FixedOffset> {
    Local::now().fixed_offset()
}

pub fn from_system(time: SystemTime) -> DateTime<FixedOffset> {
    let (seconds, nanoseconds) = match time.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(after) => (i128::from(after.as_secs()), after.subsec_nanos()),
        Err(before) => {
            let before = before.duration();
            let nanoseconds = before.subsec_nanos();
            let seconds = -i128::from(before.as_secs());
            if nanoseconds == 0 {
                (seconds, 0)
            } else {
                (seconds - 1, 1_000_000_000 - nanoseconds)
            }
        }
    };
    let latest = i128::from(LATEST_SECONDS);
    let seconds = seconds.clamp(-latest, latest);
    representable(
        i64::try_from(seconds).unwrap_or(LATEST_SECONDS),
        nanoseconds,
    )
}

/// Local time for a moment within the limits that file times are held to.
fn representable(seconds: i64, nanoseconds: u32) -> DateTime<FixedOffset> {
    let time = DateTime::from_timestamp(seconds, nanoseconds).unwrap_or_default();
    time.with_timezone(&Local).fixed_offset()
}

/// Local time to the minute.
pub fn display_time(time: DateTime<FixedOffset>) -> String {
    time.with_timezone(&Local)
        .format("%Y-%m-%d %H:%M")
        .to_string()
}

pub fn load(path: &Path) -> Result<State> {
    files::read_if_exists(path)?.map_or_else(
        || Ok(State::default()),
        |data| {
            parse_object(&data)
                .map_err(|error| Error::message(format!("read state {}: {error}", path.display())))
        },
    )
}

/// Parse JSON, letting the last of any repeated keys win.
pub fn parse<T: DeserializeOwned + Default>(data: &[u8]) -> serde_json::Result<T> {
    let value: serde_json::Value = serde_json::from_str(&String::from_utf8_lossy(data))?;
    if value.is_null() {
        return Ok(T::default());
    }
    serde_json::from_value(value)
}

/// Parse a JSON object, refusing the array that could stand for its fields.
pub fn parse_object<T: DeserializeOwned + Default>(data: &[u8]) -> serde_json::Result<T> {
    if parse::<serde_json::Value>(data)?.is_array() {
        return Err(serde::de::Error::custom("expected an object"));
    }
    parse(data)
}

/// Read a null as the type's default.
pub fn null_default<'de, T, D>(deserializer: D) -> std::result::Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: Deserializer<'de>,
{
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
}

/// RFC 3339 with the shortest exact fraction, the form earlier releases wrote.
///
/// Years that the form cannot hold are refused, because a file that contained one could
/// not be read again.
pub fn rfc3339(time: DateTime<FixedOffset>) -> Result<String> {
    if !(0..=9999).contains(&time.year()) {
        return Err(Error::message(
            "error calling MarshalJSON for type time.Time: Time.MarshalJSON: year outside of range [0,9999]",
        ));
    }
    let text = time.to_rfc3339_opts(SecondsFormat::Nanos, true);
    let (date, rest) = text.split_once('.').unwrap_or((&text, ""));
    let (fraction, offset) = rest.split_at(rest.len().min(9));
    let fraction = fraction.trim_end_matches('0');
    let point = if fraction.is_empty() { "" } else { "." };
    Ok(format!("{date}{point}{fraction}{offset}"))
}

mod timestamp {
    use super::*;

    pub fn serialize<S: Serializer>(
        time: &Timestamp,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        let text = time.map_or_else(|| Ok(ZERO_TIME.into()), rfc3339);
        serializer.serialize_str(&text.map_err(serde::ser::Error::custom)?)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Timestamp, D::Error> {
        let Some(text) = Option::<String>::deserialize(deserializer)? else {
            return Ok(None);
        };
        let time = DateTime::parse_from_rfc3339(&text).map_err(serde::de::Error::custom)?;
        let zero = DateTime::parse_from_rfc3339(ZERO_TIME).map_err(serde::de::Error::custom)?;
        Ok((time != zero).then_some(time))
    }
}

/// Remove run directories older than the retention period, except the report of an
/// unresolved failure.
pub fn prune(directory: &Path, now: SystemTime) -> Result {
    let state = load(&directory.join("state.json"))?;
    let runs = directory.join("runs");
    let entries = match fs::read_dir(&runs) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(Error::file("open", &runs, error)),
    };
    for entry in entries {
        let entry = entry.map_err(|error| Error::file("readdirent", &runs, error))?;
        let unresolved = entry.file_name().to_str() == Some(state.last_run.as_str())
            && !state.failed_fingerprint.is_empty();
        let path = entry.path();
        let metadata = entry
            .metadata()
            .map_err(|error| Error::file("lstat", &path, error))?;
        if !metadata.is_dir() || unresolved {
            continue;
        }
        let modified = metadata
            .modified()
            .map_err(|error| Error::file("lstat", &path, error))?;
        if now
            .duration_since(modified)
            .is_ok_and(|age| age > LOG_RETENTION)
        {
            fs::remove_dir_all(&path).map_err(|error| Error::file("unlinkat", &path, error))?;
        }
    }
    Ok(())
}

pub fn failure_log(
    directory: &Path,
    run_id: &str,
    baseline: &str,
    message: &str,
    details: &impl Serialize,
) -> Result {
    let details = files::to_json(details)?;
    files::create_directory(directory)?;
    let text = format!(
        "# Unresolved commit sweep\n\nRun: `{run_id}`\n\nBaseline: `{baseline}`\n\n{message}\n\n```json\n{details}\n```\n\nExecution output: `runs/{run_id}/`\n"
    );
    files::write(&directory.join("LOG.md"), text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOWS: Windows = Windows {
        quiet: Duration::from_secs(15 * 60),
        cooldown: Duration::from_secs(24 * 60 * 60),
    };

    fn at(text: &str) -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339(text).unwrap()
    }

    #[test]
    fn readiness_follows_quiet_time_and_cooldown() {
        let mut state = State::default();
        let now = at("2026-11-30T12:00:00Z");
        assert_eq!(state.readiness(WINDOWS, now, false), "clean");
        state.fingerprint = "x".into();
        assert_eq!(
            state.readiness(WINDOWS, now, false),
            "waiting: filesystem change time unavailable"
        );
        state.since = Some(at("2026-11-30T11:50:00.4Z"));
        assert!(
            state
                .readiness(WINDOWS, now, true)
                .starts_with("waiting: quiet window remaining 5m0s (last change 20")
        );
        state.since = Some(at("2026-11-30T13:00:00Z"));
        assert!(
            state
                .readiness(WINDOWS, now, false)
                .starts_with("waiting: quiet window remaining 1h15m0s ")
        );
        state.since = Some(at("2026-11-30T11:45:00Z"));
        assert_eq!(state.readiness(WINDOWS, now, false), "ready");
        state.failed_fingerprint = "x".into();
        assert_eq!(state.readiness(WINDOWS, now, false), "ready", "no failure");
        state.failed_at = Some(at("2026-11-29T12:00:01Z"));
        assert!(
            state
                .readiness(WINDOWS, now, false)
                .starts_with("waiting: failure cooldown until 20")
        );
        assert_eq!(state.readiness(WINDOWS, now, true), "ready");
        let endless = Windows {
            cooldown: Duration::from_nanos(i64::MAX as u64),
            ..WINDOWS
        };
        assert!(
            state
                .readiness(endless, now, false)
                .starts_with("waiting: failure cooldown until ")
        );
        state.failed_at = Some(at("2026-11-29T12:00:00Z"));
        assert_eq!(state.readiness(WINDOWS, now, false), "ready", "expired");
        let changed = Changes {
            fingerprint: "y".into(),
            modified: Some(at("2026-11-30T11:00:00Z")),
        };
        state.failed_at = Some(now);
        assert!(state.observe(changed, WINDOWS, now, false));
        assert_eq!(state.fingerprint, "y");
    }

    #[test]
    fn state_files_round_trip_without_losing_precision() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state.json");
        assert!(load(&path).unwrap().fingerprint.is_empty());
        let text = "{\n  \"last_run\": \"r\",\n  \"fingerprint\": \"f\",\n  \"since\": \"2026-11-30T12:00:00.123456789-08:00\",\n  \"last_attempt\": \"2026-11-30T12:00:00.1Z\",\n  \"failed_fingerprint\": \"f\",\n  \"failed_at\": \"0001-01-01T00:00:00Z\"\n}\n";
        fs::write(&path, text).unwrap();
        let state = load(&path).unwrap();
        assert!(state.failed_at.is_none());
        files::write_json(&path, &state).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
        files::write_json(&path, &State::default()).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            format!(
                "{{\n  \"fingerprint\": \"\",\n  \"since\": \"{ZERO_TIME}\",\n  \"last_attempt\": \"{ZERO_TIME}\",\n  \"failed_at\": \"{ZERO_TIME}\"\n}}\n"
            )
        );
        for lenient in [
            "null",
            "{}",
            "{\"fingerprint\":null,\"since\":null,\"unknown\":1}",
            "{\"fingerprint\":\"a\",\"fingerprint\":\"\"}",
        ] {
            fs::write(&path, lenient).unwrap();
            assert!(load(&path).unwrap().fingerprint.is_empty(), "{lenient}");
        }
        for broken in ["broken", "", "{\"since\":\"yesterday\"}", "[]"] {
            fs::write(&path, broken).unwrap();
            assert!(
                load(&path)
                    .unwrap_err()
                    .to_string()
                    .starts_with("read state "),
                "{broken}"
            );
        }
        assert!(load(directory.path()).is_err());
        assert_eq!(
            rfc3339(at("2026-11-30T12:00:00+02:00")).unwrap(),
            "2026-11-30T12:00:00+02:00"
        );
    }

    #[test]
    fn pruning_keeps_recent_and_unresolved_runs() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        prune(root, SystemTime::now()).unwrap();
        let state = State {
            last_run: "unresolved".into(),
            failed_fingerprint: "pending".into(),
            ..State::default()
        };
        files::write_json(&root.join("state.json"), &state).unwrap();
        for name in ["unresolved", "resolved", "new"] {
            let path = root.join("runs").join(name);
            files::create_directory(&path).unwrap();
            fs::write(path.join("LOG.md"), "report").unwrap();
            if name != "new" {
                let old = SystemTime::now() - 2 * LOG_RETENTION;
                fs::File::open(&path).unwrap().set_modified(old).unwrap();
            }
        }
        fs::write(root.join("runs/file"), "not a directory").unwrap();
        prune(root, SystemTime::now()).unwrap();
        assert!(root.join("runs/unresolved/LOG.md").exists());
        assert!(root.join("runs/new").exists() && root.join("runs/file").exists());
        assert!(!root.join("runs/resolved").exists());
        fs::remove_dir_all(root.join("runs")).unwrap();
        fs::write(root.join("runs"), "file").unwrap();
        assert!(prune(root, SystemTime::now()).is_err());
        assert!(prune(&root.join("runs"), SystemTime::now()).is_err());
    }

    #[test]
    fn failure_logs_hold_the_details() {
        let directory = tempfile::tempdir().unwrap();
        let details = serde_json::json!({"detail": "failed"});
        failure_log(directory.path(), "id", "sha", "error", &details).unwrap();
        assert_eq!(
            fs::read_to_string(directory.path().join("LOG.md")).unwrap(),
            "# Unresolved commit sweep\n\nRun: `id`\n\nBaseline: `sha`\n\nerror\n\n```json\n{\n  \"detail\": \"failed\"\n}\n```\n\nExecution output: `runs/id/`\n"
        );
        let file = directory.path().join("file");
        fs::write(&file, "x").unwrap();
        assert!(failure_log(&file, "id", "sha", "error", &details).is_err());
    }

    #[test]
    fn extreme_file_times_neither_panic_nor_corrupt_the_state() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state.json");
        files::write_json(&path, &State::default()).unwrap();
        let before = fs::read(&path).unwrap();
        let epoch = SystemTime::UNIX_EPOCH;
        let seconds = Duration::from_secs;
        for (time, storable) in [
            (epoch + seconds(253_402_200_000), true),
            (epoch + seconds(253_500_000_000), false),
            (epoch + seconds(i64::MAX as u64), false),
            (epoch - seconds(62_100_000_000), true),
            (epoch - seconds(62_300_000_000), false),
            (epoch - seconds(i64::MAX as u64), false),
            (epoch - Duration::from_millis(1500), true),
        ] {
            let mut state = State::default();
            let changes = Changes {
                fingerprint: "x".into(),
                modified: Some(from_system(time)),
            };
            state.observe(changes, WINDOWS, now(), false);
            assert!(!state.readiness(WINDOWS, now(), false).is_empty());
            state.failed_fingerprint = "x".into();
            state.failed_at = state.since;
            state.since = Some(from_system(epoch));
            state.readiness(WINDOWS, at("0001-01-02T00:00:00Z"), false);
            let written = files::write_json(&path, &state);
            assert_eq!(written.is_ok(), storable, "{time:?}");
            if storable {
                load(&path).unwrap();
                fs::write(&path, &before).unwrap();
            } else {
                assert_eq!(
                    written.unwrap_err().to_string(),
                    "json: error calling MarshalJSON for type time.Time: Time.MarshalJSON: year outside of range [0,9999]"
                );
            }
            assert_eq!(fs::read(&path).unwrap(), before);
        }
        let early = from_system(epoch - Duration::from_millis(1500));
        assert_eq!(early, at("1969-12-31T23:59:58.5Z"));
    }
}
