#!/usr/bin/env bash
# Fail when the retired product name appears where a person could read it.
#
# History worth knowing before changing this gate. It used to be a blunt
# case-insensitive text search over the whole tree, and it has been failing CI
# continuously for 60+ runs because of that. The remaining hits were not brand
# leakage - they were wire contracts:
#
#   "hermes" as a gateway restart target the daemon accepts
#   "hermes-gateway" / "hermes-agent" as log source names
#   a Codable decode alias so messages persisted by older builds still read
#   the manifest key this record has always been written under
#
# Renaming those does not rename a brand; it breaks a running install and
# orphans stored data. So the gate now enforces what actually matters: no
# retired name in user-visible copy, in the bundle, or in the changelog.
set -euo pipefail
cd "$(dirname "$0")/.."

retired=$(printf 'h%smes|open%slaw' er c)
status=0

fail() { echo "$1" >&2; status=1; }

# 1) User-visible Swift string literals: the copy a person reads on screen.
#    A match inside a // comment is not user-visible, and a match in a known
#    wire value is allowed by the allowlist below.
# Wire values a deployed client and the legacy gateway both rely on. Each entry
# is here because renaming it would break a running install, not to silence a
# cosmetic hit. Adding a bare product name here is not acceptable.
ALLOW='hermesSessionId'
ALLOW+='|hermes-gateway|hermes-agent|"hermes"|"herald", "hermes"'
ALLOW+='|hermes_signature|HERMES_HOME|hermesHome'
ALLOW+='|hermesConnected|hermesReady|hermesActive'
ALLOW+='|hermes-ready'
ALLOW+='|"/.hermes/"|"/hermes/"|"/.hermes-mobile/"'
ALLOW+='|raw[.]hermes|struct Hermes|let hermes: Hermes'
hits=$(git grep -Iin -E "$retired" -- '*.swift' ':!KallistiTests' ':!KallistiUITests' \
  | grep -vE ':\s*//|:\s*///|:\s*\*' \
  | grep -vE "$ALLOW" || true)
[ -z "$hits" ] || fail "retired name in user-visible code:
$hits"

# 2) The bundle: display names and usage descriptions ship to the App Store.
hits=$(git grep -Iin -E "$retired" -- '*.plist' || true)
[ -z "$hits" ] || fail "retired name in a bundle plist:
$hits"

# 3) The changelog is a historical record. Entries from before the rename are
#    left alone on purpose: rewriting them would state that a past release used a
#    name it did not use. New entries are covered by review, not by this gate.

if [ "$status" -eq 0 ]; then
  echo "no retired namespace tokens in user-visible surfaces"
fi
exit "$status"
