"""Verify a thin Mach-O image's CPU and its LC_BUILD_VERSION directly.

Usage: macho.py PATH PLATFORM [FILETYPE] [--arch arm64|x86_64]
"""
import struct
import sys
from pathlib import Path

CPUS = {"arm64": 0x0100000c, "x86_64": 0x01000007}


def require(condition, message):
    if not condition:
        sys.exit(f"{path} {message}")


args = sys.argv[1:]
arch = "arm64"
if "--arch" in args:
    i = args.index("--arch")
    if i + 1 >= len(args):
        sys.exit("--arch needs a value: " + ", ".join(CPUS))
    arch = args[i + 1]
    del args[i:i + 2]
if arch not in CPUS:
    sys.exit(f"Unsupported --arch {arch!r}; supported: {', '.join(CPUS)}")
path = Path(args[0])
expected_platform = int(args[1])
data = path.read_bytes()
require(len(data) >= 32, "has a truncated Mach-O header")
magic, cpu, _, kind, count, command_bytes, _, _ = struct.unpack_from("<8I", data)
require((magic, cpu) == (0xfeedfacf, CPUS[arch]), f"is not thin {arch} Mach-O")
if len(args) > 2:
    require(kind == int(args[2]), f"has unexpected Mach-O file type {kind}")
offset = 32
end = offset + command_bytes
require(end <= len(data), "has truncated Mach-O load commands")
versions = []
for _ in range(count):
    require(offset + 8 <= end, "has a truncated Mach-O load command header")
    cmd, size = struct.unpack_from("<II", data, offset)
    require(size >= 8 and offset + size <= end, "has an invalid Mach-O load command size")
    if cmd == 0x32:
        require(size >= 24, "has a truncated LC_BUILD_VERSION")
        versions.append(struct.unpack_from("<II", data, offset + 8))
    offset += size
require(offset == end, "has an inconsistent Mach-O load command table size")
require(len(versions) == 1 and versions[0][1] == 17 << 16,
        f"must have one LC_BUILD_VERSION with minimum iOS 17.0, found {versions}")
actual_platform = versions[0][0]
if actual_platform != expected_platform:
    sys.exit(f"Mach-O platform mismatch (expected {expected_platform}, found {actual_platform})")
