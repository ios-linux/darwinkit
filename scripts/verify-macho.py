#!/usr/bin/env python3
"""Verify Mach-O 64-bit (ARM64 / x86_64) and Universal (Fat) Mach-O headers & load commands."""
from __future__ import annotations

import struct
import sys
from pathlib import Path

MH_MAGIC_64 = 0xFEEDFACF
FAT_MAGIC = 0xCAFEBABE
FAT_CIGAM = 0xBEBAFECA

CPU_TYPES = {
    0x0100000C: "ARM64",
    0x01000007: "X86_64",
}
FILETYPES = {
    1: "MH_OBJECT",
    2: "MH_EXECUTE",
    6: "MH_DYLIB",
    8: "MH_BUNDLE",
}
PLATFORMS = {
    1: "MACOS",
    2: "IOS",
    7: "IOSSIMULATOR",
}
LC_BUILD_VERSION = 0x32
LC_CODE_SIGNATURE = 0x1D
LC_LOAD_DYLIB = 0x0C


def inspect_slice(data: bytes, offset: int, size: int) -> str:
    if size < 32:
        raise ValueError(f"Mach-O slice too small ({size} bytes)")
    magic, cputype, cpusubtype, filetype, ncmds, sizeofcmds, flags, _ = struct.unpack_from(
        "<IIIIIIII", data, offset
    )
    if magic != MH_MAGIC_64:
        raise ValueError(f"Expected MH_MAGIC_64 (0xfeedfacf), got 0x{magic:08x}")
    arch = CPU_TYPES.get(cputype, f"0x{cputype:x}")
    ft = FILETYPES.get(filetype, f"0x{filetype:x}")
    platform = "UNKNOWN"
    has_sig = False
    dylibs: list[str] = []
    pos = offset + 32
    end = offset + 32 + sizeofcmds
    for _ in range(ncmds):
        if pos + 8 > end:
            break
        cmd, cmdsize = struct.unpack_from("<II", data, pos)
        if cmd == LC_BUILD_VERSION and cmdsize >= 24:
            plat_id, minos, sdk = struct.unpack_from("<III", data, pos + 8)
            plat_name = PLATFORMS.get(plat_id, f"PLAT_{plat_id}")
            platform = f"{plat_name} minos={minos >> 16}.{(minos >> 8) & 0xff} sdk={sdk >> 16}.{(sdk >> 8) & 0xff}"
        elif cmd == LC_CODE_SIGNATURE:
            has_sig = True
        elif cmd == LC_LOAD_DYLIB and cmdsize >= 24:
            str_off = struct.unpack_from("<I", data, pos + 8)[0]
            raw = data[pos + str_off : pos + cmdsize]
            dylib = raw.split(b"\x00", 1)[0].decode("utf-8", errors="replace")
            dylibs.append(dylib)
        pos += cmdsize
    sig_str = "signed" if has_sig else "unsigned"
    return f"{arch} {ft} ({platform}, {sig_str}, dylibs={len(dylibs)})"


def inspect_file(path: Path) -> str:
    data = path.read_bytes()
    if len(data) < 8:
        raise ValueError(f"{path}: file too small")
    magic_be = struct.unpack_from(">I", data, 0)[0]
    if magic_be == FAT_MAGIC:
        nfat = struct.unpack_from(">I", data, 4)[0]
        if nfat == 0 or nfat > 16:
            raise ValueError(f"{path}: invalid fat arch count {nfat}")
        slices = []
        for i in range(nfat):
            _, _, off, sz, _ = struct.unpack_from(">IIIII", data, 8 + i * 20)
            slices.append(inspect_slice(data, off, sz))
        return f"UNIVERSAL[{nfat}]: " + " + ".join(slices)
    return inspect_slice(data, 0, len(data))


def main() -> int:
    if len(sys.argv) < 2:
        print("Usage: verify-macho.py <macho-file> [...]", file=sys.stderr)
        return 2
    for arg in sys.argv[1:]:
        p = Path(arg)
        summary = inspect_file(p)
        print(f"Mach-O OK: {p} -> {summary}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
