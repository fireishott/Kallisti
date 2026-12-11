# Contributing to Kallisti

Kallisti is a self-hosted AI companion for iPhone, iPad and Mac, and the Rust daemon
that answers it. There is no vendor backend: the app speaks to the daemon's device API
on the machine you run.

## Layout

- **App:** `Kallisti/` (Swift 6, SwiftUI), `KallistiControls/`, `KallistiWatch/`,
  `KallistiWidgets/`, `KallistiNotificationService/`, `KallistiSupport/`.
- **Daemon:** `crates/` (Rust), `contract/` (the wire contract), `install.sh`.
- **Docs:** `docs/` for both halves; the daemon's own notes are in `DAEMON.md`.

## Building

```sh
# daemon
cargo build --release
cargo test --workspace

# app - project.yml is the source of truth
xcodegen generate
open Kallisti.xcodeproj
```

Adding a Swift file means running `xcodegen generate` again; the `.xcodeproj` is
generated, not edited.

## Testing before a pull request

```sh
cargo test --workspace
xcodebuild test -project Kallisti.xcodeproj -scheme Kallisti \
  -destination "platform=iOS Simulator,name=iPhone 17 Pro" \
  -only-testing:KallistiTests
```

A daemon change ships with a test that fails without it. The suite is the contract: it
ran green on the commit you are building on.

## Style

- Rust: `cargo fmt`, `cargo clippy --workspace --all-targets`.
- Swift: the project builds with no warnings that name a file, and the app's design
  tokens live in `Design`.
- Comments explain *why* a thing is the way it is, especially where the obvious
  alternative is wrong. A comment that restates the code is noise.

## Commits

- One change per commit, with a message that says what was wrong and why the fix is
  right. The changelog is assembled from these.
- `BUILD` at the repo root is the one build counter. The Xcode project copies it, so
  the app and the daemon ship the same number, and a release is tagged
  `v<version>-build.<build>` for both.

## Shipping

One product, one version, one build number, and three checks that say so. Each of
them refuses rather than warns, because a mismatch between them is a half-shipped
product: the phone on one build, the host on another, and an updater with nothing
to offer either way.

- `scripts/check-versions.sh` - the version and the build agree across `project.yml`,
  `project.pbxproj`, `Cargo.toml` and `BUILD`.
- `scripts/check-changelog.sh` - the changelog names the build being shipped, and the
  daemon's own status line agrees. Five builds once went out with the changelog
  describing an older one; the changelog is the only record of what a build was for
  once the commits are gone.
- `scripts/check-release-sync.sh` - the published release exists for the declared
  build, with both architectures.
- `scripts/check-running-sync.sh` - the daemon actually running is the declared build.

`scripts/release-daemon.sh` ships the daemon and `scripts/release.sh` ships the app.
Both run the checks, so a build cannot go out half-documented or half-published.

## Reporting a bug

Include the daemon build (`eris version`), the app build (TestFlight number), and what
you saw. `GET /v1/diagnostics` on the device API holds the daemon's recent events, and
`GET /v1/gw/health` says whether the daemon thinks it is well.
