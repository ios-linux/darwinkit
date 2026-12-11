#!/usr/bin/env bash
set -euo pipefail

out=$1
stage_xctrunner=${2:-false}
app=/Applications/Xcode_27.2.app
export DEVELOPER_DIR="$app/Contents/Developer"
version=$(xcodebuild -version)
grep -Fx 'Xcode 27.2' <<< "$version"
grep -Fx 'Build version 27B52' <<< "$version"
[[ "$(uname -m)" == arm64 ]]
mkdir -m 700 "$out"
pkg="$app/Contents/Resources/Packages/XcodeSystemResources.pkg"
pkgutil --check-signature "$pkg" | grep -F 'Status: signed Apple Software'
install -m 600 "$pkg" "$out/XcodeSystemResources.pkg"

cd "$app"
paths=(Contents/Info.plist Contents/version.plist)
for platform in iPhoneOS iPhoneSimulator MacOSX WatchOS WatchSimulator; do
  root="Contents/Developer/Platforms/$platform.platform"
  if [[ ! -d "$root/Developer/SDKs" ]]; then
    continue
  fi
  paths+=("$root/Info.plist" "$root/Developer/SDKs")
  if [[ -d "$root/Library/Application Support" ]]; then
    paths+=("$root/Library/Application Support")
  fi
  for subtree in Library/Frameworks Library/PrivateFrameworks usr/lib; do
    path="$root/Developer/$subtree"
    if [[ -d "$path" ]]; then
      paths+=("$path")
    fi
  done
done
if [[ "$stage_xctrunner" == true ]]; then
  agents=Contents/Developer/Platforms/iPhoneSimulator.platform/Developer/Library/Xcode/Agents
  test -d "$agents/XCTRunner.app"
  paths+=("$agents/XCTRunner.app")
  if [[ -f "$agents/xctest" ]]; then
    paths+=("$agents/xctest")
  fi
fi
toolchain=Contents/Developer/Toolchains/XcodeDefault.xctoolchain
paths+=("$toolchain/usr/lib/swift")
for subtree in lib/swift_static lib/clang include lib/swift-5.5/iphoneos \
  lib/swift-5.5/iphonesimulator lib/swift-6.2/iphoneos lib/swift-6.2/iphonesimulator; do
  path="$toolchain/usr/$subtree"
  if [[ -d "$path" ]]; then
    paths+=("$path")
  fi
done
if [[ -f "$toolchain/Info.plist" ]]; then
  paths+=("$toolchain/Info.plist")
fi
if [[ -f "$toolchain/usr/bin/swift-plugin-server" ]]; then
  paths+=("$toolchain/usr/bin/swift-plugin-server")
  echo "macro_plugin_server_arch=$(file -bL "$toolchain/usr/bin/swift-plugin-server")"
fi
for plugin_name in libAppIntentsMacros.dylib libTipKitMacros.dylib; do
  plugin_path="$toolchain/usr/lib/swift/host/plugins/$plugin_name"
  if [[ -f "$plugin_path" ]]; then
    echo "macro_plugin_arch[$plugin_name]=$(file -bL "$plugin_path")"
  fi
done
export COPYFILE_DISABLE=1
/usr/bin/time -p tar --exclude '*/prebuilt-modules' --exclude '*.dSYM' \
  -cf - "${paths[@]}" | zstd -T0 -3 -o "$out/xcode-sdk-input.tar.zst"
cd "$out"
shasum -a 256 XcodeSystemResources.pkg > package.sha256
shasum -a 256 xcode-sdk-input.tar.zst > sdk.sha256
test "$(stat -f %z xcode-sdk-input.tar.zst)" -le 1500000000
pkg_sha=$(awk '{print $1}' package.sha256)
sdk_sha=$(awk '{print $1}' sdk.sha256)
cat > manifest.json <<EOF
{
  "xcode_version": "27.2",
  "xcode_build": "27B52",
  "host_arch": "$(uname -m)",
  "xctrunner_included": $([[ "$stage_xctrunner" == true ]] && echo true || echo false),
  "package_sha256": "$pkg_sha",
  "sdk_sha256": "$sdk_sha",
  "staged_at_utc": "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
}
EOF
