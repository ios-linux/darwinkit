#!/bin/bash
# x86Sim: build tests/apps/x86wcpair: the iPhone app x86wcpair.app with its watch app embedded in Watch/
# (x86wcpairWatch.app, WKCompanionAppBundleIdentifier com.x86sim.test.x86wcpair), as Xcode lays out an iOS app with a
# watchOS app target. Both from app.swift + common.swift, swiftc on Linux (build/mac-env.sh). Output:
# $X86SIM_SCRATCH/apps/x86wcpair.app (install it on the iPhone, its Watch/x86wcpairWatch.app on the watch).
set -eo pipefail
X86SIM_ROOT=${X86SIM_ROOT:-$(cd "$(dirname "$0")/../../.." && pwd)}
. "$X86SIM_ROOT/build/mac-env.sh"
A=$X86SIM_ROOT/tests/apps; OUT=$X86SIM_SCRATCH/apps; mkdir -p "$OUT"
W=$(mktemp -d "$X86SIM_SCRATCH/wcpair.XXXXXX"); trap 'rm -rf "$W"' EXIT
plist() {  # plist FILE BUNDLE-ID EXECUTABLE PLATFORM SDK FAMILY EXTRA
	cat > "$1" <<PL
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>$2</string>
<key>CFBundleName</key><string>$3</string><key>CFBundleDisplayName</key><string>$3</string>
<key>CFBundleExecutable</key><string>$3</string><key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleShortVersionString</key><string>1.0</string><key>CFBundleVersion</key><string>1</string>
<key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
<key>CFBundleSupportedPlatforms</key><array><string>$4</string></array>
<key>DTPlatformName</key><string>$5</string><key>UIDeviceFamily</key><array>$6</array>
<key>MinimumOSVersion</key><string>27.0</string>
$7
</dict></plist>
PL
}
BID=com.x86sim.test.x86wcpair
APP=$W/x86wcpair.app WAPP=$W/x86wcpair.app/Watch/x86wcpairWatch.app
mkdir -p "$WAPP"
# the watch app (Xcode's single-target watch app: WKApplication, its companion's bundle id; no WKWatchOnly)
SDK_WATCHOS=$X86SIM_ROOT/sdks/WatchSimulator-xcode.sdk nice xcrun -sdk watchsimulator swiftc -target arm64-apple-watchos27.0-simulator -Onone \
	-parse-as-library -o "$WAPP/x86wcpairWatch" "$A/common.swift" "$A/x86wcpair/app.swift"
plist "$WAPP/Info.plist" "$BID.watchkitapp" x86wcpairWatch WatchSimulator watchsimulator '<integer>4</integer>' \
	"<key>WKApplication</key><true/><key>WKCompanionAppBundleIdentifier</key><string>$BID</string>"
codesign -f -s - "$WAPP" >&2
nice xcrun -sdk iphonesimulator swiftc -target arm64-apple-ios27.0-simulator -Onone -parse-as-library \
	-o "$APP/x86wcpair" "$A/common.swift" "$A/x86wcpair/app.swift"
plist "$APP/Info.plist" "$BID" x86wcpair iPhoneSimulator iphonesimulator '<integer>1</integer>' \
	'<key>UILaunchScreen</key><dict/><key>UIApplicationSceneManifest</key><dict><key>UIApplicationSupportsMultipleScenes</key><false/></dict>'
codesign -f -s - "$APP" >&2
rm -rf "$OUT/x86wcpair.app" && mv "$APP" "$OUT/"
ls -d "$OUT/x86wcpair.app" "$OUT/x86wcpair.app/Watch/x86wcpairWatch.app"
