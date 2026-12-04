#!/bin/bash
# Un-park the iOS 27.1 iPhone Duo layer once Xcode 27 is the selected toolchain.
#
#   scripts/enable-duo-ios27.sh            check and report only
#   scripts/enable-duo-ios27.sh --apply    rename, register in the pbxproj, build
#
# The layer lives in docs/duo/DuoSupport-iOS27.swift.txt because the iOS 26.5 SDK
# in Xcode 26.6 has none of its symbols. This script refuses to act until it has
# proved the symbols exist in the SELECTED SDK, so it cannot half-enable the file
# and leave an unbuildable tree.
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SRC="$REPO/docs/duo/DuoSupport-iOS27.swift.txt"
DST="$REPO/Kallisti/Core/DuoSupport-iOS27.swift"
PBX="$REPO/Kallisti.xcodeproj/project.pbxproj"
apply=0
[ "${1:-}" = "--apply" ] && apply=1

say() { printf '%s\n' "$*"; }

command -v xcodebuild >/dev/null 2>&1 || {
  say "ABORT: xcodebuild not found. Run this on the build Mac, not the Linux host."
  exit 2
}
command -v xcrun >/dev/null 2>&1 || { say "ABORT: xcrun not found"; exit 2; }

say "=== selected toolchain ==="
xcodebuild -version | sed 's/^/  /'
SDK_PATH="$(xcrun --sdk iphoneos --show-sdk-path 2>/dev/null)" || {
  say "ABORT: no iphoneos SDK in the selected toolchain"
  exit 2
}
say "  SDK: $SDK_PATH"

# These symbols span TWO modules, and only one of them is obvious:
#   SwiftUI       ToolbarItemAxisBehavior, axisBehavior(_:)
#   SwiftUICore   ArrangementView, reservedRegions, toolbarVerticalEdge
# An earlier version of this script grepped only SwiftUI and wrongly reported
# three of the four missing on a perfectly good iOS 27.2 SDK. Search both.
CORE_IFACE="$SDK_PATH/System/Library/Frameworks/SwiftUICore.framework/Modules/SwiftUICore.swiftmodule/arm64e-apple-ios.swiftinterface"
IFACE="$SDK_PATH/System/Library/Frameworks/SwiftUI.framework/Modules/SwiftUI.swiftmodule/arm64e-apple-ios.swiftinterface"
[ -f "$IFACE" ] || { say "ABORT: no SwiftUI.swiftinterface in the selected SDK"; exit 2; }
[ -f "$CORE_IFACE" ] || { say "ABORT: no SwiftUICore.swiftinterface in the selected SDK"; exit 2; }

say "=== symbol check (all must be non-zero) ==="
missing=0
for sym in ArrangementView reservedRegions toolbarVerticalEdge ToolbarItemAxisBehavior; do
  # `grep -c` exits 1 when it finds nothing, which under `set -e` kills this
  # script mid-loop. Count with `|| true` and never let a zero count be fatal.
  a=$(grep -c "$sym" "$IFACE" 2>/dev/null || true); a=${a:-0}
  b=$(grep -c "$sym" "$CORE_IFACE" 2>/dev/null || true); b=${b:-0}
  n=$((a + b))
  where="SwiftUI"
  [ "$b" -gt 0 ] && where="SwiftUICore"
  printf '  %-26s %-4s (%s)\n' "$sym" "$n" "$where"
  [ "$n" -gt 0 ] || missing=$((missing + 1))
done
if [ "$missing" -gt 0 ]; then
  say ""
  say "ABORT: $missing required symbol(s) absent from $SDK_PATH"
  say "  Install Xcode 27 and select it:"
  say "    sudo xcode-select -s /Applications/Xcode.app"
  say "  Then re-run this script."
  exit 3
fi

say ""
say "All iOS 27.1 Duo symbols are present in the selected SDK."

if [ "$apply" -eq 0 ]; then
  say ""
  say "Would: rename $(basename "$SRC") -> Kallisti/Core/DuoSupport-iOS27.swift"
  say "Would: register it in the Kallisti target"
  say "Would: build for generic/platform=iOS"
  say "Re-run with --apply to do it."
  exit 0
fi

[ -f "$SRC" ] || { say "ABORT: $SRC not found (already enabled?)"; exit 2; }
[ -e "$DST" ] && { say "ABORT: $DST already exists"; exit 2; }

say "=== enabling ==="
mv "$SRC" "$DST"
say "  moved into Kallisti/Core/"

# Hand-register: xcodegen is not installed on the build Mac.
python3 - "$PBX" <<'PY'
import hashlib, sys
pbx = sys.argv[1]
s = open(pbx, encoding='utf-8').read()
if 'DuoSupport-iOS27.swift' in s:
    print("  pbxproj: already registered"); raise SystemExit
def nid(seed): return hashlib.sha1(seed.encode()).hexdigest()[:24].upper()
fr, bf = nid('DuoSupport-iOS27.swift:fileRef'), nid('DuoSupport-iOS27.swift:build')
anchors = [
 ("\t\tBDFA12C45D8F502E38797FD9 /* DuoSupport.swift in Sources */ = {isa = PBXBuildFile; fileRef = 4D0962B2DC9272256FC1A26A /* DuoSupport.swift */; };\n",
  f"\t\t{bf} /* DuoSupport-iOS27.swift in Sources */ = {{isa = PBXBuildFile; fileRef = {fr} /* DuoSupport-iOS27.swift */; }};\n"),
 ("\t\t4D0962B2DC9272256FC1A26A /* DuoSupport.swift */ = {isa = PBXFileReference; lastKnownFileType = sourcecode.swift; path = DuoSupport.swift; sourceTree = \"<group>\"; };\n",
  f"\t\t{fr} /* DuoSupport-iOS27.swift */ = {{isa = PBXFileReference; lastKnownFileType = sourcecode.swift; path = \"DuoSupport-iOS27.swift\"; sourceTree = \"<group>\"; }};\n"),
 ("\t\t\t\t4D0962B2DC9272256FC1A26A /* DuoSupport.swift */,\n",
  f"\t\t\t\t{fr} /* DuoSupport-iOS27.swift */,\n"),
 ("\t\t\t\tBDFA12C45D8F502E38797FD9 /* DuoSupport.swift in Sources */,\n",
  f"\t\t\t\t{bf} /* DuoSupport-iOS27.swift in Sources */,\n"),
]
for anchor, add in anchors:
    if anchor not in s:
        print(f"  ABORT: anchor missing, pbxproj unchanged: {anchor.strip()[:60]}", file=sys.stderr)
        raise SystemExit(4)
    s = s.replace(anchor, anchor + add, 1)
open(pbx, 'w', encoding='utf-8').write(s)
print("  pbxproj: registered")
PY

say "=== build ==="
( cd "$REPO" && xcodebuild -project Kallisti.xcodeproj -scheme Kallisti -configuration Release \
    -destination "generic/platform=iOS" build \
    CODE_SIGNING_ALLOWED=NO CODE_SIGN_IDENTITY="" 2>&1 \
  | grep -E "error:|BUILD (SUCCEEDED|FAILED)" | sort -u )

say ""
say "Enabled. Next: wire DuoAware around the transcript and composer so real"
say "division/occlusion frames feed DuoViewportHeight. See"
say "~/vault/projects/kallisti-duo-support-20261203.md, 'Next step'."
