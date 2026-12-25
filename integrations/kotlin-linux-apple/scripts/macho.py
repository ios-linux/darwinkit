"""Verify a thin Mach-O image's CPU and its LC_BUILD_VERSION directly.

Usage: macho.py PATH PLATFORM [FILETYPE] [--arch arm64|x86_64] [--ios-min X.Y[.Z]]

Honors --ios-min first, then the IOS_MIN environment variable (default: 17.0).
"""
import os
import struct
import sys
from pathlib import Path

CPUS = {"arm64": 0x0100000c, "x86_64": 0x01000007}


def parse_ios_min(raw: str) -> tuple[int, str]:
    text = raw.strip()
    if not text:
        raise ValueError("IOS_MIN must not be empty")
    parts = text.split(".")
    if not (1 <= len(parts) <= 3):
        raise ValueError(f"Invalid IOS_MIN version {raw!r}: expected X, X.Y, or X.Y.Z")
    nums: list[int] = []
    for part in parts:
        if not part or not part.isascii() or not part.isdigit():
            raise ValueError(f"Invalid IOS_MIN version {raw!r}: non-numeric component {part!r}")
        nums.append(int(part))
    major = nums[0]
    minor = nums[1] if len(nums) > 1 else 0
    patch = nums[2] if len(nums) > 2 else 0
    if not (1 <= major <= 0xFFFF and 0 <= minor <= 0xFF and 0 <= patch <= 0xFF):
        raise ValueError(f"Invalid IOS_MIN version {raw!r}: component out of Mach-O range")
    packed = (major << 16) | (minor << 8) | patch
    return packed, text


def normalize_ios_min(raw_env: str | None, default: str = "17.0") -> str:
    """Normalize an optional IOS_MIN env value (unset/blank defaults to 17.0) and validate it."""
    val = raw_env.strip() if raw_env and raw_env.strip() else default
    _, normalized = parse_ios_min(val)
    return normalized


def format_macho_version(packed: int) -> str:
    major = (packed >> 16) & 0xFFFF
    minor = (packed >> 8) & 0xFF
    patch = packed & 0xFF
    return f"{major}.{minor}.{patch}" if patch else f"{major}.{minor}"


def verify_macho(
    path: Path,
    expected_platform: int,
    expected_filetype: int | None = None,
    arch: str = "arm64",
    ios_min: str | None = None,
) -> None:
    def require(condition: bool, message: str) -> None:
        if not condition:
            sys.exit(f"{path} {message}")

    if arch not in CPUS:
        sys.exit(f"Unsupported --arch {arch!r}; supported: {', '.join(CPUS)}")

    try:
        if ios_min is not None:
            expected_minos, display_ios_min = parse_ios_min(ios_min)
        else:
            normalized = normalize_ios_min(os.environ.get("IOS_MIN"))
            expected_minos, display_ios_min = parse_ios_min(normalized)
    except ValueError as exc:
        sys.exit(str(exc))

    data = path.read_bytes()
    require(len(data) >= 32, "has a truncated Mach-O header")
    magic, cpu, _, kind, count, command_bytes, _, _ = struct.unpack_from("<8I", data)
    require((magic, cpu) == (0xfeedfacf, CPUS[arch]), f"is not thin {arch} Mach-O")
    if expected_filetype is not None:
        require(kind == expected_filetype, f"has unexpected Mach-O file type {kind}")
    offset = 32
    end = offset + command_bytes
    require(end <= len(data), "has truncated Mach-O load commands")
    versions: list[tuple[int, int]] = []
    for _ in range(count):
        require(offset + 8 <= end, "has a truncated Mach-O load command header")
        cmd, size = struct.unpack_from("<II", data, offset)
        require(size >= 8 and offset + size <= end, "has an invalid Mach-O load command size")
        if cmd == 0x32:
            require(size >= 24, "has a truncated LC_BUILD_VERSION")
            versions.append(struct.unpack_from("<II", data, offset + 8))
        offset += size
    require(offset == end, "has an inconsistent Mach-O load command table size")
    formatted = [(p, format_macho_version(v)) for p, v in versions]
    require(
        len(versions) == 1 and versions[0][1] == expected_minos,
        f"must have one LC_BUILD_VERSION with minimum iOS {display_ios_min}, found {formatted}",
    )
    actual_platform = versions[0][0]
    if actual_platform != expected_platform:
        sys.exit(f"Mach-O platform mismatch (expected {expected_platform}, found {actual_platform})")


def main(argv: list[str] | None = None) -> None:
    args = list(sys.argv[1:] if argv is None else argv)
    arch = "arm64"
    ios_min: str | None = None
    positional: list[str] = []
    i = 0
    while i < len(args):
        arg = args[i]
        if arg == "--arch":
            if i + 1 >= len(args):
                sys.exit("--arch needs a value: " + ", ".join(CPUS))
            arch = args[i + 1]
            i += 2
        elif arg.startswith("--arch="):
            arch = arg.split("=", 1)[1]
            i += 1
        elif arg == "--ios-min":
            if i + 1 >= len(args):
                sys.exit("--ios-min needs a version value (e.g. 14.0 or 17.0)")
            ios_min = args[i + 1]
            i += 2
        elif arg.startswith("--ios-min="):
            ios_min = arg.split("=", 1)[1]
            i += 1
        elif arg.startswith("-"):
            sys.exit(f"Unknown option: {arg}")
        else:
            positional.append(arg)
            i += 1

    if len(positional) < 2 or len(positional) > 3:
        sys.exit("Usage: macho.py PATH PLATFORM [FILETYPE] [--arch arm64|x86_64] [--ios-min X.Y[.Z]]")

    path = Path(positional[0])
    expected_platform = int(positional[1])
    expected_filetype = int(positional[2]) if len(positional) > 2 else None
    verify_macho(
        path=path,
        expected_platform=expected_platform,
        expected_filetype=expected_filetype,
        arch=arch,
        ios_min=ios_min,
    )


if __name__ == "__main__":
    main()
