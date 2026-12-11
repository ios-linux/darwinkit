#!/usr/bin/env python3
"""Find the SquashFS payload offset in a little-endian 64-bit type 2 AppImage."""
from pathlib import Path
import struct
import sys

with Path(sys.argv[1]).open("rb") as archive:
    header = archive.read(64)
    if header[:6] != b"\x7fELF\x02\x01" or header[8:11] != b"AI\x02":
        raise ValueError("Expected a 64-bit little-endian type 2 AppImage")
    (section_table,) = struct.unpack_from("<Q", header, 40)
    entry_size, count = struct.unpack_from("<HH", header, 58)
    if section_table < 64 or entry_size != 64 or count == 0:
        raise ValueError("Invalid ELF section table")
    end = section_table + entry_size * count
    archive.seek(end - entry_size)
    offset, size = struct.unpack_from("<QQ", archive.read(entry_size), 24)
    payload = max(end, offset + size)
    archive.seek(payload)
    if archive.read(4) != b"hsqs":
        raise ValueError("SquashFS signature missing after ELF")
    print(payload)
