#!/bin/bash
# One product, one version, one build counter.
#
# These drifted and nobody noticed: the app shipped as 1.9.4 build 330 while the
# daemon claimed 1.11.0 build 242 and the published release was v1.11.0-build.242.
# Three numbers for one product, two counting schemes, and the update check
# comparing one of them against the other.
#
# The app's MARKETING_VERSION is the number a person sees on the App Store. The
# daemon's Cargo.toml version is what a release tag carries. They are the same
# product, so they are the same number. The build counter is one sequence too:
# BUILD at the repo root is the only place it is written, and the Xcode project
# copies it.
#
# Refuses rather than warns. A mismatch here is what makes the updater offer a
# version that does not correspond to the app, which is exactly the confusion this
# exists to prevent.

set -uo pipefail

cd "$(dirname "$0")/.."

fail=0
note() { printf '  %s\n' "$*"; }
bad() { printf '%s\n' "$*" >&2; fail=1; }

field() { sed -n "s/^[[:space:]]*$1:[[:space:]]*\"\{0,1\}\([^\"[:space:]]*\)\"\{0,1\}[[:space:]]*$/\1/p" project.yml | head -1; }

app_version=$(field MARKETING_VERSION)
app_build=$(field CURRENT_PROJECT_VERSION)
daemon_version=$(sed -n 's/^version *= *"\(.*\)"/\1/p' Cargo.toml | head -1)
daemon_build=$(tr -dc '0-9' < BUILD)

[ -n "$app_version" ] || bad "project.yml has no MARKETING_VERSION"
[ -n "$app_build" ] || bad "project.yml has no CURRENT_PROJECT_VERSION"
[ -n "$daemon_version" ] || bad "Cargo.toml has no workspace version"
[ -n "$daemon_build" ] || bad "BUILD has no number"

if [ -n "$app_version" ] && [ -n "$daemon_version" ] && [ "$app_version" != "$daemon_version" ]; then
  bad "version disagrees: project.yml says ${app_version}, Cargo.toml says ${daemon_version}"
  note "one product ships one version; bump both together"
fi

if [ -n "$app_build" ] && [ -n "$daemon_build" ] && [ "$app_build" != "$daemon_build" ]; then
  bad "build disagrees: project.yml says ${app_build}, BUILD says ${daemon_build}"
  note "BUILD is the counter; the Xcode project copies it"
fi

# The Xcode project is generated from project.yml but is also committed, so both
# have to say the same thing or the archive and the yaml disagree.
for value in "MARKETING_VERSION = ${app_version};" "CURRENT_PROJECT_VERSION = ${app_build};"; do
  grep -qF "$value" Kallisti.xcodeproj/project.pbxproj ||
    bad "project.pbxproj is missing '${value}'"
done

if [ "$fail" -ne 0 ]; then
  printf '\nthe version fields disagree; nothing was changed\n' >&2
  exit 1
fi

printf 'version %s, build %s, agreed in project.yml, project.pbxproj, Cargo.toml and BUILD\n' \
  "$app_version" "$app_build"
