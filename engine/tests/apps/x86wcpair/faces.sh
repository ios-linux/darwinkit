#!/bin/bash
# x86Sim: a watch face chosen in the paired iPhone's Watch app (Bridge) becomes the watch's face.
#   faces.sh WATCH PHONE    two booted devices paired with each other (x86sim pair WATCH PHONE, then boot both), the
#                           watch with two faces at least in My Faces
# Opens Bridge on the iPhone, taps a face of My Faces that is not the watch's current one, taps "Set as current Watch
# Face" and waits until the watch's nanotimekitd has it as its selected face (NanoTimeKit's LibraryFaces store:
# selected-uuid.string). Apple's 27.2 pair (2026-11-30): set as current, color / style edits and Face Gallery's "Add"
# reach the watch in ~3-10 s (nanotimekitcompaniond -> com.apple.private.alloy.clockface.sync -> nanotimekitd). A face
# chosen or added on the watch never reaches the phone, there as here: the watch's nanotimekitd holds its changes
# ("marking delta sync pending as paired sync is not complete yet"), so the phone's My Faces stays as it was.
set -eo pipefail
X86SIM_ROOT=${X86SIM_ROOT:-$(cd "$(dirname "$0")/../../.." && pwd)}
. "$X86SIM_ROOT/cli/lib/config.sh"
[ $# = 2 ] || { echo "usage: faces.sh WATCH PHONE" >&2; exit 2; }
X=$X86SIM_ROOT/cli/x86sim
dir() { if [ -d "$1" ]; then echo "$1"; else echo "$(dirname "$X86SIM_DEVICE")/device-a64-${1#device-a64-}"; fi; }
WD=$(dir "$1") PD=$(dir "$2")
WU=$(sed -n 's/^SIMULATOR_UDID=//p' "$WD/sim.env")
WS=$WD/data/Library/NanoTimeKit/CollectionStores/GlobalStores/LibraryFaces
PS=$PD/data/Library/NanoTimeKit/CollectionStores/PerDeviceStores/$WU/LibraryFaces
[ -f "$PS/manifest.plist" ] || { echo "FAIL the iPhone has no faces for watch $WU (not paired, or Bridge never opened)"; exit 1; }
cur=$(cat "$WS/selected-uuid.string" 2>/dev/null || true)
# My Faces lists the faces in the manifest's order: the first one the watch does not show
read -r idx want < <(python3 -I -c '
import plistlib, sys
m = plistlib.load(open(sys.argv[1], "rb"))
print(next(("%d %s" % (i, f["uuid"]) for i, f in enumerate(m) if f["uuid"] != sys.argv[2]), "-1 -"))' "$PS/manifest.plist" "$cur")
[ "$idx" -ge 0 ] || { echo "FAIL the watch has one face: add one first (Face Gallery)"; exit 1; }
echo "watch face now $cur, choosing $want (My Faces #$((idx + 1)))"
"$X" terminate "$2" com.apple.Bridge > /dev/null 2>&1 || true
"$X" launch "$2" com.apple.Bridge > /dev/null
"$X" --phone "$2" wait-for "My Faces" --timeout 60 > /dev/null
# the face cells: the elements between the "My Faces" heading and the first button after "Edit faces"
ref=$("$X" --phone "$2" snapshot --all 2>/dev/null | awk -v n="$idx" '
	/heading "My Faces"/ { on = 1; next }
	on && / button / && !/Edit faces/ { exit }
	on && / element "/ { if (i++ == n) { print $1; exit } }')
[ -n "$ref" ] || { echo "FAIL no face #$((idx + 1)) in Bridge's My Faces"; exit 1; }
"$X" --phone "$2" tap "$ref" --after none > /dev/null
# the face's page: its button is below the editing options, in the accessibility tree only once scrolled into view
# (one screen down for Numerals Duo, three for a face with complications), and clear of the floating tab bar (a tap at
# its height lands on the tab bar: Face Gallery)
"$X" --phone "$2" wait-for "Share" --timeout 20 > /dev/null
for i in 1 2 3 4 5 6; do
	y=$("$X" --phone "$2" snapshot 2>/dev/null | sed -n 's/.*"Set as current Watch Face".*,\([0-9]*\))$/\1/p')
	[ -n "$y" ] && [ "$y" -lt 740 ] && break
	"$X" --phone "$2" scroll down > /dev/null 2>&1
done
"$X" --phone "$2" tap "Set as current Watch Face" --after none > /dev/null
t0=$(date +%s)
for i in $(seq 1 60); do [ "$(cat "$WS/selected-uuid.string" 2>/dev/null)" = "$want" ] && break; sleep 1; done
if [ "$(cat "$WS/selected-uuid.string" 2>/dev/null)" = "$want" ]; then
	echo "PASS the watch's face is $want ($(($(date +%s) - t0)) s after Set as current)"
else
	echo "FAIL the watch's face is still $(cat "$WS/selected-uuid.string" 2>/dev/null) after 60 s"; exit 1
fi
