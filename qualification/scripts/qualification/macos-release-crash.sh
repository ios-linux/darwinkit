#!/usr/bin/env bash
set -euo pipefail

evidence="$RUNNER_TEMP/release-crash-evidence"
handoff="$RUNNER_TEMP/release-crash-fixture"
bash scripts/qualification/xcode-release-symbols.sh "$evidence" keep-product crash-report
product=$(<"$evidence/app-path.txt")
xcrun nm -n "$product/Qualification" |
  awk '/qualificationIntentionalCrash/ { print }' > "$evidence/crash-function-symbols.txt"
device=''
cleanup() {
  if [[ -n "$device" ]]; then
    xcrun simctl shutdown "$device" || true
    xcrun simctl delete "$device" || true
  fi
}
trap cleanup EXIT

runtime=$(xcrun simctl list runtimes --json | jq -er '.runtimes[] | select(.isAvailable
  and .version=="27.2" and .buildversion=="24B8117") | .identifier')
device=$(xcrun simctl create QualificationCrash com.apple.CoreSimulator.SimDeviceType.iPhone-17-Pro "$runtime")
xcrun simctl boot "$device"
xcrun simctl bootstatus "$device" -b
xcrun simctl install "$device" "$product"
bundle=org.ioslinuxqualification.reference
started=$(date +%s)
xcrun simctl launch "$device" "$bundle" --qualification-intentional-crash | tee "$evidence/launch.txt"
pid=$(awk -F ': ' -v bundle="$bundle" '$1==bundle && $2 ~ /^[1-9][0-9]*$/ { print $2 }' "$evidence/launch.txt")
[[ -n "$pid" ]]
mkdir "$handoff"
python3 scripts/qualification/select-fixture-crash.py "$pid" "$started" "$device" "$product" "$evidence" "$handoff"
cp "$product/Qualification" "$handoff/Qualification"
(cd "$handoff" && shasum -a 256 Qualification fixture.ips > inputs.sha256)
