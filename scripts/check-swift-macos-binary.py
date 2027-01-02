#!/usr/bin/env python3
"""Check a Linux-built Swift macOS executable without a Mac.

For every slice of a (universal) Mach-O: the architecture set matches --arch, the file is MH_EXECUTE,
LC_BUILD_VERSION is macOS with the expected minos and an SDK version at least that high, every loaded
dylib (load, weak, re-export, upward, lazy) lives in the OS (/usr/lib or /System/Library), the Swift
runtime comes from /usr/lib/swift, and nothing loads through @rpath (other rpaths are reported).
With --signed, every slice carries a code signature whose SHA-256 CodeDirectory covers exactly the
bytes before the signature and matches them page by page, and all slices share one identifier
(--identifier pins it); --hardened-runtime also requires the runtime flag.
(rcodesign's own `verify` is documented as unreliable, and it rejects ad hoc signatures.)
All offsets read from the file are bounds-checked; a malformed file is an error, never a pass.
"""
from __future__ import annotations

import argparse
import hashlib
import re
import struct
import sys

FAT_MAGIC, FAT_MAGIC_64, MH_MAGIC_64 = 0xCAFEBABE, 0xCAFEBABF, 0xFEEDFACF
CPUS = {0x0100000C: "arm64", 0x01000007: "x86_64"}
MH_EXECUTE = 2
PLATFORM_MACOS = 1
LC_REQ_DYLD = 0x80000000
LC_LOAD_DYLIB, LC_LOAD_WEAK_DYLIB, LC_REEXPORT_DYLIB = 0x0C, 0x18 | LC_REQ_DYLD, 0x1F | LC_REQ_DYLD
LC_LAZY_LOAD_DYLIB, LC_LOAD_UPWARD_DYLIB = 0x20, 0x23 | LC_REQ_DYLD
DYLIB_COMMANDS = {LC_LOAD_DYLIB: "", LC_LOAD_WEAK_DYLIB: " (weak)", LC_REEXPORT_DYLIB: " (reexport)",
                  LC_LAZY_LOAD_DYLIB: " (lazy)", LC_LOAD_UPWARD_DYLIB: " (upward)"}
LC_RPATH, LC_CODE_SIGNATURE, LC_BUILD_VERSION = 0x1C | LC_REQ_DYLD, 0x1D, 0x32
SYSTEM_PREFIXES = ("/usr/lib/", "/System/Library/")
CSMAGIC_EMBEDDED_SIGNATURE, CSMAGIC_CODEDIRECTORY = 0xFADE0CC0, 0xFADE0C02
CS_ADHOC, CS_RUNTIME = 0x2, 0x10000
CS_HASHTYPE_SHA256, SHA256_SIZE = 2, 32
CD_HEADER = 44  # through spare2; scatterOffset 0x20100+, teamOffset 0x20200+, codeLimit64 0x20300+
CD_SUPPORTS_CODELIMIT64 = 0x20300


class Malformed(Exception):
    pass


def unpack(fmt: str, data: bytes, pos: int, end: int, what: str) -> tuple:
    if pos < 0 or pos + struct.calcsize(fmt) > end:
        raise Malformed(f"{what} at {pos} runs past its container (ends at {end})")
    return struct.unpack_from(fmt, data, pos)


def cstring(data: bytes, start: int, end: int, what: str) -> str:
    if not 0 <= start < end:
        raise Malformed(f"{what} offset {start} outside its container")
    raw = data[start:end]
    if b"\0" not in raw:
        raise Malformed(f"{what} is not NUL-terminated inside its container")
    return raw.split(b"\0", 1)[0].decode(errors="replace")


def check_signature(data: bytes, offset: int, slice_end: int, dataoff: int, datasize: int,
                    arch: str, runtime: bool) -> tuple[str, str | None, list[str]]:
    """Recompute the code-page hashes of every SHA-256 CodeDirectory in the slice's signature.

    Returns (description, identifier, errors)."""
    base, end = offset + dataoff, offset + dataoff + datasize
    if datasize < 12 or end > slice_end:
        raise Malformed(f"LC_CODE_SIGNATURE {dataoff}+{datasize} outside the slice")
    magic, sb_length, count = unpack(">III", data, base, end, "signature superblob")
    if magic != CSMAGIC_EMBEDDED_SIGNATURE:
        return "", None, [f"{arch}: signature superblob magic 0x{magic:08x}"]
    if not 12 <= sb_length <= datasize:
        raise Malformed(f"superblob length {sb_length} outside LC_CODE_SIGNATURE size {datasize}")
    end = base + sb_length
    errors: list[str] = []
    described = []
    identifiers = set()
    checked = 0
    for i in range(count):
        _, blob = unpack(">II", data, base + 12 + 8 * i, end, "superblob index")
        cd = base + blob
        cd_magic, cd_length = unpack(">II", data, cd, end, "signature blob header")
        if cd_magic != CSMAGIC_CODEDIRECTORY:
            continue
        if cd_length < CD_HEADER or cd + cd_length > end:
            raise Malformed(f"CodeDirectory length {cd_length} outside the superblob")
        cd_end = cd + cd_length
        (version, flags, hash_offset, ident_offset, _, n_code, code_limit, hash_size, hash_type, _,
         page_shift) = unpack(">IIIIIIIBBBB", data, cd + 8, cd_end, "CodeDirectory")
        if version >= CD_SUPPORTS_CODELIMIT64 and cd_length >= 64:
            code_limit64 = unpack(">Q", data, cd + 56, cd_end, "codeLimit64")[0]
            if code_limit64:
                code_limit = code_limit64
        identifier = cstring(data, cd + ident_offset, cd_end, "CodeDirectory identifier")
        identifiers.add(identifier)
        if hash_type != CS_HASHTYPE_SHA256:
            continue
        checked += 1
        if hash_size != SHA256_SIZE:
            errors.append(f"{arch}: SHA-256 CodeDirectory hashSize {hash_size}, expected {SHA256_SIZE}")
            continue
        if code_limit != dataoff:
            errors.append(f"{arch}: CodeDirectory codeLimit {code_limit} != signature offset {dataoff} "
                          "(the signature must cover every byte before it)")
            continue
        if page_shift >= 32:
            raise Malformed(f"CodeDirectory pageSize 2^{page_shift}")
        page = 1 << page_shift if page_shift else max(code_limit, 1)
        if n_code != (code_limit + page - 1) // page:
            errors.append(f"{arch}: CodeDirectory has {n_code} code slots, codeLimit {code_limit} "
                          f"needs {(code_limit + page - 1) // page}")
            continue
        if hash_offset < CD_HEADER or cd + hash_offset + n_code * hash_size > cd_end:
            raise Malformed(f"CodeDirectory hash slots outside its length {cd_length}")
        for slot in range(n_code):
            start = slot * page
            chunk = data[offset + start: offset + min(start + page, code_limit)]
            want = data[cd + hash_offset + slot * hash_size: cd + hash_offset + (slot + 1) * hash_size]
            if hashlib.sha256(chunk).digest() != want:
                errors.append(f"{arch}: code page {slot} does not match its CodeDirectory hash")
                break
        if runtime and not flags & CS_RUNTIME:
            errors.append(f"{arch}: CodeDirectory flags 0x{flags:x} lack the hardened runtime (0x10000)")
        described.append(f"{identifier} sha256 flags=0x{flags:x}"
                         + (" adhoc" if flags & CS_ADHOC else "") + (" runtime" if flags & CS_RUNTIME else "")
                         + f" {n_code} pages")
    if not checked:
        errors.append(f"{arch}: no SHA-256 CodeDirectory")
    if len(identifiers) > 1:
        errors.append(f"{arch}: CodeDirectories disagree on the identifier: {sorted(identifiers)}")
    return "; ".join(described), (identifiers.pop() if len(identifiers) == 1 else None), errors


def version(value: int) -> str:
    text = f"{value >> 16}.{(value >> 8) & 0xFF}"
    return text + (f".{value & 0xFF}" if value & 0xFF else "")


def parse_version(text: str) -> int:
    if not re.fullmatch(r"\d+(\.\d+){0,2}", text):
        raise SystemExit(f"error: --minos {text!r} is not N, N.N or N.N.N")
    parts = [int(p) for p in text.split(".")] + [0, 0]
    if parts[0] > 0xFFFF or parts[1] > 0xFF or parts[2] > 0xFF:
        raise SystemExit(f"error: --minos {text!r} out of range")
    return parts[0] << 16 | parts[1] << 8 | parts[2]


def slices(data: bytes) -> list[tuple[int, int]]:
    magic = unpack(">I", data, 0, len(data), "file magic")[0]
    if magic not in (FAT_MAGIC, FAT_MAGIC_64):
        return [(0, len(data))]
    count = unpack(">I", data, 4, len(data), "fat header")[0]
    out = []
    for i in range(count):
        if magic == FAT_MAGIC:
            _, _, offset, size, _ = unpack(">iiIII", data, 8 + 20 * i, len(data), "fat_arch")
        else:
            _, _, offset, size, _, _ = unpack(">iiQQII", data, 8 + 32 * i, len(data), "fat_arch_64")
        if offset + size > len(data):
            raise Malformed(f"fat slice {i} ({offset}+{size}) runs past the file ({len(data)} bytes)")
        out.append((offset, size))
    return out


def check_slice(data: bytes, offset: int, size: int, minos: int, signed: bool,
                runtime: bool) -> tuple[str, str, list[str], str | None, list[str]]:
    """Returns (arch, summary, dylib lines, signature identifier, errors)."""
    errors: list[str] = []
    slice_end = offset + size
    magic, cpu, _, filetype, ncmds, sizeofcmds = unpack("<IiiIII", data, offset, slice_end, "mach_header")
    if magic != MH_MAGIC_64:
        return "?", "?", [], None, [f"slice at {offset}: not a 64-bit little-endian Mach-O (0x{magic:08x})"]
    arch = CPUS.get(cpu & 0xFFFFFFFF, f"cpu 0x{cpu & 0xFFFFFFFF:08x}")
    if filetype != MH_EXECUTE:
        errors.append(f"{arch}: filetype {filetype}, expected MH_EXECUTE")
    cmds_end = offset + 32 + sizeofcmds
    if cmds_end > slice_end:
        raise Malformed(f"{arch}: sizeofcmds {sizeofcmds} runs past the slice")
    dylibs: list[tuple[str, str]] = []
    build = None
    signature = None
    pos = offset + 32
    for _ in range(ncmds):
        cmd, cmdsize = unpack("<II", data, pos, cmds_end, "load command")
        if cmdsize < 8 or pos + cmdsize > cmds_end:
            raise Malformed(f"{arch}: load command 0x{cmd:x} size {cmdsize} invalid at {pos}")
        cmd_end = pos + cmdsize
        if cmd in DYLIB_COMMANDS:
            name_offset = unpack("<I", data, pos + 8, cmd_end, "dylib name offset")[0]
            name = cstring(data, pos + name_offset, cmd_end, "dylib name")
            dylibs.append((name, DYLIB_COMMANDS[cmd]))
        elif cmd == LC_RPATH:
            path_offset = unpack("<I", data, pos + 8, cmd_end, "rpath offset")[0]
            rpath = cstring(data, pos + path_offset, cmd_end, "rpath")
            if not rpath.startswith("/usr/lib/swift"):
                # Harmless when nothing loads via @rpath (every dylib must be an absolute system path,
                # checked below); SwiftPM adds its toolchain's back-deployment dir, as it does on a Mac.
                print(f"warning: {arch}: LC_RPATH {rpath} (unused: no @rpath dylib loads)", file=sys.stderr)
        elif cmd == LC_BUILD_VERSION:
            if build is not None:
                errors.append(f"{arch}: duplicate LC_BUILD_VERSION")
            build = unpack("<III", data, pos + 8, cmd_end, "build_version_command")
        elif cmd == LC_CODE_SIGNATURE:
            signature = unpack("<II", data, pos + 8, cmd_end, "linkedit_data_command")
        pos = cmd_end
    if build is None:
        errors.append(f"{arch}: no LC_BUILD_VERSION")
    else:
        platform, min_version, sdk_version = build
        if platform != PLATFORM_MACOS:
            errors.append(f"{arch}: LC_BUILD_VERSION platform {platform}, expected 1 (macOS)")
        if min_version != minos:
            errors.append(f"{arch}: minos {version(min_version)}, expected {version(minos)}")
        if sdk_version < min_version:
            errors.append(f"{arch}: sdk {version(sdk_version)} is older than minos {version(min_version)}")
    names = [name for name, _ in dylibs]
    dylib_lines = [f"{name}{suffix}" for name, suffix in dylibs]
    for dylib in names:
        if not dylib.startswith(SYSTEM_PREFIXES):
            errors.append(f"{arch}: links non-system dylib {dylib}")
    swift = [d for d in names if "/libswift" in d]
    if "/usr/lib/swift/libswiftCore.dylib" not in swift:
        errors.append(f"{arch}: does not link /usr/lib/swift/libswiftCore.dylib")
    for dylib in swift:
        if not dylib.startswith("/usr/lib/swift/"):
            errors.append(f"{arch}: Swift runtime {dylib} not from /usr/lib/swift")
    summary = (f"{arch}: platform macOS minos {version(build[1])} sdk {version(build[2])}"
               if build else f"{arch}: no build version")
    identifier = None
    if signed or runtime:
        if signature is None:
            errors.append(f"{arch}: no LC_CODE_SIGNATURE")
        else:
            described, identifier, signature_errors = check_signature(
                data, offset, slice_end, signature[0], signature[1], arch, runtime)
            errors += signature_errors
            summary += f"; signature {described}"
    return arch, summary, dylib_lines, identifier, errors


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("binary")
    parser.add_argument("--arch", action="append", required=True, help="Expected slice (repeat)")
    parser.add_argument("--minos", required=True, help="Expected deployment target, e.g. 13.0")
    parser.add_argument("--signed", action="store_true", help="Require a valid code signature in every slice")
    parser.add_argument("--hardened-runtime", action="store_true", help="Require the hardened runtime flag (implies --signed)")
    parser.add_argument("--identifier", help="Code-signing identifier every slice must carry (implies --signed)")
    args = parser.parse_args(argv)
    if args.hardened_runtime or args.identifier is not None:
        args.signed = True
    minos = parse_version(args.minos)
    with open(args.binary, "rb") as fp:
        data = fp.read()
    errors: list[str] = []
    seen: list[str] = []
    identifiers: dict[str, str | None] = {}
    try:
        for offset, size in slices(data):
            arch, summary, dylibs, identifier, slice_errors = check_slice(
                data, offset, size, minos, args.signed, args.hardened_runtime)
            seen.append(arch)
            identifiers[arch] = identifier
            errors += slice_errors
            print(f"{args.binary} [{summary}]")
            for dylib in dylibs:
                print(f"  {dylib}")
    except Malformed as exc:
        errors.append(f"malformed Mach-O: {exc}")
    if sorted(seen) != sorted(args.arch):
        errors.append(f"architectures {sorted(seen)}, expected {sorted(args.arch)}")
    if args.signed:
        distinct = set(identifiers.values())
        if len(distinct) > 1:
            errors.append(f"slices carry different signing identifiers: {identifiers}")
        if args.identifier is not None and distinct != {args.identifier}:
            errors.append(f"signing identifiers {identifiers}, expected {args.identifier!r}")
    for error in errors:
        print(f"ERROR: {error}", file=sys.stderr)
    if not errors:
        print(f"OK: {', '.join(seen)}; macOS minos {version(minos)}; system-only dylibs"
              + ("; code signature hashes verified" if args.signed else "")
              + (f"; identifier {next(iter(set(identifiers.values())))}" if args.signed else "")
              + ("; hardened runtime" if (args.signed and args.hardened_runtime) else ""))
    return 1 if errors else 0


if __name__ == "__main__":
    raise SystemExit(main())
