#!/bin/bash
# x86Sim (issue #162): Apple's result for OpenURL on the comparison Mac ($X86SIM_MAC): built with Xcode, run on a new
# simulator (iPhone 17 Pro, Apple TV 4K, Apple Watch Series 11 or Apple Vision Pro, the Mac's newest runtime of the
# platform), which is deleted afterwards; other devices are not touched.
#   tests/apps/OpenURL/mac.sh [iOS|tvOS|watchOS|visionOS]      (default iOS)
set -uo pipefail
X86SIM_ROOT=${X86SIM_ROOT:-$(cd "$(dirname "$0")/../../.." && pwd)}
. "$X86SIM_ROOT/cli/lib/config.sh"
MAC=${X86SIM_MAC:?set X86SIM_MAC (ssh host of a Mac with Xcode) in x86sim.env}
HERE=$(cd "$(dirname "$0")" && pwd)
case ${1:-iOS} in
iOS) RTP=iOS; DT=iPhone-17-Pro ;;
tvOS) RTP=tvOS; DT=Apple-TV-4K-3rd-generation-1080p ;;
watchOS) RTP=watchOS; DT=Apple-Watch-Series-11-46mm ;;
visionOS) RTP=xrOS; DT=Apple-Vision-Pro-4K ;;
*) echo "mac.sh: iOS, tvOS, watchOS or visionOS" >&2; exit 2 ;;
esac
PLAT=${1:-iOS}
SCRIPT=$(cat <<'EOS'
set -u
W=$(mktemp -d /tmp/openurl.XXXXXX); cd $W; tar xf -
RT=$(xcrun simctl list runtimes | sed -n "s/.* - \(com.apple.CoreSimulator.SimRuntime.$RTP-[0-9-]*\)$/\1/p" | tail -1)
xcodebuild build-for-testing -project OpenURL.xcodeproj -scheme OpenURL \
	-destination "generic/platform=$PLAT Simulator" -derivedDataPath $W/dd > $W/build.log 2>&1 || { tail -30 $W/build.log; exit 1; }
U=$(xcrun simctl create openurl com.apple.CoreSimulator.SimDeviceType.$DT $RT)
xcrun simctl boot $U; xcrun simctl bootstatus $U > /dev/null 2>&1
xcodebuild test-without-building -project OpenURL.xcodeproj -scheme OpenURL \
	-destination "platform=$PLAT Simulator,id=$U" -derivedDataPath $W/dd > $W/test.txt 2>&1
for t in testOpenURLWhileRunning testOpenURLNotRunning; do
	echo "$t: $(grep -q "$t\]' passed" $W/test.txt && echo PASS || echo FAIL)"
done
grep -E 'openurl: |error: |^ +t = .*(Open|Launch|Terminate)' $W/test.txt || tail -40 $W/test.txt
xcrun simctl shutdown $U > /dev/null 2>&1; xcrun simctl delete $U
rm -rf $W
EOS
)
tar cf - -C "$HERE" --exclude mac.sh --exclude run.sh . | ssh "$MAC" "RTP=$RTP DT=$DT PLAT=$PLAT bash -c $(printf %q "$SCRIPT")"
