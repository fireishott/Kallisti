#!/bin/bash
# One product, one build counter, and one release that matches it.
#
# The files agreeing is not enough. A build can be declared in BUILD, pushed to GitHub
# and uploaded to TestFlight while the published release still carries the previous
# number - and then the daemon's own update check compares its build against a
# release that is one behind, and offers nothing, or offers the wrong thing.
#
# That is not hypothetical: the app shipped as 340 while the running daemon was 339 and
# the published release had only reached 339. Nothing complained, because nothing
# compared the three.
#
# This compares the declared build against the published release. It refuses rather
# than warns, because a release that does not exist for the shipped build is a
# half-shipped product.

set -uo pipefail

cd "$(dirname "$0")/.."

fail=0
note() { printf '  %s\n' "$*"; }
bad() { printf '%s\n' "$*" >&2; fail=1; }

daemon_version=$(sed -n 's/^version *= *"\(.*\)"/\1/p' Cargo.toml | head -1)
daemon_build=$(tr -dc '0-9' < BUILD)
[ -n "$daemon_version" ] && [ -n "$daemon_build" ] || {
  printf 'BUILD or Cargo.toml has no version\n' >&2
  exit 1
}

TAG="v${daemon_version}-build.${daemon_build}"

if ! command -v gh >/dev/null 2>&1; then
  printf 'gh is not installed; the release for %s could not be checked\n' "$TAG" >&2
  exit 1
fi

if ! gh release view "$TAG" >/dev/null 2>&1; then
  bad "there is no published release ${TAG}"
  note "the app and the daemon ship one build number, and that number needs a release"
  note "push to main; the sync job publishes ${TAG} once the daemon assets are built"
else
  assets=$(gh release view "$TAG" --json assets --jq '.assets[].name' 2>/dev/null || true)
  for arch in linux-x86_64 linux-aarch64; do
    if ! printf '%s\n' "$assets" | grep -q "eris-${TAG}-${arch}.tar.gz"; then
      bad "${TAG} has no ${arch} asset"
      note "a release without both architectures cannot be installed everywhere"
    fi
  done
  if [ "$fail" -eq 0 ]; then
    printf 'release %s is published with both architectures\n' "$TAG"
  fi
fi

if [ "$fail" -ne 0 ]; then
  printf '\nthe release does not match the declared build; nothing was changed\n' >&2
  exit 1
fi
