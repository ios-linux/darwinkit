#!/usr/bin/env bash
set -euo pipefail

work=/mnt/qualification
trap 'sudo -n rm -rf --one-file-system -- "$work"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
evidence="$RUNNER_TEMP/apple-build-evidence"
exec > >(tee "$evidence/build.log") 2>&1
export HOME="$work/home"
export XDG_CONFIG_HOME="$HOME/.config"
export TMPDIR="$work/tmp"
export XDG_DATA_HOME="$HOME/.local/share"
export XDG_CACHE_HOME="$HOME/.cache"
mkdir -p "$HOME" "$work/tool" "$TMPDIR"
archive="$work/Xcode.xip"
printf 'commit=%s\nimage=%s\n' "$GITHUB_SHA" "${ImageVersion:-unknown}"
swift --version

row=$(awk -F '\t' -v tool=xtool '$1 == tool { print }' manifests/upstreams.tsv)
IFS=$'\t' read -r name repo research release release_commit filename digest _ <<< "$row"
test "$name" = xtool
asset="$work/$filename"
curl -fsSL --retry 2 --max-time 150 "https://github.com/$repo/releases/download/$release/$filename" -o "$asset"
printf '%s  %s\n' "$digest" "$asset" | sha256sum -c
offset=$(python3 scripts/provenance/appimage-offset.py "$asset")
unsquashfs -offset "$offset" -d "$work/tool" "$asset"
xtool="$work/tool/usr/bin/xtool"
export LD_LIBRARY_PATH="$work/tool/usr/lib"
"$xtool" --version
if [[ "${SDK_INPUT:-xip}" == registry ]]; then
  /usr/bin/time -v "$xtool" sdk install --slim "$work/Xcode.app"
else
  /usr/bin/time -v "$xtool" sdk install "$archive"
  rm -f "$archive"
fi
cd fixtures/xtool-probe
/usr/bin/time -v "$xtool" dev build --triple arm64-apple-ios-simulator
find . -type f -name QualificationProbe -print0 |
  xargs -0 -r file | tee "$evidence/build-products.txt"
test -s "$evidence/build-products.txt"
grep -F Mach-O "$evidence/build-products.txt"
