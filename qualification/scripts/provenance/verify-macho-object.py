"""Verify 64-bit Mach-O type, CPU and LC_BUILD_VERSION on fixture objects."""

import hashlib
import json
from pathlib import Path
import struct
import sys


def inspect(path: Path, expected_cpu: int, expected_platform: int) -> dict:
    data = path.read_bytes()
    magic, cpu, _, file_type, command_count, command_size, _, _ = struct.unpack_from(
        "<8I", data
    )
    if (magic, cpu, file_type) != (0xFEEDFACF, expected_cpu, 1):
        raise ValueError(f"{path.name}: wrong Mach-O format, CPU or type")

    offset = 32
    limit = offset + command_size
    if limit > len(data):
        raise ValueError(f"{path.name}: truncated load commands")
    platform = minimum_os = sdk = None
    for _ in range(command_count):
        kind, size = struct.unpack_from("<2I", data, offset)
        if size < 8 or offset + size > limit:
            raise ValueError(f"{path.name}: invalid load command")
        if kind == 0x32:
            if size < 24 or platform is not None:
                raise ValueError(f"{path.name}: invalid LC_BUILD_VERSION")
            platform, minimum_os, sdk, _ = struct.unpack_from("<4I", data, offset + 8)
        offset += size

    if offset != limit or platform != expected_platform or minimum_os != 17 << 16:
        raise ValueError(f"{path.name}: invalid platform or minimum OS version")
    return {
        "file": path.name,
        "format": "Mach-O MH_OBJECT",
        "cpu": cpu,
        "platform": platform,
        "minimum_os_packed": minimum_os,
        "sdk_packed": sdk,
        "sha256": hashlib.sha256(data).hexdigest(),
    }


root = Path(sys.argv[1])
targets = {
    "arm64-apple-ios17.0": (0x0100000C, 2),
    "arm64-apple-ios17.0-simulator": (0x0100000C, 7),
    "x86_64-apple-ios17.0-simulator": (0x01000007, 7),
}
print(json.dumps([inspect(root / f"{target}.o", *ids) for target, ids in targets.items()], indent=2))
