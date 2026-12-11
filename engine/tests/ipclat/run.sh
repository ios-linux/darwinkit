#!/bin/bash
# tests/ipclat/run.sh PHONE [OUT]: IPC round-trip latency in a running x86Sim phone (ipclat.m); ref-mac.sh runs the
# same probe in Apple's simulator. Loads the probe's launchd job, runs every mode, unloads it.
# Env: LOAD=N busy loops on the host meanwhile (0: idle), ONLY="mode ..." picks modes, QUICK=1 fewer samples,
# IPCLAT_RAW=1 every sample, IPCLAT_SYS="configd ..." only those sys series. Output: OUT (default $X86SIM_SCRATCH/ipclat/<phone>-load<N>.txt), one line per series.
set -uo pipefail
S=$(cd "$(dirname "$0")" && pwd); X=${X86SIM_ROOT:-$(cd "$S/../.." && pwd)}; export X86SIM_ROOT=$X
. "$X/cli/lib/config.sh"; SCR=$X86SIM_SCRATCH
P=${1:?usage: run.sh PHONE [OUT]}; L=${LOAD:-0}
OUT=${2:-$SCR/ipclat/$P-load$L.txt}; mkdir -p "$(dirname "$OUT")"
B=$SCR/ipclat/bin; "$S/build.sh" "$B" >/dev/null || exit 1
dev=$X/var/device-a64-$P
rt=$(sed -n 's/^SIMULATOR_RUNTIME_BUILD_VERSION=//p' "$dev/sim.env" 2>/dev/null | head -1)
LC=$(ls "$X"/runtimes/*-"${rt:-none}"-arm64/RuntimeRoot/bin/launchctl 2>/dev/null | head -1)
[ -x "$LC" ] || LC=$(ls "$X"/runtimes/ios-*/RuntimeRoot/bin/launchctl | tail -1)
sp() { timeout $(( ${1} + 15 )) "$X/cli/x86sim" spawn "$P" --timeout "$1" ${IPCLAT_RAW:+--env IPCLAT_RAW=1} ${IPCLAT_SYS:+--env "IPCLAT_SYS=$IPCLAT_SYS"} "${@:2}" 2>&1 | grep -v '^arm64host'; }
# launchd_sim puts its runtime root before a job's program path: climb out of it to the host's root
UP=$(printf '../%.0s' $(seq 17))
sed "s#IPCLAT_PATH#/${UP}Volumes/SystemRoot$B/ipclat.sim#" "$S/ipclat.plist" > "$B/ipclat.plist"
pids=(); for i in $(seq "$L"); do (exec nice -n 0 sh -c 'while :; do :; done') & pids+=($!); done
trap '[ ${#pids[@]} -gt 0 ] && kill "${pids[@]}" 2>/dev/null' EXIT
sp 20 "$LC" unload "/Volumes/SystemRoot$B/ipclat.plist" >/dev/null
sp 20 "$LC" load "/Volumes/SystemRoot$B/ipclat.plist"
. "$S/modes.sh"
{ echo "# x86Sim $P load=$L host_load=$(cut -d' ' -f1 /proc/loadavg) nproc=$(nproc) $(date -Is)"
  for m in "${IPCLAT_MODES[@]}"; do set -- $m; sp "$4" "$B/ipclat.sim" "$1" "$2" "$3"; done
} | tee "$OUT"
sp 20 "$LC" unload "/Volumes/SystemRoot$B/ipclat.plist" >/dev/null
