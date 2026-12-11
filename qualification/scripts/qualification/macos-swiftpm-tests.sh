#!/usr/bin/env bash
set -euo pipefail

evidence="$RUNNER_TEMP/swiftpm-reference"
work=$(mktemp -d "$RUNNER_TEMP/swiftpm-reference.XXXXXX")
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

xcodebuild -version | tee "$evidence/xcode-version.txt" | grep -Fx 'Build version 27B52'
runtime=$(xcrun simctl list runtimes available --json \
  | jq -er '.runtimes[] | select(.buildversion == "24B8117" and (.identifier | contains("iOS"))) | .identifier')
device=$(xcrun simctl create QualificationSwiftTesting com.apple.CoreSimulator.SimDeviceType.iPhone-17-Pro "$runtime")
printf 'runtime=%s\ndevice_type=iPhone 17 Pro\n' "$runtime" > "$evidence/runtime.txt"
xcrun simctl boot "$device"
xcrun simctl bootstatus "$device" -b

if [[ "${QUALIFICATION_XCTEST_CANCELLATION:-false}" == true ]]; then
  export QUALIFICATION_SWIFTPM_FAULTS=true
fi
cd fixtures/swift-logic-tests
shasum -a 256 Package.swift Sources/QualificationLogic/*.swift Tests/QualificationLogicTests/*.swift \
  > "$evidence/source.txt"
xcodebuild -list -json > "$evidence/schemes.json"
args=(-scheme QualificationLogic -destination "platform=iOS Simulator,id=$device" \
  -derivedDataPath "$work/derived" -parallel-testing-enabled NO)
if [[ "${QUALIFICATION_XCTEST_CANCELLATION:-false}" == true ]]; then
  xcodebuild -help > "$work/xcodebuild-help.txt" 2>&1
  grep -F -- '-collect-test-diagnostics' "$work/xcodebuild-help.txt" > "$evidence/diagnostic-option.txt"
  /usr/bin/time -p xcodebuild "${args[@]}" build-for-testing 2>&1 | tee "$evidence/build-for-testing.log"
  interrupt_exit=0
  QUALIFICATION_XCTEST_INTERRUPT_GRACE_SECONDS=120 \
    python3 "$GITHUB_WORKSPACE/scripts/qualification/interrupt-running-xctest.py" "$evidence" \
    xcodebuild "${args[@]}" -only-testing:QualificationLogicTests/RunnerFailureTests/testFixtureExceedsAllowance \
    -collect-test-diagnostics never -resultBundlePath "$work/interrupted.xcresult" test-without-building ||
    interrupt_exit=$?
  jq -e '.native_case_started == true and .signal_sent == "SIGINT"' "$evidence/interruption.json"
  grep -Fx 'QUALIFICATION_XCTEST_TIMEOUT_STARTED' "$evidence/interrupted.log"
  /usr/bin/time -p xcodebuild "${args[@]}" \
    -only-testing:QualificationLogicTests/XCTestCounter/testCounterAdvancesWithXCTest \
    -collect-test-diagnostics never -resultBundlePath "$work/recovery.xcresult" test-without-building \
    2>&1 | tee "$evidence/recovery.log"
  xcrun xcresulttool get test-results tests --path "$work/recovery.xcresult" > "$evidence/recovery.json"
  jq -e '[.. | objects | select(.nodeType == "Test Case")] |
    length == 1 and (.[0] | (.name | contains("testCounterAdvancesWithXCTest")) and .result == "Passed")' \
    "$evidence/recovery.json"
  jq --argjson status "$interrupt_exit" \
    '. + {interrupt_harness_exit:$status, diagnostic_collection:"never", recovered_with_one_passing_case_on_same_guest:true}' \
    "$evidence/interruption.json" \
    > "$evidence/cancellation-verification.json"
  exit "$interrupt_exit"
fi
selector='QualificationLogicTests/SwiftTestingCounter/injectedFailure()'
positive=0
negative=0
/usr/bin/time -p xcodebuild "${args[@]}" "-skip-testing:$selector" \
  -resultBundlePath "$work/positive.xcresult" test 2>&1 | tee "$evidence/positive.log" || positive=$?
/usr/bin/time -p xcodebuild "${args[@]}" "-only-testing:$selector" \
  -resultBundlePath "$work/negative.xcresult" test 2>&1 | tee "$evidence/negative.log" || negative=$?
printf 'positive_exit=%s\nnegative_exit=%s\n' "$positive" "$negative" | tee "$evidence/exit.txt"
for result in positive negative; do
  xcrun xcresulttool get test-results tests --path "$work/$result.xcresult" > "$evidence/$result.json"
done
[[ "$positive" == 0 && "$negative" == 65 ]]
jq -e '
  [.. | objects | select(.nodeType == "Test Case")] as $cases
  | any($cases[]; (.name | contains("testCounterAdvancesWithXCTest")) and .result == "Passed")
    and any($cases[]; (.name | contains("counterAdvancesWithSwiftTesting")) and .result == "Passed")
    and any($cases[]; (.name | contains("disabledCase")) and .result == "Skipped")
    and all($cases[]; (.name | contains("injectedFailure") | not))
' "$evidence/positive.json"
jq -e '
  [.. | objects | select(.nodeType == "Test Case")]
  | length == 1 and (.[0] | (.name | contains("injectedFailure")) and .result == "Failed")
' "$evidence/negative.json"
grep -F 'QUALIFICATION_SWIFT_TESTING_NEGATIVE' "$evidence/negative.log"
