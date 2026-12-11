#!/bin/bash
# Sign and upload a Kallisti build to TestFlight, watch app included.
#
#   scripts/release.sh                      read signing config, archive, sign, upload
#   scripts/release.sh --dry-run            everything except the upload
#   scripts/release.sh --build 268          build number (default: CURRENT_PROJECT_VERSION)
#   scripts/release.sh --check              print the resolved config and exit
#
# Signing is explicit and innermost-first. Xcode is told to sign nothing: the
# automatic-provisioning flow cannot complete unattended, and the profiles are
# already installed. Every team-specific value comes from a config file that is
# NOT in this repository:
#
#   $KALLISTI_RELEASE_ENV, else ~/.config/kallisti/release.env
#
# Format (one KEY=value per line):
#
#   DIST_ID=                  signing identity, from `security find-identity -v -p codesigning`
#   ASC_KEY_ID=               App Store Connect API key id
#   ASC_ISSUER=               App Store Connect API issuer uuid
#   ASC_KEY=                  path to AuthKey_<id>.p8
#   PROFILE_DIR=              path to *.mobileprovision files
#   PROFILE_APP=              profile name for the app bundle
#   PROFILE_WIDGETS=          ... and each extension
#   PROFILE_INTENTS=
#   PROFILE_NOTIFICATION=
#   PROFILE_WATCH=
#   PROFILE_WATCH_WIDGETS=
#
# Optional, but required in practice when the signing identity lives in a
# separate keychain (it usually does):
#
#   LOGIN_KEYCHAIN=           e.g. ~/Library/Keychains/login.keychain-db
#   SIGNING_KEYCHAIN=         e.g. ~/Library/Keychains/signing.keychain-db
#   KEYCHAIN_PW_FILE=         file holding the login keychain password, mode 0600
#
# A signing identity only signs inside the security session that unlocked its
# keychain. An SSH login is that session, so the unlock, the archive and the
# upload must happen in one process - which is what this script does. Skipping it
# fails partway through signing with errSecInternalComponent, after the archive
# has already cost several minutes.
#
# See docs/BUILDING.md for a full example. A missing key is a hard exit, not a
# guess: this script must never ship a partially signed bundle.
set -euo pipefail

REPO="${KALLISTI_REPO:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)}"
ENVFILE="${KALLISTI_RELEASE_ENV:-$HOME/.config/kallisti/release.env}"
DRY_RUN=0
CHECK_ONLY=0
BUILD_OVERRIDE=""

for arg in "$@"; do
  case "$arg" in
    --dry-run) DRY_RUN=1 ;;
    --check)   CHECK_ONLY=1 ;;
    --build)   shift_next=1 ;;
    -h|--help) sed -n '2,20p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; exit 0 ;;
    -*) echo "unknown flag: $arg" >&2; exit 64 ;;
  esac
done
# --build takes a value; parse it separately so the loop above stays simple.
while [ $# -gt 0 ]; do
  case "$1" in
    --build) BUILD_OVERRIDE="${2:?--build needs a number}"; shift ;;
  esac
  shift
done

say() { printf '%s | %s\n' "$(date '+%H:%M:%S')" "$*"; }
die() { say "ABORT: $*" >&2; exit 2; }

[ -f "$ENVFILE" ] || die "no release config at $ENVFILE (see docs/BUILDING.md)"
set -a; . "$ENVFILE"; set +a

for v in DIST_ID ASC_KEY_ID ASC_ISSUER ASC_KEY PROFILE_DIR \
         PROFILE_APP PROFILE_WIDGETS PROFILE_INTENTS PROFILE_NOTIFICATION \
         PROFILE_WATCH PROFILE_WATCH_WIDGETS; do
  eval "val=\${$v:-}"
  [ -n "$val" ] || die "$v is unset in $ENVFILE"
done

cd "$REPO"
VERSION=$(xcodebuild -project Kallisti.xcodeproj -scheme Kallisti -configuration Release \
  -showBuildSettings 2>/dev/null | awk '/MARKETING_VERSION/ {print $3; exit}')
PROJECT_BUILD=$(xcodebuild -project Kallisti.xcodeproj -scheme Kallisti -configuration Release \
  -showBuildSettings 2>/dev/null | awk '/CURRENT_PROJECT_VERSION/ {print $3; exit}')
BUILD="${BUILD_OVERRIDE:-$PROJECT_BUILD}"
[ -n "$VERSION" ] || die "could not read MARKETING_VERSION from the project"

say "=== resolved ==="
say "version $VERSION build $BUILD"
say "repo    $REPO"
say "config  $ENVFILE"
[ -f "$ASC_KEY" ] || die "App Store Connect key missing at $ASC_KEY"
for p in "$PROFILE_APP" "$PROFILE_WIDGETS" "$PROFILE_INTENTS" "$PROFILE_NOTIFICATION" \
         "$PROFILE_WATCH" "$PROFILE_WATCH_WIDGETS"; do
  [ -f "$PROFILE_DIR/$p.mobileprovision" ] || die "profile missing: $p"
done
say "preflight ok"

# Unlock the signing keychain in THIS session, before any minutes are spent on an
# archive. The identity is usually in its own keychain, and codesign needs both
# that one and the login keychain available to this process.
unlock_keychains() {
  local pw=""
  if [ -n "${KEYCHAIN_PW_FILE:-}" ]; then
    [ -f "$KEYCHAIN_PW_FILE" ] || die "KEYCHAIN_PW_FILE not found: $KEYCHAIN_PW_FILE"
    pw=$(head -n1 "$KEYCHAIN_PW_FILE")
  elif [ -n "${KALLISTI_KEYCHAIN_PW:-}" ]; then
    pw="$KALLISTI_KEYCHAIN_PW"
  fi
  [ -n "$pw" ] || {
    if [ -n "${SIGNING_KEYCHAIN:-}" ]; then
      die "SIGNING_KEYCHAIN is set but no password source: set KEYCHAIN_PW_FILE or KALLISTI_KEYCHAIN_PW"
    fi
    say "no keychain config; assuming the identity is already unlocked"
    return 0
  }
  if [ -n "${LOGIN_KEYCHAIN:-}" ] && [ -f "$LOGIN_KEYCHAIN" ]; then
    security unlock-keychain -p "$pw" "$LOGIN_KEYCHAIN" \
      && say "login keychain unlocked" || die "could not unlock $LOGIN_KEYCHAIN"
  fi
  if [ -n "${SIGNING_KEYCHAIN:-}" ] && [ -f "$SIGNING_KEYCHAIN" ]; then
    # The signing keychain commonly has its OWN password, stored as a
    # generic-password item in the login keychain - which is only readable now
    # that the login keychain is unlocked. Try the shared password first, then
    # that item, rather than assuming either.
    sign_pw="$pw"
    if ! security unlock-keychain -p "$sign_pw" "$SIGNING_KEYCHAIN" 2>/dev/null; then
      stored=$(security find-generic-password -s "${SIGNING_KEYCHAIN_ITEM:-kallisti-signing}" -w 2>/dev/null || true)
      if [ -n "$stored" ]; then
        security unlock-keychain -p "$stored" "$SIGNING_KEYCHAIN" 2>/dev/null && sign_pw="$stored"
      fi
    fi
    security unlock-keychain -p "$sign_pw" "$SIGNING_KEYCHAIN" 2>/dev/null \
      && say "signing keychain unlocked" || die "could not unlock $SIGNING_KEYCHAIN (set SIGNING_KEYCHAIN_ITEM or match its password)"
    # Let the codesign tools use the item without another prompt.
    for kc in ${LOGIN_KEYCHAIN:+"$LOGIN_KEYCHAIN"} "$SIGNING_KEYCHAIN"; do
      security set-key-partition-list -S apple-tool:,apple: -s -k "$sign_pw" "$kc" \
        >/dev/null 2>&1 && say "partition ok: $(basename "$kc")" \
        || say "partition skipped: $(basename "$kc")"
    done
  fi
}

unlock_keychains

if [ "$CHECK_ONLY" -eq 1 ]; then
  say "config is complete; not building"
  exit 0
fi

OUT="${KALLISTI_OUT:-$HOME/Kallisti-Builds/$BUILD}"
mkdir -p "$OUT"
exec > >(tee -a "$OUT/release.log") 2>&1

ARCHIVE="$OUT/Kallisti-$BUILD.xcarchive"
say "=== archive (unsigned; every bundle is signed below) ==="
rm -rf "$ARCHIVE"
xcodebuild -project Kallisti.xcodeproj -scheme Kallisti -configuration Release \
  -destination generic/platform=iOS -archivePath "$ARCHIVE" \
  CODE_SIGNING_ALLOWED=NO CODE_SIGN_IDENTITY="" archive

SRC="$ARCHIVE/Products/Applications/Kallisti.app"
[ -d "$SRC" ] || die "no archived Kallisti.app under $ARCHIVE"
WATCH="$SRC/Watch/KallistiWatch.app"
[ -d "$WATCH" ] || die "the archive carries no Watch/KallistiWatch.app"

PAYLOAD="$OUT/payload"
IPA="$OUT/Kallisti-${VERSION}-${BUILD}.ipa"
rm -rf "$PAYLOAD" "$IPA"
mkdir -p "$PAYLOAD/Payload"
ditto "$SRC" "$PAYLOAD/Payload/Kallisti.app"
APP="$PAYLOAD/Payload/Kallisti.app"
WATCHAPP="$APP/Watch/KallistiWatch.app"

sign_bundle() {
  local target="$1" profile="$2" label="$3"
  local prov="$PROFILE_DIR/$profile.mobileprovision"
  [ -d "$target" ] || die "$label bundle missing at $target"
  cp "$prov" "$target/embedded.mobileprovision"
  /usr/bin/security cms -D -i "$prov" -o "/tmp/kallisti-profile-$label.plist"
  /usr/bin/plutil -extract Entitlements xml1 -o "/tmp/kallisti-ent-$label.plist" \
    "/tmp/kallisti-profile-$label.plist"
  say "signing $label"
  /usr/bin/codesign --force --sign "$DIST_ID" \
    --entitlements "/tmp/kallisti-ent-$label.plist" "$target"
  /usr/bin/codesign --verify --strict "$target"
}

say "=== sign (innermost first) ==="
sign_bundle "$WATCHAPP/PlugIns/KallistiWatchWidgets.appex" "$PROFILE_WATCH_WIDGETS" "watchwidgets"
sign_bundle "$WATCHAPP"                "$PROFILE_WATCH"         "watch"
sign_bundle "$APP/PlugIns/KallistiIntents.appex"        "$PROFILE_INTENTS"      "intents"
sign_bundle "$APP/PlugIns/KallistiNotificationService.appex" "$PROFILE_NOTIFICATION" "notificationservice"
sign_bundle "$APP/PlugIns/KallistiWidgets.appex"        "$PROFILE_WIDGETS"      "widgets"
sign_bundle "$APP"                     "$PROFILE_APP"          "app"
/usr/bin/codesign --verify --strict --deep "$APP"

say "=== checks ==="
GOT_BUILD=$(/usr/libexec/PlistBuddy -c "Print :CFBundleVersion" "$APP/Info.plist")
GOT_VERSION=$(/usr/libexec/PlistBuddy -c "Print :CFBundleShortVersionString" "$APP/Info.plist")
WATCH_BUILD=$(/usr/libexec/PlistBuddy -c "Print :CFBundleVersion" "$WATCHAPP/Info.plist")
say "app: $GOT_VERSION build $GOT_BUILD; watch build $WATCH_BUILD"
[ "$GOT_BUILD" = "$BUILD" ] || die "wrong build in the product"
[ "$WATCH_BUILD" = "$BUILD" ] || die "wrong build in the watch bundle"

ditto -c -k --keepParent "$PAYLOAD/Payload" "$IPA"
say "ipa=$IPA"
say "ipa_sha256=$(shasum -a 256 "$IPA" | awk '{print $1}')"

# The build has to be documented before it ships. Five builds went out with the
# changelog describing an older one, and nothing looked.
bash scripts/check-changelog.sh || die "the changelog does not describe this build"

# The app and the daemon ship ONE build number, and the daemon's update check compares
# a running build against the published release. Uploading an app whose build has no
# published release leaves the product half-shipped: the phone is on 340, the host runs
# 339, and the updater has nothing to offer either way. The release has to exist first.
if [ "$DRY_RUN" -eq 0 ]; then
  bash scripts/check-release-sync.sh || die "the published release does not match this build"
fi

if [ "$DRY_RUN" -eq 1 ]; then
  say "dry run: not uploading"
  exit 0
fi

say "=== upload to TestFlight ==="
xcrun altool --upload-app -f "$IPA" -t ios \
  --apiKey "$ASC_KEY_ID" --apiIssuer "$ASC_ISSUER" --apiKeyFile "$ASC_KEY" --verbose
say "UPLOAD_SUCCEEDED build=$VERSION ($BUILD)"
