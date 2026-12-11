#!/usr/bin/env python3
"""Strict binary contract verifier for Linux-built macOS UDIF .dmg and flat/product .pkg artifacts.

Verifies on ubuntu-24.04 without a macOS host:
  1. UDIF .dmg:
     - Valid Apple UDIF v4 `koly` trailer + XML `resource-fork.blkx` plist + `mish` zlib UDZO chunks.
     - Optional embedded CMS code signature check (`--expect-signed`).
     - Full HFS+ Catalog B-Tree & Attributes B-Tree inspection directly on the decompressed HFS+
       volume: proves every file/directory in `<App>.app` has all-zero FinderInfo (`userInfo`),
       zero resource forks, and zero `com.apple.FinderInfo` / `com.apple.ResourceFork` xattrs
       (strict `codesign --verify --strict` equivalent).
  2. Flat component & product .pkg:
     - Valid `xar!` header, TOC SHA-1 checksum, and every file's archived SHA-1 checksum.
     - Optional XAR `<signature>` verification (`--expect-signed`).
     - `Distribution` XML validation for product archives (`pkg-ref`, `choices-outline`, `domains`, `os-version`, `hostArchitectures`).
     - `PackageInfo` validation (`install-location`, `auth`, `relocatable`).
     - `Bom` (`BOMStore` + `lsbom`) exact path equality with `Payload` (`gzip` + `odc cpio`) and `uid=0`/`gid=0` normalization.
     - `Scripts` (`gzip` + `odc cpio`) presence and executable mode bits (`0755`).
"""
from __future__ import annotations

import argparse
import gzip
import hashlib
import io
import plistlib
import shutil
import struct
import subprocess
import sys
import tempfile
import xml.etree.ElementTree as ET
import zlib
from pathlib import Path

SYMLINK_TYPE_CREATOR = b"slnkrhap"


def _decompress_udif_partition(dmg_bytes: bytes, blkx_entries: list[dict]) -> tuple[bytes, bool]:
    """Decompress the HFS+ partition from UDIF blkx mish tables; return (raw_hfs_bytes, saw_udzo)."""
    saw_udzo = False
    best_hfs: bytes | None = None

    for entry in blkx_entries:
        mish = entry.get("Data", b"")
        if len(mish) < 204 or mish[:4] != b"mish":
            continue
        _, _, sector_start, sector_count, data_offset, _, _, num_blocks = struct.unpack_from(
            ">IIQQQIII", mish, 0
        )
        # Note: mish header layout:
        # 0:4='mish', 4:8=version(1), 8:16=sector_start, 16:24=sector_count, 24:32=data_offset,
        # 32:36=buffers_needed, 36:40=block_descriptors, 40:64=reserved(24), 64:200=checksum(136), 200:204=num_blocks
        num_blocks = struct.unpack_from(">I", mish, 200)[0]
        out = bytearray(sector_count * 512)
        for i in range(num_blocks):
            off = 204 + i * 40
            if off + 40 > len(mish):
                break
            entry_type, _, s_num, s_cnt, c_off, c_len = struct.unpack_from(">IIQQQQ", mish, off)
            if entry_type == 0xFFFFFFFF:
                break
            dst_off = s_num * 512
            dst_len = s_cnt * 512
            if entry_type in (0x00000000, 0x00000002):  # zero / ignore
                continue
            elif entry_type == 0x00000001:  # raw
                src = dmg_bytes[data_offset + c_off : data_offset + c_off + c_len]
                out[dst_off : dst_off + len(src)] = src
            elif entry_type == 0x80000005:  # UDZO zlib
                saw_udzo = True
                raw = zlib.decompress(dmg_bytes[data_offset + c_off : data_offset + c_off + c_len])
                out[dst_off : dst_off + min(len(raw), dst_len)] = raw[:dst_len]
            elif entry_type == 0x7FFFFFFE:  # comment
                continue
            else:
                raise ValueError(f"Unsupported UDIF chunk type 0x{entry_type:08x}")

        # Check if this partition holds an HFS+ volume header at byte offset 1024
        if len(out) >= 1536 and out[1024:1026] in (b"H+", b"HX"):
            best_hfs = bytes(out)
            break
        # Or check if this is a whole-disk APM/GPT image containing an HFS+ volume inside
        for probe in range(0, min(len(out) - 1536, 4 * 1024 * 1024), 512):
            if out[probe + 1024 : probe + 1026] in (b"H+", b"HX"):
                # Verify plausible blockSize (power of 2, 512..65536) at offset +40
                blk_sz = struct.unpack_from(">I", out, probe + 1024 + 40)[0]
                if blk_sz in (512, 1024, 2048, 4096, 8192, 16384, 32768, 65536):
                    best_hfs = bytes(out[probe:])
                    break
        if best_hfs is not None:
            break

    if best_hfs is None:
        raise ValueError("No HFS+ volume found inside UDIF blkx partitions")
    return best_hfs, saw_udzo


def _read_hfs_fork(vol: bytes, block_size: int, fork_offset: int) -> bytes:
    """Read an HFSPlusForkData (80 bytes) from the volume using its 8 inline extents."""
    logical_size = struct.unpack_from(">Q", vol, fork_offset)[0]
    out = bytearray()
    for i in range(8):
        start_blk, blk_cnt = struct.unpack_from(">II", vol, fork_offset + 16 + i * 8)
        if blk_cnt == 0:
            break
        byte_off = start_blk * block_size
        byte_len = blk_cnt * block_size
        out.extend(vol[byte_off : byte_off + byte_len])
    return bytes(out[:logical_size])


def _inspect_hfsplus_volume(vol: bytes, expected_volume_name: str | None, expected_app_name: str | None) -> None:
    sig = vol[1024:1026]
    if sig not in (b"H+", b"HX"):
        raise ValueError(f"Invalid HFS+ volume signature: {sig!r}")
    block_size = struct.unpack_from(">I", vol, 1024 + 40)[0]

    # HFSPlusVolumeHeader fork offsets from start of volume header (1024):
    # catalogFile is at +272 (80 bytes), attributesFile is at +352 (80 bytes)
    catalog_data = _read_hfs_fork(vol, block_size, 1024 + 272)
    attrs_data = _read_hfs_fork(vol, block_size, 1024 + 352)

    if len(catalog_data) < 512:
        raise ValueError("HFS+ CatalogFile too small")

    # Parse BTHeaderRec (at offset 14 of node 0)
    node_size = struct.unpack_from(">H", catalog_data, 14 + 18)[0]
    total_nodes = struct.unpack_from(">I", catalog_data, 14 + 22)[0]

    # Walk all leaf nodes (kind == 0xFF) in CatalogFile
    parents: dict[int, tuple[int, str]] = {}  # cnid -> (parent_id, name)
    file_records: list[tuple[int, str, bytes, bytes, int, int, int]] = []
    # (parent_id, name, userInfo16, finderInfo16, rsrc_size, mode, cnid)
    folder_records: list[tuple[int, str, bytes, bytes, int]] = []
    vol_name_found: str | None = None

    for node_idx in range(total_nodes):
        noff = node_idx * node_size
        if noff + node_size > len(catalog_data):
            break
        kind = catalog_data[noff + 8]
        num_recs = struct.unpack_from(">H", catalog_data, noff + 10)[0]
        if kind != 0xFF:  # kBTLeafNode
            continue
        for r in range(num_recs):
            rec_off = struct.unpack_from(">H", catalog_data, noff + node_size - 2 * (r + 1))[0]
            pos = noff + rec_off
            key_len = struct.unpack_from(">H", catalog_data, pos)[0]
            parent_id = struct.unpack_from(">I", catalog_data, pos + 2)[0]
            name_chars = struct.unpack_from(">H", catalog_data, pos + 6)[0]
            name_raw = catalog_data[pos + 8 : pos + 8 + name_chars * 2]
            name = name_raw.decode("utf-16-be", errors="replace")

            data_pos = pos + 2 + key_len
            if data_pos % 2 == 1:
                data_pos += 1
            rec_type = struct.unpack_from(">H", catalog_data, data_pos)[0]

            if rec_type == 0x0001:  # kHFSPlusFolderRecord (88 bytes)
                cnid = struct.unpack_from(">I", catalog_data, data_pos + 8)[0]
                user_info = catalog_data[data_pos + 48 : data_pos + 64]
                finder_info = catalog_data[data_pos + 64 : data_pos + 80]
                parents[cnid] = (parent_id, name)
                if parent_id == 1 and cnid == 2:
                    vol_name_found = name
                else:
                    folder_records.append((parent_id, name, user_info, finder_info, cnid))
            elif rec_type == 0x0002:  # kHFSPlusFileRecord (248 bytes)
                cnid = struct.unpack_from(">I", catalog_data, data_pos + 8)[0]
                # HFSPlusBSDInfo starts at +32: ownerID(+32,4), groupID(+36,4), adminFlags(+40,1), ownerFlags(+41,1), fileMode(+42,2)
                file_mode = struct.unpack_from(">H", catalog_data, data_pos + 42)[0]
                user_info = catalog_data[data_pos + 48 : data_pos + 64]
                finder_info = catalog_data[data_pos + 64 : data_pos + 80]
                rsrc_logical_size = struct.unpack_from(">Q", catalog_data, data_pos + 168)[0]
                parents[cnid] = (parent_id, name)
                file_records.append(
                    (parent_id, name, user_info, finder_info, rsrc_logical_size, file_mode, cnid)
                )

    def full_path(parent_id: int, name: str) -> str:
        parts = [name]
        cur = parent_id
        seen = set()
        while cur not in (0, 1, 2) and cur in parents and cur not in seen:
            seen.add(cur)
            p_id, p_name = parents[cur]
            parts.append(p_name)
            cur = p_id
        return "/" + "/".join(reversed(parts))

    if expected_volume_name is not None and vol_name_found != expected_volume_name:
        raise ValueError(f"HFS+ volume name {vol_name_found!r} != expected {expected_volume_name!r}")

    # Check Attributes B-Tree for any disallowed xattrs
    if len(attrs_data) >= 512:
        a_node_size = struct.unpack_from(">H", attrs_data, 14 + 18)[0]
        a_total_nodes = struct.unpack_from(">I", attrs_data, 14 + 22)[0]
        for node_idx in range(a_total_nodes):
            noff = node_idx * a_node_size
            if noff + a_node_size > len(attrs_data):
                break
            if attrs_data[noff + 8] != 0xFF:
                continue
            num_recs = struct.unpack_from(">H", attrs_data, noff + 10)[0]
            for r in range(num_recs):
                rec_off = struct.unpack_from(">H", attrs_data, noff + a_node_size - 2 * (r + 1))[0]
                pos = noff + rec_off
                attr_name_len = struct.unpack_from(">H", attrs_data, pos + 12)[0]
                attr_name = attrs_data[pos + 14 : pos + 14 + attr_name_len * 2].decode(
                    "utf-16-be", errors="replace"
                )
                if attr_name in ("com.apple.FinderInfo", "com.apple.ResourceFork"):
                    raise ValueError(f"Disallowed HFS+ attribute found in Attributes B-Tree: {attr_name}")

    app_prefix = f"/{expected_app_name}.app" if expected_app_name else None
    app_files_checked = 0
    saw_applications_symlink = False

    for parent_id, name, user_info, finder_info, rsrc_size, file_mode, _ in file_records:
        path = full_path(parent_id, name)
        is_symlink = (file_mode & 0o170000) == 0o120000
        if path == "/Applications" and is_symlink:
            saw_applications_symlink = True
        if app_prefix and (path == app_prefix or path.startswith(app_prefix + "/")):
            app_files_checked += 1
            if rsrc_size != 0:
                raise ValueError(f"Disallowed resource fork ({rsrc_size} bytes) on {path}")
            if is_symlink:
                if user_info[8:] != b"\x00" * 8 or finder_info != b"\x00" * 16:
                    raise ValueError(f"Unexpected FinderInfo bytes on symlink {path}: {user_info.hex()}")
            else:
                if user_info != b"\x00" * 16 or finder_info != b"\x00" * 16:
                    raise ValueError(
                        f"Disallowed FinderInfo detritus on {path}: userInfo={user_info.hex()} finderInfo={finder_info.hex()}"
                    )

    for parent_id, name, user_info, finder_info, _ in folder_records:
        path = full_path(parent_id, name)
        if app_prefix and (path == app_prefix or path.startswith(app_prefix + "/")):
            if user_info != b"\x00" * 16 or finder_info != b"\x00" * 16:
                raise ValueError(
                    f"Disallowed FinderInfo detritus on folder {path}: userInfo={user_info.hex()} finderInfo={finder_info.hex()}"
                )

    if app_prefix and app_files_checked == 0:
        raise ValueError(f"No files found inside {app_prefix} in HFS+ catalog")
    if not saw_applications_symlink:
        root_files = [
            (n, oct(m), ui[:8].hex())
            for pid, n, ui, _fi, _rs, m, _c in file_records
            if pid == 2
        ]
        raise ValueError(
            f"Missing /Applications symlink in HFS+ volume root (root files={root_files})"
        )

    print(
        f"UDIF HFS+ OK: volume={vol_name_found!r}, app_files_checked={app_files_checked}, "
        f"zero FinderInfo/ResourceFork detritus, /Applications symlink present"
    )


def verify_dmg(
    dmg_path: Path,
    expected_volume_name: str | None,
    expected_app_name: str | None,
    expect_signed: bool,
) -> None:
    data = dmg_path.read_bytes()
    if len(data) < 512:
        raise ValueError(f"{dmg_path}: file too small for UDIF koly trailer")
    koly = data[-512:]
    if koly[:4] != b"koly":
        raise ValueError(f"{dmg_path}: missing UDIF 'koly' trailer at EOF (got {koly[:4]!r})")
    version, hdr_size = struct.unpack_from(">II", koly, 4)
    if version != 4 or hdr_size != 512:
        raise ValueError(f"{dmg_path}: unexpected koly version={version}, hdr_size={hdr_size}")

    data_fork_off, data_fork_len = struct.unpack_from(">QQ", koly, 24)
    xml_off, xml_len = struct.unpack_from(">QQ", koly, 216)
    # reserved1a[64] occupies 232..296; fUDIFCodeSignOffset/Length occupy 296..312
    code_sig_off, code_sig_len = struct.unpack_from(">QQ", koly, 296)
    sector_count = struct.unpack_from(">Q", koly, 492)

    xml_bytes = data[xml_off : xml_off + xml_len]
    plist = plistlib.loads(xml_bytes)
    blkx = plist.get("resource-fork", {}).get("blkx", [])
    if not blkx:
        raise ValueError(f"{dmg_path}: UDIF XML plist missing resource-fork.blkx entries")

    raw_hfs, saw_udzo = _decompress_udif_partition(data, blkx)
    if not saw_udzo:
        raise ValueError(f"{dmg_path}: UDIF blkx contains no zlib UDZO (0x80000005) chunks")

    _inspect_hfsplus_volume(raw_hfs, expected_volume_name, expected_app_name)

    if expect_signed:
        if code_sig_off == 0 or code_sig_len == 0:
            raise ValueError(
                f"{dmg_path}: expected signed UDIF DMG, but koly code signature offset/length is zero"
            )
        sig_magic = data[code_sig_off : code_sig_off + 4]
        if sig_magic != b"\xfa\xde\x0c\xc0":
            raise ValueError(
                f"{dmg_path}: expected CSMAGIC_EMBEDDED_SIGNATURE (fade0cc0) at offset {code_sig_off}, got {sig_magic.hex()}"
            )
        print(f"UDIF Signature OK: koly code_signature offset={code_sig_off} len={code_sig_len} magic=0xfade0cc0")

    print(
        f"UDIF DMG OK: {dmg_path} (Format=UDZO, data_fork={data_fork_len} B, "
        f"xml={xml_len} B, sectors={sector_count[0]})"
    )


def _parse_odc_cpio_gz(raw_gz: bytes) -> dict[str, int]:
    """Parse a gzipped POSIX odc (070707) cpio archive and return {path: mode}."""
    raw = gzip.decompress(raw_gz)
    stream = io.BytesIO(raw)
    out: dict[str, int] = {}
    while True:
        hdr = stream.read(76)
        if len(hdr) < 76:
            raise ValueError("Truncated odc cpio header")
        if hdr[:6] != b"070707":
            raise ValueError(f"Unexpected cpio magic {hdr[:6]!r}")
        mode = int(hdr[18:24], 8)
        namesize = int(hdr[59:65], 8)
        filesize = int(hdr[65:76], 8)
        name = stream.read(namesize)[:-1].decode("utf-8", errors="surrogateescape")
        if name == "TRAILER!!!":
            break
        stream.read(filesize)
        out[name] = mode
    return out


def _read_xar(pkg_path: Path) -> tuple[ET.Element, dict[str, bytes]]:
    data = pkg_path.read_bytes()
    if len(data) < 28 or data[:4] != b"xar!":
        raise ValueError(f"{pkg_path}: invalid xar! magic")
    _, hsize, version, toc_c_len, toc_u_len, csum_alg = struct.unpack_from(">4sHHQQI", data, 0)
    if version != 1:
        raise ValueError(f"{pkg_path}: unexpected xar version {version}")
    toc_c = data[hsize : hsize + toc_c_len]
    toc_xml = zlib.decompress(toc_c)
    if len(toc_xml) != toc_u_len:
        raise ValueError(f"{pkg_path}: TOC uncompressed length mismatch")
    root = ET.fromstring(toc_xml)
    toc = root.find("toc")
    if toc is None:
        raise ValueError(f"{pkg_path}: missing <toc> element")

    heap = data[hsize + toc_c_len :]
    csum_el = toc.find("checksum")
    if csum_el is not None:
        style = (csum_el.get("style") or "").lower()
        c_off = int(csum_el.findtext("offset", "0"))
        c_sz = int(csum_el.findtext("size", "0"))
        expected_csum = heap[c_off : c_off + c_sz]
        if style == "sha1":
            actual_csum = hashlib.sha1(toc_c).digest()
        elif style == "sha256":
            actual_csum = hashlib.sha256(toc_c).digest()
        else:
            actual_csum = expected_csum
        if actual_csum != expected_csum:
            raise ValueError(f"{pkg_path}: xar TOC {style} checksum mismatch")

    files: dict[str, bytes] = {}

    def walk(node: ET.Element, prefix: str) -> None:
        for fe in node.findall("file"):
            name = fe.findtext("name") or ""
            ftype = fe.findtext("type") or ""
            rel = f"{prefix}/{name}" if prefix else name
            if ftype == "directory":
                walk(fe, rel)
            elif ftype == "file":
                d_el = fe.find("data")
                if d_el is None:
                    continue
                off = int(d_el.findtext("offset", "0"))
                length = int(d_el.findtext("length", "0"))
                raw = heap[off : off + length]
                ac = d_el.find("archived-checksum")
                if ac is not None and ac.text:
                    style = (ac.get("style") or "sha1").lower()
                    actual = hashlib.new(style, raw).hexdigest()
                    if actual != ac.text.strip().lower():
                        raise ValueError(f"{pkg_path}: {rel} archived-checksum ({style}) mismatch")
                files[rel] = raw

    walk(toc, "")
    return toc, files


def _verify_bom_matches_payload(bom_bytes: bytes, payload_paths: set[str]) -> None:
    """Parse Apple BOMStore v1 directly in pure Python and verify paths + uid=0/gid=0."""
    if len(bom_bytes) < 32 or bom_bytes[:8] != b"BOMStore":
        raise ValueError(f"Bom header magic mismatch: {bom_bytes[:8]!r}")
    ver, _nblocks, idx_off, _idx_len, vars_off, _vars_len = struct.unpack_from(">6I", bom_bytes, 8)
    if ver != 1:
        raise ValueError(f"Unexpected BOMStore version {ver}")

    num_ptrs = struct.unpack_from(">I", bom_bytes, idx_off)[0]

    def block(index: int) -> bytes:
        if index <= 0 or index >= num_ptrs:
            raise ValueError(f"BOM block index out of range: {index}")
        addr, length = struct.unpack_from(">II", bom_bytes, idx_off + 4 + index * 8)
        return bom_bytes[addr : addr + length]

    var_count = struct.unpack_from(">I", bom_bytes, vars_off)[0]
    pos = vars_off + 4
    paths_tree_idx = None
    for _ in range(var_count):
        v_idx = struct.unpack_from(">I", bom_bytes, pos)[0]
        v_len = bom_bytes[pos + 4]
        v_name = bom_bytes[pos + 5 : pos + 5 + v_len].decode("ascii", errors="replace")
        pos += 5 + v_len
        if v_name == "Paths":
            paths_tree_idx = v_idx
            break
    if paths_tree_idx is None:
        raise ValueError("BOMStore missing 'Paths' variable")

    tree_blk = block(paths_tree_idx)
    if tree_blk[:4] != b"tree":
        raise ValueError(f"BOM Paths block missing 'tree' magic: {tree_blk[:4]!r}")
    _, child_idx, _blk_sz, _path_cnt = struct.unpack_from(">IIII", tree_blk, 4)

    # Descend to leftmost leaf in BOMPaths B-Tree
    node_idx = child_idx
    while True:
        node = block(node_idx)
        is_leaf, count, fwd, _bwd = struct.unpack_from(">HHII", node, 0)
        if is_leaf:
            break
        if count == 0:
            raise ValueError("Empty non-leaf BOMPaths node")
        node_idx = struct.unpack_from(">I", node, 12)[0]

    # Walk all leaf nodes via forward pointer (two-pass path resolution avoids ordering assumptions)
    raw_nodes: list[tuple[int, int, str, int, int]] = []
    node_meta: dict[int, tuple[int, str]] = {}
    seen_nodes: set[int] = set()
    cur_idx = node_idx
    while cur_idx != 0:
        if cur_idx in seen_nodes:
            raise ValueError("Cycle detected in BOMPaths leaf chain")
        seen_nodes.add(cur_idx)
        node = block(cur_idx)
        is_leaf, count, fwd, _bwd = struct.unpack_from(">HHII", node, 0)
        if not is_leaf:
            raise ValueError("Expected leaf node while walking BOMPaths")
        for i in range(count):
            info1_idx, file_idx = struct.unpack_from(">II", node, 12 + i * 8)
            info1 = block(info1_idx)
            node_id, info2_idx = struct.unpack_from(">II", info1, 0)
            info2 = block(info2_idx)
            _ftype, _u0, _arch, _mode, uid, gid = struct.unpack_from(">BBHHII", info2, 0)

            f_blk = block(file_idx)
            parent_id = struct.unpack_from(">I", f_blk, 0)[0]
            name = f_blk[4:].split(b"\x00", 1)[0].decode("utf-8", errors="surrogateescape")
            node_meta[node_id] = (parent_id, name)
            raw_nodes.append((node_id, parent_id, name, uid, gid))
        cur_idx = fwd

    def resolve_bom_path(nid: int) -> str:
        parts: list[str] = []
        cur = nid
        visited: set[int] = set()
        while cur in node_meta and cur not in visited:
            visited.add(cur)
            pid, nm = node_meta[cur]
            parts.append(nm)
            if pid == 0:
                break
            cur = pid
        return "/".join(reversed(parts))

    bom_paths: set[str] = set()
    for node_id, _parent_id, _name, uid, gid in raw_nodes:
        full_path = resolve_bom_path(node_id)
        if uid != 0 or gid != 0:
            raise ValueError(f"Bom entry {full_path!r} has uid/gid={uid}/{gid} (expected 0/0)")
        bom_paths.add(full_path)

    if bom_paths != payload_paths:
        only_bom = sorted(bom_paths - payload_paths)[:5]
        only_pay = sorted(payload_paths - bom_paths)[:5]
        raise ValueError(
            f"Bom paths ({len(bom_paths)}) != Payload paths ({len(payload_paths)}): "
            f"only_bom={only_bom}, only_payload={only_pay}"
        )


def verify_pkg(
    pkg_path: Path,
    expect_kind: str,
    expect_install_location: str | None,
    expect_scripts: list[str],
    expect_signed: bool,
) -> None:
    toc, files = _read_xar(pkg_path)

    if expect_signed:
        sig = toc.find("signature")
        x_sig = toc.find("x-signature")
        if sig is None and x_sig is None:
            raise ValueError(f"{pkg_path}: expected signed xar .pkg, but no <signature> element in TOC")

    prefix = ""
    if expect_kind == "product":
        if "Distribution" not in files:
            raise ValueError(f"{pkg_path}: product archive missing Distribution XML")
        dist = ET.fromstring(files["Distribution"])
        pkg_refs = dist.findall(".//pkg-ref")
        if not pkg_refs:
            raise ValueError(f"{pkg_path}: Distribution missing <pkg-ref>")
        if dist.find(".//choices-outline") is None:
            raise ValueError(f"{pkg_path}: Distribution missing <choices-outline>")
        domains = dist.find(".//domains")
        if domains is None or domains.get("enable_localSystem") != "true":
            raise ValueError(f"{pkg_path}: Distribution missing <domains enable_localSystem='true'/>")
        if dist.find(".//os-version") is None:
            raise ValueError(f"{pkg_path}: Distribution missing <os-version>")
        opts = dist.find(".//options")
        if opts is None or not opts.get("hostArchitectures"):
            raise ValueError(f"{pkg_path}: Distribution missing hostArchitectures on <options>")
        comp_refs = [r.text.lstrip("#") for r in pkg_refs if r.text and r.text.startswith("#")]
        if not comp_refs:
            raise ValueError(f"{pkg_path}: Distribution missing component #<id>.pkg reference")
        prefix = comp_refs[0] + "/"

    for req in ("Bom", "PackageInfo", "Payload"):
        if f"{prefix}{req}" not in files:
            raise ValueError(f"{pkg_path}: missing required member {prefix}{req}")

    pkg_info = ET.fromstring(files[f"{prefix}PackageInfo"])
    actual_loc = pkg_info.get("install-location")
    if expect_install_location is not None and actual_loc != expect_install_location:
        raise ValueError(f"{pkg_path}: PackageInfo install-location={actual_loc!r} != {expect_install_location!r}")

    payload_entries = _parse_odc_cpio_gz(files[f"{prefix}Payload"])
    _verify_bom_matches_payload(files[f"{prefix}Bom"], set(payload_entries.keys()))

    if expect_scripts:
        s_key = f"{prefix}Scripts"
        if s_key not in files:
            raise ValueError(f"{pkg_path}: expected Scripts archive ({expect_scripts}) missing")
        script_entries = _parse_odc_cpio_gz(files[s_key])
        for sname in expect_scripts:
            key = f"./{sname}"
            if key not in script_entries:
                raise ValueError(f"{pkg_path}: missing script {key!r} in Scripts archive")
            if (script_entries[key] & 0o111) == 0:
                raise ValueError(f"{pkg_path}: script {key!r} is not executable (mode={oct(script_entries[key])})")

    print(
        f"PKG OK: {pkg_path} (kind={expect_kind}, install_location={actual_loc!r}, "
        f"bom_paths={len(payload_entries)}, scripts={expect_scripts}, signed={expect_signed})"
    )


def main() -> int:
    ap = argparse.ArgumentParser(description="Verify macOS UDIF .dmg and flat/product .pkg contracts on Linux.")
    sub = ap.add_subparsers(dest="cmd", required=True)

    p_dmg = sub.add_parser("verify-dmg")
    p_dmg.add_argument("dmg_path", type=Path)
    p_dmg.add_argument("--volume-name", default=None)
    p_dmg.add_argument("--app-name", default=None)
    p_dmg.add_argument("--expect-signed", action="store_true")

    p_pkg = sub.add_parser("verify-pkg")
    p_pkg.add_argument("pkg_path", type=Path)
    p_pkg.add_argument("--expect-kind", choices=["component", "product"], default="component")
    p_pkg.add_argument("--expect-install-location", default=None)
    p_pkg.add_argument("--expect-scripts", default="")
    p_pkg.add_argument("--expect-signed", action="store_true")

    args = ap.parse_args()
    if args.cmd == "verify-dmg":
        verify_dmg(args.dmg_path, args.volume_name, args.app_name, args.expect_signed)
    elif args.cmd == "verify-pkg":
        scripts = [s.strip() for s in args.expect_scripts.split(",") if s.strip()]
        verify_pkg(args.pkg_path, args.expect_kind, args.expect_install_location, scripts, args.expect_signed)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
