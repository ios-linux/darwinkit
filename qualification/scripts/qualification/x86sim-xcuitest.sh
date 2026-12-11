#!/usr/bin/env bash
set -euo pipefail

device=$1
evidence=$2
input="$RUNNER_TEMP/xctest-input"
plan=$(find "$input/Products" -maxdepth 1 -name '*.xctestrun' -print -quit)
test -n "$plan"
cp "$input/fixture-revision.txt" "$evidence/xcuitest-fixture-revision.txt"
if [[ -s "$input/xcuitest-source.sha256" ]]; then
  sha256sum --check "$input/xcuitest-source.sha256"
  cp "$input/xcuitest-source.sha256" "$evidence/xcuitest-source.sha256"
fi
target=QualificationUITests/QualificationUITests
args=("$device" --xctestrun "$plan" --platform "$input/Platforms" --timeout 360)

if [[ "${XCUI_PLAN_TEST:-false}" == true ]]; then
  bash scripts/qualification/xcuitest-plan.sh "$device" "$evidence" "$plan" "$input/Platforms" "$input"
  exit 0
fi

if [[ "${XCUI_ATTACHMENT_TEST:-false}" == true ]]; then
  name=testFailureScreenshotAttachment
  work="$input/attachment-test"
  failure=0
  /usr/bin/time -p timeout 540 x86sim test "${args[@]}" \
    --only-testing "$target/$name" --out "$work" --result-bundle "$input/attachment.xcresult" \
    --junit "$evidence/attachment-test.xml" 2>&1 | tee "$evidence/attachment-test.log" || failure=$?
  printf 'failure_exit=%s\n' "$failure" | tee "$evidence/attachment-test-exit.txt"
  [[ "$failure" == 1 ]]
  grep -F 'QUALIFICATION_SCREENSHOT_EXPECTED_FAILURE' "$evidence/attachment-test.xml"
  test -s "$input/attachment.xcresult/Info.plist"
  screenshot=$(jq -er --arg name "$name" '[.. | objects | select(
    .result == "failed" and ((.name // "") | tostring | startswith($name))
  ) | .attachments[]? | select(.name == "Qualification-failure-screenshot" and .type == "public.png") |
    .path] | if length == 1 then .[0] else error("Expected one named screenshot for the failing case") end' "$work/results.json")
  python3 scripts/qualification/record-xctest-screenshot.py "$work" "$screenshot" "$evidence"
  exit 0
fi

success=0
failure=0
printf 'interaction_start=%s\n' "$(date -u +%FT%TZ)"
/usr/bin/time -p timeout 540 x86sim test "${args[@]}" \
  --only-testing "$target/testNativeAccessibilityAndInteraction" \
  --out "$input/success" --junit "$evidence/xcuitest-success.xml" \
  2>&1 | tee "$evidence/xcuitest-success.log" || success=$?
printf 'negative_control_start=%s\n' "$(date -u +%FT%TZ)"
/usr/bin/time -p timeout 540 x86sim test "${args[@]}" \
  --only-testing "$target/testInjectedFailure" \
  --out "$input/failure" --junit "$evidence/xcuitest-failure.xml" \
  2>&1 | tee "$evidence/xcuitest-failure.log" || failure=$?
printf 'success_exit=%s\nfailure_exit=%s\n' "$success" "$failure" | tee "$evidence/xcuitest-exit.txt"
[[ "$success" == 0 && "$failure" == 1 ]]
python3 scripts/qualification/require-junit-execution.py "$evidence/xcuitest-success.xml"
grep -F 'testNativeAccessibilityAndInteraction' "$evidence/xcuitest-success.xml"
grep -F 'QUALIFICATION_EXPECTED_FAILURE' "$evidence/xcuitest-failure.xml"
