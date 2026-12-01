//! Private state files: owner-only modes, atomic JSON and locks.
use crate::{Error, Result};
use rustix::io::Errno;
use serde::Serialize;
use std::{
    fs::{self, DirBuilder, File, OpenOptions, TryLockError},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::Path,
};

pub fn create_directory(path: &Path) -> Result {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .map_err(|error| match error.kind() {
            // A file stands where a directory is needed.
            io::ErrorKind::AlreadyExists => Error::file("mkdir", path, Errno::NOTDIR.into()),
            _ => Error::file("mkdir", path, error),
        })
}

pub fn create_parent(path: &Path) -> Result {
    path.parent().map_or(Ok(()), create_directory)
}

/// Open a file for writing from its start, owner-only if it is new.
pub fn truncate(path: &Path) -> Result<File> {
    open_truncated(path, 0o600)
}

/// Open an agent's stream for writing from its start, with the umask's permissions.
pub fn create_stream(path: &Path) -> Result<File> {
    open_truncated(path, 0o666)
}

fn open_truncated(path: &Path, mode: u32) -> Result<File> {
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode)
        .open(path)
        .map_err(|error| Error::file("open", path, error))
}

pub fn write(path: &Path, data: &[u8]) -> Result {
    truncate(path)?
        .write_all(data)
        .map_err(|error| Error::file("write", path, error))
}

pub fn read(path: &Path) -> Result<Vec<u8>> {
    fs::read(path).map_err(|error| Error::file("open", path, error))
}

/// Read a file that may not exist.
pub fn read_if_exists(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(data) => Ok(Some(data)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Error::file("open", path, error)),
    }
}

pub fn remove_if_exists(path: &Path) -> Result {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            Err(Error::file("remove", path, error))
        }
        _ => Ok(()),
    }
}

/// Indented JSON that is also safe inside HTML, the form earlier releases wrote.
pub fn to_json(value: &impl Serialize) -> Result<String> {
    let text = serde_json::to_string_pretty(value)
        .map_err(|error| Error::message(format!("json: {error}")))?;
    // These characters only occur inside strings.
    Ok(text
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029"))
}

/// Replace a JSON file atomically.
pub fn write_json(path: &Path, value: &impl Serialize) -> Result {
    let encoded = to_json(value)? + "\n";
    create_parent(path)?;
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".new");
    let temporary = Path::new(&temporary);
    write(temporary, encoded.as_bytes())?;
    fs::rename(temporary, path).map_err(|error| {
        Error::file("rename", temporary, error).context(format!("replace {}: ", path.display()))
    })
}

/// A held lock. Dropping it unlocks explicitly, because a child that is just being
/// started briefly shares the open file and would keep it locked past closing.
#[derive(Debug)]
pub struct Lock(File);

impl Drop for Lock {
    fn drop(&mut self) {
        // Closing the file releases the lock as well.
        let _ = self.0.unlock();
    }
}

/// Take an exclusive lock that is released when the returned guard is dropped. The lock
/// file stays in place, because other holders may already have it open.
pub fn lock(path: &Path) -> Result<Lock> {
    create_parent(path)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)
        .map_err(|error| Error::file("open", path, error))?;
    match file.try_lock() {
        Ok(()) => Ok(Lock(file)),
        Err(TryLockError::WouldBlock) => Err(Error::Locked),
        Err(TryLockError::Error(error)) => Err(Error::file("lock", path, error)),
    }
}

/// Whether another open file holds the lock, without creating the lock file.
pub fn is_locked(path: &Path) -> Result<bool> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(Error::file("open", path, error)),
    };
    match file.try_lock_shared() {
        Ok(()) => {
            drop(Lock(file));
            Ok(false)
        }
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(error)) => Err(Error::file("lock", path, error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn json_escapes_markup_and_replaces_atomically() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("nested/state.json");
        write_json(&path, &"old").unwrap();
        write_json(&path, &["<a> & b\u{2028}\u{2029}"]).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[\n  \"\\u003ca\\u003e \\u0026 b\\u2028\\u2029\"\n]\n"
        );
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
        assert!(!path.with_extension("json.new").exists());
        let keys = std::collections::HashMap::from([((1, 2), 3)]);
        assert!(write_json(&path, &keys).is_err(), "unrepresentable value");
    }

    #[test]
    fn failures_name_the_path() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("file");
        write(&file, b"occupied").unwrap();
        let child = file.join("child");
        assert!(
            lock(&child)
                .unwrap_err()
                .to_string()
                .contains("not a directory")
        );
        assert!(lock(directory.path()).is_err());
        assert!(write_json(&child, &"x").is_err());
        assert!(write_json(directory.path(), &"x").is_err());
        let blocked = directory.path().join("blocked");
        fs::create_dir(directory.path().join("blocked.new")).unwrap();
        assert!(write_json(&blocked, &"x").is_err());
        assert!(read(&child).is_err());
        assert!(read_if_exists(&child).is_err());
        assert!(read_if_exists(&blocked).unwrap().is_none());
        assert!(remove_if_exists(&child).is_err());
        remove_if_exists(&blocked).unwrap();
        assert!(is_locked(&child).is_err());
        let target = directory.path().join("full");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("x"), "x").unwrap();
        assert!(
            write_json(&target, &"x")
                .unwrap_err()
                .to_string()
                .starts_with("replace ")
        );
    }

    #[test]
    fn locks_exclude_each_other_until_dropped() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("nested/a.lock");
        assert!(!is_locked(&path).unwrap());
        let held = lock(&path).unwrap();
        assert!(lock(&path).unwrap_err().is_locked());
        assert!(is_locked(&path).unwrap());
        drop(held);
        assert!(!is_locked(&path).unwrap());
        lock(&path).unwrap();
        assert!(path.exists());
    }
}
