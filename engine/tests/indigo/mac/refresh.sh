#!/bin/bash
# tests/indigo/mac/refresh.sh: the goldens of tests/indigo again, from the Mac's Xcode ($X86SIM_MAC in x86sim.env):
# indigodump.m is built there and its output (SimulatorKit's own Indigo messages) becomes tests/indigo/goldens.txt.
# Comparison only: nothing built on the Mac is used by x86Sim.
set -e
X=$(cd "$(dirname "$0")/../../.." && pwd)
. "$X/cli/lib/config.sh"
MAC=${X86SIM_MAC:?set X86SIM_MAC (ssh host of a Mac with Xcode) in x86sim.env}
ssh -o BatchMode=yes "$MAC" 'W=$(mktemp -d) && cat > "$W/indigodump.m" && cd "$W" &&
	clang -fobjc-arc -o indigodump indigodump.m -framework Foundation -framework AppKit -framework IOKit -framework GameController >&2 &&
	./indigodump; r=$?; rm -rf "$W"; exit $r' < "$X/tests/indigo/mac/indigodump.m" > "$X/tests/indigo/goldens.txt.new"
mv "$X/tests/indigo/goldens.txt.new" "$X/tests/indigo/goldens.txt"
echo "tests/indigo/goldens.txt: $(wc -l < "$X/tests/indigo/goldens.txt") cases"
