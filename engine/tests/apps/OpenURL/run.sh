#!/bin/bash
# x86Sim (issue #162): build OpenURL on Linux (the xcodebuild stand-in) and run its UI tests on a phone: they call
# XCUIApplication.open(_:) on the app under test, which XCUIAutomation sends to the IDE
# (_XCT_openURL:processPath:bundleID:arguments:environmentVariables:; host/ideagent answers it). Prints one line per test.
#   tests/apps/OpenURL/run.sh PHONE [iOS|tvOS|watchOS|visionOS]      (the phone's platform; default iOS)
set -uo pipefail
X86SIM_ROOT=${X86SIM_ROOT:-$(cd "$(dirname "$0")/../../.." && pwd)}
export X86SIM_ROOT
PHONE=${1:?usage: run.sh PHONE [iOS|tvOS|watchOS|visionOS]}
PLAT=${2:-iOS}
HERE=$(cd "$(dirname "$0")" && pwd)
OUT=${OUT:-${X86SIM_SCRATCH:-$HOME/scratch/x86sim}/apps/OpenURL}
mkdir -p "$OUT"
# the xcodebuild stand-in of this checkout's x86sim (x86sim tool xcodebuild) first on PATH
"$X86SIM_ROOT/tools/launcher/target/release/x86sim" tool --wrappers "$OUT/bin" || exit 1
export PATH="$OUT/bin:$PATH"
cd "$HERE"
xcodebuild build-for-testing -project OpenURL.xcodeproj -scheme OpenURL \
	-destination "platform=$PLAT Simulator,name=$PHONE" -derivedDataPath "$OUT/dd" > "$OUT/build.log" 2>&1 ||
	{ tail -30 "$OUT/build.log"; echo "run.sh: build failed ($OUT/build.log)"; exit 1; }
log=$OUT/test.txt
xcodebuild test-without-building -project OpenURL.xcodeproj -scheme OpenURL \
	-destination "platform=$PLAT Simulator,name=$PHONE" -derivedDataPath "$OUT/dd" > "$log" 2>&1
rc=0
for t in testOpenURLWhileRunning testOpenURLNotRunning; do
	r=$(grep -q "$t\]' passed" "$log" && echo PASS || echo FAIL)
	[ $r = PASS ] || rc=1
	echo "$t: $r"
done
grep -o 'openurl: .*' "$log"
[ $rc = 0 ] || echo "log: $log"
exit $rc
