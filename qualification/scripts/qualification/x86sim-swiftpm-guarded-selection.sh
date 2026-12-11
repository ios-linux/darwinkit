#!/usr/bin/env bash
set -euo pipefail

device=$1
evidence=$2
platform=/mnt/qualification/Xcode.app/Contents/Developer/Platforms
fixture="$PWD/fixtures/swift-logic-tests"
work=$(mktemp -d "$RUNNER_TEMP/swiftpm-guarded.XXXXXX")
trap 'rm -rf "$work"' EXIT
mkdir -p "$evidence"

verify_selection() {
  local label=$1 selector=$2 expected=$3
  local engine_status=0
  /usr/bin/time -p timeout 360 x86sim dev test --xctest "$fixture" --phone "$device" -- \
    --platform "$platform" --timeout 120 --only-testing "$selector" \
    --out "$work/$label" --junit "$evidence/$label.xml" \
    2>&1 | tee "$evidence/$label.log" || engine_status=$?

  local guarded_status=$engine_status
  if ((engine_status == 0)); then
    python3 scripts/qualification/require-junit-execution.py "$evidence/$label.xml" \
      2>&1 | tee "$evidence/$label-guard.log" || guarded_status=$?
  fi
  printf '%s_engine_exit=%s\n%s_guarded_exit=%s\n' \
    "$label" "$engine_status" "$label" "$guarded_status" | tee -a "$evidence/exits.txt"
  [[ "$engine_status" == 0 && "$guarded_status" == "$expected" ]]
}

verify_selection selected 'QualificationLogicTests/XCTestCounter/testCounterAdvancesWithXCTest' 0
grep -F 'name="testCounterAdvancesWithXCTest"' "$evidence/selected.xml"
verify_selection empty 'QualificationLogicTests/NonexistentSuite/nonexistentCase' 1
grep -Fx 'JUnit reports zero executed tests.' "$evidence/empty-guard.log"
