"""Inspect thin arm64 simulator Mach-O commands and verify ad-hoc code pages."""
import hashlib
from pathlib import Path
import struct
from uuid import UUID


def need(ok, message):
    if not ok:
        raise ValueError(message)


def inspect(path, filetype, minimum, *, receipt_slices=None, expected_platform=7, require_signature=True):
    data = path.read_bytes()
    magic, cpu, subtype, kind, commands, size = struct.unpack_from("<6I", data)
    need((magic, cpu, kind) == (0xfeedfacf, 0x0100000c, filetype), "Wrong Mach-O type")
    offset = 32
    loads = []
    rpaths = []
    signature = None
    platform = None
    slice_record = {"cpuType": cpu, "cpuSubtype": subtype}
    for _ in range(commands):
        cmd, length = struct.unpack_from("<II", data, offset)
        need(length >= 8 and offset + length <= 32 + size, "Invalid load command")
        if cmd == 0x32:  # LC_BUILD_VERSION
            platform, version = struct.unpack_from("<II", data, offset + 8)
        elif cmd == 0x1b:  # LC_UUID
            need(length == 24 and "uuid" not in slice_record, "Invalid LC_UUID")
            slice_record["uuid"] = str(UUID(bytes=data[offset + 8:offset + 24])).upper()
        elif cmd == 0x1d:  # LC_CODE_SIGNATURE
            sigoff, sigsize = struct.unpack_from("<II", data, offset + 8)
            signature = data[sigoff:sigoff + sigsize]
        elif cmd in (0xc, 0x80000018, 0x8000001f, 0x8000001c):
            start, = struct.unpack_from("<I", data, offset + 8)
            value = data[offset + start:offset + length].split(b"\0", 1)[0].decode()
            (rpaths if cmd == 0x8000001c else loads).append(value)
        offset += length
    need(offset == size + 32 and platform == expected_platform,
         f"Expected Mach-O build platform {expected_platform}, got {platform}")
    if receipt_slices is not None:
        need(receipt_slices == [slice_record], "Mach-O UUID receipt mismatch: " + path.name)
    if minimum:
        major, minor = map(int, minimum.split("."))
        need(version == (major << 16 | minor << 8), "Wrong host deployment target")
    need(all(p.startswith(("/usr/lib/", "/System/Library/", "@rpath/", "@loader_path/"))
             for p in loads), "Non-runtime library install name")
    if not require_signature and signature is None:
        return loads, rpaths
    need(signature is not None, "Unsigned Mach-O")
    magic, length, count = struct.unpack_from(">III", signature)
    need(magic == 0xfade0cc0 and length <= len(signature), "Invalid signature superblob")
    indexes = dict(struct.iter_unpack(">II", signature[12:12 + 8 * count]))
    cd = signature[indexes[0]:]
    magic, length, _, flags, hashes, _, special, pages, limit = struct.unpack_from(">9I", cd)
    hashsize, algorithm, _, shift = struct.unpack_from("4B", cd, 36)
    digest = {1: hashlib.sha1, 2: hashlib.sha256, 3: hashlib.sha256, 4: hashlib.sha384}[algorithm]
    need(magic == 0xfade0c02 and flags & 2 and limit == sigoff, "Expected full ad-hoc CodeDirectory")
    need(hashsize == (20 if algorithm == 3 else digest().digest_size) and
         hashes >= special * hashsize and hashes + pages * hashsize <= length <= len(cd),
         "Invalid code hash table")
    page = 1 << shift
    need(0 < shift <= 20 and pages == (limit + page - 1) // page, "Invalid page count")
    for i in range(pages):
        actual = digest(data[i * page:min((i + 1) * page, limit)]).digest()[:hashsize]
        need(actual == cd[hashes + i * hashsize:hashes + (i + 1) * hashsize], "Code hash mismatch")
    for slot, rel in [(1, "Info.plist"), (3, "_CodeSignature/CodeResources")]:
        if special >= slot:
            stored = cd[hashes - slot * hashsize:hashes - (slot - 1) * hashsize]
            if any(stored):
                need(stored == digest((path.parent / rel).read_bytes()).digest()[:hashsize],
                     "Bundle signature slot mismatch")
    return loads, rpaths


def read_dsym_uuid(path):
    """Inspect a thin arm64 MH_DSYM Mach-O companion binary and return its slice UUID record."""
    data = path.read_bytes()
    magic, cpu, subtype, kind, commands, size = struct.unpack_from("<6I", data)
    need((magic, cpu, kind) == (0xfeedfacf, 0x0100000c, 10), "Wrong dSYM Mach-O type")
    offset = 32
    slice_record = {"cpuType": cpu, "cpuSubtype": subtype}
    for _ in range(commands):
        cmd, length = struct.unpack_from("<II", data, offset)
        need(length >= 8 and offset + length <= 32 + size, "Invalid dSYM load command")
        if cmd == 0x1b:  # LC_UUID
            need(length == 24 and "uuid" not in slice_record, "Invalid dSYM LC_UUID")
            slice_record["uuid"] = str(UUID(bytes=data[offset + 8:offset + 24])).upper()
        offset += length
    need(offset == size + 32 and "uuid" in slice_record, "Missing dSYM LC_UUID")
    return slice_record
