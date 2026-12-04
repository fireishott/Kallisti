# Building Kallisti

Two products build from this repository: the **iOS app** (SwiftUI) and the
**Eris daemon** (Rust). They version independently.

## Prerequisites

- macOS 26.6 or later
- Xcode 27.2 or later, selected with `sudo xcode-select -s /Applications/Xcode.app`
- `xcodebuild -downloadComponent MetalToolchain` (Xcode 27 refuses to compile
  Metal shaders until this is installed; the failure reads
  `cannot execute tool 'metal' due to missing Metal Toolchain`)
- Rust stable (pinned by `rust-toolchain.toml`)
- [XcodeGen](https://github.com/yonaskolb/XcodeGen): `brew install xcodegen`

## The app

```sh
xcodegen generate
open Kallisti.xcodeproj
```

`project.yml` is the source of truth. The `.xcodeproj` is generated, so add a
source file to `project.yml` and regenerate. If you cannot install XcodeGen, the
pbxproj is checked in and can be edited by hand — it is what the build reads.

Set your own team and bundle identifiers in `project.yml` for a local build:

```yaml
DEVELOPMENT_TEAM: YOUR_TEAM_ID
PRODUCT_BUNDLE_IDENTIFIER: com.example.kallisti
```

### Tests

```sh
xcodebuild test -project Kallisti.xcodeproj -scheme Kallisti \
  -destination "platform=iOS Simulator,name=iPhone 17 Pro" \
  -only-testing:KallistiTests
```

The iOS 27.2 runtime also provides an **iPhone Duo** simulator. Kallisti's
foldable support is verified there:

```sh
xcrun simctl list devices | grep "iPhone Duo"
xcrun simctl boot <udid>
xcodebuild test -project Kallisti.xcodeproj -scheme Kallisti \
  -destination "id=<udid>" -only-testing:KallistiTests
```

`simctl io <udid> screenshot` needs `--display=1` on a Duo; a bare screenshot fails
with `Cannot choose between 2 displays`.

### Building for a device

```sh
xcodebuild -project Kallisti.xcodeproj -scheme Kallisti -configuration Debug \
  -destination 'generic/platform=iOS' build -allowProvisioningUpdates \
  DEVELOPMENT_TEAM=YOUR_TEAM_ID
```

### Entitlements

The repository ships full entitlements (HealthKit, push, app groups, Siri). A free
Apple ID cannot use them. Strip them for a local build:

```sh
plutil -replace . -json '{}' Kallisti/Kallisti.entitlements
# restore when done
git checkout Kallisti/Kallisti.entitlements
```

## TestFlight

`scripts/release.sh` archives, signs innermost-first, and uploads. It reads **no**
team-specific values from the repository; everything comes from a config file that
must stay outside version control:

```sh
export KALLISTI_RELEASE_ENV=~/.config/kallisti/release.env   # optional override
```

`~/.config/kallisti/release.env` (mode 0600). Values are sourced by the shell,
so quote anything containing spaces:

```sh
DIST_ID="Apple Distribution: Your Name (TEAMID)"
ASC_KEY_ID=XXXXXXXXXX
ASC_ISSUER=00000000-0000-0000-0000-000000000000
ASC_KEY="$HOME/.appstoreconnect/private_keys/AuthKey_XXXXXXXXXX.p8"
PROFILE_DIR="$HOME/Library/MobileDevice/Provisioning Profiles"
PROFILE_APP=Kallisti_App_Store
PROFILE_WIDGETS=Kallisti_Widgets_App_Store
PROFILE_INTENTS=Kallisti_Intents_App_Store
PROFILE_NOTIFICATION=Kallisti_NotificationService_App_Store
PROFILE_WATCH="Kallisti Watch App Store"
PROFILE_WATCH_WIDGETS="Kallisti Watch Widgets App Store"

# Only if your signing identity is in its own keychain (common).
LOGIN_KEYCHAIN="$HOME/Library/Keychains/login.keychain-db"
SIGNING_KEYCHAIN="$HOME/Library/Keychains/signing.keychain-db"
KEYCHAIN_PW_FILE="$HOME/.config/kallisti/keychain-pw"   # mode 0600, one line
# The signing keychain's own password, stored as a generic-password item in the
# login keychain. Find the item's name with:
#   security find-generic-password -s <name> -w
SIGNING_KEYCHAIN_ITEM=kallisti-signing
```

If you set `SIGNING_KEYCHAIN` you must also give a password source, or the script
stops rather than signing with a locked keychain.

Then:

```sh
scripts/release.sh --check        # resolve and validate the config, build nothing
scripts/release.sh --dry-run      # archive and sign, do not upload
scripts/release.sh                # the real thing
scripts/release.sh --build 268    # override CURRENT_PROJECT_VERSION
```

A signing identity signs only within the security session that unlocked its
keychain. If the release runs over SSH, do the unlock, the archive, and the upload
in **one** session, or `codesign` fails partway through with
`errSecInternalComponent`.

## The daemon

```sh
cargo build --release
cargo test --workspace
scripts/deploy.sh                 # waits for idle turns, then installs and restarts
```

See `DAEMON.md` for configuration and `docs/adr/` for the design decisions.

## Releasing

1. Bump `MARKETING_VERSION` / `CURRENT_PROJECT_VERSION` in `project.yml` and the
   pbxproj (both, if you are not running XcodeGen).
2. Add a `CHANGELOG.md` entry. Describe the user-visible change and why it
   mattered; leave out machine names, credentials, and paths from your own
   environment.
3. `scripts/release.sh`.
4. Tag the daemon release if the daemon changed; `.github/workflows/release.yml`
   builds the installer assets from a `v*` tag.
