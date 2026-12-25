#!/usr/bin/env python3
"""Parse rcodesign notary-submit output into submission_id and final status cleanly (Linux + Windows)."""
from __future__ import annotations

import argparse
import json
from pathlib import Path
import re
import sys

UUID_RE = r"[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}"
SUBMISSION_PATTERNS = (
    re.compile(rf"created\s+submission\s+ID[:=\s]+({UUID_RE})", re.IGNORECASE),
    re.compile(rf"submission(?:\s+ID)?[:=\s]+({UUID_RE})", re.IGNORECASE),
    re.compile(rf"\b({UUID_RE})\b", re.IGNORECASE),
)
STATUS_RE = re.compile(
    r'(?:notarization\s+)?status[:=\s]+"?(Accepted|Invalid|Rejected|In Progress)"?\b',
    re.IGNORECASE,
)


def parse_notary_log(text: str, *, issuer_id: str = "") -> tuple[str, str]:
    """Return `(submission_id, status)` without false-positive bare 'accepted' matching."""
    excluded = issuer_id.strip().lower()
    submission_id = ""
    for pat in SUBMISSION_PATTERNS:
        for m in pat.finditer(text):
            cand = m.group(1)
            if excluded and cand.lower() == excluded:
                continue
            submission_id = cand
            break
        if submission_id:
            break

    matches = STATUS_RE.findall(text)
    if matches:
        raw_status = matches[-1].strip().lower()
        status_map = {
            "accepted": "Accepted",
            "invalid": "Invalid",
            "rejected": "Rejected",
            "in progress": "In Progress",
        }
        status = status_map.get(raw_status, raw_status.title())
    elif re.search(r"\bnotarization\s+succeeded\b", text, re.IGNORECASE):
        status = "Accepted"
    else:
        status = "Failed"

    return submission_id, status


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description="Parse rcodesign notary-submit log output.")
    ap.add_argument("log_file", type=Path, help="Path to notary-submit log file")
    ap.add_argument("--issuer-id", default="", help="App Store Connect API Issuer UUID to exclude")
    ap.add_argument("--json", action="store_true", help="Print JSON object instead of KEY=VALUE lines")
    args = ap.parse_args(argv)

    text = args.log_file.read_text(encoding="utf-8", errors="replace") if args.log_file.is_file() else ""
    sub_id, status = parse_notary_log(text, issuer_id=args.issuer_id)
    if args.json:
        print(json.dumps({"submission_id": sub_id, "status": status}))
    else:
        print(f"submission_id={sub_id}")
        print(f"status={status}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
