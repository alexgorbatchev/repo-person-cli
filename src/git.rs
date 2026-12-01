//! Bounded Git commands, checkout eligibility and the fingerprint of pending changes.
use crate::{
    Context, Error, Result,
    config::hex,
    join,
    process::{Output, Process},
    state::{Timestamp, from_system},
};
use path_clean::PathClean;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    ffi::{OsStr, OsString},
    fs::{self, File, Metadata},
    io,
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::MetadataExt,
    },
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

pub const GIT_TIMEOUT: Duration = Duration::from_secs(30);
const MUTATION_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const FILE_TYPE_MASK: u32 = 0o170_000;

/// Build an argument list from values that convert to [`OsString`].
#[macro_export]
#[doc(hidden)]
macro_rules! args {
    ($($arg:expr),* $(,)?) => { &[$(::std::ffi::OsString::from($arg)),*] };
}

/// Run Git in `repo` and return its raw output.
pub fn git(context: &Context, repo: &Path, args: &[OsString]) -> Result<Vec<u8>> {
    let slow = ["fetch", "merge", "rebase", "-c", "push", "commit"];
    let timeout = if args
        .first()
        .is_some_and(|arg| slow.iter().any(|s| arg == s))
    {
        MUTATION_TIMEOUT
    } else {
        GIT_TIMEOUT
    };
    let context = context.with_timeout(timeout);
    let mut command = vec![OsString::from("-C"), repo.into()];
    command.extend_from_slice(args);
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let outcome = Process {
        program: OsStr::new("git"),
        args: &command,
        directory: None,
        variables: &[("GIT_TERMINAL_PROMPT", OsStr::new("0"))],
        stdin: None,
    }
    .run(&context, Output::Separate(&mut stdout, &mut stderr));
    let Err(error) = outcome.result else {
        return Ok(stdout);
    };
    let failure = join([Some(error), context.error()]).expect_err("the command failed");
    let args: Vec<_> = args.iter().map(|arg| arg.to_string_lossy()).collect();
    Err(Error::Context {
        before: format!("git [{}] in {}: ", args.join(" "), repo.display()),
        source: Box::new(failure),
        after: format!(": {}", String::from_utf8_lossy(&stderr).trim()),
    })
}

/// Run Git and return its output without surrounding whitespace.
pub fn git_value(context: &Context, repo: &Path, args: &[OsString]) -> Result<OsString> {
    let output = git(context, repo, args)?;
    Ok(OsString::from_vec(output.trim_ascii().to_vec()))
}

/// Whether a Git query answered yes, where exit status 1 means no.
pub fn git_test(context: &Context, repo: &Path, args: &[OsString]) -> Result<bool> {
    match git(context, repo, args) {
        Ok(_) => Ok(true),
        Err(error) if error.exit_code() == Some(1) => Ok(false),
        Err(error) => Err(error),
    }
}

pub fn concat(parts: &[&OsStr]) -> OsString {
    let mut joined = OsString::new();
    for part in parts {
        joined.push(part);
    }
    joined
}

/// Where a branch publishes to.
#[derive(Debug)]
pub struct Upstream {
    pub remote: OsString,
    pub reference: OsString,
    /// The remote-tracking reference.
    pub local: OsString,
}

pub fn tracking(context: &Context, repo: &Path, branch: &OsStr) -> Result<Upstream> {
    let setting = |name: &str| {
        let key = concat(&[OsStr::new("branch."), branch, OsStr::new(name)]);
        git_value(context, repo, args!["config", "--get", key])
    };
    let remote = setting(".remote")?;
    let reference = setting(".merge")?;
    let single_line = |value: &OsStr| !value.as_bytes().iter().any(|byte| b"\r\n".contains(byte));
    let Some(name) = reference.as_bytes().strip_prefix(b"refs/heads/") else {
        return Err(Error::message("expected a single remote tracking branch"));
    };
    if remote == "." || remote.is_empty() || !single_line(&remote) || !single_line(&reference) {
        return Err(Error::message("expected a single remote tracking branch"));
    }
    let local = concat(&[
        OsStr::new("refs/remotes/"),
        &remote,
        OsStr::new("/"),
        OsStr::from_bytes(name),
    ]);
    Ok(Upstream {
        remote,
        reference,
        local,
    })
}

/// Whether the checkout is on `branch`, tracks a remote, has nothing staged and has no
/// Git operation in progress.
pub fn eligible(context: &Context, repo: &Path, branch: &OsStr) -> Result<bool> {
    let current = git_value(context, repo, args!["branch", "--show-current"])?;
    if current.is_empty() || current != branch {
        return Ok(false);
    }
    tracking(context, repo, branch)?;
    for marker in [
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "rebase-merge",
        "rebase-apply",
        "sequencer",
        "index.lock",
    ] {
        let path = git_value(context, repo, args!["rev-parse", "--git-path", marker])?;
        let path = repo.join(path);
        match fs::metadata(&path) {
            Ok(_) => return Ok(false),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(Error::file("stat", &path, error)),
        }
    }
    git_test(context, repo, args!["diff", "--cached", "--quiet"])
}

/// Pending changes: their fingerprint, empty for a clean checkout, and when the newest
/// of them happened.
#[derive(Clone, Debug, Default)]
pub struct Changes {
    pub fingerprint: String,
    pub modified: Timestamp,
}

/// Inspect pending changes. Modification and inode-change times date them, so the
/// result does not depend on when they were first seen.
pub fn inspect_changes(context: &Context, repo: &Path) -> Result<Changes> {
    let status = git(
        context,
        repo,
        args!["status", "--porcelain=v1", "-z", "--untracked-files=all"],
    )?;
    if status.is_empty() {
        return Ok(Changes::default());
    }
    let mut digest = Sha256::new();
    digest.update(status);
    digest.update(git(context, repo, args!["rev-parse", "HEAD"])?);
    let diff = args!["diff", "--binary", "--no-ext-diff", "--no-textconv", "HEAD"];
    digest.update(git(context, repo, diff)?);
    let tracked = args!["diff", "--name-only", "-z", "--no-renames", "HEAD"];
    let untracked = args!["ls-files", "--others", "--exclude-standard", "-z"];
    let mut names = BTreeSet::new();
    for listing in [git(context, repo, tracked)?, git(context, repo, untracked)?] {
        let listed = listing.split(|byte| *byte == 0);
        names.extend(listed.filter(|name| !name.is_empty()).map(<[u8]>::to_vec));
    }
    let mut newest: Option<SystemTime> = None;
    for name in names {
        let modified = digest_path(&mut digest, repo, &name)?;
        newest = newest.max(Some(modified));
    }
    Ok(Changes {
        fingerprint: hex(&digest.finalize()),
        modified: newest.map(from_system),
    })
}

fn digest_path(digest: &mut Sha256, repo: &Path, name: &[u8]) -> Result<SystemTime> {
    let relative = Path::new(OsStr::from_bytes(name));
    let cleaned = relative.clean();
    if relative.is_absolute() || cleaned.starts_with("..") {
        return Err(Error::message(format!(
            "invalid changed path {:?}",
            relative.to_string_lossy()
        )));
    }
    let path = repo.join(cleaned);
    digest.update(name);
    digest.update([0]);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // A removed file has no timestamps. Its nearest surviving directory
            // records entry removal, including removal of an entire subtree.
            let modified = latest_change(&deleted_parent(repo, &path)?);
            digest.update(format!("deleted:{}", nanoseconds(modified)));
            return Ok(modified);
        }
        Err(error) => return Err(Error::file("lstat", &path, error)),
    };
    let modified = latest_change(&metadata);
    digest.update(format!(
        "{}:{}:{}:{}:{}",
        mode(&metadata),
        metadata.size(),
        nanoseconds(file_time(metadata.mtime(), metadata.mtime_nsec())),
        metadata.ino(),
        nanoseconds(modified)
    ));
    if metadata.is_symlink() {
        let target = fs::read_link(&path).map_err(|error| Error::file("readlink", &path, error))?;
        digest.update(target.as_os_str().as_bytes());
    } else if metadata.is_file() {
        let mut file = File::open(&path).map_err(|error| Error::file("open", &path, error))?;
        io::copy(&mut file, &mut HashWriter(digest))
            .map_err(|error| Error::file("read", &path, error))?;
    } else {
        return Err(Error::message(format!(
            "unsupported changed path (nested repository or special file): {}",
            relative.display()
        )));
    }
    Ok(modified)
}

struct HashWriter<'a>(&'a mut Sha256);

impl io::Write for HashWriter<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0.update(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn deleted_parent(repo: &Path, path: &Path) -> Result<Metadata> {
    let mut path = PathBuf::from(path);
    while path != repo {
        if !path.pop() {
            break;
        }
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_dir() => return Ok(metadata),
            Ok(_) => {
                return Err(Error::message(format!(
                    "deleted path parent is not a directory: {}",
                    path.display()
                )));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(Error::file("lstat", &path, error)),
        }
    }
    Err(Error::message(format!(
        "cannot determine deletion time in {}",
        repo.display()
    )))
}

/// The file mode as the fingerprint has always encoded it: permission bits, with the
/// file type and special bits above them. Changing this would discard the cooldown of
/// every recorded failure.
fn mode(metadata: &Metadata) -> u32 {
    let raw = metadata.mode();
    let kind = match raw & FILE_TYPE_MASK {
        0o040_000 => 1 << 31,
        0o120_000 => 1 << 27,
        0o060_000 => 1 << 26,
        0o010_000 => 1 << 25,
        0o140_000 => 1 << 24,
        0o020_000 => 1 << 26 | 1 << 21,
        _ => 0,
    };
    let special = [(0o4000, 1 << 23), (0o2000, 1 << 22), (0o1000, 1 << 20)];
    let special = special.iter().filter(|(bit, _)| raw & bit != 0);
    special.fold(raw & 0o777 | kind, |mode, (_, flag)| mode | flag)
}

fn file_time(seconds: i64, nanoseconds: i64) -> SystemTime {
    let nanoseconds = Duration::from_nanos(nanoseconds.unsigned_abs());
    let whole = Duration::from_secs(seconds.unsigned_abs());
    if seconds < 0 {
        SystemTime::UNIX_EPOCH - whole + nanoseconds
    } else {
        SystemTime::UNIX_EPOCH + whole + nanoseconds
    }
}

fn latest_change(metadata: &Metadata) -> SystemTime {
    file_time(metadata.mtime(), metadata.mtime_nsec())
        .max(file_time(metadata.ctime(), metadata.ctime_nsec()))
}

/// Nanoseconds since the epoch, wrapping as the fingerprint always has.
fn nanoseconds(time: SystemTime) -> i64 {
    let nanoseconds = match time.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(elapsed) => elapsed.as_nanos().cast_signed(),
        Err(before) => -before.duration().as_nanos().cast_signed(),
    };
    nanoseconds as i64
}

/// Whether `ancestor` is reachable from `descendant`.
pub fn is_ancestor(
    context: &Context,
    repo: &Path,
    ancestor: &OsStr,
    descendant: &OsStr,
) -> Result<bool> {
    let args = args!["merge-base", "--is-ancestor", ancestor, descendant];
    git_test(context, repo, args)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_before_the_epoch_keep_their_order() {
        assert_eq!(nanoseconds(file_time(-2, 500_000_000)), -1_500_000_000);
        assert_eq!(nanoseconds(file_time(2, 5)), 2_000_000_005);
    }

    #[test]
    fn deletion_needs_a_surviving_directory() {
        let directory = tempfile::tempdir().unwrap();
        let repo = directory.path().join("repo");
        assert!(
            deleted_parent(&repo, &repo)
                .unwrap_err()
                .to_string()
                .starts_with("cannot determine deletion time in ")
        );
        fs::create_dir(&repo).unwrap();
        fs::write(repo.join("file"), "x").unwrap();
        assert!(
            deleted_parent(&repo, &repo.join("file/gone"))
                .unwrap_err()
                .to_string()
                .starts_with("deleted path parent is not a directory: ")
        );
        assert!(deleted_parent(&repo, &repo.join("file/gone/deeper")).is_err());
        assert!(deleted_parent(&repo, &repo.join("a/b/c")).unwrap().is_dir());
        let mut digest = Sha256::new();
        for name in ["../escape", "/absolute", "a/../../b"] {
            let error = digest_path(&mut digest, &repo, name.as_bytes()).unwrap_err();
            assert!(error.to_string().starts_with("invalid changed path "));
        }
        let error = digest_path(&mut digest, &repo, b"file/child").unwrap_err();
        assert!(error.to_string().ends_with("not a directory"));
    }

    #[test]
    fn modes_encode_types_and_special_bits() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("file");
        fs::write(&path, "x").unwrap();
        let permissions = |bits| {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(bits)).unwrap();
            mode(&fs::symlink_metadata(&path).unwrap())
        };
        assert_eq!(permissions(0o640), 0o640);
        assert_eq!(permissions(0o4755), 0o755 | 1 << 23);
        assert_eq!(permissions(0o2755), 0o755 | 1 << 22);
        let link = directory.path().join("link");
        std::os::unix::fs::symlink("file", &link).unwrap();
        assert_eq!(
            mode(&fs::symlink_metadata(&link).unwrap()) & 1 << 27,
            1 << 27
        );
        assert_eq!(
            mode(&fs::metadata("/tmp").unwrap()),
            0o777 | 1 << 31 | 1 << 20
        );
        assert_eq!(
            mode(&fs::metadata("/dev/null").unwrap()),
            0o666 | 1 << 26 | 1 << 21
        );
        let socket = directory.path().join("socket");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        assert_eq!(mode(&fs::metadata(&socket).unwrap()) & 1 << 24, 1 << 24);
    }

    #[test]
    fn file_times_wrap_like_earlier_fingerprints() {
        // Nanoseconds since the epoch at the start of the year 10000, in 64 bits.
        assert_eq!(
            nanoseconds(file_time(253_402_300_800, 1)),
            -4_852_116_231_933_722_623
        );
        nanoseconds(file_time(i64::MAX, 999_999_999));
        nanoseconds(file_time(i64::MIN, 0));
    }
}
