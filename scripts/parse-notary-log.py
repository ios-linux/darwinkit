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
    re.compile(rf'"(?:submission[_-]?id|id)"\s*:\s*"({UUID_RE})"', re.IGNORECASE),
)
BARE_UUID_RE = re.compile(rf"\b({UUID_RE})\b", re.IGNORECASE)
STATUS_RE = re.compile(
    r'"?(?:notarization\s+)?status"?\s*[:=]\s*"?(Accepted|Invalid|Rejected|In Progress)"?(?=\W|$)',
    re.IGNORECASE,
)

STATUS_MAP = {
    "accepted": "Accepted",
    "invalid": "Invalid",
    "rejected": "Rejected",
    "in progress": "In Progress",
}


def _normalize_status(raw: str) -> str:
    low = raw.strip().lower()
    return STATUS_MAP.get(low, raw.strip().title())


def _extract_from_json(text: str, excluded: str) -> tuple[str, str]:
    """Parse whole-document or line-delimited JSON payloads from rcodesign / notarytool."""
    sub_id = ""
    status = ""

    def _visit(obj: object) -> None:
        nonlocal sub_id, status
        if isinstance(obj, dict):
            for key in ("submission_id", "submissionId", "id"):
                val = obj.get(key)
                if isinstance(val, str) and re.fullmatch(UUID_RE, val.strip()):
                    cand = val.strip()
                    if not (excluded and cand.lower() == excluded) and not sub_id:
                        sub_id = cand
            st = obj.get("status")
            if isinstance(st, str) and st.strip().lower() in STATUS_MAP:
                status = _normalize_status(st)
            for v in obj.values():
                if isinstance(v, (dict, list)):
                    _visit(v)
        elif isinstance(obj, list):
            for item in obj:
                _visit(item)

    stripped = text.strip()
    if stripped.startswith("{") or stripped.startswith("["):
        try:
            _visit(json.loads(stripped))
        except json.JSONDecodeError:
            pass
    if not status or not sub_id:
        for line in text.splitlines():
            s = line.strip()
            if s.startswith("{") and s.endswith("}"):
                try:
                    _visit(json.loads(s))
                except json.JSONDecodeError:
                    continue
    return sub_id, status


def parse_notary_log(text: str, *, issuer_id: str = "") -> tuple[str, str]:
    """Return `(submission_id, status)` without false-positive bare 'accepted' matching."""
    excluded = issuer_id.strip().lower()
    json_sub_id, json_status = _extract_from_json(text, excluded)

    submission_id = json_sub_id
    if not submission_id:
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
    if json_status:
        status = json_status
    elif matches:
        status = _normalize_status(matches[-1])
    elif re.search(r"\bnotarization\s+succeeded\b", text, re.IGNORECASE):
        status = "Accepted"
    else:
        status = "Failed"

    # Only fall back to an unlabeled bare UUID when a real notarization status was reported,
    # never misattributing an unrelated request/error UUID on a failed submission.
    if not submission_id and status != "Failed":
        for m in BARE_UUID_RE.finditer(text):
            cand = m.group(1)
            if excluded and cand.lower() == excluded:
                continue
            submission_id = cand
            break

    return submission_id, status


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description="Parse rcodesign notary-submit log output.")
    ap.add_argument("log_file", type=Path, help="Path to notary-submit log file")
    ap.add_argument("--issuer-id", default="", help="App Store Connect API Issuer UUID to exclude")
    ap.add_argument("--json", action="store_true", help="Print JSON object instead of KEY=VALUE lines")
    args = ap.parse_args(argv)

    if not args.log_file.is_file():
        print(f"parse-notary-log: log file not found: {args.log_file}", file=sys.stderr)
        return 1
    text = args.log_file.read_text(encoding="utf-8", errors="replace")
    sub_id, status = parse_notary_log(text, issuer_id=args.issuer_id)
    if args.json:
        print(json.dumps({"submission_id": sub_id, "status": status}))
    else:
        print(f"submission_id={sub_id}")
        print(f"status={status}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
