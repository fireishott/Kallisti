#!/bin/bash
# The changelog has to name the build the product ships.
#
# Five builds went out - 336 through 340 - with the changelog still describing 332 and
# the README still saying twelve footer switches when there were sixteen. Nothing
# complained, because nothing looked. A release that documents itself is the only record
# of what a build was for once the commits are gone.
#
# This refuses rather than warns. The number has to be there, and the daemon's own
# current-state line has to agree with it.
#
# It checks the number, not the prose. What a build changed is the author's job; that
# the build is named at all is a mechanical fact.

set -uo pipefail

cd "$(dirname "$0")/.."

fail=0
note() { printf '  %s\n' "$*"; }
bad() { printf '%s\n' "$*" >&2; fail=1; }

build=$(tr -dc '0-9' < BUILD)
version=$(sed -n 's/^version *= *"\(.*\)"/\1/p' Cargo.toml | head -1)
[ -n "$build" ] && [ -n "$version" ] || {
  printf 'BUILD or Cargo.toml has no version\n' >&2
  exit 1
}

# The changelog names the build somewhere: the daemon section header is the usual
# place, and it is what a reader looking for this build finds.
if ! grep -q "build ${build}\b" CHANGELOG.md; then
  bad "CHANGELOG.md does not mention build ${build}"
  note "a build that ships without a changelog entry documents nothing"
fi

# The daemon's own status line says what is running. It is a current-state claim, so
# it has to be current.
if ! grep -q "Shipped and running: \*\*Kallisti-Eris ${version}, build ${build}\*\*" DAEMON.md; then
  bad "DAEMON.md does not say the daemon is running ${version} build ${build}"
  note "the Status section is a current-state claim; it has to be current"
fi

if [ "$fail" -ne 0 ]; then
  printf '\nthe changelog does not describe this build; nothing was changed\n' >&2
  exit 1
fi

printf 'CHANGELOG.md names build %s and DAEMON.md agrees\n' "$build"
