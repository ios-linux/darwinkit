#!/usr/bin/env bash
set -euo pipefail

device=$1
evidence=$2
plan=$3
platform=$4
work=$5
bundle=org.ioslinuxqualification.reference.uitests.xctrunner
test_name=testPlanSelectionAndRetry
test -s "$plan"

python3 - "$plan" <<'CHECK_TEST_PLAN' | tee "$evidence/test-plan-configurations.json"
import json
import plistlib
import sys

with open(sys.argv[1], "rb") as source:
    plan = plistlib.load(source)
version = plan["__xctestrun_metadata__"]["FormatVersion"]
enabled = [entry for entry in plan["TestConfigurations"] if entry.get("IsEnabled", True)]
names = sorted(entry["Name"] for entry in enabled)
assert version == 2 and names == ["Retry", "Stable"], (version, names)
for entry in enabled:
    targets = entry["TestTargets"]
    expected_value = entry["Name"].lower()
    assert len(targets) == 1 and targets[0]["BlueprintName"] == "QualificationUITests"
    assert targets[0]["EnvironmentVariables"]["QUALIFICATION_TEST_CONFIGURATION"] == expected_value
print(json.dumps({"format_version": version, "enabled_configurations": names}))
CHECK_TEST_PLAN

if [[ "$(uname -s)" == Darwin ]]; then
  sim=(xcrun simctl get_app_container "$device")
  args=(-xctestrun "$plan" -destination "platform=iOS Simulator,id=$device"
        -parallel-testing-enabled NO -collect-test-diagnostics never)
  /usr/bin/time -p xcodebuild "${args[@]}" -only-test-configuration Stable \
    -resultBundlePath "$work/plan-stable.xcresult" test-without-building 2>&1 |
    tee "$evidence/test-plan-stable.log"
else
  sim=(timeout 25 x86sim --phone "$device" get_app_container)
  args=("$device" --xctestrun "$plan" --platform "$platform" --timeout 360)
  /usr/bin/time -p timeout 540 x86sim test "${args[@]}" --only-test-configuration Stable \
    --out "$work/plan-stable" --junit "$evidence/test-plan-stable.xml" 2>&1 |
    tee "$evidence/test-plan-stable.log"
fi
stable_container=$("${sim[@]}" "$bundle" data)
test -s "$stable_container/Documents/qualification-plan-stable.txt"
test ! -e "$stable_container/Documents/qualification-plan-first.txt"

if [[ "$(uname -s)" == Darwin ]]; then
  /usr/bin/time -p xcodebuild "${args[@]}" -skip-test-configuration Stable \
    -retry-tests-on-failure -test-iterations 2 -test-repetition-relaunch-enabled YES \
    -resultBundlePath "$work/plan-retry.xcresult" test-without-building 2>&1 |
    tee "$evidence/test-plan-retry.log"
  for selection in stable retry; do
    xcrun xcresulttool get test-results tests --path "$work/plan-$selection.xcresult" |
      jq -e --arg name "$test_name" '
        [.. | objects | select(.nodeType == "Test Case") | {name, result}] |
        if length == 1 and (.[0] | (.name | contains($name)) and (.result | startswith("Passed")))
        then . else error("Expected one passing XCTest case") end
      ' | tee "$evidence/test-plan-$selection.json"
  done
else
  /usr/bin/time -p timeout 540 x86sim test "${args[@]}" --skip-test-configuration Stable \
    --retry-tests-on-failure --test-iterations 2 --test-repetition-relaunch \
    --out "$work/plan-retry" --junit "$evidence/test-plan-retry.xml" 2>&1 |
    tee "$evidence/test-plan-retry.log"
  for selection in Stable Retry; do
    label=${selection,,}
    jq -e --arg configuration "$selection" --arg name "$test_name" '
      [.targets[] | {configuration, tests: [.tests[] | {name, result, iterations:
        [(.iterations // [])[] | {iteration, result}]}]}] |
      if length == 1 and (.[0] | .configuration == $configuration and (.tests | length == 1) and
          (.tests[0] | (.name | startswith($name)) and .result == "passed" and
          (.iterations == (if $configuration == "Retry" then
            [{iteration: 1, result: "failed"}, {iteration: 2, result: "passed"}] else [] end))))
      then . else error("Unexpected test plan selection or attempt verdict") end
    ' "$work/plan-$label/results.json" | tee "$evidence/test-plan-$label.json"
  done
fi
grep -F 'QUALIFICATION_PLAN_FIRST_ATTEMPT' "$evidence/test-plan-retry.log"
if [[ "$(uname -s)" == Darwin ]]; then
  python3 - "$evidence/test-plan-retry.log" <<'CHECK_APPLE_RUNNER_RETRY' | tee "$evidence/test-plan-runner-reuse.json"
import json
from pathlib import Path
import re
import sys

retry_log = Path(sys.argv[1]).read_text()
pids = [int(pid) for pid in re.findall(
    r"QualificationUITests-Runner\[(\d+):\d+\].*Running tests", retry_log
)]
assert len(pids) == 2 and len(set(pids)) == 2, pids
# The selected test verifies the Stable marker on both attempts and reads the first PID on retry.
print(json.dumps({"test_runner_data_persisted": True, "retry_runner_processes": pids}))
CHECK_APPLE_RUNNER_RETRY
  exit 0
fi
# The test proves that runner data survives across configurations and attempts.
# Collect independent PIDs from x86Sim's two native runner launch records.
jq -e '
  [.targets[0].runs[].pid] as $pids |
  if ($pids | length) == 2 and ($pids | unique | length) == 2 and
      all($pids[]; type == "number" and . > 1 and . == floor)
  then {test_runner_data_persisted:true, retry_runner_processes:$pids}
  else error("Expected exactly two distinct XCTest runner PIDs")
  end
' "$work/plan-retry/results.json" | tee "$evidence/test-plan-runner-reuse.json"
