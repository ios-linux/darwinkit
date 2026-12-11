#!/usr/bin/env bash
set -euo pipefail

evidence="$RUNNER_TEMP/xcode-input-metadata"
mkdir -p "$evidence"
work=$(mktemp -d "$RUNNER_TEMP/xcode-input.XXXXXX")
trap 'rm -rf "$work"' EXIT

record_file() {
  local name=$1 path=$2
  if [[ -f "$path" ]]; then
    printf '%s bytes=%s sha256=%s\n' "$name" "$(stat -f %z "$path")" "$(shasum -a 256 "$path" | cut -d ' ' -f1)"
  else
    printf '%s missing\n' "$name"
  fi
}
record_tree() {
  if [[ -d "$2" ]]; then
    printf '%s size_kib=%s\n' "$1" "$(du -skH "$2" | cut -f1)"
  else
    printf '%s missing\n' "$1"
  fi
}
{
  xcodebuild -version
  xcodebuild -version | grep -Fx 'Build version 27B52'
  uname -m
  df -h "$RUNNER_TEMP"
  for platform in iphoneos iphonesimulator macosx; do
    sdk=$(xcrun --sdk "$platform" --show-sdk-path)
    printf '%s version=%s\n' "$platform" "$(xcrun --sdk "$platform" --show-sdk-version)"
    record_tree "$platform-sdk" "$sdk"
    record_file "$platform-sdk-settings" "$sdk/SDKSettings.json"
  done
  record_tree swift-darwin-resources "$DEVELOPER_DIR/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift"
  package="$XCODE_APP/Contents/Resources/Packages/XcodeSystemResources.pkg"
  record_file XcodeSystemResources.pkg "$package"
  if [[ -f "$package" ]]; then
    pkgutil --check-signature "$package"
    /usr/bin/time -lp pkgutil --expand-full "$package" "$work/system-resources"
  fi
  for component in SimulatorHID CoreSimulatorBridge com.apple.CoreSimulator.bridge.plist; do
    hit=$(find "$work" "$XCODE_APP" /Library/Developer/PrivateFrameworks -type f -name "$component" 2>/dev/null |
      awk '/Platforms\/iphoneos\// && !seen { print; seen=1 }')
    record_file "iphoneos/$component" "$hit"
  done
} 2>&1 | tee "$evidence/components.txt"
