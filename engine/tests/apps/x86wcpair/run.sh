#!/bin/bash
# x86Sim: WatchConnectivity between a paired iPhone and Apple Watch (tests/apps/x86wcpair, built by build.sh).
#   run.sh WATCH PHONE     on x86Sim: two booted devices paired with each other (x86sim pair WATCH PHONE, then boot both)
#   run.sh --mac           the same app pair on Apple's simulators on $X86SIM_MAC (comparison): a watch and an iPhone made
#                          there once (x86wcpair-watch / x86wcpair-phone, watchOS / iOS 27.2), paired with simctl pair
# Installs the iPhone app and its Watch/x86wcpairWatch.app, launches the iPhone app then the watch app, and prints both
# apps' X86TEST lines once the iPhone app is done (~150 s at most). Apple's 27.2 simulators (2026-11-29): every check
# passes except userinfo-in on both sides (transferUserInfo finishes, the other side never gets it) and the watch's
# message (WCErrorDomain 7007, not reachable).
set -eo pipefail
X86SIM_ROOT=${X86SIM_ROOT:-$(cd "$(dirname "$0")/../../.." && pwd)}
. "$X86SIM_ROOT/cli/lib/config.sh"
APP=${X86SIM_SCRATCH:-$HOME/scratch/x86sim}/apps/x86wcpair.app
B=com.x86sim.test.x86wcpair
[ -d "$APP" ] || { echo "build it first: tests/apps/x86wcpair/build.sh" >&2; exit 1; }
if [ "${1:-}" = --mac ]; then
	M=${X86SIM_MAC:?set X86SIM_MAC in x86sim.env}
	tar czf - -C "$(dirname "$APP")" x86wcpair.app | ssh -o BatchMode=yes "$M" 'rm -rf /tmp/x86wcpair && mkdir -p /tmp/x86wcpair && tar xzf - -C /tmp/x86wcpair'
	ssh -o BatchMode=yes "$M" bash -s <<'MAC'
set -e
id() { xcrun simctl list devices | sed -n "s/^ *$1 (\([0-9A-F-]*\)).*/\1/p" | head -1; }
P=$(id x86wcpair-phone); [ -n "$P" ] || P=$(xcrun simctl create x86wcpair-phone "iPhone 17 Pro" com.apple.CoreSimulator.SimRuntime.iOS-27-2)
W=$(id x86wcpair-watch); [ -n "$W" ] || W=$(xcrun simctl create x86wcpair-watch "Apple Watch Series 11 (46mm)" com.apple.CoreSimulator.SimRuntime.watchOS-27-2)
xcrun simctl list pairs | grep -q "$W" || xcrun simctl pair "$W" "$P" > /dev/null
xcrun simctl boot "$P" 2>/dev/null || true; xcrun simctl boot "$W" 2>/dev/null || true
xcrun simctl bootstatus "$P" > /dev/null; xcrun simctl bootstatus "$W" > /dev/null
xcrun simctl install "$P" /tmp/x86wcpair/x86wcpair.app
xcrun simctl install "$W" /tmp/x86wcpair/x86wcpair.app/Watch/x86wcpairWatch.app
xcrun simctl terminate "$P" com.x86sim.test.x86wcpair 2>/dev/null || true
xcrun simctl terminate "$W" com.x86sim.test.x86wcpair.watchkitapp 2>/dev/null || true
f=$(xcrun simctl get_app_container "$P" com.x86sim.test.x86wcpair data)/Documents/x86test-results.txt; rm -f "$f"
xcrun simctl launch "$P" com.x86sim.test.x86wcpair > /dev/null; sleep 8
xcrun simctl launch "$W" com.x86sim.test.x86wcpair.watchkitapp > /dev/null
for i in $(seq 1 90); do grep -qs " done " "$f" && break; sleep 2; done
echo "== iPhone (Apple)"; grep -v " start " "$f"
echo "== watch (Apple)"; grep -v " start " "$(xcrun simctl get_app_container "$W" com.x86sim.test.x86wcpair.watchkitapp data)/Documents/x86test-results.txt"
MAC
	exit
fi
[ $# = 2 ] || { echo "usage: run.sh WATCH PHONE | run.sh --mac" >&2; exit 2; }
X=$X86SIM_ROOT/cli/x86sim
"$X" --phone "$2" install "$APP" > /dev/null
"$X" --phone "$1" install "$APP/Watch/x86wcpairWatch.app" > /dev/null
"$X" terminate "$2" $B > /dev/null 2>&1 || true; "$X" terminate "$1" $B.watchkitapp > /dev/null 2>&1 || true
f=$("$X" get_app_container "$2" $B data)/Documents/x86test-results.txt; rm -f "$f"
"$X" launch "$2" $B > /dev/null; sleep 10
"$X" launch "$1" $B.watchkitapp > /dev/null
for i in $(seq 1 90); do grep -qs " done " "$f" && break; sleep 2; done
echo "== iPhone"; grep -v " start " "$f"
echo "== watch"; grep -v " start " "$("$X" get_app_container "$1" $B.watchkitapp data)/Documents/x86test-results.txt"
