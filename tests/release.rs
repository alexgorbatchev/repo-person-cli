//! The release script, against a stub GitHub client that keeps releases in a directory.
#![cfg(target_os = "linux")]
mod common;

use common::write_executable;
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

const GH: &str = r#"#!/usr/bin/env bash
set -euo pipefail
echo "$*" >> "$GH_STATE/calls"
action=$2 tag=$3
release="$GH_STATE/$tag"
shift 3
files=()
for word in "$@"; do [[ "$word" == *.tar.gz || "$word" == checksums.txt ]] && files+=("$word"); done
case "$action" in
  view)
    [[ -d "$release" ]] || { echo "release not found" >&2; exit 1; }
    if [[ "$*" == *isDraft* ]]; then cat "$release/draft"; else ls "$release/assets"; fi ;;
  create)
    [[ ! -d "$release" ]] || { echo "already exists" >&2; exit 1; }
    mkdir -p "$release/assets"
    echo true > "$release/draft"
    count=0
    for file in "${files[@]}"; do
      [[ "${GH_FAIL_AFTER:-100}" -gt "$count" ]] || { echo "upload failed" >&2; exit 1; }
      cp "$file" "$release/assets/"
      count=$((count + 1))
    done
    echo false > "$release/draft" ;;
  upload)
    [[ "$*" == *--clobber* ]] || exit 1
    cp "${files[@]}" "$release/assets/" ;;
  edit) echo false > "$release/draft" ;;
esac
"#;

fn publish(base: &Path, fail_after: Option<&str>) -> Output {
    let path = std::env::var("PATH").unwrap();
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/publish-release.sh");
    let mut command = Command::new("bash");
    command
        .arg(script)
        .args(["example/tool", "v1.0.0"])
        .arg(base.join("notes"))
        .current_dir(base.join("dist"))
        .env("PATH", format!("{}:{path}", base.join("bin").display()))
        .env("GH_STATE", base.join("state"));
    if let Some(count) = fail_after {
        command.env("GH_FAIL_AFTER", count);
    }
    command.output().unwrap()
}

#[test]
fn a_partly_failed_release_is_finished_by_the_next_run() {
    let directory = tempfile::tempdir().unwrap();
    let base = directory.path();
    for name in ["bin", "dist", "state"] {
        fs::create_dir(base.join(name)).unwrap();
    }
    write_executable(&base.join("bin/gh"), GH);
    fs::write(base.join("notes"), "## Summary\n").unwrap();
    assert!(
        !publish(base, None).status.success(),
        "archives are missing"
    );
    for number in 0..8 {
        fs::write(base.join(format!("dist/{number}.tar.gz")), "first build").unwrap();
    }
    let assets = base.join("state/v1.0.0/assets");
    assert!(!publish(base, Some("3")).status.success());
    assert_eq!(fs::read_dir(&assets).unwrap().count(), 3);
    for number in 0..8 {
        fs::write(base.join(format!("dist/{number}.tar.gz")), "second build").unwrap();
    }
    let output = publish(base, None);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(fs::read_dir(&assets).unwrap().count(), 9);
    assert_eq!(
        fs::read_to_string(assets.join("0.tar.gz")).unwrap(),
        "second build"
    );
    let draft = base.join("state/v1.0.0/draft");
    assert_eq!(fs::read_to_string(draft).unwrap(), "false\n");
    // A complete release is not replaced by a later build.
    fs::write(base.join("dist/0.tar.gz"), "third build").unwrap();
    let output = publish(base, None);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        fs::read_to_string(assets.join("0.tar.gz")).unwrap(),
        "second build"
    );
}
