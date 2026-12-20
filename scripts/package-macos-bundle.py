#!/usr/bin/env python3
"""Assemble, sign (rcodesign), and package macOS .app, UDIF .dmg, and flat/product .pkg on Linux.

Runs 100% on Ubuntu Linux (ubuntu-24.04) with zero macOS host dependencies:
  - Universal (fat) Mach-O creation via `llvm-lipo`
  - Standard `.app` bundle layout (`Contents/MacOS`, `Contents/Resources`, `Info.plist`, `PkgInfo`)
  - Code signing via `rcodesign` (ad-hoc or Developer ID Application `.p12`, plus Developer ID Installer `.p12`)
  - Genuine Apple UDIF (`UDZO`) HFS+ `.dmg` via `mkfs.hfsplus` + `hfsplus` + `dmg` (zero FinderInfo/resource-fork detritus, signable & notarizable)
  - Genuine macOS Installer `.pkg` (component or product archive with `Distribution`, `PackageInfo`, `Bom` via `mkbom -u 0 -g 0`, `Payload`, optional `Scripts`, and `rcodesign` Installer signing)
"""
from __future__ import annotations

import argparse
from datetime import datetime, timezone
import gzip
import hashlib
import math
import os
import plistlib
import shutil
import struct
import subprocess
import sys
import tempfile
import xml.etree.ElementTree as ET
import zlib
from pathlib import Path
from xml.sax.saxutils import escape as xml_escape

sys.path.insert(0, str(Path(__file__).resolve().parent))
from win_acl import lock_owner_only, secure_rmtree  # noqa: E402


def run(cmd: list[str], cwd: str | None = None, env: dict[str, str] | None = None) -> None:
    redacted: list[str] = []
    skip_next = False
    for arg in cmd:
        if skip_next:
            redacted.append("***")
            skip_next = False
            continue
        redacted.append(arg)
        if arg in ("--p12-password",):
            skip_next = True
    print(f"+ {' '.join(redacted)}", flush=True)
    subprocess.run(cmd, cwd=cwd, env=env, check=True)


def clean_rcodesign_env() -> dict[str, str]:
    """Strip RCODESIGN_BIN so rcodesign's figment loader never mistakes it for a config key."""
    return {k: v for k, v in os.environ.items() if k != "RCODESIGN_BIN"}


def find_tool(candidates: tuple[str, ...], install_hint: str) -> str:
    for cand in candidates:
        found = shutil.which(cand)
        if found:
            return found
    sys.exit(f"package-macos-bundle: none of {candidates} found on PATH ({install_hint})")


def assemble_app_bundle(
    app_name: str,
    bundle_id: str,
    version: str,
    min_macos: str,
    executable_path: Path,
    out_dir: Path,
    info_plist: Path | None,
    resources_dir: Path | None,
) -> Path:
    app_dir = out_dir / f"{app_name}.app"
    if app_dir.exists():
        secure_rmtree(app_dir)
    macos_dir = app_dir / "Contents" / "MacOS"
    res_dir = app_dir / "Contents" / "Resources"
    macos_dir.mkdir(parents=True, exist_ok=True)
    res_dir.mkdir(parents=True, exist_ok=True)

    dest_exe = macos_dir / app_name
    shutil.copy2(executable_path, dest_exe)
    if os.name != "nt":
        os.chmod(dest_exe, 0o755)

    if resources_dir and resources_dir.is_dir():
        for item in resources_dir.iterdir():
            dst = res_dir / item.name
            if item.is_symlink():
                link_target = os.readlink(item)
                is_dir_link = item.is_dir()
                try:
                    os.symlink(link_target, dst, target_is_directory=is_dir_link)
                except OSError:
                    if is_dir_link:
                        shutil.copytree(item, dst, symlinks=False, dirs_exist_ok=True)
                    elif item.exists():
                        shutil.copy2(item, dst)
            elif item.is_dir():
                try:
                    shutil.copytree(item, dst, symlinks=True, dirs_exist_ok=True)
                except (shutil.Error, OSError):
                    if os.name == "nt":
                        shutil.copytree(item, dst, symlinks=False, dirs_exist_ok=True)
                    else:
                        raise
            else:
                shutil.copy2(item, dst)

    (app_dir / "Contents" / "PkgInfo").write_bytes(b"APPL????")

    plist_dst = app_dir / "Contents" / "Info.plist"
    if info_plist and info_plist.is_file():
        shutil.copy2(info_plist, plist_dst)
    else:
        plist_data = {
            "CFBundleDevelopmentRegion": "en",
            "CFBundleExecutable": app_name,
            "CFBundleIdentifier": bundle_id,
            "CFBundleInfoDictionaryVersion": "6.0",
            "CFBundleName": app_name,
            "CFBundlePackageType": "APPL",
            "CFBundleShortVersionString": version,
            "CFBundleVersion": version,
            "LSMinimumSystemVersion": min_macos,
            "NSHighResolutionCapable": True,
        }
        with open(plist_dst, "wb") as fp:
            plistlib.dump(plist_data, fp, fmt=plistlib.FMT_XML)
    return app_dir


def sign_with_rcodesign(
    target: Path,
    sign_mode: str,
    p12_path: Path | None,
    p12_password_env: str | None,
    entitlements: Path | None = None,
    hardened_runtime: bool = True,
) -> None:
    if sign_mode == "none":
        return
    rcodesign = find_tool(("rcodesign",), "run actions/setup-toolchain with install_rcodesign=true")
    cmd = [rcodesign, "sign"]
    env = clean_rcodesign_env()
    if sign_mode == "p12":
        if not p12_path or not p12_path.is_file():
            sys.exit("package-macos-bundle: --sign-mode p12 requires --p12-path")
        cmd.extend(["--p12-file", str(p12_path)])
        pw = env.get(p12_password_env, "") if p12_password_env else ""
        if hardened_runtime:
            cmd.extend(["--code-signature-flags", "runtime"])
        if entitlements and entitlements.is_file():
            ent_str = str(entitlements)
            cmd.extend(["--entitlements-xml-file", f"@main:{ent_str}" if ":" in ent_str else ent_str])
        with tempfile.TemporaryDirectory(prefix="p12pw.") as pw_dir:
            if pw:
                lock_owner_only(pw_dir)
                pw_file = Path(pw_dir) / "pw"
                pw_file.write_text(pw, encoding="utf-8")
                lock_owner_only(pw_file)
                cmd.extend(["--p12-password-file", str(pw_file)])
            cmd.append(str(target))
            run(cmd, env=env)
        return
    elif sign_mode != "adhoc":
        sys.exit(f"package-macos-bundle: unsupported --sign-mode {sign_mode!r}")

    if entitlements and entitlements.is_file():
        ent_str = str(entitlements)
        cmd.extend(["--entitlements-xml-file", f"@main:{ent_str}" if ":" in ent_str else ent_str])

    cmd.append(str(target))
    run(cmd, env=env)


def _dir_tree_bytes(path: Path) -> tuple[int, int]:
    total_bytes = 0
    file_count = 0
    for cur, dirs, files in os.walk(path):
        file_count += len(dirs) + len(files)
        for fn in files:
            full = Path(cur) / fn
            if not full.is_symlink():
                total_bytes += full.stat().st_size
    return total_bytes, file_count


def _default_volume_name(app_name: str) -> str:
    # Truncate cleanly to 27 characters (HFS+ friendly, avoids ISO-9660 32-char overflow)
    vol = app_name[:27].rstrip()
    return vol or "Application"


def _synthesize_cpio_mode(full: Path, rel_posix: str, st: os.stat_result) -> int:
    """Return a valid POSIX mode for odc cpio (synthesizing executable bits on Windows)."""
    if os.name != "nt":
        return st.st_mode & 0o777777
    if full.is_symlink():
        return 0o120777
    if full.is_dir():
        return 0o040755
    norm = rel_posix.lstrip("./")
    is_exec = (
        "/Contents/MacOS/" in f"/{norm}"
        or Path(norm).name in ("preinstall", "postinstall", "preupgrade", "postupgrade")
        or norm.endswith((".sh", ".command"))
    )
    if not is_exec:
        try:
            with open(full, "rb") as fp:
                head = fp.read(4)
            if head[:2] == b"#!" or head in (
                b"\xcf\xfa\xed\xfe",
                b"\xfe\xed\xfa\xcf",
                b"\xce\xfa\xed\xfe",
                b"\xfe\xed\xfa\xce",
                b"\xca\xfe\xba\xbe",
                b"\xbe\xba\xfe\xca",
                b"\xca\xfe\xba\xbf",
                b"\xbf\xba\xfe\xca",
            ):
                is_exec = True
        except OSError:
            pass
    return 0o100755 if is_exec else 0o100644


def build_udif_dmg(
    app_dir: Path,
    dmg_path: Path,
    volume_name: str,
    include_applications_symlink: bool = True,
    use_pkgtools: bool = False,
) -> None:
    """Build a genuine HFS+ filesystem (zero FinderInfo on bundle files) wrapped as UDIF UDZO."""
    if dmg_path.exists():
        dmg_path.unlink()

    pkgtools = shutil.which("darwinkit-pkgtools")
    if use_pkgtools or (os.name == "nt" and pkgtools):
        if not pkgtools:
            sys.exit("package-macos-bundle: darwinkit-pkgtools not found on PATH")
        cmd = [
            pkgtools,
            "dmg",
            "--src",
            str(app_dir),
            "--out",
            str(dmg_path),
            "--volume-name",
            volume_name,
        ]
        if not include_applications_symlink:
            cmd.append("--no-applications-symlink")
        run(cmd)
        return

    mkfs = find_tool(("mkfs.hfsplus", "/sbin/mkfs.hfsplus", "/usr/sbin/mkfs.hfsplus"), "install hfsprogs")
    hfsplus = find_tool(("hfsplus",), "run actions/setup-toolchain with install_packaging_tools=true")
    dmg_bin = find_tool(("dmg",), "run actions/setup-toolchain with install_packaging_tools=true")

    payload_bytes, entry_count = _dir_tree_bytes(app_dir)
    # Allocate comfortable HFS+ headroom (catalog B-tree + 4 KiB block rounding + margin, min 16 MiB)
    overhead = max(12 * 1024 * 1024, int(payload_bytes * 0.35) + entry_count * 8192)
    raw_mb = max(16, int(math.ceil((payload_bytes + overhead) / (1024 * 1024))))
    raw_bytes = raw_mb * 1024 * 1024

    with tempfile.TemporaryDirectory(prefix="udif-dmg.") as work:
        work_p = Path(work)
        raw_hfs = work_p / "volume.hfs"
        with open(raw_hfs, "wb") as fp:
            fp.truncate(raw_bytes)

        run([mkfs, "-v", volume_name, str(raw_hfs)])

        # Populate HFS+ explicitly so directories, regular files, executable permissions, and symlinks
        # are all preserved with ZERO FinderInfo/resource-fork detritus on bundle files.
        app_root_hfs = f"/{app_dir.name}"
        run([hfsplus, str(raw_hfs), "mkdir", app_root_hfs])

        for cur, dirs, files in os.walk(app_dir):
            dirs.sort()
            files.sort()
            cur_p = Path(cur)
            rel_dir = cur_p.relative_to(app_dir)
            hfs_dir = app_root_hfs if rel_dir == Path(".") else f"{app_root_hfs}/{rel_dir.as_posix()}"

            # Separate symlinked directories from real directories
            real_dirs = []
            for d in dirs:
                full_d = cur_p / d
                if full_d.is_symlink():
                    target = os.readlink(full_d)
                    run([hfsplus, str(raw_hfs), "symlink", f"{hfs_dir}/{d}", target])
                else:
                    run([hfsplus, str(raw_hfs), "mkdir", f"{hfs_dir}/{d}"])
                    real_dirs.append(d)
            dirs[:] = real_dirs

            for fn in files:
                full_f = cur_p / fn
                hfs_f = f"{hfs_dir}/{fn}"
                if full_f.is_symlink():
                    target = os.readlink(full_f)
                    run([hfsplus, str(raw_hfs), "symlink", hfs_f, target])
                else:
                    mode = full_f.stat().st_mode & 0o777
                    run([hfsplus, str(raw_hfs), "add", str(full_f), hfs_f])
                    run([hfsplus, str(raw_hfs), "chmod", f"{mode:o}", hfs_f])

        if include_applications_symlink:
            run([hfsplus, str(raw_hfs), "symlink", "/Applications", "/Applications"])

        # Wrap raw HFS+ image into zlib-compressed UDIF UDZO with koly trailer & blkx plist
        run([dmg_bin, "dmg", str(raw_hfs), str(dmg_path)])


def _make_odc_cpio_gz(root_dir: Path, normalize_root_owner: bool = True) -> tuple[bytes, int, int]:
    """Create a gzip-compressed POSIX odc (070707) cpio archive (uid/gid 0 when normalized)."""
    buf = bytearray()
    nfiles = 0
    total_bytes = 0
    ino = 1

    def emit(rel_path: str, full_path: Path, st: os.stat_result, data: bytes) -> None:
        nonlocal ino
        uid = 0 if normalize_root_owner else (st.st_uid & 0o777777)
        gid = 0 if normalize_root_owner else (st.st_gid & 0o777777)
        mode = _synthesize_cpio_mode(full_path, rel_path, st)
        name_bytes = rel_path.encode("utf-8") + b"\x00"
        hdr = (
            f"070707"
            f"{0:06o}"
            f"{ino & 0o777777:06o}"
            f"{mode & 0o777777:06o}"
            f"{uid:06o}"
            f"{gid:06o}"
            f"{1:06o}"
            f"{0:06o}"
            f"{int(st.st_mtime) & 0o77777777777:011o}"
            f"{len(name_bytes):06o}"
            f"{len(data):011o}"
        ).encode("ascii")
        buf.extend(hdr)
        buf.extend(name_bytes)
        buf.extend(data)
        ino += 1

    root_st = os.lstat(root_dir)
    emit(".", root_dir, root_st, b"")
    for cur, dirs, files in os.walk(root_dir):
        dirs.sort()
        files.sort()
        cur_p = Path(cur)
        for name in dirs + files:
            full = cur_p / name
            rel = "./" + full.relative_to(root_dir).as_posix()
            st = os.lstat(full)
            nfiles += 1
            if full.is_symlink():
                target = os.readlink(full).replace("\\", "/").encode("utf-8")
                emit(rel, full, st, target)
            elif full.is_dir():
                emit(rel, full, st, b"")
            else:
                raw = full.read_bytes()
                total_bytes += len(raw)
                emit(rel, full, st, raw)

    trailer = b"TRAILER!!!\x00"
    buf.extend(
        f"07070700000000000000000000000000000000000100000000000000000{len(trailer):06o}00000000000".encode(
            "ascii"
        )
    )
    buf.extend(trailer)
    return gzip.compress(bytes(buf), compresslevel=6), nfiles, (total_bytes + 1023) // 1024


def _write_xar(out_path: Path, entries: list[tuple[str, bytes]]) -> None:
    """Write a standards-compliant Apple xar! v1 archive supporting flat and nested directory paths."""
    now_iso = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    xar_el = ET.Element("xar")
    toc_el = ET.SubElement(xar_el, "toc")
    ET.SubElement(toc_el, "creation-time").text = now_iso

    # Place TOC SHA-1 checksum at heap offset 0 (20 bytes)
    csum_size = 20
    csum_el = ET.SubElement(toc_el, "checksum", style="sha1")
    ET.SubElement(csum_el, "offset").text = "0"
    ET.SubElement(csum_el, "size").text = str(csum_size)

    heap = bytearray()
    next_id = 1
    dir_nodes: dict[tuple[str, ...], ET.Element] = {}

    def add_common_meta(fe: ET.Element, ftype: str, mode: str, name: str, inode: int) -> None:
        ET.SubElement(fe, "ctime").text = now_iso
        ET.SubElement(fe, "mtime").text = now_iso
        ET.SubElement(fe, "atime").text = now_iso
        ET.SubElement(fe, "group").text = "wheel"
        ET.SubElement(fe, "gid").text = "0"
        ET.SubElement(fe, "user").text = "root"
        ET.SubElement(fe, "uid").text = "0"
        ET.SubElement(fe, "mode").text = mode
        ET.SubElement(fe, "deviceno").text = "0"
        ET.SubElement(fe, "inode").text = str(inode)
        ET.SubElement(fe, "type").text = ftype
        ET.SubElement(fe, "name").text = name

    def ensure_dir(parts: tuple[str, ...]) -> ET.Element:
        nonlocal next_id
        if not parts:
            return toc_el
        if parts in dir_nodes:
            return dir_nodes[parts]
        parent = ensure_dir(parts[:-1])
        fid = next_id
        next_id += 1
        fe = ET.SubElement(parent, "file", id=str(fid))
        add_common_meta(fe, "directory", "0755", parts[-1], fid)
        dir_nodes[parts] = fe
        return fe

    for rel_path, raw in entries:
        parts = tuple(p for p in rel_path.strip("/").split("/") if p)
        parent = ensure_dir(parts[:-1])
        offset = csum_size + len(heap)
        heap.extend(raw)
        sha1_hex = hashlib.sha1(raw).hexdigest()

        fid = next_id
        next_id += 1
        fe = ET.SubElement(parent, "file", id=str(fid))
        add_common_meta(fe, "file", "0644", parts[-1], fid)
        data_el = ET.SubElement(fe, "data")
        ET.SubElement(data_el, "length").text = str(len(raw))
        ET.SubElement(data_el, "offset").text = str(offset)
        ET.SubElement(data_el, "size").text = str(len(raw))
        ET.SubElement(data_el, "encoding", style="application/octet-stream")
        ET.SubElement(data_el, "archived-checksum", style="sha1").text = sha1_hex
        ET.SubElement(data_el, "extracted-checksum", style="sha1").text = sha1_hex

    toc_xml = b'<?xml version="1.0" encoding="UTF-8"?>\n' + ET.tostring(xar_el, encoding="utf-8")
    toc_compressed = zlib.compress(toc_xml, level=6)
    toc_sha1 = hashlib.sha1(toc_compressed).digest()

    # xar header: magic(4), size(2)=28, version(2)=1, toc_len_c(8), toc_len_u(8), csum_alg(4)=1(SHA1)
    header = struct.pack(">4sHHQQI", b"xar!", 28, 1, len(toc_compressed), len(toc_xml), 1)
    with open(out_path, "wb") as fp:
        fp.write(header)
        fp.write(toc_compressed)
        fp.write(toc_sha1)
        fp.write(heap)


def _generate_distribution_xml(
    title: str,
    bundle_id: str,
    version: str,
    min_macos: str,
    install_kbytes: int,
    component_pkg_name: str,
    host_architectures: str,
) -> bytes:
    t = xml_escape(title)
    bid = xml_escape(bundle_id)
    ver = xml_escape(version)
    minos = xml_escape(min_macos)
    comp = xml_escape(component_pkg_name)
    arches = xml_escape(host_architectures)
    return (
        '<?xml version="1.0" encoding="utf-8"?>\n'
        '<installer-gui-script minSpecVersion="2">\n'
        f'  <title>{t}</title>\n'
        f'  <options customize="never" require-scripts="false" hostArchitectures="{arches}"/>\n'
        '  <domains enable_anywhere="false" enable_currentUserHome="false" enable_localSystem="true"/>\n'
        '  <volume-check>\n'
        '    <allowed-os-versions>\n'
        f'      <os-version min="{minos}"/>\n'
        '    </allowed-os-versions>\n'
        '  </volume-check>\n'
        '  <choices-outline>\n'
        '    <line choice="default">\n'
        f'      <line choice="{bid}"/>\n'
        '    </line>\n'
        '  </choices-outline>\n'
        '  <choice id="default"/>\n'
        f'  <choice id="{bid}" visible="false">\n'
        f'    <pkg-ref id="{bid}"/>\n'
        '  </choice>\n'
        f'  <pkg-ref id="{bid}" version="{ver}" onConclusion="none" '
        f'installKBytes="{install_kbytes}">#{comp}</pkg-ref>\n'
        '</installer-gui-script>\n'
    ).encode("utf-8")


def build_pkg(
    app_dir: Path,
    pkg_path: Path,
    app_name: str,
    bundle_id: str,
    version: str,
    min_macos: str,
    pkg_kind: str = "component",
    install_location: str = "/",
    relocatable: bool = False,
    auth: str = "root",
    scripts_dir: Path | None = None,
    distribution_xml: Path | None = None,
    host_architectures: str = "arm64,x86_64",
    use_pkgtools: bool = False,
) -> None:
    """Build a genuine flat component or product macOS Installer .pkg with Bom, Payload, and optional Scripts."""
    pkgtools = shutil.which("darwinkit-pkgtools")
    if use_pkgtools or (os.name == "nt" and pkgtools):
        if not pkgtools:
            sys.exit("package-macos-bundle: darwinkit-pkgtools not found on PATH")
        mkbom_cmd_prefix = [pkgtools, "mkbom"]
    else:
        mkbom = find_tool(("mkbom",), "run actions/setup-toolchain with install_packaging_tools=true")
        mkbom_cmd_prefix = [mkbom]
    if pkg_path.exists():
        pkg_path.unlink()

    with tempfile.TemporaryDirectory(prefix="pkg-stage.") as stage:
        stage_p = Path(stage)
        root = stage_p / "root"
        if install_location == "/":
            target_parent = root / "Applications"
            bundle_rel = f"./Applications/{app_dir.name}"
        else:
            target_parent = root
            bundle_rel = f"./{app_dir.name}"
        target_parent.mkdir(parents=True, exist_ok=True)
        shutil.copytree(app_dir, target_parent / app_dir.name, symlinks=True)

        # Build Bom with uid=0, gid=0 (root:wheel) normalization
        bom_path = stage_p / "Bom"
        run([*mkbom_cmd_prefix, "-u", "0", "-g", "0", str(root), str(bom_path)])
        bom_bytes = bom_path.read_bytes()

        # Build gzipped odc cpio Payload
        payload_gz, nfiles, install_kbytes = _make_odc_cpio_gz(root, normalize_root_owner=True)

        # Optional gzipped odc cpio Scripts (preserving executable modes)
        scripts_gz: bytes | None = None
        scripts_xml = ""
        if scripts_dir is not None:
            if not scripts_dir.is_dir():
                sys.exit(f"package-macos-bundle: --scripts-dir not found: {scripts_dir}")
            scripts_gz, _, _ = _make_odc_cpio_gz(scripts_dir, normalize_root_owner=True)
            script_tags = []
            if (scripts_dir / "preinstall").is_file():
                script_tags.append('    <preinstall file="./preinstall"/>')
            if (scripts_dir / "postinstall").is_file():
                script_tags.append('    <postinstall file="./postinstall"/>')
            if script_tags:
                scripts_xml = "  <scripts>\n" + "\n".join(script_tags) + "\n  </scripts>\n"

    reloc_str = "true" if relocatable else "false"
    pkg_info = (
        '<?xml version="1.0" encoding="utf-8"?>\n'
        f'<pkg-info format-version="2" identifier="{xml_escape(bundle_id)}" '
        f'version="{xml_escape(version)}" install-location="{xml_escape(install_location)}" '
        f'relocatable="{reloc_str}" auth="{xml_escape(auth)}">\n'
        f'  <payload numberOfFiles="{nfiles}" installKBytes="{install_kbytes}"/>\n'
        '  <bundle-version>\n'
        f'    <bundle id="{xml_escape(bundle_id)}" CFBundleIdentifier="{xml_escape(bundle_id)}" '
        f'path="{xml_escape(bundle_rel)}" CFBundleShortVersionString="{xml_escape(version)}" '
        f'CFBundleVersion="{xml_escape(version)}"/>\n'
        '  </bundle-version>\n'
        f'{scripts_xml}'
        '</pkg-info>\n'
    ).encode("utf-8")

    if pkg_kind == "component":
        entries: list[tuple[str, bytes]] = [
            ("Bom", bom_bytes),
            ("PackageInfo", pkg_info),
            ("Payload", payload_gz),
        ]
        if scripts_gz is not None:
            entries.append(("Scripts", scripts_gz))
        _write_xar(pkg_path, entries)
    elif pkg_kind == "product":
        comp_name = f"{bundle_id}.pkg"
        if distribution_xml and distribution_xml.is_file():
            dist_bytes = distribution_xml.read_bytes()
        else:
            dist_bytes = _generate_distribution_xml(
                title=app_name,
                bundle_id=bundle_id,
                version=version,
                min_macos=min_macos,
                install_kbytes=install_kbytes,
                component_pkg_name=comp_name,
                host_architectures=host_architectures,
            )
        entries = [
            ("Distribution", dist_bytes),
            (f"{comp_name}/Bom", bom_bytes),
            (f"{comp_name}/PackageInfo", pkg_info),
            (f"{comp_name}/Payload", payload_gz),
        ]
        if scripts_gz is not None:
            entries.append((f"{comp_name}/Scripts", scripts_gz))
        _write_xar(pkg_path, entries)
    else:
        sys.exit(f"package-macos-bundle: unsupported --pkg-kind {pkg_kind!r} (expected component or product)")


def main() -> int:
    ap = argparse.ArgumentParser(description="Assemble, sign, and package macOS .app, UDIF .dmg & .pkg on Linux.")
    ap.add_argument("--app-name", required=True, help="Application name (without .app)")
    ap.add_argument("--volume-name", default="", help="Optional DMG volume name (defaults to app_name[:27])")
    ap.add_argument("--bundle-id", required=True, help="CFBundleIdentifier")
    ap.add_argument("--version", default="1.0.0", help="CFBundleShortVersionString / CFBundleVersion")
    ap.add_argument("--min-macos", default="15.0", help="LSMinimumSystemVersion")
    ap.add_argument("--arm64-bin", type=Path, help="Path to aarch64-apple-darwin Mach-O executable")
    ap.add_argument("--x86-64-bin", type=Path, help="Path to x86_64-apple-darwin Mach-O executable")
    ap.add_argument("--app-bundle", type=Path, help="Existing .app bundle directory to sign/package")
    ap.add_argument("--info-plist", type=Path, help="Custom Info.plist path")
    ap.add_argument("--resources", type=Path, help="Optional directory copied into Contents/Resources")
    ap.add_argument("--out-dir", type=Path, required=True, help="Output directory")
    ap.add_argument("--sign-mode", choices=["adhoc", "p12", "none"], default="adhoc")
    ap.add_argument("--p12-path", type=Path, help="Path to Developer ID Application .p12 when --sign-mode=p12")
    ap.add_argument("--p12-password-env", default="APPLE_P12_PASSWORD")
    ap.add_argument("--entitlements", type=Path, help="Optional entitlements.plist for rcodesign")
    ap.add_argument("--make-dmg", action="store_true", help="Build a genuine UDIF (UDZO) HFS+ .dmg")
    ap.add_argument("--make-pkg", action="store_true", help="Build a macOS Installer .pkg")
    ap.add_argument("--pkg-kind", choices=["component", "product"], default="component")
    ap.add_argument("--install-location", default="/", help="PackageInfo install-location (default '/')")
    ap.add_argument("--relocatable", action="store_true", help="Allow bundle relocation in PackageInfo")
    ap.add_argument("--pkg-auth", default="root", help="PackageInfo auth attribute (default 'root')")
    ap.add_argument("--scripts-dir", type=Path, help="Optional directory containing preinstall/postinstall scripts")
    ap.add_argument("--distribution-xml", type=Path, help="Optional Distribution XML for --pkg-kind=product")
    ap.add_argument("--installer-p12-path", type=Path, help="Optional Developer ID Installer .p12 for signing .pkg")
    ap.add_argument("--installer-p12-password-env", default="APPLE_INSTALLER_P12_PASSWORD")
    ap.add_argument("--use-pkgtools", action="store_true", help="Force darwinkit-pkgtools even on Linux")
    args = ap.parse_args()

    args.out_dir.mkdir(parents=True, exist_ok=True)
    host_arches = "arm64,x86_64"

    if args.app_bundle:
        app_dir = args.out_dir / f"{args.app_name}.app"
        if app_dir.exists():
            secure_rmtree(app_dir)
        shutil.copytree(args.app_bundle, app_dir, symlinks=True)
    else:
        bins = [p for p in (args.arm64_bin, args.x86_64_bin) if p is not None]
        if not bins:
            sys.exit("package-macos-bundle: provide --arm64-bin, --x86-64-bin, or --app-bundle")
        for b in bins:
            if not b.is_file():
                sys.exit(f"package-macos-bundle: binary not found: {b}")
        if args.arm64_bin and not args.x86_64_bin:
            host_arches = "arm64"
        elif args.x86_64_bin and not args.arm64_bin:
            host_arches = "x86_64"
        with tempfile.TemporaryDirectory(prefix="lipo.") as tmp:
            if len(bins) == 2:
                pkgtools = shutil.which("darwinkit-pkgtools")
                lipo_bin = shutil.which("llvm-lipo-18") or shutil.which("llvm-lipo") or shutil.which("lipo")
                exe_path = Path(tmp) / args.app_name
                if lipo_bin:
                    run([lipo_bin, "-create", str(bins[0]), str(bins[1]), "-output", str(exe_path)])
                elif pkgtools:
                    run([pkgtools, "lipo", "-create", str(bins[0]), str(bins[1]), "-output", str(exe_path)])
                else:
                    sys.exit("package-macos-bundle: neither llvm-lipo nor darwinkit-pkgtools found on PATH")
            else:
                exe_path = bins[0]
            app_dir = assemble_app_bundle(
                app_name=args.app_name,
                bundle_id=args.bundle_id,
                version=args.version,
                min_macos=args.min_macos,
                executable_path=exe_path,
                out_dir=args.out_dir,
                info_plist=args.info_plist,
                resources_dir=args.resources,
            )

    sign_with_rcodesign(
        app_dir,
        sign_mode=args.sign_mode,
        p12_path=args.p12_path,
        p12_password_env=args.p12_password_env,
        entitlements=args.entitlements,
        hardened_runtime=(args.sign_mode == "p12"),
    )
    print(f"APP_BUNDLE={app_dir}")

    if args.make_dmg:
        vol_name = args.volume_name.strip() if args.volume_name else _default_volume_name(args.app_name)
        dmg_path = args.out_dir / f"{args.app_name}.dmg"
        build_udif_dmg(app_dir, dmg_path, vol_name, use_pkgtools=args.use_pkgtools)
        if args.sign_mode == "p12":
            sign_with_rcodesign(
                dmg_path,
                sign_mode="p12",
                p12_path=args.p12_path,
                p12_password_env=args.p12_password_env,
                hardened_runtime=False,
            )
        print(f"DMG_PATH={dmg_path}")

    if args.make_pkg:
        pkg_path = args.out_dir / f"{args.app_name}.pkg"
        build_pkg(
            app_dir=app_dir,
            pkg_path=pkg_path,
            app_name=args.app_name,
            bundle_id=args.bundle_id,
            version=args.version,
            min_macos=args.min_macos,
            pkg_kind=args.pkg_kind,
            install_location=args.install_location,
            relocatable=args.relocatable,
            auth=args.pkg_auth,
            scripts_dir=args.scripts_dir,
            distribution_xml=args.distribution_xml,
            host_architectures=host_arches,
            use_pkgtools=args.use_pkgtools,
        )
        if args.installer_p12_path:
            sign_with_rcodesign(
                pkg_path,
                sign_mode="p12",
                p12_path=args.installer_p12_path,
                p12_password_env=args.installer_p12_password_env,
                hardened_runtime=False,
            )
        print(f"PKG_PATH={pkg_path}")

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
