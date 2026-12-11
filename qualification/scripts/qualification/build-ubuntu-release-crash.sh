#!/usr/bin/env bash
set -euo pipefail
umask 077

work="$RELEASE_CRASH_WORK"
project="$work/project"
stage="$work/apple-input"
registry="$work/xtool-registry.json"
trap 'rm -rf -- "$registry" "$stage" "$work/config" "$work/xtool-oci" "$work/tool" "$work/tmp"' EXIT
stage_name="xtool AppImage setup"
report_failure() {
  printf '::error::Release crash fixture failed during %s\n' "$stage_name" >&2
  if [[ "$stage_name" == "original-host Release build" ]]; then
    sed -E 's|/(mnt|home)/[^[:space:]]+|<runner-path>|g' "$work/build.log" | tail -n 60 >&2
  fi
}
trap report_failure ERR
export XDG_CONFIG_HOME="$work/config" TMPDIR="$work/tmp"
mkdir -p "$project" "$stage/Xcode.app" "$XDG_CONFIG_HOME" "$TMPDIR" "$work/xtool-oci"
cp -R fixtures/release-crash/. "$project/"

xtool_package=ghcr.io/ios-linux/qualification-xtool-ci
[[ "$XTOOL_REF" =~ ^ghcr[.]io/ios-linux/qualification-xtool-ci(:[A-Za-z0-9_][A-Za-z0-9_.-]{0,127}|@sha256:[0-9a-f]{64})$ ]]
printf '%s' "$GH_TOKEN" | oras login --registry-config "$registry" ghcr.io \
  --username "$GITHUB_ACTOR" --password-stdin >/dev/null
digest=$(oras resolve --registry-config "$registry" "$XTOOL_REF")
[[ "$digest" =~ ^sha256:[0-9a-f]{64}$ ]]
image="$xtool_package@$digest"
revision=$(oras manifest fetch --registry-config "$registry" "$image" | jq -er '
  .annotations | select(.["org.opencontainers.image.source"] == "https://github.com/ios-linux/xtool")
  | .["org.opencontainers.image.revision"] | select(test("^[a-f0-9]{40}$"))')
oras pull --registry-config "$registry" "$image" -o "$work/xtool-oci" >/dev/null
rm -f "$registry"
(
  cd "$work/xtool-oci"
  checksum=$(grep -Ex '[0-9a-f]{64}  xtool-x86_64[.]AppImage' SHA256SUMS)
  printf '%s\n' "$checksum" | sha256sum --check --strict
)
appimage="$work/xtool-oci/xtool-x86_64.AppImage"
offset=$(python3 scripts/provenance/appimage-offset.py "$appimage")
unsquashfs -offset "$offset" -d "$work/tool" "$appimage" >/dev/null
rm -rf "$work/xtool-oci"

# Reuse the encrypted, digest-addressed component store for both SDK and simulator resources.
stage_name="encrypted Apple input retrieval"
bash scripts/setup/receive-xcode-registry.sh "$stage" > "$work/store.log" 2>&1
component_ref="$PACKAGE_REGISTRY_REF"
unset PACKAGE_AGE_IDENTITY PACKAGE_REGISTRY_REF GH_TOKEN
stage_name="Apple SDK and simulator resource verification"
(
  cd "$stage"
  unzip -q artifact.zip xcode-sdk-input.tar.zst sdk.sha256 XcodeSystemResources.pkg package.sha256
  rm -f artifact.zip
  sha256sum --check --strict sdk.sha256
  sha256sum --check --strict package.sha256
  tar --warning=no-unknown-keyword --zstd -xf xcode-sdk-input.tar.zst -C Xcode.app
  rm -f xcode-sdk-input.tar.zst
  x86sim ctl xip applesim "$stage/XcodeSystemResources.pkg" --out "$X86SIM_APPLESIM"
  rm -f XcodeSystemResources.pkg
) > "$work/apple-input.log" 2>&1

export LD_LIBRARY_PATH="$work/tool/usr/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
export PATH="$PATH:/usr/lib/llvm-18/bin"
xtool="$work/tool/usr/bin/xtool"
stage_name="xtool simulator SDK installation"
"$xtool" sdk install --slim "$stage/Xcode.app" > "$work/sdk-install.log" 2>&1

stage_name="original-host Release build"

sdk="$stage/Xcode.app/Contents/Developer/Platforms/iPhoneSimulator.platform/Developer/SDKs/iPhoneSimulator27.2.sdk"
linker="$XDG_CONFIG_HOME/swiftpm/swift-sdks/darwin.artifactbundle/toolset/bin/ld64.lld"
framework="$project/CrashWitness.framework"
mkdir -p "$framework/Headers" "$framework/Modules"
cp "$project/CrashWitness.h" "$framework/Headers/"
cp "$project/CrashWitness.modulemap" "$framework/Modules/module.modulemap"
python3 - "$framework/Info.plist" <<'PY'
from pathlib import Path
import plistlib
import sys

Path(sys.argv[1]).write_bytes(plistlib.dumps({
    "CFBundleIdentifier": "org.ioslinuxqualification.releasecrash.CrashWitness",
    "CFBundleName": "CrashWitness",
    "CFBundleExecutable": "CrashWitness",
    "CFBundlePackageType": "FMWK",
    "CFBundleVersion": "1",
    "CFBundleShortVersionString": "1.0",
    "CFBundleSupportedPlatforms": ["iPhoneSimulator"],
    "MinimumOSVersion": "17.0",
}))
PY
(
  cd "$project"
  clang-18 -target arm64-apple-ios17.0-simulator -isysroot "$sdk" -std=gnu17 -O2 \
    -c CrashWitness.c -o "$work/CrashWitness.o"
  "$linker" -arch arm64 -dylib -platform_version ios-simulator 17.0 27.2 \
    -syslibroot "$sdk" -lSystem -install_name @rpath/CrashWitness.framework/CrashWitness \
    -o "$framework/CrashWitness" "$work/CrashWitness.o"
  # Remap private build paths from the replayable Swift DWARF.
  python3 - "$work" <<'PY'
from pathlib import Path
import json
import sys

schema = Path("xtool.yml")
schema.write_text(schema.read_text().replace(
    "  emitDSYM: true\n", "  emitDSYM: true\n  extraSwiftFlags: " +
    json.dumps(["-debug-prefix-map", sys.argv[1] + "=/qualification"]) + "\n"
))
PY
  "$xtool" dev build --configuration release --triple arm64-apple-ios-simulator --receipt release.json
) > "$work/build.log" 2>&1

stage_name="build provenance"
jq -n --arg image "$image" --arg revision "$revision" --arg components "$component_ref" \
  --arg runtime "$RELEASE_CRASH_RUNTIME" --arg commit "$GITHUB_SHA" --arg runner_image "${ImageVersion:-unknown}" \
  '{xtool_image: $image, xtool_revision: $revision, component_ref: $components, runtime_build: $runtime,
    qualification_commit: $commit, runner_label: "ubuntu-24.04", runner_image: $runner_image,
    x86sim_release: "v0.11.0"}' > "$work/provenance.json"
