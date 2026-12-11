#!/usr/bin/env bash
set -euo pipefail

evidence="$RUNNER_TEMP/interface-builder-evidence"
work=$(mktemp -d "$RUNNER_TEMP/interface-builder.XXXXXX")
mkdir -p "$evidence"
device=''
cleanup() {
  if [[ -n "$device" ]]; then
    xcrun simctl shutdown "$device" || true
    xcrun simctl delete "$device" || true
  fi
  rm -rf "$work"
}
trap cleanup EXIT
if ! command -v tesseract >/dev/null; then
  HOMEBREW_NO_AUTO_UPDATE=1 brew install tesseract
fi
tesseract --version > "$evidence/ocr-version.txt"
xcodebuild -version | tee "$evidence/xcode.txt"
grep -Fx 'Build version 27B52' "$evidence/xcode.txt"
/usr/bin/time -lp xcodebuild -project fixtures/interface-builder/Qualification.xcodeproj \
  -scheme Qualification -configuration Debug -sdk iphonesimulator \
  -destination 'generic/platform=iOS Simulator' -derivedDataPath "$work" \
  ARCHS=arm64 CODE_SIGNING_ALLOWED=NO build 2>&1 | tee "$evidence/build.log"
product="$work/Build/Products/Debug-iphonesimulator/Qualification.app"
bash scripts/qualification/check-interface-builder-package.sh "$product" "$evidence/built-resources.txt"
runtime=$(xcrun simctl list runtimes --json | jq -er '.runtimes[]
  | select(.isAvailable and .version=="27.2" and .buildversion=="24B8117") | .identifier')
device=$(xcrun simctl create QualificationInterfaceBuilder com.apple.CoreSimulator.SimDeviceType.iPhone-17-Pro "$runtime")
xcrun simctl boot "$device"
xcrun simctl bootstatus "$device" -b
bundle=org.ioslinuxqualification.reference
xcrun simctl install "$device" "$product"
installed=$(xcrun simctl get_app_container "$device" "$bundle" app)
bash scripts/qualification/check-interface-builder-package.sh "$installed" "$evidence/installed-resources.txt"
cmp "$evidence/built-resources.txt" "$evidence/installed-resources.txt"
xcrun simctl launch "$device" "$bundle" | tee "$evidence/launch.txt"
data=$(xcrun simctl get_app_container "$device" "$bundle" data)
result="$data/Documents/interface-builder-decoded.json"
for ((attempt = 0; attempt < 30; attempt++)); do
  [[ ! -s "$result" ]] || break
  sleep 1
done
jq -e '. == ["Storyboard decoded", "XIB decoded"]' "$result" | tee "$evidence/decode-verified.txt"
cp "$result" "$evidence/interface-builder-decoded.json"
visual_status=1
for attempt in 1 2 3; do
  frame="$evidence/interface-builder-frame-$attempt.png"
  xcrun simctl io "$device" screenshot "$frame"
  tesseract "$frame" stdout -l eng --psm 11 > "$evidence/interface-builder-ocr-$attempt.txt"
  if grep -Fx 'Storyboard decoded' "$evidence/interface-builder-ocr-$attempt.txt" &&
      grep -Fx 'XIB decoded' "$evidence/interface-builder-ocr-$attempt.txt"; then
    visual_status=0
    break
  fi
  sleep 2
done
printf 'visual_exit=%s\n' "$visual_status" > "$evidence/visual-verification.txt"
UI_TEST_FIXTURE=interface-builder UI_TEST_AXE_SERVE=0 PIP_ONLY_BINARY=Pillow \
  bash integrations/ui-test-actions/loopback.sh "$device" "$bundle" "$evidence"
exit "$visual_status"
