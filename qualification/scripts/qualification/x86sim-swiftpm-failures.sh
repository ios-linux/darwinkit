#!/usr/bin/env bash
set -euo pipefail

device=$1
evidence=$2
platform=/mnt/qualification/Xcode.app/Contents/Developer/Platforms
fixture="$PWD/fixtures/swift-logic-tests"
work=$(mktemp -d "$RUNNER_TEMP/swiftpm-failures.XXXXXX")
trap 'rm -rf "$work"' EXIT
mkdir -p "$evidence"
export QUALIFICATION_SWIFTPM_FAULTS=true

{
  sha256sum "$fixture/Package.swift" "$fixture/Tests/QualificationLogicTests/RunnerFailureTests.swift"
  swift --version
} > "$evidence/provenance.log"

args=(dev test --xctest "$fixture" --phone "$device" -- --platform "$platform" --timeout 110)
run_case() {
  local label=$1 selector=$2 host_deadline=$3 result=0
  shift 3
  /usr/bin/time -p timeout "$host_deadline" x86sim "${args[@]}" --only-testing "$selector" \
    --out "$work/$label" --junit "$evidence/$label.xml" --json "$evidence/$label.json" "$@" \
    2>&1 | tee "$evidence/$label.log" || result=$?
  printf '%s_exit=%s\n' "$label" "$result" | tee -a "$evidence/exit.txt"
}

run_case crash 'QualificationLogicTests/RunnerFailureTests/testFixtureCrashes' 420
run_case timeout 'QualificationLogicTests/RunnerFailureTests/testFixtureExceedsAllowance' 210 \
  --test-timeouts-enabled YES --default-test-execution-time-allowance 60 --maximum-test-execution-time-allowance 60
run_case empty 'QualificationLogicTests/NonexistentSuite/nonexistentCase' 160

python3 - "$evidence" <<'PY'
import re
import sys
from pathlib import Path
import xml.etree.ElementTree as ET

directory = Path(sys.argv[1])
exits = dict(line.split("=") for line in (directory / "exit.txt").read_text().splitlines())
verified = True
for label, case, diagnostic in (
    ("crash", "testFixtureCrashes", r"Crash:|SIGILL|SIGTRAP|unexpected exit"),
    ("timeout", "testFixtureExceedsAllowance", r"execution time allowance|timed out"),
):
    filename = directory / f"{label}.xml"
    classified = False
    if filename.exists():
        root = ET.parse(filename).getroot()
        for item in root.findall(".//testcase"):
            if item.get("name") == case and any(result.tag in ("failure", "error") for result in item):
                classified = re.search(diagnostic, ET.tostring(item, encoding="unicode"), re.IGNORECASE) is not None
    runner_output = (directory / f"{label}.log").read_text()
    started = re.search(
        rf"^Test Case '-\[[^\]]+ {re.escape(case)}\]' started\.$",
        runner_output,
        re.MULTILINE,
    ) is not None
    passed = exits[f"{label}_exit"] == "1" and classified and started
    print(f"{label}: {'verified' if passed else 'unverified'}, exit={exits[f'{label}_exit']}, test_started={started}, classified_in_junit={classified}")
    verified &= passed

filename = directory / "empty.xml"
case_count = len(ET.parse(filename).getroot().findall(".//testcase")) if filename.exists() else 0
empty_result = (directory / "empty.log").read_text()
empty_diagnostic = re.search(
    r"no test matched|no matching tests|no selected tests",
    empty_result,
    re.IGNORECASE,
) is not None
rejected = exits["empty_exit"] not in ("0", "124", "137") and case_count == 0 and empty_diagnostic
print(f"empty_selection: {'verified rejection' if rejected else 'unverified rejection'}, exit={exits['empty_exit']}, cases={case_count}")
sys.exit(0 if verified and rejected else 1)
PY
