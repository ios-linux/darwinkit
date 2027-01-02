#!/bin/sh
# x86Sim release build: everything the AppImage carries, built from source, nothing from Apple.
#   OUT (default build/release/out): all outputs; the source tree is only read (works on a read-only checkout)
#   Darling is configured with the fixed install prefix /opt/x86sim/darling (its binaries carry that path: darling
#   execs $PREFIX/bin/darlingserver, darlingserver overlays $PREFIX/libexec/darling) and installed with DESTDIR into
#   $OUT/destdir. The setup wizard's privileged step copies it to /opt/x86sim/darling-<version> (root-owned, bin/darling
#   setuid) and points the /opt/x86sim/darling symlink at it.
#   JOBS (default nproc), STEPS (default "darling arm64jit arm64host mtlvk launcher lavapipe")
set -e
X=$(cd "$(dirname "$0")/../.." && pwd)
OUT=$(mkdir -p "${OUT:-$X/build/release/out}" && cd "${OUT:-$X/build/release/out}" && pwd)
JOBS=${JOBS:-$(nproc)}
STEPS=${STEPS:-darling arm64jit arm64host mtlvk launcher lavapipe}
PREFIX=/opt/x86sim/darling
DB=$OUT/dbuild
DEST=$OUT/destdir
L=$DEST$PREFIX/libexec/darling/usr/libexec/darling
# Reproducible Darling: Darling's ld64 writes each object file's mtime into the N_OSO debug stabs of every Mach-O it
# links unless ZERO_AR_DATE is set, so each build of the same source gave a different DARLING_ID (appimage.sh) and every
# release made system-mode users reinstall Darling (a password prompt) though Darling had not changed
export ZERO_AR_DATE=1
# and __DATE__ / __TIME__ (CoreFoundation's version string, nano, vim, perl, Python): clang takes them from
# SOURCE_DATE_EPOCH, here Darling's commit time
[ -n "${SOURCE_DATE_EPOCH:-}" ] || SOURCE_DATE_EPOCH=$(git -C "$X/external/darling" log -1 --format=%ct 2>/dev/null) || true
[ -z "${SOURCE_DATE_EPOCH:-}" ] || export SOURCE_DATE_EPOCH
t0=$(date +%s)
step() { echo "== $1 ($(( $(date +%s) - t0 )) s)"; }
for s in $STEPS; do case $s in
darling)
	step "darling: configure"
	set --   # Darling as x86Sim uses it: build/darling-options.sh
	while IFS= read -r o; do set -- "$@" "$o"; done <<-EOF
	$("$X/build/darling-options.sh" --args)
	EOF
	[ -f "$DB/build.ninja" ] || cmake -S "$X/external/darling" -B "$DB" -G Ninja \
		-DCMAKE_BUILD_TYPE=RelWithDebInfo -DCMAKE_C_COMPILER=clang -DCMAKE_CXX_COMPILER=clang++ \
		-DCMAKE_INSTALL_PREFIX="$PREFIX" -DTARGET_i386=OFF -DENABLE_METAL=OFF \
		-DCMAKE_C_FLAGS=-fno-objc-constant-literals -DCMAKE_CXX_FLAGS=-fno-objc-constant-literals \
		${CCACHE:+-DCMAKE_C_COMPILER_LAUNCHER=ccache -DCMAKE_CXX_COMPILER_LAUNCHER=ccache} "$@" > "$OUT/dconfigure.log" 2>&1 \
		|| { tail -40 "$OUT/dconfigure.log"; exit 1; }
	# a build dir configured before with other options is switched over
	"$X/build/darling-options.sh" "$DB" >> "$OUT/dconfigure.log" 2>&1 || { tail -40 "$OUT/dconfigure.log"; exit 1; }
	step "darling: build"
	ninja -C "$DB" -j"$JOBS" > "$OUT/dbuild.log" 2>&1 || { grep -E 'FAILED|error:' "$OUT/dbuild.log" | head -30; tail -20 "$OUT/dbuild.log"; exit 1; }
	step "darling: install (DESTDIR)"
	rm -rf "$DEST"
	DESTDIR=$DEST ninja -C "$DB" install > "$OUT/dinstall.log" 2>&1 || { tail -30 "$OUT/dinstall.log"; exit 1; }
	# as tools/debug/dinstall.sh
	mkdir -p "$DEST$PREFIX/libexec/darling/private/var/tmp" && chmod 1777 "$DEST$PREFIX/libexec/darling/private/var/tmp"
	# /private/var/log (syslogd, aslmanager): only cups installed it, and cups is not built (build/darling-options.sh)
	mkdir -p "$DEST$PREFIX/libexec/darling/private/var/log"
	python3 -I "$X/tools/debug/set_macho_platform.py" "$DEST$PREFIX/libexec/darling/usr/lib/darling/libkqueue_sim.dylib" >/dev/null
	;;
arm64jit)
	step "arm64jit"
	B=$OUT/build-arm64jit
	[ -f "$B/build.ninja" ] || cmake -S "$X/linux/arm64jit" -B "$B" -G Ninja -DCMAKE_BUILD_TYPE=Release \
		-DCMAKE_C_COMPILER=clang -DCMAKE_CXX_COMPILER=clang++ \
		${CCACHE:+-DCMAKE_C_COMPILER_LAUNCHER=ccache -DCMAKE_CXX_COMPILER_LAUNCHER=ccache} > "$OUT/arm64jit-cmake.log" 2>&1
	JIT_TARGETS="arm64jit a64hugecopy a64-aot-elf"
	if [ "$(uname -m)" = "x86_64" ]; then JIT_TARGETS="$JIT_TARGETS astcenc_avx2"; fi
	ninja -C "$B" -j"$JOBS" $JIT_TARGETS > "$OUT/arm64jit.log" 2>&1 || { grep -E 'FAILED|error:' "$OUT/arm64jit.log" | head; exit 1; }
	mkdir -p "$L" && cp "$B/libarm64jit.so" "$B/a64hugecopy" "$B/a64-aot-elf" "$L/"
	if [ -f "$B/libastcenc_avx2.so" ]; then cp "$B/libastcenc_avx2.so" "$L/"; fi
	;;
arm64host)
	step "arm64host"
	# Darling's in-tree SDK links its usr/lib dylibs into external/darling/build; on a fresh checkout point that at $DB
	[ -e "$X/external/darling/build" ] || ln -s "$DB" "$X/external/darling/build"
	mkdir -p "$L" && ARM64HOST_OUT=$L/arm64host "$X/host/arm64host/build.sh" "$DB"
	;;
mtlvk)
	step "mtlvk"
	(cd "$X/linux/mtlvk" && CARGO_TARGET_DIR=$OUT/cargo-mtlvk cargo build --release --locked -q)
	;;
launcher)
	step "launcher"
	(cd "$X/tools/launcher" && CARGO_TARGET_DIR=$OUT/cargo-launcher cargo build --release --locked -q)
	;;
lavapipe)
	# Mesa's CPU Vulkan driver for the GPU setting "cpu" (build/lavapipe.sh; skipped when $OUT/lavapipe is this version)
	step "lavapipe"
	LAVAPIPE_DL=$OUT/lavapipe-build "$X/build/lavapipe.sh" "$OUT/lavapipe" > "$OUT/lavapipe.log" 2>&1 || { tail -30 "$OUT/lavapipe.log"; exit 1; }
	;;
*) echo "unknown step $s"; exit 1 ;;
esac; done
step done
