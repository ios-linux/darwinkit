#!/usr/bin/env bash
set -euo pipefail

[[ "${TOOL:-xtool}" == xtool ]]

work=/mnt/qualification
app="$work/Xcode.app"
if [[ ! -d "$app/Contents/Developer" ]]; then
  printf 'The staged Xcode Developer directory is missing from %s.\n' "$app" >&2
  exit 1
fi
state=$(mktemp -d "$work/sdk-install.XXXXXX")
trap 'rm -rf -- "$state"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
export XDG_CONFIG_HOME="$state/config" XDG_CACHE_HOME="$state/cache" XDG_DATA_HOME="$state/data" TMPDIR="$state/tmp"
mkdir -p "$XDG_CONFIG_HOME" "$XDG_CACHE_HOME" "$XDG_DATA_HOME" "$TMPDIR"
printf 'runner=%s arch=%s image=%s\n' "$RUNNER_OS" "$RUNNER_ARCH" "${ImageVersion:-unknown}"
swift --version

asset_column=6
if [[ "$RUNNER_ARCH" == ARM64 ]]; then
  asset_column=8
fi
row=$(awk -F '\t' -v OFS='\t' -v tool=xtool -v asset="$asset_column" \
  '$1 == tool { print $1, $2, $4, $asset, $(asset + 1) }' manifests/upstreams.tsv)
IFS=$'\t' read -r name repo release filename digest <<< "$row"
test "$name" = xtool
test -n "$filename"
test -n "$digest"
asset="$work/$filename"
mkdir -p "$work/tool"
curl -fsSL --retry 2 --max-time 150 "https://github.com/$repo/releases/download/$release/$filename" -o "$asset"
printf '%s  %s\n' "$digest" "$asset" | sha256sum --check
offset=$(python3 scripts/provenance/appimage-offset.py "$asset")
unsquashfs -offset "$offset" -d "$work/tool" "$asset"
xtool="$work/tool/usr/bin/xtool"
export LD_LIBRARY_PATH="$work/tool/usr/lib"
"$xtool" --version
/usr/bin/time -v "$xtool" sdk install --slim "$app"
"$xtool" sdk status
cd fixtures/xtool-probe
/usr/bin/time -v "$xtool" dev build --triple arm64-apple-ios-simulator

product=xtool/QualificationProbe.app/QualificationProbe
test -s "$product"
file "$product"
llvm-readobj-18 --file-headers --macho-version-min "$product" |
  tee "$RUNNER_TEMP/build-products.txt"
grep -Ei 'Platform: (iossimulator|7)([[:space:]]|$)' "$RUNNER_TEMP/build-products.txt" >/dev/null
