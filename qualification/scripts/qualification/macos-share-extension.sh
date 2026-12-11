#!/usr/bin/env bash
set -euo pipefail

evidence="$RUNNER_TEMP/share-extension-evidence"
work=$(mktemp -d "$RUNNER_TEMP/share-extension.XXXXXX")
mkdir -p "$evidence"
device=''
cleanup() {
  if [[ -n "$device" ]]; then
    xcrun simctl spawn "$device" log show --last 5m --info \
      --predicate 'subsystem == "org.ioslinuxqualification.share"' > "$evidence/share-extension-guest.log" 2>&1 || true
    xcrun simctl shutdown "$device" || true
    xcrun simctl delete "$device" || true
  fi
  rm -rf "$work"
}
trap cleanup EXIT
xcodebuild -version | tee "$evidence/xcode.txt"
grep -Fx 'Build version 27B52' "$evidence/xcode.txt"
/usr/bin/time -lp xcodebuild -project fixtures/share-extension/Qualification.xcodeproj \
  -scheme Qualification -configuration Debug -sdk iphonesimulator \
  -destination 'generic/platform=iOS Simulator' -derivedDataPath "$work" \
  ARCHS=arm64 CODE_SIGNING_ALLOWED=NO build 2>&1 | tee "$evidence/build.log"
product="$work/Build/Products/Debug-iphonesimulator/Qualification.app"
bash scripts/qualification/check-share-extension-package.sh "$product" "$evidence"
if [[ "${REFERENCE_SHARE_EXTENSION_UI:-false}" == true ]]; then
  if ! command -v tesseract >/dev/null; then
    HOMEBREW_NO_AUTO_UPDATE=1 brew install tesseract
  fi
  tesseract --version | tee "$evidence/share-ocr-version.txt"
fi
runtime=$(xcrun simctl list runtimes --json | jq -er '.runtimes[]
  | select(.isAvailable and .version=="27.2" and .buildversion=="24B8117") | .identifier')
device=$(xcrun simctl create QualificationShareReference com.apple.CoreSimulator.SimDeviceType.iPhone-17-Pro "$runtime")
xcrun simctl boot "$device"
xcrun simctl bootstatus "$device" -b
xcrun simctl install "$device" "$product" 2>&1 | tee "$evidence/install.txt"
bundle=org.ioslinuxqualification.reference
installed=$(xcrun simctl get_app_container "$device" "$bundle" app)
bash scripts/qualification/check-share-extension-package.sh "$installed" "$evidence/installed"
xcrun simctl launch "$device" "$bundle" | tee "$evidence/launch.txt"
xcrun simctl io "$device" screenshot "$evidence/host.png"
if [[ "${REFERENCE_SHARE_EXTENSION_UI:-false}" == true ]]; then
  UI_TEST_FIXTURE=share-extension UI_TEST_AXE_SERVE=0 PIP_ONLY_BINARY=Pillow \
    bash integrations/ui-test-actions/loopback.sh "$device" "$bundle" "$evidence"
fi
