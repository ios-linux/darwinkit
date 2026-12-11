#!/bin/bash
# tests/ipclat/ref-mac.sh [OUT]: run.sh's probe in Apple's simulator on the Mac ($X86SIM_MAC, over ssh): a new
# iPhone simulator (DEVTYPE, RUNTIME: newest iOS), booted and left to settle (SETTLE s), every mode, then the simulator
# is deleted. LOAD=N busy loops on the Mac meanwhile; ONLY, QUICK and IPCLAT_RAW as for run.sh.
set -uo pipefail
S=$(cd "$(dirname "$0")" && pwd); X=${X86SIM_ROOT:-$(cd "$S/../.." && pwd)}; export X86SIM_ROOT=$X
. "$X/cli/lib/config.sh"; SCR=$X86SIM_SCRATCH
MAC=${X86SIM_MAC:?set X86SIM_MAC (ssh host of a Mac with Xcode) in x86sim.env}
L=${LOAD:-0}; OUT=${1:-$SCR/ipclat/apple-load$L.txt}; mkdir -p "$(dirname "$OUT")"
B=$SCR/ipclat/bin; "$S/build.sh" "$B" >/dev/null || exit 1
. "$S/modes.sh"
R=/tmp/x86sim-ipclat-$$
ssh -o BatchMode=yes "$MAC" "mkdir -p $R" && scp -q "$B/ipclat.sim" "$MAC:$R/" || exit 1
# ssh joins its arguments into one command line: quote each for the remote shell
args=$(printf ' %q' "$R" "$L" "${DEVTYPE:-iPhone 18 Pro}" "${RUNTIME:-}" "${SETTLE:-60}" "${IPCLAT_RAW:-}" "${IPCLAT_MODES[@]}")
ssh -o BatchMode=yes "$MAC" "bash -s --$args" <<'REMOTE' | tee "$OUT"
R=$1 L=$2 DT=$3 RT=$4 SETTLE=$5 RAW=$6; shift 6
cd "$R" || exit 1
codesign -s - -f ipclat.sim 2>/dev/null
[ -n "$RT" ] || RT=$(xcrun simctl list runtimes -j | python3 -c "import json,sys; r=[x for x in json.load(sys.stdin)['runtimes'] if x['platform']=='iOS' and x['isAvailable']]; print(r[-1]['identifier'])")
U=$(xcrun simctl create "ipclat-ref-$$" "$DT" "$RT") || exit 1
trap 'xcrun simctl shutdown $U >/dev/null 2>&1; xcrun simctl delete $U; rm -rf "$R"; [ -n "${pids:-}" ] && kill $pids 2>/dev/null' EXIT
xcrun simctl boot "$U" && xcrun simctl bootstatus "$U" >/dev/null 2>&1
sleep "$SETTLE"
pids=; for i in $(seq "$L"); do (exec sh -c 'while :; do :; done') & pids="$pids $!"; done
# no launchd job here: launchd_sim puts its runtime root before a job's program path, and the cryptex mount it lives on
# refuses a climb out of it ("../"), so ondemand reports itself unavailable; the other modes spawn their own server
echo "# Apple $(sw_vers -productVersion) $DT $RT load=$L host_load=$(sysctl -n vm.loadavg | awk '{print $2}') ncpu=$(sysctl -n hw.ncpu) $(date +%FT%T)"
for m in "$@"; do
	set -- $m
	# no timeout(1) on the Mac: a watchdog per run
	[ -n "$RAW" ] && export SIMCTL_CHILD_IPCLAT_RAW=1
	xcrun simctl spawn "$U" "$R/ipclat.sim" "$1" "$2" "$3" & p=$!
	( sleep "$4"; kill $p 2>/dev/null && echo "$1: timed out after $4 s" ) & w=$!
	wait $p; kill $w 2>/dev/null
done
REMOTE
