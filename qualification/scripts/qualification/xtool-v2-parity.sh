#!/usr/bin/env bash
set -euo pipefail
umask 077
unset PYTHONOPTIMIZE
[[ ${GITHUB_ACTIONS:-} == true && ${RUNNER_OS:-} == Linux ]]
root="${RUNNER_TEMP:?}/xtool-v2-private"
mkdir -m700 "$root"
trap 'rm -rf -- "$root"' EXIT
export TMPDIR="$root/tmp" XDG_CONFIG_HOME="$root/config" XDG_CACHE_HOME="$root/cache"
export CLANG_MODULE_CACHE_PATH="$root/modules" SWIFT_MODULECACHE_PATH="$root/modules"
export PYTHONDONTWRITEBYTECODE=1
xcode="$root/Xcode.app"
mkdir -p "$TMPDIR" "$xcode" "$root/project"
bash "$GITHUB_WORKSPACE/scripts/setup/receive-xcode-registry.sh" "$root/handoff"
unset GH_TOKEN PACKAGE_AGE_IDENTITY
cd "$root/handoff"
archive=xcode-sdk-input.tar.zst
unzip -q artifact.zip "$archive" manifest.json sdk.sha256
rm artifact.zip
grep -Ex '[0-9a-f]{64}  (\./)?xcode-sdk-input.tar.zst' sdk.sha256 | sha256sum -c -
sdk_digest=$(sha256sum "$archive" | cut -d' ' -f1)
jq -e --arg hash "$sdk_digest" '.sdk_sha256 == $hash and .xcode_version == "27.2" and .xcode_build == "27B52"' manifest.json
# Extract the disposable iOS-only copy directly, avoiding a second full Xcode tree.
tar --zstd --exclude='MacOSX.platform' --exclude='MacOSX*.sdk' -xf "$archive" -C "$xcode"
chmod -R u+rwX "$xcode"
cd "$root/project"
rm -rf "$root/handoff"
mac=$(find "$xcode" \( -name MacOSX.platform -o -name 'MacOSX*.sdk' \) -print -quit)
[[ -z $mac ]]
sim_dir="$xcode/Contents/Developer/Platforms/iPhoneSimulator.platform/Developer/SDKs"
sim_sdks=("$sim_dir"/iPhoneSimulator[0-9]*.sdk)
[[ ${#sim_sdks[@]} == 1 && -d ${sim_sdks[0]} ]]
sim_src=${sim_sdks[0]}
reject() {
  local reason=$1
  shift
  if "$@" >"$root/rejection.log" 2>&1; then
    echo "Unexpected acceptance (expected: $reason)" >&2
    exit 1
  fi
  grep -F -- "$reason" "$root/rejection.log" || { tail -30 "$root/rejection.log" >&2; exit 1; }
}
install_sdk=(xtool sdk install --slim "$xcode")
settings="$sim_src/SDKSettings.plist"
if [[ -e $settings || -L $settings ]]; then mv "$settings" "$root/original.plist"; fi
printf 'broken plist\n' > "$settings"
reject 'Invalid SDK settings plist for iPhoneSimulator' "${install_sdk[@]}"
test ! -e "$XDG_CONFIG_HOME/swiftpm/swift-sdks/darwin.artifactbundle"
rm "$settings"
if [[ -e $root/original.plist || -L $root/original.plist ]]; then mv "$root/original.plist" "$settings"; fi
stub="$sim_src/usr/lib/libSystem.tbd"
test -f "$stub"
mv "$stub" "$root/original.tbd"
mkdir "$stub"
reject 'Missing essential SDK payload for iPhoneSimulator' "${install_sdk[@]}"
test ! -e "$XDG_CONFIG_HOME/swiftpm/swift-sdks/darwin.artifactbundle"
rmdir "$stub"
mv "$root/original.tbd" "$stub"
"${install_sdk[@]}"
bundle="$XDG_CONFIG_HOME/swiftpm/swift-sdks/darwin.artifactbundle"
metadata="$bundle/swift-sdk.json"
jq -e '.targetTriples | keys == ["arm64-apple-ios","arm64-apple-ios-simulator","x86_64-apple-ios-simulator"]' "$metadata"
test ! -e "$bundle/Xcode.app"
rm -rf "$xcode"
for triple in arm64-apple-ios arm64-apple-ios-simulator x86_64-apple-ios-simulator; do
  sdk=$(jq -er --arg t "$triple" '.targetTriples[$t].sdkRootPath' "$metadata")
  sdk=$(realpath -e "$bundle/$sdk")
  [[ $sdk == "$bundle/"* && -s $sdk/usr/lib/libSystem.tbd ]]
  [[ $triple != x86_64* ]] || continue
  identifier=ios-arm64
  target=arm64-apple-ios16.0
  if [[ $triple == *simulator ]]; then identifier+=-simulator; target+=-simulator; fi
  fw="Probe.xcframework/$identifier/Probe.framework"
  mkdir -p "$fw/Headers" "$fw/Modules"
  echo 'int probe_value(void);' > "$fw/Headers/Probe.h"
  echo 'framework module Probe { umbrella header "Probe.h" export * }' > "$fw/Modules/module.modulemap"
  echo 'int probe_value(void) { return 42; }' > probe.c
  /usr/lib/llvm-20/bin/clang -target "$target" -isysroot "$sdk" -dynamiclib -fuse-ld=lld --ld-path="$bundle/toolset/bin/ld64.lld" \
    -Wl,-install_name,@rpath/Probe.framework/Probe probe.c -o "$fw/Probe"
done

helper="$GITHUB_WORKSPACE/scripts/qualification/xtool-v2-fixture.py"
/usr/bin/python3 "$helper" prepare
# Let xtool choose both tools and configure strict mode for its storyboard subprocess.
unset XTOOL_ACTOOL XTOOL_IBTOOL X86SIM_IBTOOL_STRICT
wrappers="$root/host-tools"
host_probe="$root/host-library-probe"
mkdir "$wrappers" "$host_probe"
appdir=$(realpath -e "$RUNNER_TEMP/option-a-tools/xtool/extracted")
appimage_lib="$appdir/usr/lib"
[[ -x $appdir/AppRun && -x $appdir/usr/bin/xtool && -d $appimage_lib ]]
host_library_path="$host_probe${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
[[ ":$host_library_path:" != *":$appimage_lib:"* ]]
cat > "$wrappers/actool" <<'WRAPPER'
#!/bin/bash
set -eu
# Check the child environment before any wrapper can change it.
tool=${0##*/}
if [[ ${LD_LIBRARY_PATH:-} != "$XTOOL_PARITY_HOST_LIBRARY_PATH" ]]; then
  echo "Expected xtool to remove its AppImage library path and preserve the host library path for $tool" >&2
  exit 1
fi
case "$tool" in
  actool) target=$ACTOOL ;;
  x86sim)
    if [[ ${1:-} != tool || ${2:-} != ibtool || ${X86SIM_IBTOOL_STRICT:-} != 1 ]]; then
      echo 'Expected xtool to invoke x86sim tool ibtool with X86SIM_IBTOOL_STRICT=1' >&2
      exit 1
    fi
    target=$X86SIM
    ;;
esac
: > "$0.called"
exec "$target" "$@"
WRAPPER
cp "$wrappers/actool" "$wrappers/x86sim"
chmod 700 "$wrappers/actool" "$wrappers/x86sim"
export PATH="$wrappers:$PATH"
# Exercise packaged-binary detection without the launcher's saved host path or APPDIR.
build=(env -u XTOOL_HOST_LD_LIBRARY_PATH -u OPTION_A_HOST_LD_LIBRARY_PATH -u APPDIR
  "LD_LIBRARY_PATH=$appimage_lib:$host_library_path"
  "XTOOL_PARITY_HOST_LIBRARY_PATH=$host_library_path"
  "$appdir/usr/bin/xtool" dev build --configuration debug --triple arm64-apple-ios-simulator)
build_receipt="$root/xtool-build-receipt.json"
"${build[@]}" --receipt "$build_receipt"
[[ -f $wrappers/actool.called && -f $wrappers/x86sim.called ]]
PYTHONPATH="$GITHUB_WORKSPACE/integrations/option-a" /usr/bin/python3 "$helper" verify "$build_receipt"
rm -rf xtool
cp Probe.xcframework/{ios-arm64,ios-arm64-simulator}/Probe.framework/Probe
reject 'targets platform 2, expected 7' "${build[@]}"
jq -n --arg xtool "$XTOOL_REF" --arg simulator "$SIM_REF" --arg sdk "$sdk_digest" \
  '{schema:1, runner:"ubuntu-24.04", xcode_build:"27B52", sdk_sha256:$sdk, xtool:$xtool, x86sim:$simulator,
    verified:["ios-only-triples","invalid-sdk-plist-rejected","directory-stub-rejected","simulator-slice-linked",
              "asset-catalog","launch-storyboard","merged-plist","framework-identity","adhoc-code-pages",
              "native-appimage-child-loader-path","host-macho-uuid","embedded-framework-macho-uuid",
              "device-slice-rejected"]}' > "$root/receipt.json"
mv "$root/receipt.json" "$RUNNER_TEMP/xtool-v2-parity-receipt.json"
