#!/bin/bash
# The published release has to exist for the build the product ships.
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
# The public API is used rather than `gh`, because the build Mac does not have `gh` on
# it at all, and a release is a public document - asking for it needs no credential.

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

# The repository comes from the remote, so this checks the repository it is about to
# publish into rather than a name written down here.
REPO=$(git remote get-url origin 2>/dev/null |
  sed -E 's#^[^:]+://[^/]+/##; s#^git@[^:]+:##; s#\.git$##; s#^/+##; s#/+$##')
case "$REPO" in
  */*) ;;
  *)
    printf 'the git remote does not name a repository: %s\n' "${REPO:-none}" >&2
    exit 1
    ;;
esac

assets=$(python3 - "$REPO" "$TAG" <<'PY'
import json, sys, urllib.request
repo, tag = sys.argv[1], sys.argv[2]
url = f"https://api.github.com/repos/{repo}/releases/tags/{tag}"
try:
    with urllib.request.urlopen(url, timeout=30) as response:
        document = json.load(response)
except Exception as error:
    print(f"__MISSING__ {error}")
    raise SystemExit(0)
for asset in document.get("assets", []):
    print(asset.get("name", ""))
PY
)

if [ "${assets#__MISSING__}" != "$assets" ]; then
  bad "there is no published release ${TAG} for ${REPO}"
  note "the app and the daemon ship one build number, and that number needs a release"
  note "push to main; the sync job publishes ${TAG} once the daemon assets are built"
elif [ -z "$assets" ]; then
  bad "${TAG} has no assets"
  note "a release with no assets is a tag, not a release"
else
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
