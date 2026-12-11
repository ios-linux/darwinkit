"""Check two sanitized receipts collected across a hosted cold relaunch."""

import json
import re
import sys
from pathlib import Path


def require(condition, message):
    if not condition:
        raise SystemExit(message)


def status(row, name, allowed):
    value = row.get(name)
    require(type(value) is int and value in allowed, f"{name}: unexpected OSStatus {value!r}")


def rows(phase):
    receipt = json.loads((directory / f"{phase}.json").read_text())
    require(receipt["phase"] == phase and receipt["protectedData"] is True,
            f"{phase}: expected protected data to be available")
    require(receipt["bundle"] == group.split(".", 1)[1] and receipt["accessGroup"] == group,
            f"{phase}: identity mismatch")
    require(type(receipt["pid"]) is int and receipt["pid"] > 0, f"{phase}: missing PID")
    cases = receipt["cases"]
    indexed = {(row["class"], row["group"]): row for row in cases}
    require(len(cases) == len(expected) and indexed.keys() == expected, f"{phase}: incomplete matrix")
    return receipt["pid"], indexed


directory = Path(sys.argv[1])
entitlements = json.loads(Path(sys.argv[2]).read_text())
group = entitlements["application-identifier"]
require(entitlements["keychain-access-groups"] == [group], "Unexpected access groups")
expected = {(label, mode) for label in ("afterFirstUnlockDeviceOnly", "whenUnlockedDeviceOnly", "whenUnlocked")
            for mode in ("matching", "omitted")}
writer, writes = rows("write")
reader, reads = rows("reopen")
require(writer != reader, "Cold relaunch reused PID")
for key in sorted(expected):
    first, second = writes[key], reads[key]
    for name in ("add", "read", "update"):
        status(first, name, {0})
    for name in ("coldRead", "delete"):
        status(second, name, {0})
    status(second, "afterDelete", {-25300})
    for name in ("initialDigest", "updatedDigest"):
        require(re.fullmatch(r"[a-f0-9]{64}", first[name]), f"{key}: malformed digest")
    require(first["initialDigest"] != first["updatedDigest"], f"{key}: unchanged test value")
    require(first["readDigest"] == first["initialDigest"], f"{key}: initial value mismatch")
    require(second["coldReadDigest"] == first["updatedDigest"], f"{key}: cold value mismatch")
    if key[1] == "matching":
        denied = first["wrongGroup"]
        status(denied, "add", {-34018})
        for name in ("read", "update", "delete"):
            status(denied, name, {-34018, -25300})
