#!/bin/bash
# x86Sim: a start of a device that does not exist is refused (exit 2) and makes no folder, on every path: `x86sim start
# NAME`, the configured X86SIM_DEVICE, `x86sim aot --device DIR sim start`, `x86sim ctl boot` (A64_DEVICE) and
# mksimdevice. A boot of a wrong path used to leave a skeleton device (var/device-a64-device-a64). Offline: a temporary
# X86SIM_ROOT, nothing boots. Needs tools/launcher built (cargo build --release).
set -u
X=$(cd "$(dirname "$0")/../.." && pwd)
B=$X/tools/launcher/target/release
W=$(mktemp -d "${TMPDIR:-/tmp}/start-unknown.XXXXXX")
trap 'rm -rf "$W"' EXIT
mkdir -p "$W/var" "$W/cli/lib"
cp "$X/cli/lib/config.sh" "$W/cli/lib/"
export X86SIM_ROOT=$W X86SIM_LIMITS=0
D=$W/var/device-a64-nosuch
fail=0
t() {
	local what=$1; shift
	out=$("$@" 2>&1); rc=$?
	if [ $rc = 2 ] && grep -q "no device" <<<"$out" && [ ! -e "$D" ] && [ -z "$(ls "$W/var" | grep ^device-a64)" ]; then echo "ok   $what"; else echo "FAIL $what: exit $rc: $out; devices: $(ls "$W/var" | grep ^device-a64)"; fail=1; fi
}
t "x86sim start NAME" "$B/x86sim" start nosuch
t "x86sim restart NAME" "$B/x86sim" restart nosuch
t "x86sim start (X86SIM_DEVICE)" env X86SIM_DEVICE="$D" "$B/x86sim" start
t "x86sim aot sim start" "$B/x86sim" aot --device "$D" sim start
t "x86sim ctl boot" env A64_DEVICE="$D" A64_STATE="$W/run" A64_DPREFIX="$W/prefix" timeout 30 "$B/x86sim" ctl boot
t "x86sim ctl mksimdevice" "$B/x86sim" ctl mksimdevice "$D"
[ $fail = 0 ] && echo "all ok" || echo "FAILED"
exit $fail
