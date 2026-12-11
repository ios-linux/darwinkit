#!/usr/bin/env bash
set -euo pipefail

device=$1
evidence=$2
platform=/mnt/qualification/Xcode.app/Contents/Developer/Platforms
fixture="$PWD/fixtures/swift-logic-tests"
work=$(mktemp -d "$RUNNER_TEMP/swiftpm-cancellation.XXXXXX")
trap 'rm -rf "$work"' EXIT
mkdir -p "$evidence"
export QUALIFICATION_SWIFTPM_FAULTS=true

sha256sum "$fixture"/Package.swift "$fixture"/Tests/QualificationLogicTests/{RunnerFailureTests,CounterTests}.swift \
  > "$evidence/source.txt"
args=(dev test --xctest "$fixture" --phone "$device" -- --platform "$platform" --timeout 180)
python3 scripts/qualification/interrupt-running-xctest.py "$evidence" x86sim "${args[@]}" \
  --only-testing QualificationLogicTests/RunnerFailureTests/testFixtureExceedsAllowance \
  --out "$work/interrupted" --junit "$evidence/interrupted.xml"

/usr/bin/time -p timeout 660 x86sim "${args[@]}" \
  --only-testing QualificationLogicTests/XCTestCounter/testCounterAdvancesWithXCTest \
  --out "$work/recovery" --junit "$evidence/recovery.xml" 2>&1 | tee "$evidence/recovery.log"
python3 scripts/qualification/require-junit-execution.py "$evidence/recovery.xml"
python3 - "$evidence" <<'PY'
import json
from pathlib import Path
import sys
from xml.etree import ElementTree as ET

evidence = Path(sys.argv[1])
case, = ET.parse(evidence / "recovery.xml").findall(".//testcase")
assert case.get("name") == "testCounterAdvancesWithXCTest" and not list(case)
record = json.loads((evidence / "interruption.json").read_text())
record["recovered_with_one_passing_case_on_same_guest"] = True
(evidence / "cancellation-verification.json").write_text(json.dumps(record, indent=2) + "\n")
PY
