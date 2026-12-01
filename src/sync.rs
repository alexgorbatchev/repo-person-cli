//! Safe synchronization: fetch, fast-forward or rebase, scan, and push without force.
use crate::{
    Context, Error, Result, args,
    config::Config,
    files,
    git::{GIT_TIMEOUT, concat, eligible, git, git_value, is_ancestor, tracking},
    join, merge,
    output::incomplete,
    process::{Output, Process},
};
use std::{
    ffi::{OsStr, OsString},
    os::unix::ffi::OsStrExt,
    path::Path,
};

/// Whether the checkout is eligible, has no changes and is still at `head`.
fn clean(context: &Context, repo: &Path, branch: &OsStr, head: &OsStr) -> Result<bool> {
    if !eligible(context, repo, branch)? {
        return Ok(false);
    }
    let status = args!["status", "--porcelain", "--untracked-files=normal"];
    if !git(context, repo, status)?.is_empty() {
        return Ok(false);
    }
    Ok(git_value(context, repo, args!["rev-parse", "HEAD"])? == head)
}

/// Fail when the checkout moved since it was inspected.
fn still_clean(
    context: &Context,
    repo: &Path,
    branch: &OsStr,
    head: &OsStr,
    changed: &str,
) -> Result {
    if clean(context, repo, branch, head)? {
        Ok(())
    } else {
        Err(Error::message(changed))
    }
}

/// Bring a clean checkout and its upstream together. A checkout that is not clean is
/// left alone, and its remote is not contacted.
pub fn synchronize(context: &Context, config: &Config, branch: &OsStr, log: &Path) -> Result {
    incomplete(&config.state_dir)?;
    let repo = &config.repo;
    let mut head = git_value(context, repo, args!["rev-parse", "HEAD"])?;
    if !clean(context, repo, branch, &head)? {
        return Ok(());
    }
    refuse_blocked(context, config, &head)?;
    let upstream = tracking(context, repo, branch)?;
    let remote = &upstream.remote;
    let fetch_url = git_value(context, repo, args!["remote", "get-url", "--all", remote])?;
    let push_args = args!["remote", "get-url", "--push", "--all", remote];
    let push_url = git_value(context, repo, push_args)?;
    if fetch_url != push_url || fetch_url.as_bytes().contains(&b'\n') {
        return Err(Error::message(
            "fetch and push must use the same single destination",
        ));
    }
    let target = fetch(context, repo, &upstream)?;
    let changed = "checkout changed during fetch";
    still_clean(context, repo, branch, &head, changed)?;
    let no_submodules = "submodule.recurse=false";
    if is_ancestor(context, repo, &head, &target)? {
        let merge = args![
            "-c",
            no_submodules,
            "merge",
            "--no-autostash",
            "--ff-only",
            target
        ];
        git(context, repo, merge)?;
        return Ok(());
    }
    scan(context, repo, &config.scanner, &target, &head, log)?;
    if !is_ancestor(context, repo, &target, &head)? {
        let changed = "checkout changed during scan";
        still_clean(context, repo, branch, &head, changed)?;
        let rebase = args![
            "-c",
            no_submodules,
            "-c",
            "rebase.updateRefs=false",
            "rebase",
            "--no-autostash",
            &target,
        ];
        if let Err(error) = git(context, repo, rebase) {
            // The original checkout must return even when the cycle was interrupted.
            let cleanup = context.detached().with_timeout(GIT_TIMEOUT);
            let aborted = git(&cleanup, repo, args!["rebase", "--abort"]);
            return join([Some(error), aborted.err()]);
        }
        head = git_value(context, repo, args!["rev-parse", "HEAD"])?;
        scan(context, repo, &config.scanner, &target, &head, log)?;
    }
    let changed = "checkout changed before push";
    still_clean(context, repo, branch, &head, changed)?;
    let mirror = concat(&[OsStr::new("remote."), remote, OsStr::new(".mirror=false")]);
    let refspec = concat(&[&head, OsStr::new(":"), &upstream.reference]);
    let push = args![
        "-c",
        "push.followTags=false",
        "-c",
        mirror,
        "push",
        "--recurse-submodules=check",
        remote,
        refspec,
    ];
    git(context, repo, push)?;
    Ok(())
}

/// Refuse to publish a history that contains an unvalidated agent commit.
fn refuse_blocked(context: &Context, config: &Config, head: &OsStr) -> Result {
    let blocked = files::read_if_exists(&config.state_dir.join("blocked-head"))?;
    let blocked = blocked.unwrap_or_default();
    if blocked.is_empty() {
        return Ok(());
    }
    let commit = OsStr::from_bytes(blocked.trim_ascii());
    if is_ancestor(context, &config.repo, commit, head)? {
        return Err(Error::message(format!(
            "publication blocked by an unvalidated agent commit; review {} and remove blocked-head after resolving it",
            config.state_dir.display()
        )));
    }
    Ok(())
}

/// Fetch the upstream branch and return its commit. An upstream that lost commits is
/// refused, and the remote-tracking reference is put back so the next run refuses too.
fn fetch(context: &Context, repo: &Path, upstream: &crate::git::Upstream) -> Result<OsString> {
    let local = &upstream.local;
    let verify = args!["rev-parse", "--verify", "--quiet", local];
    let previous = match git_value(context, repo, verify) {
        Ok(commit) => Some(commit),
        Err(error) if error.exit_code() == Some(1) => None,
        Err(error) => return Err(error),
    };
    let refspec = concat(&[OsStr::new("+"), &upstream.reference, OsStr::new(":"), local]);
    let fetch = args![
        "fetch",
        "--no-recurse-submodules",
        "--no-write-fetch-head",
        &upstream.remote,
        refspec,
    ];
    git(context, repo, fetch)?;
    let target = git_value(context, repo, args!["rev-parse", local])?;
    if let Some(previous) = previous
        && !is_ancestor(context, repo, &previous, &target)?
    {
        let restore = args!["update-ref", local, previous, &target];
        let restored = git(context, repo, restore);
        join([
            Some(Error::message(
                "upstream rewound or diverged; manual reconciliation required",
            )),
            restored.err(),
        ])?;
    }
    Ok(target)
}

/// Inspect outgoing commits, keeping the scanner's output in `log`.
pub fn scan(
    context: &Context,
    repo: &Path,
    scanner: &[String],
    base: &OsStr,
    head: &OsStr,
    log: &Path,
) -> Result {
    let (program, args) = match scanner.split_first() {
        Some((program, rest)) => {
            let mut args: Vec<_> = rest.iter().map(OsString::from).collect();
            args.extend([repo.into(), base.into(), head.into()]);
            (program.as_str(), args)
        }
        None => {
            let range = concat(&[OsStr::new("--log-opts="), base, OsStr::new(".."), head]);
            let args = args!["git", "--redact", "--no-banner", range, repo];
            ("gitleaks", args.to_vec())
        }
    };
    let mut output = Vec::new();
    let outcome = Process {
        program: OsStr::new(program),
        args: &args,
        directory: Some(repo),
        variables: &[],
        stdin: None,
    }
    .run(context, Output::Merged(&mut output));
    let scanned = outcome.result.map_err(|error| Error::Context {
        before: "outgoing scanner failed: ".into(),
        source: Box::new(error),
        after: format!("; see {}", log.display()),
    });
    let logged = files::create_parent(log).and_then(|()| files::write(log, &output));
    merge(scanned, logged)
}

#[cfg(test)]
mod tests;
