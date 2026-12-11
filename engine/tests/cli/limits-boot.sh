#!/bin/bash
# x86Sim: the resource limits on the real boot path, without booting a device (docs/LIMITS.md).
#  1. x86sim ctl boot refuses a boot when X86SIM_MAX_DEVICES is reached (here: the devices running on this host + a claim),
#     exit 3 with the reason, before it touches the device or starts anything
#  2. with X86SIM_LIMITS_WAIT it waits, then boots once the slot frees (the claim's owner ends)
#  3. a device's own caps (launcher.json cpu_quota / mem_max) reach its systemd scope as the boot makes it (its caps
#     before the configuration: `x86sim ctl boot scope`): CPUQuotaPerSecUSec / MemoryMax on the scope, under x86sim.slice
# Usage: tests/cli/limits-boot.sh   (needs a systemd user manager for 3; scratch under ~/scratch, removed after)
set -u
X=$(cd "$(dirname "$0")/../.." && pwd)
W=$(mktemp -d "$HOME/scratch/limits-boot.XXXXXX")
H=; trap '[ -n "$H" ] && kill "$H" 2>/dev/null; rm -rf "$W"' EXIT
fail=0
ok() { echo "ok   $*"; }
bad() { echo "FAIL $*"; fail=1; }
export X86SIM_LIMITS_DIR=$W/state X86SIM_LIMITS_CONFIG=$W/none.env X86SIM_MIN_FREE_MEM=0 X86SIM_MAX_LOAD=0
dev() { mkdir -p "$W/var/device-a64-$1"; echo ios-27.2-24B8117-arm64 > "$W/var/device-a64-$1/runtime"; echo "$W/var/device-a64-$1"; }
A=$(dev a); B=$(dev b)

# 1. the slot after the running devices is taken by a's claim (held by a sleep): b is refused by the boot itself
n=$("$X/tools/launcher/target/release/x86sim" ctl limits status --json | python3 -c 'import json,sys; print(json.load(sys.stdin)["usage"]["devices"])')
export X86SIM_MAX_DEVICES=$((n + 1))
sleep 60 & H=$!
"$X/tools/launcher/target/release/x86sim" ctl limits gate "$A" --owner $H || bad "claiming the last slot for a"
t0=$(date +%s%N)
out=$(A64_GATE_ONLY=1 A64_DEVICE=$B A64_RUNTIME=/nonexistent A64_STATE=$W/run-b A64_DPREFIX=$W/prefix-b SECS=1 timeout 30 "$X/tools/launcher/target/release/x86sim" ctl boot 2>&1); rc=$?
dt=$(( ($(date +%s%N) - t0) / 1000000 ))
if [ $rc = 3 ] && grep -q "X86SIM_MAX_DEVICES" <<<"$out"; then ok "the boot refused b at $X86SIM_MAX_DEVICES devices (exit 3, ${dt} ms): $(tail -1 <<<"$out")"; else bad "boot: exit $rc: $out"; fi
[ ! -e "$W/run-b" ] && [ ! -e "$W/prefix-b" ] || bad "a refused boot made its state dir or prefix"

# 2. waiting: the claim's owner ends 2 s in; b's boot gets past the gate (A64_GATE_ONLY: and stops there)
(sleep 2; kill $H) &
out=$(A64_GATE_ONLY=1 A64_DEVICE=$B A64_RUNTIME=/nonexistent A64_STATE=$W/run-b A64_DPREFIX=$W/prefix-b X86SIM_LIMITS_WAIT=20 \
	SECS=1 timeout 40 "$X/tools/launcher/target/release/x86sim" ctl boot 2>&1); rc=$?; H=
if [ $rc = 0 ] && grep -q "waiting to boot" <<<"$out"; then ok "X86SIM_LIMITS_WAIT: waited, then let through"; else bad "wait: exit $rc: $out"; fi

# 3. a device's caps on its scope
if systemctl --user show-environment >/dev/null 2>&1; then
	echo '{"cpu_quota": "300%", "mem_max": "3G"}' > "$A/launcher.json"
	( unset X86SIM_MEM_MAX X86SIM_CPU_QUOTA; exec "$X/tools/launcher/target/release/x86sim" ctl boot scope --device "$A" sleep 5 ) &
	P=$!; sleep 1.5
	got=$(systemctl --user show "x86sim-$P.scope" -p CPUQuotaPerSecUSec -p MemoryMax -p Slice)
	wait $P
	if grep -qx "CPUQuotaPerSecUSec=3s" <<<"$got" && grep -qx "MemoryMax=3221225472" <<<"$got" && grep -qx "Slice=x86sim.slice" <<<"$got"; then
		ok "device caps on its scope: $(tr '\n' ' ' <<<"$got")"
	else bad "scope: $got"; fi
else
	echo "skip scope caps: no systemd user manager"
fi
[ $fail = 0 ] && echo "all ok" || echo "FAILED"
exit $fail
