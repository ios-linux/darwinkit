"""Publish only the named screenshot from the original synthetic XCUITest."""

from hashlib import sha256
import json
from pathlib import Path
import struct
import sys


directory, screenshot, evidence = map(Path, sys.argv[1:])
screenshot = screenshot.resolve(strict=True)
if not screenshot.is_relative_to(directory.resolve(strict=True)) or not screenshot.is_file():
    raise SystemExit("The named XCTest attachment is outside the job's attachment directory.")
if not 128 <= screenshot.stat().st_size <= 25_000_000:
    raise SystemExit("The named XCTest screenshot has an unexpected size.")

payload = screenshot.read_bytes()
if payload[:16] != b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR":
    raise SystemExit("The named XCTest screenshot is not a PNG with an IHDR.")
width, height = struct.unpack(">II", payload[16:24])
if not 1 <= width <= 8192 or not 1 <= height <= 8192:
    raise SystemExit("The named XCTest screenshot has invalid dimensions.")

output = evidence / "qualification-failure-screenshot.png"
output.write_bytes(payload)
summary = {
    "test": "testFailureScreenshotAttachment",
    "attachment": "Qualification-failure-screenshot",
    "bytes": len(payload),
    "width": width,
    "height": height,
    "sha256": sha256(payload).hexdigest(),
}
(evidence / "attachment-screenshot.json").write_text(json.dumps(summary, indent=2) + "\n")
