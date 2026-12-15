#!/bin/bash

set -e
shopt -s nullglob

cd "$(dirname "$0")"

if ! command -v fusermount &>/dev/null; then
    # Docker doesn't support FUSE
    export APPIMAGE_EXTRACT_AND_RUN=1
fi

rm -rf staging/tmp
mkdir -p staging/tmp staging/linuxdeploy

swift build --package-path .. -c release --product xtool
bin="$(swift build --package-path .. -c release --show-bin-path)"
strip "${bin}/xtool"

extra_execs=()
if [[ -f /actool-src/Package.swift ]]; then
    echo "[info] Building bundled Linux actool..."
    # Copy from :ro bind mount into writable staging so SwiftPM never hits EROFS writing Package.resolved.
    rm -rf staging/tmp/actool-src
    cp -a /actool-src staging/tmp/actool-src
    swift build --package-path staging/tmp/actool-src -c release --scratch-path /xtool/.build/actool-scratch --product actool
    actool_bin="$(swift build --package-path staging/tmp/actool-src -c release --scratch-path /xtool/.build/actool-scratch --show-bin-path)/actool"
    strip "${actool_bin}"
    extra_execs+=(-e "${actool_bin}")
fi

# linuxdeploy, a tagged release pinned by SHA-256 (not the moving "continuous" tag)
linuxdeploy_tag="1-alpha-20251107-1"
curr_arch="$(uname -m)"
case "$curr_arch" in
    x86_64) linuxdeploy_sha="c20cd71e3a4e3b80c3483cef793cda3f4e990aca14014d23c544ca3ce1270b4d" ;;
    aarch64) linuxdeploy_sha="620095110d693282b8ebeb244a95b5e911cf8f65f76c88b4b47d16ae6346fcff" ;;
    *) echo "[error] no linuxdeploy pin for $curr_arch" >&2; exit 1 ;;
esac

if [[ ! -f staging/linuxdeploy/tag ]] || [[ "$(cat staging/linuxdeploy/tag)" != "$linuxdeploy_tag" ]] \
    || ! echo "$linuxdeploy_sha  staging/linuxdeploy/linuxdeploy.AppImage" | sha256sum --check --status -; then
    echo "[info] Downloading linuxdeploy $linuxdeploy_tag"
    rm -f staging/linuxdeploy/linuxdeploy.AppImage staging/linuxdeploy/git.json
    curl -fsSL --retry 3 "https://github.com/linuxdeploy/linuxdeploy/releases/download/${linuxdeploy_tag}/linuxdeploy-${curr_arch}.AppImage" \
        -o staging/linuxdeploy/linuxdeploy.AppImage.part
    echo "$linuxdeploy_sha  staging/linuxdeploy/linuxdeploy.AppImage.part" | sha256sum --check --quiet -
    mv staging/linuxdeploy/linuxdeploy.AppImage.part staging/linuxdeploy/linuxdeploy.AppImage
    chmod +x staging/linuxdeploy/linuxdeploy.AppImage
    echo "$linuxdeploy_tag" > staging/linuxdeploy/tag
fi

mkdir -p staging/tmp/AppDir/usr/bin
find "${bin}"/ -name '*.resources' -or -name '*.bundle' -print0 | xargs -0 -I {} cp -a {} "${PWD}/staging/tmp/AppDir/usr/bin/"

export LINUXDEPLOY_OUTPUT_VERSION="${XTOOL_VERSION:-unversioned}"
export LDAI_OUTPUT="staging/tmp/xtool-${curr_arch}.AppImage"
export LDAI_UPDATE_INFORMATION="gh-releases-zsync|xtool-org|xtool|latest|xtool-${curr_arch}.AppImage.zsync"
./staging/linuxdeploy/linuxdeploy.AppImage \
    --appdir staging/tmp/AppDir \
    --output appimage \
    -e "${bin}/xtool" \
    "${extra_execs[@]}" \
    -d xtool.desktop \
    -i xtool.png
mkdir -p packages
mv -f "staging/tmp/xtool-${curr_arch}.AppImage" "./xtool-${curr_arch}.AppImage.zsync" packages/

rm -rf staging/tmp

echo "[info] Success!"
