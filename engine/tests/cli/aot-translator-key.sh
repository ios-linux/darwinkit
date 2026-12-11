#!/bin/bash
# x86sim aot must not call an AOT image usable when the installed translator keys its cache another way (2026-12-01:
# main's libarm64jit predated the host CPU features in the key, so no phone process ever found the image, while
# `x86sim aot status` said "current"). Builds stand-in libarm64jit.so files with clang (only the symbols core key.rs
# reads), puts each in a private root's darling-prefix (X86SIM_ROOT) and checks `x86sim aot translator`'s line and
# exit code (the boot warns with the same mismatch text: core boot/, key.rs). Needs tools/launcher built (cargo build --release) and clang.
set -u
X=$(cd "$(dirname "$0")/../.." && pwd)
A=$X/tools/launcher/target/release/x86sim
[ -x "$A" ] || { echo "SKIP: $A not built"; exit 0; }
command -v clang > /dev/null || { echo "SKIP: no clang"; exit 0; }
W=$(mktemp -d "${XDG_CACHE_HOME:-$HOME/.cache}/x86sim-test.XXXXXX"); trap 'rm -rf "$W"' EXIT
fail=0
# lib NAME C-SOURCE: a root with that stand-in translator (and the checkout's jitcache.cpp: its codegen is the source's)
lib() {
	local r=$W/$1 d=$W/$1/darling-prefix/libexec/darling/usr/libexec/darling
	mkdir -p "$d" "$r/linux/arm64jit"
	printf 'constexpr u64 kCodegenVersion = 0x00000046ull;\n' > "$r/linux/arm64jit/jitcache.cpp"
	echo "$2" | clang -x c -shared -fPIC -o "$d/libarm64jit.so" - || { echo "FAIL: clang $1"; fail=1; }
}
GB='unsigned long long g_build __asm__("_ZN3a6412_GLOBAL__N_17g_buildE")'
HF='unsigned long long hf(void) __asm__("_ZN8Dynarmic3A643Jit12HostFeaturesEv"); unsigned long long hf(void) { return 0; }'
lib before "$GB = 0x43;"                                                           # before a663a2dd: no host features
lib between "$GB = 0x46; $HF"                                                      # a663a2dd .. the marker
lib marked "$GB = 0x46; const unsigned long long x86sim_a64_key_scheme = 2;"
lib newer "$GB = 0x47; const unsigned long long x86sim_a64_key_scheme = 3;"
# expect NAME RC PATTERN
expect() {
	local out rc
	out=$(X86SIM_ROOT=$W/$1 timeout 20 "$A" aot translator 2>&1); rc=$?
	if [ "$rc" = "$2" ] && grep -qE "$3" <<< "$out"; then echo "ok: $1: rc $rc, $out"; else echo "FAIL: $1: rc $rc (want $2), \"$out\" (want /$3/)"; fail=1; fi
}
expect before 2 '^translator mismatch: installed translator is older than the image .*linux/arm64jit/install.sh'
expect between 0 '^translator ok \(codegen 0x46, cache key kind 2\)$'
expect marked 0 '^translator ok \(codegen 0x46, cache key kind 2\)$'
expect newer 2 '^translator mismatch: installed translator is newer than x86sim-aot'
# an install older than the source: usable (rc 0), with a note
lib behind "$GB = 0x43; const unsigned long long x86sim_a64_key_scheme = 2;"
expect behind 0 'note: installed translator \(codegen 0x43\) is older than the source \(0x46\)'
# --json says the same
j=$(X86SIM_ROOT=$W/before timeout 20 "$A" aot translator --json 2>/dev/null)
if python3 -c 'import json,sys; d=json.loads(sys.argv[1]); assert d["usable"] is False and d["key_scheme"] == 1 and d["expected_key_scheme"] == 2 and d["codegen"] == 0x43' "$j"; then
	echo "ok: --json: usable false, key_scheme 1 of 2"
else
	echo "FAIL: --json: $j"; fail=1
fi
exit $fail
