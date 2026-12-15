#!/usr/bin/env python3
"""Assemble the split, zero-Apple-content Windows x86_64 portable bundle:
  darwinkit-<version>-windows-x86_64.zip
and verify:
  1. Zero proprietary Apple SDK/runtime files inside the archive.
  2. Strict private DLL isolation (bin/ contains ONLY standalone Rust/PE64 executables
     and 45 KB darwinkit-shim.exe trampolines — never Swift/OpenSSL/liblzma DLLs that
     could shadow host git.exe/curl.exe/python.exe on PATH).
  3. Cryptographic SHA256SUMS manifest covering both the split Windows bundle and
     optional companion darwinkit-simrootfs-<version>-x86_64.tar.zst.
"""
from __future__ import annotations

import argparse
import hashlib
import os
from pathlib import Path
import shutil
import sys
import tempfile
import zipfile

FORBIDDEN_NAMES = (
    "dyld_sim_shared_cache",
    ".simruntime",
    "iPhoneSimulator.sdk",
    "iPhoneOS.sdk",
    "MacOSX.sdk",
    "GeoServicesData",
    "RuntimeRoot",
    "Xcode.app",
    "XcodeSystemResources",
)

# DLLs that must live privately beside xtool/xtool.exe or actool/actool.exe, NEVER in bin/.
FORBIDDEN_BIN_DLL_PREFIXES = (
    "swift",
    "libcrypto",
    "libssl",
    "libcurl",
    "nghttp2",
    "liblzma",
    "icu",
    "foundation",
    "dispatch",
)


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def copy_tree(src: Path, dst: Path) -> None:
    src_resolved = src.resolve()
    dst.mkdir(parents=True, exist_ok=True)
    for item in src.iterdir():
        if item.is_symlink():
            resolved = item.resolve()
            if not resolved.is_relative_to(src_resolved):
                raise SystemExit(f"SYMLINK-CONTAINMENT GUARD: refusing symlink escaping {src}: {item} -> {resolved}")
        target = dst / item.name
        if item.is_dir():
            copy_tree(item, target)
        else:
            shutil.copy2(item, target)


def write_pe_shim(shim_exe: Path, bin_dir: Path, name: str, rel_target: str) -> None:
    dst_exe = bin_dir / f"{name}.exe"
    dst_cfg = bin_dir / f"{name}.shim"
    shutil.copy2(shim_exe, dst_exe)
    dst_cfg.write_text(f"mode=passthrough\ntarget={rel_target}\n", encoding="utf-8", newline="\n")


def audit_staging(stage_dir: Path) -> None:
    # 1. Zero Apple proprietary content check
    for root, dirs, files in os.walk(stage_dir):
        for name in list(dirs) + list(files):
            low = name.lower()
            for bad in FORBIDDEN_NAMES:
                if bad.lower() in low:
                    raise SystemExit(
                        f"APPLE-CONTENT GUARD: refusing to pack {Path(root) / name} (matched {bad!r})"
                    )
    # 2. Strict private DLL isolation check inside bin/ (zero DLLs allowed in bin/)
    bin_dir = stage_dir / "bin"
    if bin_dir.is_dir():
        for entry in bin_dir.iterdir():
            if entry.suffix.lower() == ".dll":
                raise SystemExit(
                    f"DLL-ISOLATION GUARD: forbidden DLL in bin/: {entry.name} "
                    "(all runtime DLLs must live inside private xtool/, actool/, or lavapipe/ directories)"
                )


def pack_zip(stage_dir: Path, out_zip: Path) -> None:
    out_zip.parent.mkdir(parents=True, exist_ok=True)
    with zipfile.ZipFile(out_zip, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=6) as zf:
        for path in sorted(stage_dir.rglob("*")):
            if path.is_file():
                arcname = path.relative_to(stage_dir).as_posix()
                zi = zipfile.ZipInfo(arcname, date_time=(2026, 1, 1, 0, 0, 0))
                zi.compress_type = zipfile.ZIP_DEFLATED
                zf.writestr(zi, path.read_bytes())


def selftest() -> int:
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        stage = tmp / "stage"
        (stage / "bin").mkdir(parents=True)
        (stage / "xtool").mkdir(parents=True)
        (stage / "bin" / "x86sim.exe").write_bytes(b"MZ_TEST")
        (stage / "bin" / "xtool.exe").write_bytes(b"MZ_SHIM")
        (stage / "bin" / "xtool.shim").write_text("mode=passthrough\ntarget=..\\xtool\\xtool.exe\n", encoding="utf-8")
        (stage / "xtool" / "xtool.exe").write_bytes(b"MZ_XTOOL")
        (stage / "xtool" / "swiftCore.dll").write_bytes(b"MZ_DLL")
        audit_staging(stage)
        out_zip = tmp / "darwinkit-test-windows-x86_64.zip"
        pack_zip(stage, out_zip)
        assert out_zip.is_file() and out_zip.stat().st_size > 0
        # Negative test: forbidden DLL in bin/
        (stage / "bin" / "swiftCore.dll").write_bytes(b"BAD")
        try:
            audit_staging(stage)
            raise AssertionError("DLL-ISOLATION GUARD failed to catch swiftCore.dll in bin/")
        except SystemExit:
            pass
        (stage / "bin" / "swiftCore.dll").unlink()
        # Negative test: Apple SDK name
        (stage / "MacOSX.sdk").mkdir()
        try:
            audit_staging(stage)
            raise AssertionError("APPLE-CONTENT GUARD failed to catch MacOSX.sdk")
        except SystemExit:
            pass
    print("win-bundle.py selftest: PASS")
    return 0


def main() -> int:
    ap = argparse.ArgumentParser(description="Assemble Windows x86_64 darwinkit portable zip bundle")
    ap.add_argument("--selftest", action="store_true", help="Run built-in guard & zip selftest")
    ap.add_argument("--version", default="1.1.1-win")
    ap.add_argument("--out-dir", type=Path)
    ap.add_argument("--x86sim", type=Path)
    ap.add_argument("--pkgtools", type=Path)
    ap.add_argument("--shim", type=Path)
    ap.add_argument("--rcodesign", type=Path, help="Optional pinned rcodesign.exe bundled into bin/")
    ap.add_argument("--mtlvk", type=Path)
    ap.add_argument("--openvmm", type=Path)
    ap.add_argument("--bzimage", type=Path)
    ap.add_argument("--xtool-dir", type=Path)
    ap.add_argument("--actool-dir", type=Path)
    ap.add_argument("--actool-exe", type=Path, help="Optional actool.exe placed beside xtool.exe in xtool/ to share private Swift runtime DLLs")
    ap.add_argument("--lavapipe-dir", type=Path)
    ap.add_argument("--simrootfs", type=Path, help="Optional companion simrootfs archive to include in SHA256SUMS")
    args = ap.parse_args()

    if args.selftest:
        return selftest()

    if not args.out_dir or not args.x86sim or not args.pkgtools or not args.shim:
        ap.error("--out-dir, --x86sim, --pkgtools, and --shim are required")

    args.out_dir.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory() as td:
        stage = Path(td) / "darwinkit"
        bin_dir = stage / "bin"
        bin_dir.mkdir(parents=True)

        shutil.copy2(args.x86sim, bin_dir / "x86sim.exe")
        # `darwinkit.exe` shares the unified CLI entrypoint with `x86sim.exe` on Windows.
        shutil.copy2(args.x86sim, bin_dir / "darwinkit.exe")
        shutil.copy2(args.pkgtools, bin_dir / "darwinkit-pkgtools.exe")
        shutil.copy2(args.shim, bin_dir / "darwinkit-shim.exe")

        if args.rcodesign and args.rcodesign.is_file():
            shutil.copy2(args.rcodesign, bin_dir / "rcodesign.exe")
        if args.mtlvk and args.mtlvk.is_file():
            shutil.copy2(args.mtlvk, bin_dir / "mtlvk.exe")
        if args.openvmm and args.openvmm.is_file():
            shutil.copy2(args.openvmm, bin_dir / "openvmm.exe")
        if args.bzimage and args.bzimage.is_file():
            kdir = stage / "kernel"
            kdir.mkdir(parents=True, exist_ok=True)
            shutil.copy2(args.bzimage, kdir / "darwinkit-bzImage")
            (kdir / "darwinkit-bzImage.sha256").write_text(
                f"{sha256_file(args.bzimage)}  darwinkit-bzImage\n", encoding="utf-8", newline="\n"
            )
        if args.xtool_dir and args.xtool_dir.is_dir():
            copy_tree(args.xtool_dir, stage / "xtool")
            write_pe_shim(args.shim, bin_dir, "xtool", r"..\xtool\xtool.exe")
        if args.actool_exe and args.actool_exe.is_file():
            (stage / "xtool").mkdir(parents=True, exist_ok=True)
            shutil.copy2(args.actool_exe, stage / "xtool" / "actool.exe")
            write_pe_shim(args.shim, bin_dir, "actool", r"..\xtool\actool.exe")
        elif args.actool_dir and args.actool_dir.is_dir():
            copy_tree(args.actool_dir, stage / "actool")
            write_pe_shim(args.shim, bin_dir, "actool", r"..\actool\actool.exe")
        if args.lavapipe_dir and args.lavapipe_dir.is_dir():
            copy_tree(args.lavapipe_dir, stage / "lavapipe")

        (stage / "VERSION").write_text(f"{args.version}\n", encoding="utf-8", newline="\n")
        audit_staging(stage)

        zip_name = f"darwinkit-{args.version}-windows-x86_64.zip"
        out_zip = args.out_dir / zip_name
        pack_zip(stage, out_zip)

    sums = [f"{sha256_file(out_zip)}  {out_zip.name}"]
    if args.simrootfs and args.simrootfs.is_file():
        dst_rootfs = args.out_dir / args.simrootfs.name
        if dst_rootfs.resolve() != args.simrootfs.resolve():
            shutil.copy2(args.simrootfs, dst_rootfs)
        sums.append(f"{sha256_file(dst_rootfs)}  {dst_rootfs.name}")

    sums_path = args.out_dir / "SHA256SUMS"
    sums_path.write_text("\n".join(sums) + "\n", encoding="utf-8", newline="\n")
    print(f"Packed {out_zip} ({out_zip.stat().st_size / (1024 * 1024):.2f} MiB)")
    print(sums_path.read_text(encoding="utf-8").strip())
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
