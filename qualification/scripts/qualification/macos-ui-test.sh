#!/usr/bin/env bash
set -euo pipefail

evidence="$RUNNER_TEMP/xcuitest-evidence"
work=$(mktemp -d "$RUNNER_TEMP/xcuitest.XXXXXX")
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

{
  printf 'commit=%s\nrun=%s\nattempt=%s\nimage=%s\n' \
    "$GITHUB_SHA" "$GITHUB_RUN_ID" "$GITHUB_RUN_ATTEMPT" "${ImageVersion:-unknown}"
  xcodebuild -version
  xcrun simctl list runtimes
} | tee "$evidence/provenance.txt"

model=iPhone-16
diagnostics=()
if [[ "${MATCHED_IOS27:-false}" == true ]]; then
  grep -Fx 'Build version 27B52' "$evidence/provenance.txt"
  runtime=$(xcrun simctl list runtimes available --json |
    jq -er '.runtimes[] | select(.buildversion == "24B8117" and (.identifier | contains("iOS"))) | .identifier')
  model=iPhone-17-Pro
  diagnostics=(-collect-test-diagnostics never)
  git ls-files -z fixtures/swiftui | xargs -0 shasum -a 256 > "$evidence/xcuitest-source.sha256"
else
  sdk=$(xcrun --sdk iphonesimulator --show-sdk-version)
  runtime="com.apple.CoreSimulator.SimRuntime.iOS-${sdk//./-}"
fi
printf 'runtime=%s\nmodel=%s\n' "$runtime" "$model" > "$evidence/runtime.txt"
device=$(xcrun simctl create QualificationUITest "com.apple.CoreSimulator.SimDeviceType.$model" "$runtime")
xcrun simctl boot "$device"
/usr/bin/time -p xcrun simctl bootstatus "$device" -b 2>&1 | tee "$evidence/boot.log"

target=QualificationUITests/QualificationUITests
args=(-project fixtures/swiftui/Qualification.xcodeproj
      -destination "platform=iOS Simulator,id=$device" -derivedDataPath "$work/derived"
      -parallel-testing-enabled NO)
if [[ "${XCUI_PLAN_TEST:-false}" == true ]]; then
  args+=(-scheme QualificationPlan -testPlan QualificationPlan)
else
  args+=(-scheme Qualification)
fi
action=test
if [[ "${MATCHED_IOS27:-false}" == true ]]; then
  /usr/bin/time -p xcodebuild "${args[@]}" build-for-testing 2>&1 | tee "$evidence/build-for-testing.log"
  action=test-without-building
fi
if [[ "${XCUI_PLAN_TEST:-false}" == true ]]; then
  plans=("$work/derived/Build/Products/"*_QualificationPlan_*.xctestrun)
  test "${#plans[@]}" -eq 1
  bash scripts/qualification/xcuitest-plan.sh "$device" "$evidence" "${plans[0]}" "" "$work"
  exit 0
fi

if [[ "${XCUI_ATTACHMENT_TEST:-false}" == true ]]; then
  name=testFailureScreenshotAttachment
  test_rc=0
  /usr/bin/time -p xcodebuild "${args[@]}" ${diagnostics[@]+"${diagnostics[@]}"} \
    -resultBundlePath "$work/attachment.xcresult" "-only-testing:$target/$name" "$action" \
    2>&1 | tee "$evidence/attachment-test.log" || test_rc=$?
  printf 'failure_exit=%s\n' "$test_rc" | tee "$evidence/attachment-test-exit.txt"
  [[ "$test_rc" == 65 ]]
  grep -F 'QUALIFICATION_SCREENSHOT_EXPECTED_FAILURE' "$evidence/attachment-test.log"
  xcrun xcresulttool get test-results tests --path "$work/attachment.xcresult" > "$evidence/attachment-cases.json"
  jq -e --arg name "$name" '[.. | objects | select(.nodeType == "Test Case")] |
    length == 1 and (.[0] | (.name | contains($name)) and .result == "Failed")' "$evidence/attachment-cases.json"
  export_dir="$work/attachments"
  xcrun xcresulttool export attachments --path "$work/attachment.xcresult" --output-path "$export_dir"
  filename=$(jq -er '[.[] | .attachments[] | select(
    (.suggestedHumanReadableName // "") | startswith("Qualification-failure-screenshot")
  ) | .exportedFileName] | if length == 1 then .[0] else error("Expected one named screenshot") end' \
    "$export_dir/manifest.json")
  python3 scripts/qualification/record-xctest-screenshot.py "$export_dir" "$export_dir/$filename" "$evidence"
  exit 0
fi
/usr/bin/time -p xcodebuild "${args[@]}" ${diagnostics[@]+"${diagnostics[@]}"} \
  -resultBundlePath "$work/pass.xcresult" "-only-testing:$target/testNativeAccessibilityAndInteraction" "$action" \
  2>&1 | tee "$evidence/success.log"
grep -Ex '\*\* TEST (EXECUTE )?SUCCEEDED \*\*' "$evidence/success.log"
xcrun xcresulttool get test-results summary --path "$work/pass.xcresult" > "$evidence/success.json"

set +e
/usr/bin/time -p xcodebuild "${args[@]}" ${diagnostics[@]+"${diagnostics[@]}"} -resultBundlePath "$work/fail.xcresult" \
  "-only-testing:$target/testInjectedFailure" test-without-building \
  2>&1 | tee "$evidence/failure.log"
test_rc=${PIPESTATUS[0]}
set -e
[[ "$test_rc" -eq 65 ]]
grep -F 'QUALIFICATION_EXPECTED_FAILURE' "$evidence/failure.log"
xcrun xcresulttool get test-results summary --path "$work/fail.xcresult" > "$evidence/failure.json"
if [[ "${MATCHED_IOS27:-false}" == true ]]; then
  for result in pass fail; do
    xcrun xcresulttool get test-results tests --path "$work/$result.xcresult" > "$evidence/$result-cases.json"
  done
  jq -e '[.. | objects | select(.nodeType == "Test Case")] |
    length == 1 and (.[0] | (.name | contains("testNativeAccessibilityAndInteraction")) and .result == "Passed")' \
    "$evidence/pass-cases.json"
  jq -e '[.. | objects | select(.nodeType == "Test Case")] |
    length == 1 and (.[0] | (.name | contains("testInjectedFailure")) and .result == "Failed")' \
    "$evidence/fail-cases.json"
fi
