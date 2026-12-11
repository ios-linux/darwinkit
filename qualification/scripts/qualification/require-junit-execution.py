"""Fail a nominally successful CI invocation that lacks passing executed tests."""

from pathlib import Path
import sys
import xml.etree.ElementTree as ET

report = Path(sys.argv[1])
try:
    root = ET.parse(report).getroot()
except (OSError, ET.ParseError) as error:
    raise SystemExit(f"Invalid or missing JUnit report: {error}")

if root.tag not in ("testsuite", "testsuites"):
    raise SystemExit("Expected a JUnit testsuite or testsuites report.")

executed = [case for case in root.findall(".//testcase") if case.find("skipped") is None]
if not executed:
    raise SystemExit("JUnit reports zero executed tests.")
if any(case.find("failure") is not None or case.find("error") is not None for case in executed):
    raise SystemExit("JUnit reports failed or errored tests.")
print(f"JUnit verified {len(executed)} passing, executed tests.")
