#!/bin/bash
# The declared build, the published release and the RUNNING daemon are one number.
#
# The files agreeing is not enough and the release existing is not enough either.
# The daemon can be built from source, deployed, and still be an older build than the
# one the app ships: that happened when an app-only change bumped BUILD, the daemon was
# not redeployed, and the host ran 339 while the app shipped 340.
#
# This compares the running daemon against the declared build, where a daemon is
# installed. It is skipped where there is none - the build Mac has no daemon, and the
# daemon host has no app build.
#
# Refuses rather than warns: a host running an older build than the product declares is
# a half-shipped product, and the updater compares exactly these two numbers.

set -uo pipefail

cd "$(dirname "$0")/.."

BIN="$HOME/.local/opt/kallisti/bin/eris"
if [ ! -x "$BIN" ]; then
  printf 'no daemon is installed here; the running build was not checked\n'
  exit 0
fi

declared=$(tr -dc '0-9' < BUILD)
running=$("$BIN" version 2>/dev/null || echo "")
[ -n "$running" ] || {
  printf 'the installed daemon reported no version\n' >&2
  exit 1
}

case "$running" in
  *"build ${declared}"*)
    printf 'the running daemon is build %s, the declared build\n' "$declared"
    ;;
  *)
    printf 'the running daemon reports "%s" but the declared build is %s\n' "$running" "$declared" >&2
    printf '  the app ships %s and the host runs something else; deploy before shipping\n' "$declared" >&2
    exit 1
    ;;
esac
