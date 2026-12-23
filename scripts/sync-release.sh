#!/usr/bin/env bash
# Copy the source of a published release from crates.io into this repository.
#
#   scripts/sync-release.sh <version>
#
# README.md and the other files that exist only here are left alone. Review
# the diff before committing: a change accepted here that the release does
# not contain shows up as a removal, and must be released before you sync.
set -euo pipefail

name=tauri-plugin-fission
version="${1:?usage: scripts/sync-release.sh <version>}"
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo "Not a release version: $version" >&2; exit 1; }
cd "$(dirname "${BASH_SOURCE[0]}")/.."
[[ -z "$(git status --porcelain)" ]] || { echo "Commit or stash your changes first." >&2; exit 1; }

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
curl -fsSL "https://index.crates.io/ta/ur/$name" -o "$tmp/index"
curl -fsSL "https://static.crates.io/crates/$name/$name-$version.crate" -o "$tmp/release.crate"
want="$(grep -F "\"vers\":\"$version\"" "$tmp/index" | sed -n 's/.*"cksum":"\([0-9a-f]\{64\}\)".*/\1/p')"
got="$( (sha256sum "$tmp/release.crate" 2>/dev/null || shasum -a 256 "$tmp/release.crate") | cut -d' ' -f1)"
[[ -n "$want" && "$got" == "$want" ]] || { echo "The download does not match the crates.io checksum." >&2; exit 1; }

tar -xzf "$tmp/release.crate" -C "$tmp"
source="$tmp/$name-$version"
rm -rf src permissions wire
cp -R "$source/src" "$source/permissions" "$source/wire" .
cp "$source/build.rs" "$source/LICENSE" "$source/Cargo.lock" .
cp "$source/Cargo.toml.orig" Cargo.toml

echo "Copied $name $version. Changes to review:"
git status --short
git diff --stat
