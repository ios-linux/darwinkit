#!/bin/bash
# x86Sim (issue #113): Apple's result for KeyboardDismiss, on the comparison Mac ($X86SIM_MAC). A new simulator
# (iPhone 17 Pro, the Mac's newest iOS) is created, used and deleted; other devices are not touched. Cases:
#   sw       hardware keyboard disconnected
#   hw       hardware keyboard connected (as Simulator.app's Connect Hardware Keyboard), new device
#   hw-used  hardware keyboard connected after one key from it (Indigo, as typing in Simulator.app)
# Recorded 2026-11-30 (Xcode 27.2, iOS 27.2): sw PASS, hw PASS (keyboard up at {{0, 590}, {402, 226}}, then gone),
# hw-used FAIL (keyboard minimized at {{0, 918}, {402, 226}}, never gone): the same as x86Sim with the same state.
#   tests/apps/KeyboardDismiss/mac.sh [case ...]      (default: sw hw hw-used)
set -uo pipefail
X86SIM_ROOT=${X86SIM_ROOT:-$(cd "$(dirname "$0")/../../.." && pwd)}
. "$X86SIM_ROOT/cli/lib/config.sh"
MAC=${X86SIM_MAC:?set X86SIM_MAC (ssh host of a Mac with Xcode) in x86sim.env}
CASES=${*:-sw hw hw-used}
HERE=$(cd "$(dirname "$0")" && pwd)
SCRIPT=$(cat <<'EOF'
set -u
W=$(mktemp -d /tmp/kbdismiss.XXXXXX); cd $W; tar xf -
clang -fobjc-arc -o hwkb mac/hwkb.m -framework Foundation || exit 1
clang -fobjc-arc -o indigo mac/indigo.m -framework Foundation -framework AppKit -framework IOKit || exit 1
RT=$(xcrun simctl list runtimes | sed -n 's/.* - \(com.apple.CoreSimulator.SimRuntime.iOS-[0-9-]*\)$/\1/p' | tail -1)
xcodebuild build-for-testing -project KeyboardDismiss.xcodeproj -scheme KeyboardDismiss \
	-destination "generic/platform=iOS Simulator" -derivedDataPath $W/dd > $W/build.log 2>&1 || { tail -30 $W/build.log; exit 1; }
for c in $CASES; do
	U=$(xcrun simctl create kbdismiss-$c com.apple.CoreSimulator.SimDeviceType.iPhone-17-Pro $RT)
	xcrun simctl boot $U; xcrun simctl bootstatus $U > /dev/null 2>&1
	case $c in
	sw) ./hwkb $U off > /dev/null ;;
	hw) ./hwkb $U on > /dev/null ;;
	hw-used) ./hwkb $U on > /dev/null; sleep 3; ./indigo $U key 4 > /dev/null; sleep 3 ;;
	esac
	xcodebuild test-without-building -project KeyboardDismiss.xcodeproj -scheme KeyboardDismiss \
		-destination "platform=iOS Simulator,id=$U" -derivedDataPath $W/dd > $W/test-$c.txt 2>&1
	r=$(grep -q "testDragDismissesKeyboard\]' passed" $W/test-$c.txt && echo PASS || echo FAIL)
	echo "$c: $r  $(grep -o 'kbd: .*' $W/test-$c.txt | tr '\n' ' ')"
	xcrun simctl shutdown $U > /dev/null 2>&1; xcrun simctl delete $U
done
rm -rf $W
EOF
)
tar cf - -C "$HERE" KeyboardDismiss KeyboardDismissUITests KeyboardDismiss.xcodeproj mac \
	-C "$X86SIM_ROOT/tests/apps/sdkcov" mac/indigo.m |
	ssh -o BatchMode=yes "$MAC" "CASES='$CASES' bash -c $(printf %q "$SCRIPT")"
