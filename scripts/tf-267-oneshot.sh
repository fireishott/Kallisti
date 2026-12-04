#!/bin/bash
# Kallisti 1.9.4 build 267 - unlock, probe, archive, sign, upload in ONE session.
#
# A keychain unlock is scoped to the security session that performed it. A second
# ssh connection is a second session, so unlocking separately leaves the keychain
# locked with no visible error and codesign fails errSecInternalComponent several
# minutes into an archive. Everything below therefore runs in this one process.
#
# The distribution identity lives in kallisti_signing.keychain-db, not the login
# keychain; both are in the search list, which is why find-identity finds it while
# signing still fails. The login password unlocks login.keychain-db, and the
# generic-password item holds the password for the signing keychain, so the order
# matters. See ~/vault/projects/kallisti-ios-testflight-signing.md.
set -uo pipefail

REPO="${REPO:-$HOME/kallisti-duo}"
ENVFILE="$HOME/.hermes/.env"
DIST_ID="663AF799645F8B5A9DCB66037519ADF3AE18FECE"
LOGIN_KC="$HOME/Library/Keychains/login.keychain-db"
SIGN_KC="$HOME/Library/Keychains/kallisti_signing.keychain-db"
say() { printf '%s | %s\n' "$(date '+%H:%M:%S')" "$*"; }

# Read the value without sourcing: that file holds prose and a "Vault:" line a
# shell would try to execute.
pw_from_env() {
  grep -m1 "^$1=" "$ENVFILE" 2>/dev/null | cut -d= -f2- | tr -d '"'"'"'\r'
}

LOGIN_PW="$(pw_from_env MBP_KEYCHAIN_PW)"
[ -n "${LOGIN_PW:-}" ] || { say "ABORT: MBP_KEYCHAIN_PW missing from $ENVFILE"; exit 2; }

say "=== unlock (this session only) ==="
security unlock-keychain -p "$LOGIN_PW" "$LOGIN_KC" && say "login_unlock=ok" || { say "login_unlock=FAILED"; exit 2; }

# The signing keychain's password is stored in the login keychain, so it is only
# readable now.
SIGN_PW="$(security find-generic-password -s kallisti-nightly-signing -w 2>/dev/null)"
if [ -z "${SIGN_PW:-}" ]; then
  say "ABORT: generic-password item kallisti-nightly-signing not readable"
  exit 2
fi
security unlock-keychain -p "$SIGN_PW" "$SIGN_KC" && say "signing_unlock=ok" || { say "signing_unlock=FAILED"; exit 2; }

for kc in "$LOGIN_KC" "$SIGN_KC"; do
  security set-key-partition-list -S apple-tool:,apple: -s -k "$SIGN_PW" "$kc" >/dev/null 2>&1 \
    && say "partition ok: $(basename "$kc")" || say "partition failed: $(basename "$kc")"
done

say "=== probe (a copy of /bin/echo, so a bad session costs seconds not minutes) ==="
PROBE=/tmp/sigtest-probe-$$
cp /bin/echo "$PROBE"
# Capture first, grep second. `codesign ... | grep -q` looks fine but `grep -q`
# exits on the first match, which SIGPIPEs codesign, and under `set -o pipefail`
# that makes the whole pipeline report failure - so a PERFECTLY SIGNED binary
# aborts the release. This bit the 264 release once; do not put the pipe back.
SIGN_OUT="$(codesign --force --sign "$DIST_ID" "$PROBE" 2>&1 || true)"
if printf '%s' "$SIGN_OUT" | grep -q errSecInternalComponent; then
  say "ABORT: keychain unusable in this session (errSecInternalComponent)"
  rm -f "$PROBE"
  exit 3
fi
INFO_OUT="$(codesign -dv "$PROBE" 2>&1 || true)"
rm -f "$PROBE"
case "$INFO_OUT" in
  *"TeamIdentifier=58U7UPFS53"*) say "probe ok: TeamIdentifier=58U7UPFS53" ;;
  *) say "ABORT: probe signed but the team is not 58U7UPFS53"
     printf '%s\n' "$INFO_OUT" | tail -3
     exit 3 ;;
esac

say "=== archive, sign, upload ==="
cd "$REPO" || exit 2
REPO="$REPO" exec bash "$REPO/scripts/release-267.sh" "$@"
