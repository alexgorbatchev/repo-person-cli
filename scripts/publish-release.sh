#!/usr/bin/env bash
# Publish the archives in the current directory as a release, or finish a release that an
# earlier run left incomplete. A complete published release is never changed.
# Usage: publish-release.sh <owner/repo> <tag> <notes-file>
set -euo pipefail

repository=$1
tag=$2
notes=$3

shopt -s nullglob
archives=(*.tar.gz)
if [[ "${#archives[@]}" -ne 8 ]]; then
  printf 'Expected 8 archives, found %s\n' "${#archives[@]}" >&2
  exit 1
fi
sha256sum "${archives[@]}" > checksums.txt
test -s "$notes"
assets=("${archives[@]}" checksums.txt)

if ! draft=$(gh release view "$tag" --repo "$repository" --json isDraft --jq .isDraft 2>/dev/null); then
  gh release create "$tag" "${assets[@]}" --repo "$repository" --verify-tag --title "$tag" --notes-file "$notes"
  exit 0
fi

uploaded=$(gh release view "$tag" --repo "$repository" --json assets \
  --jq '.assets[] | select(.state == "uploaded") | .name')
missing=0
for asset in "${assets[@]}"; do
  grep -Fxq -- "$asset" <<< "$uploaded" || missing=1
done
if [[ "$draft" == false && "$missing" -eq 0 ]]; then
  printf 'Release %s is already complete\n' "$tag"
  exit 0
fi

# Archives from another run may differ, so upload the set that matches the checksums.
gh release upload "$tag" "${assets[@]}" --repo "$repository" --clobber
gh release edit "$tag" --repo "$repository" --verify-tag --draft=false --title "$tag" --notes-file "$notes"
