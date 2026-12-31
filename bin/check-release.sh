#!/usr/bin/env bash
#
# Checks that a commit carries the version a release tag names. Run it before creating the tag.
#
# The tag build makes the same comparison in smoke-release.sh, but by then the tag is pushed.

set -euo pipefail

if [ "$#" -ne 2 ] || [ -z "$1" ] || [ -z "$2" ]; then
  echo "usage: check-release.sh TAG COMMIT" >&2
  exit 2
fi

tag="$1"
commit="$2"

manifest="$(git show "$commit:Cargo.toml")"
version="$(awk -F'"' '/^\[/ { on = ($0 == "[workspace.package]") } on && /^version *=/ { print $2 }' <<<"$manifest")"

if [ -z "$version" ]; then
  echo "check-release: found no workspace version in Cargo.toml at $commit" >&2
  exit 1
fi

if [ "v$version" != "$tag" ]; then
  {
    echo "check-release: Cargo.toml at $commit says $version, so its tag is v$version, not $tag"
    echo "check-release: for a new release, set the version in Cargo.toml, run 'cargo update --workspace', and merge that before tagging"
  } >&2
  exit 1
fi

echo "check-release: $commit is ready to tag as $tag"
