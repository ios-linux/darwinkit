"""Assert the architecture and target platform of a synthetic Mach-O executable."""

import hashlib
from pathlib import Path
import struct
import sys

path, arch, platform = sys.argv[1:]
data = Path(path).read_bytes()
magic, cpu, _, kind, count, size, _, _ = struct.unpack_from("<8I", data)
expected_cpu = {"arm64": 0x0100000C, "x86_64": 0x01000007}[arch]
if (magic, cpu, kind) != (0xFEEDFACF, expected_cpu, 2):
    sys.exit("Wrong Mach-O format, architecture or executable type")

offset = 32
limit = offset + size
build_versions = []
for _ in range(count):
    command, length = struct.unpack_from("<2I", data, offset)
    if length < 8 or offset + length > min(limit, len(data)):
        sys.exit("Invalid load command")
    if command == 0x32:
        build_versions.append(struct.unpack_from("<3I", data, offset + 8))
    offset += length
if offset != limit or build_versions != [(int(platform), 17 << 16, 17 << 16)]:
    sys.exit(f"Unexpected build version: {build_versions}")
print(f"{Path(path).name} {arch} platform={platform} sha256={hashlib.sha256(data).hexdigest()}")
