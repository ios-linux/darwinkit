#!/bin/bash
# x86Sim: the paired iPhone's Watch app (Bridge) draws every Face Gallery preview.
#   gallery.sh WATCH PHONE    two booted devices paired with each other (x86sim pair WATCH PHONE, then boot both)
# Bridge's gallery shows each face as a snapshot NanoTimeKit renders on the phone (nanotimekitcompaniond ->
# NTKFaceSnapshotService, Metal for the faces that draw with it) into Library/Caches/NanoTimeKit/GallerySnapshots, a
# cpbitmap of 416 x 496 BGRA pixels per face. This clears that cache, opens the Face Gallery and the Nike Collection
# (Nike Bounce, NTKMagmaFaceBundle, is a Metal face) and fails on a snapshot with no ink: every pixel black.
# Apple's 27.2 pair (2026-11-30): every snapshot has ink, the least a sparse face's ~1.4 % (Cloudraker), Nike Bounce
# 22-96 %. x86Sim drew Nike Bounce solid black before 2026-11-30: its faces set the viewport depth range [-1, 1],
# which mtlvk's Metal runtime refused at the draw.
set -eo pipefail
X86SIM_ROOT=${X86SIM_ROOT:-$(cd "$(dirname "$0")/../../.." && pwd)}
. "$X86SIM_ROOT/cli/lib/config.sh"
[ $# = 2 ] || { echo "usage: gallery.sh WATCH PHONE" >&2; exit 2; }
X=$X86SIM_ROOT/cli/x86sim
dir() { if [ -d "$1" ]; then echo "$1"; else echo "$(dirname "$X86SIM_DEVICE")/device-a64-${1#device-a64-}"; fi; }
PD=$(dir "$2")
C=$PD/data/Library/Caches/NanoTimeKit/GallerySnapshots
"$X" terminate "$2" com.apple.Bridge > /dev/null 2>&1 || true
rm -f "$C"/*.cpbitmap
"$X" launch "$2" com.apple.Bridge > /dev/null
"$X" --phone "$2" wait-for "Face Gallery" --timeout 60 > /dev/null
"$X" --phone "$2" tap "Face Gallery" --after none > /dev/null
"$X" --phone "$2" wait-for "New Watch Faces" --timeout 30 > /dev/null
# the Nike Collection's card is near the end of the page: scrolled into view, clear of the floating tab bar
y=
for i in $(seq 1 12); do
	y=$("$X" --phone "$2" snapshot 2>/dev/null | sed -n 's/.*button "Nike Collection.*,\([0-9]*\))$/\1/p' | head -1)
	[ -n "$y" ] && [ "$y" -lt 740 ] && break
	"$X" --phone "$2" scroll down > /dev/null 2>&1
done
[ -n "$y" ] || { echo "FAIL no Nike Collection in Bridge's Face Gallery"; exit 1; }
"$X" --phone "$2" tap "Nike Collection" --after none > /dev/null
"$X" --phone "$2" wait-for "Nike Bounce" --timeout 30 > /dev/null
# the snapshots are rendered one after another: wait until Nike Bounce's six are written and no new file came for 10 s
last=-1 still=0
for i in $(seq 1 120); do
	n=$(ls "$C" 2>/dev/null | wc -l)
	b=$(ls "$C" 2>/dev/null | grep -c '^fMagma' || true)
	if [ "$n" = "$last" ]; then still=$((still + 1)); else still=0; last=$n; fi
	[ "$b" -ge 6 ] && [ "$still" -ge 10 ] && break
	sleep 1
done
python3 -I - "$C" <<'PY'
import os, sys
d = sys.argv[1]
names = sorted(f for f in os.listdir(d) if f.endswith('.cpbitmap'))
w, h = 416, 496
blank, magma = [], 0
for f in names:
    px = open(os.path.join(d, f), 'rb').read()[:w * h * 4]
    s = range(0, len(px) - 3, 64)
    ink = sum(1 for j in s if px[j + 3] and max(px[j:j + 3]) > 16) / max(len(s), 1)
    magma += f.startswith('fMagma')
    if ink < 0.005:
        blank.append(f)
if not names:
    print("FAIL Bridge rendered no gallery snapshot"); sys.exit(1)
if magma < 6:
    print("FAIL %d of Nike Bounce's 6 snapshots rendered" % magma); sys.exit(1)
if blank:
    print("FAIL %d of %d gallery snapshots have no ink:" % (len(blank), len(names)))
    for f in blank: print("  " + f[:100])
    sys.exit(1)
print("PASS %d gallery snapshots, Nike Bounce's 6 among them, all with ink" % len(names))
PY
