#!/bin/bash
# x86Sim: build the test apps (tests/apps/<name>) for the arm64 iOS Simulator on Linux with swiftc — no Xcode project —
# and copy the .app bundles to $X86SIM_SCRATCH/apps/. Usage: tests/apps/build.sh [name...]
# build/mac-env.sh: build/linux-bin's xcrun/codesign map to build/linux-swiftc.sh + ld64.lld and the SDKs in sdks/.
# An app's own Info.plist keys (usage descriptions...): tests/apps/<name>/Info.keys, plist XML pasted into the dict.
# X86SIM_PLATFORM=tvos|watchos|xros: for that simulator, into <name>-<platform>.app (tests/apps/platform.sh).
# <name>/swiftc.flags: extra swiftc options for that app (x86dyldfail: an import no library exports).
set -eo pipefail
X86SIM_ROOT=${X86SIM_ROOT:-$(cd "$(dirname "$0")/../.." && pwd)}
. "$X86SIM_ROOT/build/mac-env.sh"
. "$X86SIM_ROOT/tests/apps/platform.sh"
A=$X86SIM_ROOT/tests/apps; OUT=$X86SIM_SCRATCH/apps; mkdir -p "$OUT"
# (an app with its own build.sh, e.g. x86wcpair's iPhone + watch pair, is built by that)
names=${*:-$(cd "$A" && for d in x86*/; do [ -f "$d/build.sh" ] || echo "${d%/}"; done)}
for n in $names; do
	echo "== $n" >&2
	tar cf - -C "$A" common.swift "$n" | mac "set -e; W=\$(mktemp -d /tmp/x86app.XXXXXX); cd \$W; tar xf -
		APP=$n$PSUF.app; mkdir -p \$APP
		nice xcrun -sdk $PSDK swiftc -target ${PTRIPLE}27.0-simulator -Onone \$( [ -f $n/main.swift ] || echo -parse-as-library ) \
			\$(cat $n/swiftc.flags 2>/dev/null) -o \$APP/$n common.swift $n/*.swift >&2
		cat > \$APP/Info.plist <<PL
<?xml version=\"1.0\" encoding=\"UTF-8\"?>
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">
<plist version=\"1.0\"><dict>
<key>CFBundleIdentifier</key><string>com.x86sim.test.$n</string>
<key>CFBundleName</key><string>$n</string><key>CFBundleDisplayName</key><string>$n</string>
<key>CFBundleExecutable</key><string>$n</string><key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleShortVersionString</key><string>1.0</string><key>CFBundleVersion</key><string>1</string>
$PKEYS
\$( [ ! -f $n/Info.keys ] || cat $n/Info.keys )
<key>MinimumOSVersion</key><string>27.0</string><key>UILaunchScreen</key><dict/>
<key>UIApplicationSceneManifest</key><dict><key>UIApplicationSupportsMultipleScenes</key><false/></dict>
<key>NSAppTransportSecurity</key><dict><key>NSAllowsArbitraryLoads</key><true/></dict>
</dict></plist>
PL
		codesign -f -s - \$APP >&2
		tar cf - \$APP; cd /; rm -rf \$W" | (cd "$OUT" && rm -rf "$n$PSUF.app" && tar xf -)
	ls -d "$OUT/$n$PSUF.app"
done
