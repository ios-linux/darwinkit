#!/bin/bash
# x86Sim (issue #113): build KeyboardDismiss on Linux (the xcodebuild stand-in) and run its UI test on a phone, once
# with the hardware keyboard connected and once disconnected. Prints one result line per case.
#   tests/apps/KeyboardDismiss/run.sh PHONE [hw|sw ...]      (default: hw sw)
# Apple's simulator (Xcode 27.2, iOS 27.2, iPhone 17 Pro; mac.sh) passes both cases on a new device: after typing, the
# software keyboard is up ({{0, 590}, {402, 226}}) and the drag takes it away. A device that has had a key from a
# hardware keyboard (UIKit then writes HardwareKeyboardLastSeen) fails the hw case on Apple too: the keyboard stays
# minimized below the screen ({{0, 918}, ...}) and in the accessibility tree, and no drag dismisses it (mac.sh hw-used).
# x86sim device create used to copy that state from the main phone (fixed: core devices.rs FRESH_KEYBOARD).
# mac.sh uses a new device per case; for the same here, run one case per boot (`run.sh PHONE sw` with the phone off):
# switching the hardware keyboard off on a running phone, sw's keyboard was still below the screen right after typing.
set -uo pipefail
X86SIM_ROOT=${X86SIM_ROOT:-$(cd "$(dirname "$0")/../../.." && pwd)}
export X86SIM_ROOT
PHONE=${1:?usage: run.sh PHONE [hw|sw ...]}; shift
CASES=${*:-hw sw}
HERE=$(cd "$(dirname "$0")" && pwd)
OUT=${OUT:-${X86SIM_SCRATCH:-$HOME/scratch/x86sim}/apps/KeyboardDismiss}
mkdir -p "$OUT"
# the xcodebuild stand-in of this checkout's x86sim (x86sim tool xcodebuild) first on PATH
"$X86SIM_ROOT/tools/launcher/target/release/x86sim" tool --wrappers "$OUT/bin" || exit 1
export PATH="$OUT/bin:$PATH"
cd "$HERE"
xcodebuild build-for-testing -project KeyboardDismiss.xcodeproj -scheme KeyboardDismiss \
	-destination "platform=iOS Simulator,name=$PHONE" -derivedDataPath "$OUT/dd" > "$OUT/build.log" 2>&1 ||
	{ tail -30 "$OUT/build.log"; echo "run.sh: build failed ($OUT/build.log)"; exit 1; }
rc=0
for c in $CASES; do
	case $c in hw) want=connect ;; sw) want=disconnect ;; *) echo "run.sh: case hw or sw, not $c"; exit 2 ;; esac
	"$X86SIM_ROOT/cli/x86sim" --phone "$PHONE" keyboard hardware $want > /dev/null 2>&1
	log=$OUT/test-$c.txt
	for try in 1 2; do
		xcodebuild test-without-building -project KeyboardDismiss.xcodeproj -scheme KeyboardDismiss \
			-destination "platform=iOS Simulator,name=$PHONE" -derivedDataPath "$OUT/dd" > "$log" 2>&1
		# the stand-in's check right after it boots the phone can miss testmanagerd (a separate issue): once more
		grep -q "which this device was not booted with" "$log" || break
	done
	r=$(grep -q "testDragDismissesKeyboard\]' passed" "$log" && echo PASS || echo FAIL)
	[ $r = PASS ] || rc=1
	echo "$c ($want): $r  $(grep -o 'kbd: .*' "$log" | tr '\n' ' ')"
done
exit $rc
