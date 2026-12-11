#!/usr/bin/env bash
set -euo pipefail

# Build CapabilitiesProbeApp.app 100% on Ubuntu using ios-linux/xtool and the
# persistent encrypted private Xcode SDK store (ZERO macOS runners).
fixture_dir=${1:?specify fixtures/capabilities directory}
output_dir=${2:?specify output directory}
xcode_app=${3:?specify extracted Xcode.app directory}
xtool_ref=${4:-ghcr.io/ios-linux/qualification-xtool-ci:main}

start_epoch=$(date +%s)
work=$(mktemp -d "$RUNNER_TEMP/capabilities-ubuntu-build.XXXXXX")
trap 'rm -rf -- "$work"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
export XDG_CONFIG_HOME="$work/config" TMPDIR="$work/tmp"
mkdir -p "$output_dir" "$XDG_CONFIG_HOME" "$TMPDIR"

xtool_bin=""
if [[ -n "${XTOOL_LOCAL_APPIMAGE:-}" && -s "$XTOOL_LOCAL_APPIMAGE" ]]; then
  appimage="$XTOOL_LOCAL_APPIMAGE"
else
  mkdir -p "$work/xtool-oci"
  if command -v oras >/dev/null 2>&1 && oras pull "$xtool_ref" --output "$work/xtool-oci" >/dev/null 2>&1; then
    (cd "$work/xtool-oci" && sha256sum --check SHA256SUMS)
    appimage="$work/xtool-oci/xtool-x86_64.AppImage"
    printf 'xtool_source=%s\n' "$xtool_ref"
  else
    # Fallback to pinned upstream xtool AppImage until qualification-xtool-ci:main is published
    row=$(awk -F '\t' '$1 == "xtool" { print $2, $4, $6, $7 }' manifests/upstreams.tsv)
    read -r repo release filename digest <<< "$row"
    appimage="$work/$filename"
    curl -fsSL --retry 2 --max-time 180 \
      "https://github.com/$repo/releases/download/$release/$filename" -o "$appimage"
    printf '%s  %s\n' "$digest" "$appimage" | sha256sum --check
    printf 'xtool_source=fallback:%s@%s\n' "$repo" "$release"
  fi
fi

offset=$(python3 scripts/provenance/appimage-offset.py "$appimage")
unsquashfs -offset "$offset" -d "$work/tool" "$appimage" >/dev/null
xtool_bin="$work/tool/usr/bin/xtool"
export LD_LIBRARY_PATH="$work/tool/usr/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"

"$xtool_bin" --version
swift --version
/usr/bin/time -p "$xtool_bin" sdk install --slim "$xcode_app"
"$xtool_bin" sdk status

cp -R "$fixture_dir" "$work/pkg"
(
  cd "$work/pkg"
  TERM=dumb /usr/bin/time -p "$xtool_bin" dev build --triple arm64-apple-ios-simulator
)

product="$work/pkg/xtool/CapabilitiesProbeApp.app"
test -d "$product"
test -x "$product/CapabilitiesProbeApp"
llvm-readobj-18 --file-headers --macho-version-min "$product/CapabilitiesProbeApp" | tee "$output_dir/fixture-macho.txt"
grep -Eq '^Format: Mach-O arm64[[:space:]]*$' "$output_dir/fixture-macho.txt"
grep -Eiq '^[[:space:]]*Platform:[[:space:]]*(iossimulator|ios simulator|7)[[:space:]]*$' "$output_dir/fixture-macho.txt"
python3 - "$product/Info.plist" <<'PY'
import plistlib, sys
with open(sys.argv[1], "rb") as f:
    info = plistlib.load(f)
assert info["CFBundleIdentifier"] == "org.ioslinuxqualification.capabilities", info
assert info["CFBundleExecutable"] == "CapabilitiesProbeApp", info
assert "_x86sim-mc._tcp" in info.get("NSBonjourServices", []), info
assert "iPhoneSimulator" in info.get("CFBundleSupportedPlatforms", []), info
print("Info.plist verified:", info["CFBundleIdentifier"], info["CFBundleSupportedPlatforms"])
PY

(cd "$work/pkg/xtool" && zip -q -r "$output_dir/capabilities-fixture.zip" CapabilitiesProbeApp.app)
end_epoch=$(date +%s)
printf 'ubuntu_fixture_build_seconds=%d\n' "$((end_epoch - start_epoch))" | tee "$output_dir/build-timing.txt"
