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

if [ "$DRY_RUN" -eq 1 ]; then
  say "dry run: not uploading"
  exit 0
fi

say "=== upload to TestFlight ==="
xcrun altool --upload-app -f "$IPA" -t ios \
  --apiKey "$ASC_KEY_ID" --apiIssuer "$ASC_ISSUER" --apiKeyFile "$ASC_KEY" --verbose
say "UPLOAD_SUCCEEDED build=$VERSION ($BUILD)"
