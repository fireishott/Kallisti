#!/bin/bash
# Ship the daemon and prove the published release matches what got installed.
#
# The order matters and it is the whole point of this script:
#
#   1. gates,
#   2. add 1 to BUILD,
#   3. push - which is what makes the release,
#   4. WAIT for that release to carry its assets,
#   5. only then deploy,
#   6. confirm the running binary is the build the release describes.
#
# Step 4 is the part that was missing. Deploying a build whose release was never
# published is how ten builds reached this host while the updater kept saying
# there was nothing newer: the daemon reads releases, it does not publish them,
# and nothing connected the two.
#
# Refuses to run on a dirty tree, because a build number is only meaningful if the
# commit that carries it is the commit that was built.

set -euo pipefail

cd "$(dirname "$0")/.."

say() { printf '%s %s\n' "$(date +%H:%M:%S)" "$*"; }
die() { printf 'ABORT: %s\n' "$*" >&2; exit 1; }

export PATH="$HOME/.cargo/bin:$PATH"

# --- 0. a clean tree --------------------------------------------------------
[ -z "$(git status --porcelain)" ] || die "the tree is dirty; commit or stash first"

BRANCH=$(git rev-parse --abbrev-ref HEAD)
[ "$BRANCH" = "main" ] || die "on $BRANCH, not main"

# --- 1. gates ---------------------------------------------------------------
say "gates"
cargo fmt --check || die "cargo fmt"
bash scripts/check-namespace.sh || die "namespace"
bash scripts/check-identifiers.sh || die "identifiers"
bash scripts/check-versions.sh || die "versions"
cargo clippy --workspace --all-targets -- -D warnings || die "clippy"
cargo test -p eris-host --lib --quiet || die "daemon tests"
say "gates passed"

# --- 2. the next build number ----------------------------------------------
CURRENT=$(tr -dc '0-9' < BUILD)
NEXT=$((CURRENT + 1))
# One counter, two files. The app's build number IS the daemon's, so a release
# that advanced one and not the other would fail check-versions.sh immediately.
printf '%s\n' "$NEXT" > BUILD
sed -i "s/CURRENT_PROJECT_VERSION: \"${CURRENT}\"/CURRENT_PROJECT_VERSION: \"${NEXT}\"/" project.yml
sed -i "s/CURRENT_PROJECT_VERSION = ${CURRENT};/CURRENT_PROJECT_VERSION = ${NEXT};/g" \
  Kallisti.xcodeproj/project.pbxproj
bash scripts/check-versions.sh || die "the build bump did not keep the two projects in step"
VERSION=$(sed -n 's/^version *= *"\(.*\)"/\1/p' Cargo.toml | head -1)
TAG="v${VERSION}-build.${NEXT}"
say "build ${CURRENT} -> ${NEXT} (${TAG})"

# --- 3. push, which is what publishes --------------------------------------
git add BUILD project.yml Kallisti.xcodeproj/project.pbxproj
# Takes the identity from the local git config rather than naming one here: the
# identifier gate scans the tracked tree, and an address in a script ships with
# the source.
git commit -q -m "build(daemon): ${NEXT}"
git push -q origin main
say "pushed; waiting for the release to publish"

# --- 4. wait for the release to carry assets -------------------------------
# The sync job on main dispatches the asset build, and that takes a few minutes.
# Bounded: a release that never appears is a failure to report, not something to
# paper over by deploying anyway.
command -v gh >/dev/null || die "gh is not installed, so the release cannot be confirmed"
# Both architectures, by name. A count of one is a HALF-published release: the two
# matrix jobs upload independently, so waiting for "some asset" deploys into a
# window where one architecture has nothing to download. The first run of this
# script did exactly that and counted two.
DEADLINE=$(( $(date +%s) + 900 ))
while [ "$(date +%s)" -lt "$DEADLINE" ]; do
  names=$(gh release view "$TAG" --json assets --jq '.assets[].name' 2>/dev/null || true)
  if printf '%s\n' "$names" | grep -qx "eris-${TAG}-linux-x86_64.tar.gz" &&
     printf '%s\n' "$names" | grep -qx "eris-${TAG}-linux-aarch64.tar.gz"; then
    say "${TAG} published for both architectures"
    break
  fi
  sleep 15
done
names=$(gh release view "$TAG" --json assets --jq '.assets[].name' 2>/dev/null || true)
printf '%s\n' "$names" | grep -qx "eris-${TAG}-linux-x86_64.tar.gz" &&
  printf '%s\n' "$names" | grep -qx "eris-${TAG}-linux-aarch64.tar.gz" ||
  die "${TAG} is missing an architecture after 15 minutes; the updater would offer this build to a host that cannot download it"

# --- 5. the build has to be documented ----------------------------------------
# The changelog is the only record of what a build was for once the commits are gone.
bash scripts/check-changelog.sh || die "the changelog does not describe this build"

# --- 6. the published release has to match the declared build -------------
# The app and the daemon ship one build number. The daemon's own update check
# compares a running build against the published release, so a build that ships
# without a release is a half-shipped product: the app is on 340, the host runs 339,
# and the updater has nothing to offer either way.
bash scripts/check-release-sync.sh || die "the published release does not match the declared build"

# --- 7. deploy -------------------------------------------------------------
bash scripts/deploy.sh --wait 420

# --- 8. the running binary is the published build --------------------------
RUNNING=$("$HOME/.local/opt/kallisti/bin/eris" version 2>/dev/null || echo "")
case "$RUNNING" in
  *"build ${NEXT}"*) say "deployed: ${RUNNING}" ;;
  *) die "the running daemon reports '${RUNNING}', not build ${NEXT}" ;;
esac

say "shipped ${TAG}: published and deployed, and they agree"
