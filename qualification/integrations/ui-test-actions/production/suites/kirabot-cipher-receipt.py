"""Bind the SQLite3MC diagnostic result to the verified Option A handoff."""

from hashlib import file_digest
import json
from pathlib import Path
import sys

from qualification_uita import dump

raw, output, app_sha, probe, link = sys.argv[1:]
text = Path(raw).read_text()


def parse_probe_payload(raw_text):
    stripped = raw_text.strip()
    if not stripped:
        raise SystemExit("SQLite3MC guest diagnostic produced empty output")
    try:
        return json.loads(stripped)
    except json.JSONDecodeError:
        pass
    # x86Sim's `spawn` merges guest stderr into stdout via dup2(1, 2), so arm64host/simshim
    # translator lines can surround the single JSON receipt line. Require exactly one JSON
    # object line and reject any non-diagnostic extra lines.
    allowed_prefixes = ("arm64host:", "simshim:")
    parsed = []
    for line in raw_text.splitlines():
        item = line.strip()
        if not item:
            continue
        if item.startswith("{"):
            try:
                parsed.append(json.loads(item))
            except json.JSONDecodeError as exc:
                raise SystemExit("Malformed SQLite3MC guest JSON line") from exc
        elif not item.startswith(allowed_prefixes):
            raise SystemExit("Unexpected non-diagnostic line in SQLite3MC guest output")
    if len(parsed) != 1:
        raise SystemExit("Expected exactly one SQLite3MC guest JSON receipt line")
    return parsed[0]


payload = parse_probe_payload(text)
expected = {
    "engine": "SQLite3MultipleCiphers",
    "cipher": "sqlcipher",
    "legacy": 4,
    "fts5_match": True,
    "correct_key_reads_canary": True,
    "wrong_key_denied": True,
    "no_key_denied": True,
}
if (type(payload) is not dict or payload.keys() != expected.keys() or
        any(type(payload[key]) is not type(value) or payload[key] != value
            for key, value in expected.items())):
    raise SystemExit("Unexpected SQLite3MC guest result")

linkage = json.loads(Path(link).read_text())
if linkage["app_sha256"] != app_sha:
    raise SystemExit("SQLite3MC guest result does not match the app handoff")
with Path(probe).open("rb") as handle:
    probe_sha = file_digest(handle, "sha256").hexdigest()
dump(Path(output), {**payload, "app_sha256": app_sha, "probe_sha256": probe_sha,
                    "archive_sha256": linkage["archive_sha256"], "runtime": "x86sim"})
