#!/usr/bin/env bash
set -euo pipefail

evidence="$RUNNER_TEMP/localization-evidence"
work=$(mktemp -d "$RUNNER_TEMP/localization.XXXXXX")
device=''
mkdir -p "$evidence"
cleanup() {
  if [[ -n "$device" ]]; then
    xcrun simctl shutdown "$device" || true
    xcrun simctl delete "$device" || true
  fi
  rm -rf "$work"
}
trap cleanup EXIT

xcodebuild -version | tee "$evidence/xcode.txt"
grep -Fx 'Build version 27B52' "$evidence/xcode.txt"
shasum -a 256 fixtures/localization/{QualificationApp.swift,Localizable.xcstrings,Qualification.xcodeproj/project.pbxproj} |
  tee "$evidence/localization-source.sha256"
/usr/bin/time -lp xcodebuild -project fixtures/localization/Qualification.xcodeproj \
  -scheme Qualification -configuration Debug -sdk iphonesimulator \
  -destination 'generic/platform=iOS Simulator' -derivedDataPath "$work" \
  ARCHS=arm64 CODE_SIGNING_ALLOWED=NO build 2>&1 | tee "$evidence/build.log"
product="$work/Build/Products/Debug-iphonesimulator/Qualification.app"
runtime=$(xcrun simctl list runtimes --json | jq -er '.runtimes[]
  | select(.isAvailable and .version=="27.2" and .buildversion=="24B8117") | .identifier')
device=$(xcrun simctl create QualificationLocalization com.apple.CoreSimulator.SimDeviceType.iPhone-17-Pro "$runtime")
xcrun simctl boot "$device"
xcrun simctl bootstatus "$device" -b
xcrun simctl install "$device" "$product"
bash scripts/qualification/localization-evidence.sh macos "$device" "$product" "$evidence"
