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

# The daemon keeps one section per build, and the section header is what a reader
# looking for this build finds. A mention of the number somewhere in the file is not
# the same thing: the entry has to exist under its own header.
if ! grep -qE "^## ${version//./\\.} - build ${build} - [0-9]{4}-[0-9]{2}-[0-9]{2}$" CHANGELOG.md; then
  bad "CHANGELOG.md has no dated section for ${version} build ${build}"
  note "the daemon section header is '## ${version} - build ${build} - <YYYY-MM-DD>'"
  note "a build that ships without a section of its own documents nothing, and a section"
  note "with no date reads as though nothing has happened since the last one that had one"
fi

# The sections have to be CONTIGUOUS.
#
# Build 339 shipped - there is a release and a tag for it - and it had no section
# for nine builds, because nothing looked. The gap was only found by reading the
# whole file against the release list, and a reader looking for 339 would have
# found nothing.
#
# So the sections must not have a hole in them: the numbers present have to run
# without a gap up to the build being shipped. A gap means a build shipped without
# being described, and this refuses rather than warns.
sections=$(grep -oE "^## ${version//./\\.} - build [0-9]+( - [0-9]{4}-[0-9]{2}-[0-9]{2})?$" CHANGELOG.md |
    sed -E 's/^.* - build ([0-9]+).*$/\1/' | sort -n -u)
if [ -n "$sections" ]; then
    lowest=$(printf '%s\n' "$sections" | head -1)
    highest=$(printf '%s\n' "$sections" | tail -1)
    expected=$lowest
    for number in $sections; do
        if [ "$number" -ne "$expected" ]; then
            bad "the ${version} sections have a gap: build $expected has none"
            note "a build shipped without being described"
            note "the sections run $lowest to $highest, and $expected is missing"
            break
        fi
        expected=$((expected + 1))
    done
fi

# The app keeps one section per version, and the entries inside it say which build
# each change shipped in. A change with no build named cannot be traced to one.
if ! grep -qE "^## \[$version\] - [0-9]{4}-[0-9]{2}-[0-9]{2}$" CHANGELOG.md; then
  bad "CHANGELOG.md has no dated section for ${version}"
  note "the app section header is '## [${version}] - <date>'"
fi
# The app section's date is the newest build's date. It sat at the day the version began
# for a week while builds kept shipping, so the page read as if nothing had changed.
app_date=$(sed -n "s/^## \[$version\] - \([0-9-]*\)$/\1/p" CHANGELOG.md | head -1)
build_date=$(sed -n -E "s/^## ${version//./\\.} - build ${build} - ([0-9-]+)$/\1/p" CHANGELOG.md | head -1)
if [ -n "$app_date" ] && [ -n "$build_date" ] && [ "$app_date" != "$build_date" ]; then
  bad "the app section is dated $app_date but build ${build} is dated $build_date"
  note "the app section's date moves with every build it contains"
fi

# The phone's own section has to account for every build in its range.
#
# The app and the daemon share one build counter, so a daemon-only fix advances the
# app's build too - and a build that changed the phone has to say so. Build 351 was
# missing here for a while: the phone stopped sending a bare model id, and the
# changelog said nothing about it, because the entry had gone into the daemon's
# section by mistake.
#
# So every build in the range is either tagged in the phone's section or listed as
# daemon-only, and a build that is neither fails this gate.
ios_section=$(sed -n '/^## Kallisti for iOS/,/^## \[2\.0\.0\]/p' CHANGELOG.md)
app_builds=$(printf '%s\n' "$ios_section" | grep -oE '\(build [0-9]+\)' |
    grep -oE '[0-9]+' | sort -n -u)
daemon_only=$(printf '%s\n' "$ios_section" |
    grep -oE '^\*Daemon-only builds[^:]*: [0-9, ]+\.' |
    grep -oE '[0-9]+' | sort -n -u)
if [ -n "$app_builds" ]; then
    lowest=$(printf '%s\n' "$app_builds" | head -1)
    expected=$lowest
    while [ "$expected" -le "$build" ]; do
        if ! printf '%s\n' "$app_builds" | grep -qx "$expected" &&
            ! printf '%s\n' "$daemon_only" | grep -qx "$expected"
        then
            bad "build $expected changed nothing the phone can see, or the entry is missing"
            note "every build in the phone's range is either tagged in its section"
            note "or listed as daemon-only in the note above them"
            break
        fi
        expected=$((expected + 1))
    done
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
