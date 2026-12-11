#!/usr/bin/env bash
# darwinkit: pack the Linux build inputs of one Xcode (run on macOS, by the temporary bootstrap workflow only).
# Same artifact.zip format as ios-linux-qualification (scripts/qualification/stage-xcode-linux-input.sh), so every
# ported suite stages it unchanged: XcodeSystemResources.pkg + package.sha256, xcode-sdk-input.tar.zst (the Xcode.app
# subset xtool's slim SDK and x86sim read, Platforms/*/Library/Application Support included: xtool#27) + sdk.sha256,
# manifest.json.
#   stage-xcode-input.sh OUT_DIR XCODE_APP [stage_xctrunner=true]
set -euo pipefail
out=$1
app=$2
stage_xctrunner=${3:-true}
export DEVELOPER_DIR="$app/Contents/Developer"
version=$(xcodebuild -version)
xcode_version=$(sed -n 's/^Xcode //p' <<< "$version")
xcode_build=$(sed -n 's/^Build version //p' <<< "$version")
[[ "$xcode_version" =~ ^[0-9]+(\.[0-9]+)*$ && "$xcode_build" =~ ^[0-9A-Za-z]+$ ]]
mkdir -p "$(dirname "$out")"
mkdir -m 700 "$out"
pkg="$app/Contents/Resources/Packages/XcodeSystemResources.pkg"
pkgutil --check-signature "$pkg" | grep -F 'Status: signed Apple Software'
install -m 600 "$pkg" "$out/XcodeSystemResources.pkg"

cd "$app"
paths=(Contents/Info.plist Contents/version.plist)
for platform in iPhoneOS iPhoneSimulator MacOSX WatchOS WatchSimulator; do
  root="Contents/Developer/Platforms/$platform.platform"
  [[ -d "$root/Developer/SDKs" ]] || continue
  paths+=("$root/Info.plist" "$root/Developer/SDKs")
  [[ ! -d "$root/Library/Application Support" ]] || paths+=("$root/Library/Application Support")
  for subtree in Library/Frameworks Library/PrivateFrameworks usr/lib; do
    [[ ! -d "$root/Developer/$subtree" ]] || paths+=("$root/Developer/$subtree")
  done
done
if [[ "$stage_xctrunner" == true ]]; then
  agents=Contents/Developer/Platforms/iPhoneSimulator.platform/Developer/Library/Xcode/Agents
  [[ ! -d "$agents/XCTRunner.app" ]] || paths+=("$agents/XCTRunner.app")
  [[ ! -f "$agents/xctest" ]] || paths+=("$agents/xctest")
fi
toolchain=Contents/Developer/Toolchains/XcodeDefault.xctoolchain
paths+=("$toolchain/usr/lib/swift")
for subtree in lib/swift_static lib/clang include lib/swift-5.5/iphoneos lib/swift-5.5/iphonesimulator \
  lib/swift-6.2/iphoneos lib/swift-6.2/iphonesimulator; do
  [[ ! -d "$toolchain/usr/$subtree" ]] || paths+=("$toolchain/usr/$subtree")
done
[[ ! -f "$toolchain/Info.plist" ]] || paths+=("$toolchain/Info.plist")
[[ ! -f "$toolchain/usr/bin/swift-plugin-server" ]] || paths+=("$toolchain/usr/bin/swift-plugin-server")
sticker="Contents/Developer/Platforms/iPhoneSimulator.platform/Library/Application Support/MessagesApplicationExtensionStub/MessagesApplicationExtensionStub"
has_sticker=false; [[ ! -f "$sticker" ]] || has_sticker=true
export COPYFILE_DISABLE=1
tar --exclude '*/prebuilt-modules' --exclude '*.dSYM' -cf - "${paths[@]}" | zstd -T0 -3 -o "$out/xcode-sdk-input.tar.zst"
cd "$out"
shasum -a 256 XcodeSystemResources.pkg > package.sha256
shasum -a 256 xcode-sdk-input.tar.zst > sdk.sha256
sdks=$(ls "$app/Contents/Developer/Platforms/"*.platform/Developer/SDKs 2>/dev/null | grep -E '^[A-Za-z]+[0-9.]+\.sdk$' | sort -u | paste -sd, -)
cat > manifest.json <<JSON
{
  "xcode_version": "$xcode_version",
  "xcode_build": "$xcode_build",
  "host_arch": "$(uname -m)",
  "sdks": "$sdks",
  "messages_extension_stub": $has_sticker,
  "xctrunner_included": $([[ "$stage_xctrunner" == true ]] && echo true || echo false),
  "package_sha256": "$(awk '{print $1}' package.sha256)",
  "sdk_sha256": "$(awk '{print $1}' sdk.sha256)",
  "staged_at_utc": "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
}
JSON
cat manifest.json
