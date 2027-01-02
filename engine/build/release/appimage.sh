#!/bin/sh
# x86Sim release: assemble the AppDir from build/release/build.sh's outputs and the checkout, then pack the AppImage.
#   OUT        build.sh's output dir (default build/release/out); the AppDir and the AppImage land there
#   VERSION    release version (default: git describe of the checkout, e.g. v0.1.0-pre1-3-gabc1234)
#   UPDATE_INFO  AppImage update information (default: GitHub releases of ios-linux/darwinkit, zsync); "none" for none
#   ZSTD_LEVEL squashfs zstd level (default 19, as releases; CI's non-release builds pack faster at a lower one)
# Nothing from Apple goes in: the payload is `git ls-files` of our own dirs (the committed simulator-side binaries are
# ours, built from host/ sources) plus build outputs; check_no_apple below refuses a tree with Apple runtime/SDK files.
# Third-party tools are downloaded pinned (sha256 checked): ipsw (MIT), 7-Zip's 7zz (LGPL-2.1 + unRAR),
# and WebKit's Web Inspector frontend (BSD-2 + MIT, from a pinned WebKitGTK package: build/webinspector.sh).
set -e
X=$(cd "$(dirname "$0")/../.." && pwd)
OUT=$(cd "${OUT:-$X/build/release/out}" && pwd)
VERSION=${VERSION:-$(git -C "$X" describe --tags --always --dirty 2>/dev/null || echo 0.0.0-dev)}
VERSION=${VERSION#v}
UPDATE_INFO=${UPDATE_INFO:-gh-releases-zsync|ios-linux|darwinkit|latest|darwinkit-*-x86_64.AppImage.zsync}
# APPIMAGE_PREFIX  file name prefix (darwinkit: the unified engine; x86sim for a standalone build)
APPIMAGE_PREFIX=${APPIMAGE_PREFIX:-darwinkit}
# XTOOL_APPDIR  an unpacked xtool AppDir (engine/xtool, built by the engine workflow) packed at usr/share/x86sim/xtool
#               and run by `AppRun xtool`: one AppImage carries both, xtool's private libraries stay off LD_LIBRARY_PATH
XTOOL_APPDIR=${XTOOL_APPDIR:-}
XTOOL_VERSION=${XTOOL_VERSION:-}
ZSTD_LEVEL=${ZSTD_LEVEL:-19}
APPIMAGE_DIET=${APPIMAGE_DIET:-1}
APPIMAGE_KEEP_DIAG=${APPIMAGE_KEEP_DIAG:-0}
SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH:-$(git -C "$X" log -1 --format=%ct 2>/dev/null || echo 1704067200)}
export SOURCE_DATE_EPOCH
DL=$OUT/downloads
A=$OUT/AppDir
S=$A/usr/share/x86sim
P=$S/payload
DEST=$OUT/destdir/opt/x86sim/darling
mkdir -p "$DL"

IPSW_VER=3.1.763
IPSW_SHA=${IPSW_SHA:-9276aae126aecb53bbcb30c66c893dde2f796e39e1a8d2ad4aee22b9ef8acea2}
SZ_VER=2604
SZ_SHA=${SZ_SHA:-fc0327ba27e89bd086cf426dff17d77de582953cdbbc10a6576540a06853ffcd}
RCS_VER=0.29.0
RCS_SHA=${RCS_SHA:-dbe85cedd8ee4217b64e9a0e4c2aef92ab8bcaaa41f20bde99781ff02e600002}

fetch() {  # <url> <file> [sha256]: cached in downloads/, checked when a hash is given, the hash printed otherwise
	if [ ! -s "$DL/$2" ]; then curl -fsSL --retry 3 --retry-all-errors -o "$DL/$2.part" "$1" && mv "$DL/$2.part" "$DL/$2"; fi
	h=$(sha256sum "$DL/$2" | cut -d' ' -f1)
	if [ -n "$3" ] && [ "$3" != "$h" ]; then echo "appimage: $2: sha256 $h, expected $3" >&2; exit 1; fi
	echo "  $2 sha256 $h"
}

[ -x "$DEST/bin/darling" ] || { echo "appimage: no Darling in $OUT/destdir (run build/release/build.sh)" >&2; exit 1; }
rm -rf "$A"
mkdir -p "$P" "$S/bin"

echo "== payload (version $VERSION)"
# our files, as committed (no gitignored Apple data can come along)
git -C "$X" ls-files -z -- cli host linux tools/debug tools/dev tests/arm64 docs/RELEASE.md README.md LICENSE* \
	| (cd "$X" && xargs -0 cp -P --parents -t "$P" 2>/dev/null) || true
[ -f "$X/host/metalhostd/arm64/libvkmtl.dylib" ] && cp -P "$X/host/metalhostd/arm64/libvkmtl.dylib" "$P/host/metalhostd/arm64/libvkmtl.dylib"
rm -rf "$P/linux/mtlvk/src"
# build outputs at the paths the scripts and the launcher expect (repo-relative)
mkdir -p "$P/linux/mtlvk/target/release" "$P/tools/launcher/target/release"
cp "$OUT/cargo-mtlvk/release/mtlvk" "$P/linux/mtlvk/target/release/"
cp "$OUT/cargo-launcher/release/x86sim" "$P/tools/launcher/target/release/"
strip --strip-debug "$P/linux/mtlvk/target/release/mtlvk" "$P/tools/launcher/target/release/"*
# lavapipe for a device's GPU setting "cpu", beside mtlvk (gpus.rs finds it at <mtlvk's dir>/../lavapipe): there on every
# computer, with or without a GPU or a Vulkan driver
# (build.sh builds it; CI may restore it from its cache, on a runner without Mesa's build tools)
[ -f "$OUT/lavapipe/libvulkan_lvp.so" ] || LAVAPIPE_DL=$OUT/lavapipe-build "$X/build/lavapipe.sh" "$OUT/lavapipe"
cp -a "$OUT/lavapipe" "$P/linux/mtlvk/target/lavapipe"
echo "$VERSION" > "$S/VERSION"

echo "== Darling (installed by the setup wizard into /opt/x86sim)"
cp -a "$DEST" "$S/darling"
# Strip debug sections across all Linux ELF binaries/shared libraries in Darling (using --strip-debug so
# libarm64jit.so keeps its .symtab for g_build / kCodegenVersion read by core/src/key.rs).
find "$S/darling" -type f \( -perm /111 -o -name '*.so*' \) | while IFS= read -r elf; do
	[ -L "$elf" ] && continue
	[ "$(od -An -tx1 -N4 "$elf" 2>/dev/null | tr -d ' \n')" = "7f454c46" ] || continue
	strip --strip-debug "$elf" 2>/dev/null || true
done
# content id: a new AppImage reinstalls Darling (one password prompt) only when Darling itself changed
DID=$(cd "$S/darling" && find . -type f -o -type l | LC_ALL=C sort | while read -r f; do
	if [ -L "$f" ]; then echo "$f -> $(readlink "$f")"; else echo "$f $(stat -c %a "$f") $(sha256sum < "$f" | cut -c1-16)"; fi
done | sha256sum | cut -c1-16)
echo "$DID" > "$S/DARLING_ID"
cp "$X/build/release/install-helper.sh" "$X/build/release/darling-userns.sh" "$X/build/release/darling-nonroot.sh" "$S/"
echo "  darling id $DID, $(du -sh "$S/darling" | cut -f1)"

echo "== tools"
fetch "https://github.com/blacktop/ipsw/releases/download/v$IPSW_VER/ipsw_${IPSW_VER}_linux_x86_64.tar.gz" ipsw.tar.gz "$IPSW_SHA"
mkdir -p "$OUT/tmp-ipsw" && tar xzf "$DL/ipsw.tar.gz" -C "$OUT/tmp-ipsw" && cp "$(find "$OUT/tmp-ipsw" -name ipsw -type f | head -1)" "$S/bin/ipsw"
cp "$(find "$OUT/tmp-ipsw" -iname 'LICENSE*' | head -1)" "$S/bin/LICENSE.ipsw" 2>/dev/null || true
rm -rf "$OUT/tmp-ipsw"
fetch "https://www.7-zip.org/a/7z$SZ_VER-linux-x64.tar.xz" 7z.tar.xz "$SZ_SHA"
mkdir -p "$OUT/tmp-7z" && tar xJf "$DL/7z.tar.xz" -C "$OUT/tmp-7z" && cp "$OUT/tmp-7z/7zz" "$S/bin/7zz" && cp "$OUT/tmp-7z/License.txt" "$S/bin/LICENSE.7zip"
rm -rf "$OUT/tmp-7z"
# rcodesign: ad-hoc re-signing of device builds converted for the simulator (x86sim install X.ipa, core/src/devapp.rs)
fetch "https://github.com/indygreg/apple-platform-rs/releases/download/apple-codesign%2F$RCS_VER/apple-codesign-$RCS_VER-x86_64-unknown-linux-musl.tar.gz" rcodesign.tar.gz "$RCS_SHA"
mkdir -p "$OUT/tmp-rcs" && tar xzf "$DL/rcodesign.tar.gz" -C "$OUT/tmp-rcs" && cp "$OUT/tmp-rcs"/apple-codesign-*/rcodesign "$S/bin/rcodesign" && cp "$OUT/tmp-rcs"/apple-codesign-*/COPYING "$S/bin/LICENSE.rcodesign"
rm -rf "$OUT/tmp-rcs"
# x86sim runtime fetch runs `7z`
ln -s 7zz "$S/bin/7z"
# x86sim inspect's frontend (share/inspect.rs), so the AppImage needs no WebKitGTK; AppRun copies it next to the payload
WEBINSPECTOR_DL=$DL "$X/build/webinspector.sh" "$OUT/webinspector"
cp -a "$OUT/webinspector" "$S/webinspector"

if [ -n "$XTOOL_APPDIR" ]; then
	echo "== xtool (engine/xtool)"
	[ -x "$XTOOL_APPDIR/usr/bin/xtool" ] || { echo "appimage: no usr/bin/xtool in $XTOOL_APPDIR" >&2; exit 1; }
	mkdir -p "$S/xtool"
	cp -a "$XTOOL_APPDIR/usr" "$S/xtool/"
	[ -z "$XTOOL_VERSION" ] || echo "$XTOOL_VERSION" > "$S/xtool/VERSION"
	# x86sim dev / account find xtool on PATH: AppRun puts <app>/bin (a copy of bin/) first and exports DARWINKIT_APPRUN
	cat > "$S/bin/xtool" <<'SHIM'
#!/bin/sh
# darwinkit: the xtool packed in this AppImage (AppRun exports DARWINKIT_APPRUN while the AppImage is mounted)
[ -n "${DARWINKIT_APPRUN:-}" ] && [ -x "$DARWINKIT_APPRUN" ] || { echo "xtool: run through the darwinkit AppImage" >&2; exit 127; }
exec "$DARWINKIT_APPRUN" xtool "$@"
SHIM
	chmod 755 "$S/bin/xtool"
	if [ -x "$S/xtool/usr/bin/actool" ]; then
		cat > "$S/bin/actool" <<'SHIM'
#!/bin/sh
# darwinkit: pre-compiled Linux actool packed in this AppImage (shares xtool's private Swift RUNPATH)
[ -n "${DARWINKIT_APPRUN:-}" ] && [ -x "$DARWINKIT_APPRUN" ] || { echo "actool: run through the darwinkit AppImage" >&2; exit 127; }
exec "$DARWINKIT_APPRUN" actool "$@"
SHIM
		chmod 755 "$S/bin/actool"
	fi
	echo "  xtool $(du -sh "$S/xtool" | cut -f1)"
fi

echo "== licenses"
mkdir -p "$S/licenses"
# a submodule's license comes from its checkout, or (CI, where a component restored from its cache leaves its submodules
# unchecked-out) from what build/release/ci.sh collect kept in $OUT/parts/<component>/licenses; a missing one is an error
lic() {  # <licenses/ name> <checkout path> <component>
	if [ -f "$2" ]; then cp "$2" "$S/licenses/$1"
	elif [ -f "$OUT/parts/$3/licenses/$1" ]; then cp "$OUT/parts/$3/licenses/$1" "$S/licenses/$1"
	else echo "appimage: no $2 (check out the submodule)" >&2; exit 1; fi
}
lic darling-LICENSE "$X/external/darling/LICENSE" darling
lic dynarmic-LICENSE "$X/external/dynarmic/LICENSE.txt" arm64jit
if [ -f "$X/external/metal2vulkan/LICENSE" ]; then
	for f in "$X"/external/metal2vulkan/LICENSE*; do cp "$f" "$S/licenses/metal2vulkan-$(basename "$f")"; done
else lic metal2vulkan-LICENSE "$X/external/metal2vulkan/LICENSE" mtlvk; cp "$OUT"/parts/mtlvk/licenses/metal2vulkan-* "$S/licenses/"; fi
cp "$X/linux/arm64jit/third_party/astcenc/LICENSE.txt" "$S/licenses/astcenc-LICENSE" 2>/dev/null || true
cp "$X/linux/arm64jit/third_party/lzfse/LICENSE" "$S/licenses/lzfse-LICENSE" 2>/dev/null || true
cp "$X/LICENSE" "$S/licenses/x86sim-LICENSE"
cp "$X/tools/dev/LICENSE" "$S/licenses/omarchy-apple-dev-LICENSE"
cp "$S/webinspector/LICENSE" "$S/licenses/webinspector-LICENSE"
cp "$P/linux/mtlvk/target/lavapipe/LICENSE" "$S/licenses/lavapipe-LICENSE"
[ ! -d "$S/xtool" ] || cp "$X/xtool/LICENSE.md" "$S/licenses/xtool-LICENSE.md"
cp "$X/NOTICE" "$S/NOTICE"

echo "== Apple content check"
# no Apple runtime / SDK / host data: none of their marker paths, no dyld shared cache
bad=$(find "$A" \( -name 'dyld_sim_shared_cache_*' -o -name '*.simruntime' -o -name 'iPhoneSimulator.sdk' -o -name 'MacOSX.sdk' \
	-o -name 'GeoServicesData' -o -name 'RuntimeRoot' -o -path '*/CoreSimulator/Profiles/*' \) -print | head -5)
[ -z "$bad" ] || { echo "appimage: refusing, Apple content found:"; echo "$bad"; exit 1; } >&2

echo "== AppDir"
cp "$X/build/release/AppRun" "$A/AppRun"
chmod +x "$A/AppRun"
cp "$X/build/release/x86sim.desktop" "$A/x86sim.desktop"
cp "$X/build/release/x86sim.png" "$A/x86sim.png"
mkdir -p "$A/usr/share/icons/hicolor/256x256/apps" "$A/usr/share/applications"
cp "$X/build/release/x86sim.png" "$A/usr/share/icons/hicolor/256x256/apps/"
cp "$X/build/release/x86sim.desktop" "$A/usr/share/applications/"
ln -s x86sim.png "$A/.DirIcon"

# Wave P (E18) AppImage diet: drop opt-in diagnostic shims, Python caches, static archives,
# and debug sections on bundled ELF helpers (preserving .symtab/.dynsym on libarm64jit.so).
if [ "$APPIMAGE_DIET" = "1" ]; then
	echo "== AppImage diet"
	if [ "$APPIMAGE_KEEP_DIAG" != "1" ]; then
		rm -rf "$P/host/simshim/diag/arm64"
	fi
	find "$A" -type d \( -name '__pycache__' -o -name '*.dSYM' \) -exec rm -rf {} + 2>/dev/null || true
	find "$A" -type f \( -name '*.pyc' -o -name '*.pyo' -o -name '.DS_Store' -o -name '*.a' \) -delete 2>/dev/null || true
	if command -v strip >/dev/null 2>&1; then
		for elf_dir in "$S/bin" "$S/xtool/usr/bin" "$S/xtool/usr/lib" "$P/linux/mtlvk/target/lavapipe"; do
			[ -d "$elf_dir" ] || continue
			find "$elf_dir" -type f \( -perm /111 -o -name '*.so*' \) | while IFS= read -r elf; do
				[ -L "$elf" ] && continue
				[ "$(od -An -tx1 -N4 "$elf" 2>/dev/null | tr -d ' \n')" = "7f454c46" ] || continue
				strip --strip-debug "$elf" 2>/dev/null || true
			done
		done
	fi
fi

# Wave P (E18) SOURCE_DATE_EPOCH determinism & .zsync delta-friendly SquashFS layout:
#   1. Normalize all file/symlink timestamps to SOURCE_DATE_EPOCH (do NOT combine SOURCE_DATE_EPOCH
#      with explicit -mkfs-time/-all-time because modern mksquashfs rejects both simultaneously).
#   2. Pass -no-fragments, -no-xattrs, and -b 131072 so small scripts/configs aren't interleaved into
#      shared fragments with frequently-recompiled binaries.
#   3. Directory-level deterministic -sort puts stable heavy trees (darling, lavapipe, webinspector,
#      xtool, tools) first at stable offsets and fast-changing binaries (x86sim, mtlvk, VERSION) at
#      the tail, keeping .zsync deltas compact (~20-60 MB across binary releases, <10 MB on script bumps).
find "$A" -exec touch -h -d "@$SOURCE_DATE_EPOCH" {} + 2>/dev/null || true
SORT_FILE="$OUT/squashfs.sort"
: > "$SORT_FILE"
for entry in \
	"usr/share/x86sim/licenses:-100" \
	"usr/share/x86sim/NOTICE:-100" \
	"usr/share/x86sim/webinspector:-100" \
	"usr/share/x86sim/darling:-80" \
	"usr/share/x86sim/payload/linux/mtlvk/target/lavapipe:-60" \
	"usr/share/x86sim/bin:-40" \
	"usr/share/x86sim/xtool:-20" \
	"usr/share/x86sim/payload/host:0" \
	"usr/share/x86sim/payload/cli:20" \
	"usr/share/x86sim/payload/tools/dev:20" \
	"usr/share/x86sim/payload/linux/mtlvk/target/release:60" \
	"usr/share/x86sim/payload/tools/launcher/target/release:80" \
	"usr/share/x86sim/VERSION:100" \
	"usr/share/x86sim/DARLING_ID:100" \
	"AppRun:100"; do
	rel=${entry%:*}
	prio=${entry##*:}
	if [ -e "$A/$rel" ]; then
		printf '%s %s\n' "$rel" "$prio" >> "$SORT_FILE"
	fi
done

echo "== pack (SOURCE_DATE_EPOCH=$SOURCE_DATE_EPOCH, -no-fragments, deterministic -sort)"
# appimagetool 1.9.1, pinned by hash (APPIMAGETOOL_URL / APPIMAGETOOL_SHA override both together)
fetch "${APPIMAGETOOL_URL:-https://github.com/AppImage/appimagetool/releases/download/1.9.1/appimagetool-x86_64.AppImage}" \
	appimagetool-1.9.1.AppImage "${APPIMAGETOOL_SHA:-ed4ce84f0d9caff66f50bcca6ff6f35aae54ce8135408b3fa33abfc3cb384eb0}"
cp "$DL/appimagetool-1.9.1.AppImage" "$DL/appimagetool.AppImage"
chmod +x "$DL/appimagetool.AppImage"
NAME=$APPIMAGE_PREFIX-$VERSION-x86_64.AppImage
rm -f "$OUT/$NAME" "$OUT/$NAME.zsync"
set -- --comp zstd \
	--mksquashfs-opt -b --mksquashfs-opt 131072 \
	--mksquashfs-opt -no-fragments \
	--mksquashfs-opt -no-xattrs \
	--mksquashfs-opt -Xcompression-level --mksquashfs-opt "$ZSTD_LEVEL" \
	--mksquashfs-opt -sort --mksquashfs-opt "$SORT_FILE" \
	--no-appstream
[ "$UPDATE_INFO" = none ] || set -- "$@" -u "$UPDATE_INFO"
# Unset SOURCE_DATE_EPOCH only for appimagetool itself: appimagetool internally passes `-mkfs-time 0`
# to mksquashfs, and modern squashfs-tools aborts if both SOURCE_DATE_EPOCH and -mkfs-time are set.
# Every file/symlink in $A was already normalized to @$SOURCE_DATE_EPOCH above for deterministic builds.
(cd "$OUT" && env -u SOURCE_DATE_EPOCH ARCH=x86_64 APPIMAGE_EXTRACT_AND_RUN=1 "$DL/appimagetool.AppImage" "$@" "$A" "$OUT/$NAME") > "$OUT/appimagetool.log" 2>&1 \
	|| { tail -30 "$OUT/appimagetool.log"; exit 1; }
(cd "$OUT" && sha256sum "$NAME" $( [ -f "$NAME.zsync" ] && echo "$NAME.zsync") > SHA256SUMS)
echo "$OUT/$NAME ($(du -h "$OUT/$NAME" | cut -f1))"
