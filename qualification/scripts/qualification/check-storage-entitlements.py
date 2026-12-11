"""Verify simulator app entitlements in a Mach-O section or its signature."""

import json
import plistlib
import struct
import sys
from pathlib import Path


def load_commands(binary):
    magic, _, _, _, command_count, _, _, _ = struct.unpack_from("<8I", binary)
    if magic != 0xFEEDFACF:
        raise SystemExit("Expected a thin 64-bit little-endian Mach-O")
    offset = 32
    for _ in range(command_count):
        command, size = struct.unpack_from("<2I", binary, offset)
        if size < 8 or offset + size > len(binary):
            raise SystemExit("Malformed Mach-O load command")
        yield command, binary[offset : offset + size]
        offset += size


def section_entitlements(binary):
    for command, payload in load_commands(binary):
        if command != 0x19:  # LC_SEGMENT_64
            continue
        count, = struct.unpack_from("<I", payload, 64)
        for index in range(count):
            name, segment, _, size, offset = struct.unpack_from("<16s16sQQI", payload, 72 + index * 80)
            if (segment.rstrip(b"\0"), name.rstrip(b"\0")) == (b"__TEXT", b"__entitlements"):
                return plistlib.loads(binary[offset : offset + size])
    raise SystemExit("The simulator __TEXT,__entitlements section is absent")


def signature_entitlements(binary):
    for command, payload in load_commands(binary):
        if command == 0x1D:  # LC_CODE_SIGNATURE
            offset, size = struct.unpack_from("<2I", payload, 8)
            signature = binary[offset : offset + size]
            break
    else:
        raise SystemExit("Code signature load command is absent")

    magic, total_size, slot_count = struct.unpack_from(">3I", signature)
    if magic != 0xFADE0CC0 or total_size > len(signature):
        raise SystemExit("Expected an embedded signature superblob")
    for index in range(slot_count):
        slot, start = struct.unpack_from(">2I", signature, 12 + index * 8)
        if slot == 5:  # CSSLOT_ENTITLEMENTS
            magic, size = struct.unpack_from(">2I", signature, start)
            if magic != 0xFADE7171 or not 8 < size <= total_size - start:
                raise SystemExit("Malformed XML entitlement slot")
            return plistlib.loads(signature[start + 8 : start + size])
    raise SystemExit("XML entitlements are absent from the code signature")


binary = Path(sys.argv[1]).read_bytes()
expected = plistlib.loads(Path(sys.argv[2]).read_bytes())
read_entitlements = {"section": section_entitlements, "signature": signature_entitlements}[sys.argv[3]]
entitlements = read_entitlements(binary)
print(json.dumps(entitlements, indent=2, sort_keys=True))
if any(entitlements.get(key) != value for key, value in expected.items()):
    raise SystemExit("Embedded fixture entitlements differ from the requested app identity and group")
