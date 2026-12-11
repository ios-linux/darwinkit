#!/usr/bin/env bash
set -euo pipefail

device=$1
evidence=$2
platform="${QUALIFICATION_XCTEST_PLATFORMS:-/mnt/qualification/Xcode.app/Contents/Developer/Platforms}"
fixture="$PWD/fixtures/swift-logic-tests"
selector='QualificationLogicTests/SwiftTestingCounter/injectedFailure()'
work=$(mktemp -d "$RUNNER_TEMP/swiftpm-tests.XXXXXX")
trap 'rm -rf "$work"' EXIT
mkdir -p "$evidence"

{
  sha256sum "$fixture/Package.swift" "$fixture"/Sources/QualificationLogic/*.swift \
    "$fixture"/Tests/QualificationLogicTests/*.swift
  swift --version
} > "$evidence/provenance.log"

args=(dev test --xctest "$fixture" --phone "$device" -- --platform "$platform" --timeout 180)
positive=0
negative=0
/usr/bin/time -p timeout 540 x86sim "${args[@]}" --skip-testing "$selector" \
  --out "$work/positive" --junit "$evidence/positive.xml" \
  --json "$evidence/positive.json" 2>&1 | tee "$evidence/positive.log" || positive=$?
/usr/bin/time -p timeout 360 x86sim "${args[@]}" --only-testing "$selector" \
  --out "$work/negative" --junit "$evidence/negative.xml" \
  --json "$evidence/negative.json" 2>&1 | tee "$evidence/negative.log" || negative=$?
xctest_negative=0
# Evaluate the fault-enabled manifest in a fresh package directory.
fault_fixture="$work/swift-logic-tests"
mkdir "$fault_fixture"
cp -R "$fixture"/{Package.swift,Sources,Tests} "$fault_fixture/"
args=(dev test --xctest "$fault_fixture" --phone "$device" -- --platform "$platform" --timeout 180)
QUALIFICATION_SWIFTPM_FAULTS=true /usr/bin/time -p timeout 360 x86sim "${args[@]}" \
  --only-testing 'QualificationLogicTests/RunnerFailureTests/testInjectedAssertion' \
  --out "$work/xctest-negative" --junit "$evidence/xctest-negative.xml" \
  2>&1 | tee "$evidence/xctest-negative.log" || xctest_negative=$?
printf 'positive_exit=%s\nnegative_exit=%s\nxctest_negative_exit=%s\n' "$positive" "$negative" "$xctest_negative" | tee "$evidence/exit.txt"
[[ "$positive" == 0 && "$negative" == 1 && "$xctest_negative" == 1 ]]

python3 -E - "$evidence" <<'PY'
from pathlib import Path
import sys
import xml.etree.ElementTree as ET

evidence = Path(sys.argv[1])

def test_cases(name):
    root = ET.parse(evidence / name)
    return {item.attrib["name"].removesuffix("()"): item for item in root.findall(".//testcase")}

positive = test_cases("positive.xml")
for name in ("testCounterAdvancesWithXCTest", "counterAdvancesWithSwiftTesting"):
    assert not list(positive[name]), f"{name} had an unexpected result"
assert positive["disabledCase"].find("skipped") is not None
assert "injectedFailure" not in positive
negative = test_cases("negative.xml")
assert set(negative) == {"injectedFailure"}
failure = negative["injectedFailure"].find("failure")
assert failure is not None and "QUALIFICATION_SWIFT_TESTING_NEGATIVE" in ET.tostring(failure, encoding="unicode")
cases = ET.parse(evidence / "xctest-negative.xml").findall(".//testcase")
assert len(cases) == 1 and cases[0].get("name") == "testInjectedAssertion"
failure = cases[0].find("failure")
assert failure is not None and "QUALIFICATION_XCTEST_ASSERTION_NEGATIVE" in ET.tostring(failure, encoding="unicode")
PY
