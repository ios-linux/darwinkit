#!/usr/bin/env python3
"""Fetch an official MacOSX.sdk directly from Apple's public Command Line Tools CDN on Linux.

Apple serves Command Line Tools packages via swscan.apple.com / swcdn.apple.com without
authentication (the same public catalog used by `xcode-select --install`). This script
downloads CLTools_macOSNMOS_SDK.pkg (~70 MB), verifies the xar Payload checksum, unpacks
pbzx + cpio in pure Python stdlib, and extracts MacOSX<version>.sdk to --out.

With --swift-out, it also downloads CLTools_Executables.pkg (~330 MB) from the same CLT release
and extracts only the Swift pieces a Linux-hosted swiftc needs to target *-apple-macosx: the
toolchain's usr/lib/swift (macosx/ compatibility archives, apinotes, C++ interop headers) and
the matching clang resource directory (builtin headers, libclang_rt.*osx*.a). Executables,
host plugins (Mach-O) and other platforms are skipped. clt-swift.json records the release and
the Apple Swift compiler version of the SDK's swiftinterface files.

Nothing downloaded by this script is committed to or redistributed by ios-linux/darwinkit.
By passing --accept-apple-clt-license, the caller confirms acceptance of Apple's Xcode and
Apple SDKs Agreement.
"""
from __future__ import annotations

import argparse
import collections
from concurrent.futures import ThreadPoolExecutor
import gzip
import hashlib
import http.client
import io
import lzma
import os
import plistlib
import random
import shutil
import struct
import sys
import tempfile
import time
import urllib.error
import urllib.request
import xml.etree.ElementTree as ET
import zlib

CATALOG = (
    "https://swscan.apple.com/content/catalogs/others/"
    "index-27-26-15-14-13-12-10.16-10.15-10.14-10.13-10.12-"
    "10.11-10.10-10.9-mountainlion-lion-snowleopard-leopard.merged-1.sucatalog.gz"
)
SDK_PKG = "CLTools_macOSNMOS_SDK.pkg"
EXECUTABLES_PKGS = ("CLTools_Executables.pkg", "CLTools_Executables_Universal.pkg")
RETRYABLE_HTTP_CODES = frozenset({408, 429, 500, 502, 503, 504})


def _is_retryable_exc(exc: BaseException) -> bool:
    if isinstance(exc, urllib.error.HTTPError):
        return exc.code in RETRYABLE_HTTP_CODES
    return isinstance(
        exc,
        (
            urllib.error.URLError,
            TimeoutError,
            http.client.IncompleteRead,
            http.client.RemoteDisconnected,
            ConnectionResetError,
            ConnectionAbortedError,
            BrokenPipeError,
        ),
    )


def _retry_sleep(attempt: int) -> None:
    # Exponential backoff: ~2s, 4s, 8s (+ small jitter) across 4 total attempts.
    delay = (2 ** attempt) + random.uniform(0.0, 0.5)
    time.sleep(delay)


def fetch_bytes(url: str) -> bytes:
    last_err: BaseException | None = None
    for attempt in range(1, 5):
        try:
            with urllib.request.urlopen(url, timeout=60) as resp:
                return resp.read()
        except Exception as exc:
            last_err = exc
            if attempt < 4 and _is_retryable_exc(exc):
                print(
                    f"fetch-macos-sdk: transient error fetching {url} (attempt {attempt}/4): {exc}; retrying...",
                    file=sys.stderr,
                )
                _retry_sleep(attempt)
                continue
            raise
    raise RuntimeError(f"fetch-macos-sdk: failed to fetch {url}: {last_err}")


def list_releases(catalog_url: str) -> list[tuple[object, str, str, int, dict[str, tuple[str, int]]]]:
    """(date, product id, SDK pkg URL, SDK pkg size, {pkg name: (URL, size)}) per CLT release, oldest first."""
    data = fetch_bytes(catalog_url)
    if data[:2] == b"\x1f\x8b":
        data = gzip.decompress(data)
    out = []
    for pid, product in plistlib.loads(data).get("Products", {}).items():
        pkgs = {
            pkg.get("URL", "").rsplit("/", 1)[-1]: (pkg.get("URL", ""), int(pkg.get("Size", 0)))
            for pkg in product.get("Packages", [])
        }
        if SDK_PKG in pkgs:
            url, size = pkgs[SDK_PKG]
            out.append((product.get("PostDate"), pid, url, size, pkgs))
    return sorted(out, key=lambda row: (str(row[0]), row[1]))


def download_file(url: str, expected_size: int, dest: str) -> None:
    part = f"{dest}.{os.getpid()}.part"
    last_err: BaseException | None = None
    for attempt in range(1, 5):
        written = 0
        try:
            with urllib.request.urlopen(url, timeout=120) as resp, open(part, "wb") as out:
                while True:
                    chunk = resp.read(1 << 20)
                    if not chunk:
                        break
                    out.write(chunk)
                    written += len(chunk)
            if expected_size and written != expected_size:
                raise http.client.IncompleteRead(b"", expected_size - written)
            os.replace(part, dest)
            return
        except Exception as exc:
            last_err = exc
            try:
                if os.path.lexists(part):
                    os.unlink(part)
            except OSError:
                pass
            if attempt < 4 and _is_retryable_exc(exc):
                print(
                    f"fetch-macos-sdk: transient error downloading {url} (attempt {attempt}/4): {exc}; retrying...",
                    file=sys.stderr,
                )
                _retry_sleep(attempt)
                continue
            if expected_size and written != expected_size and isinstance(exc, http.client.IncompleteRead):
                sys.exit(f"fetch-macos-sdk: {url}: got {written} bytes, catalog expected {expected_size}")
            raise
    sys.exit(f"fetch-macos-sdk: failed to download {url}: {last_err}")


def xar_payload_info(fp) -> tuple[int, int, tuple[str, str]]:
    magic, hsize, _, toc_c, _toc_u = struct.unpack(">4sHHQQ", fp.read(24))
    if magic != b"xar!":
        sys.exit("fetch-macos-sdk: downloaded package is not a valid xar archive")
    fp.seek(hsize)
    toc = ET.fromstring(zlib.decompress(fp.read(toc_c)))
    heap = hsize + toc_c
    for fe in toc.iter("file"):
        if fe.findtext("name") == "Payload":
            data_node = fe.find("data")
            sha_node = data_node.find("archived-checksum") if data_node is not None else None
            if sha_node is None or not (sha_node.text or "").strip():
                sys.exit("fetch-macos-sdk: xar Payload has no archived-checksum; refusing an unverified payload")
            return (
                heap + int(data_node.findtext("offset")),
                int(data_node.findtext("length")),
                (sha_node.get("style", "").lower(), sha_node.text.strip().lower()),
            )
    sys.exit("fetch-macos-sdk: no Payload entry found inside xar package")


XAR_CHECKSUMS = ("sha1", "sha256", "sha512", "md5")


def verify_payload(fp, off: int, length: int, alg: str, expected_digest: str, name: str) -> None:
    """Hash the xar heap bytes of the Payload against the TOC's archived-checksum."""
    if alg not in XAR_CHECKSUMS:
        sys.exit(f"fetch-macos-sdk: {name}: unsupported xar checksum style {alg!r}")
    fp.seek(off)
    hasher = hashlib.new(alg)
    remaining = length
    while remaining > 0:
        chunk = fp.read(min(1 << 20, remaining))
        if not chunk:
            sys.exit(f"fetch-macos-sdk: {name}: truncated xar Payload")
        hasher.update(chunk)
        remaining -= len(chunk)
    if hasher.hexdigest() != expected_digest:
        sys.exit(f"fetch-macos-sdk: {name}: xar Payload checksum mismatch")


def _decode_pbzx_chunk(chunk: bytes) -> bytes:
    return lzma.decompress(chunk) if chunk[:6] == b"\xfd7zXZ\x00" else chunk


class PbzxReader(io.RawIOBase):
    """Streaming decoder for Apple pbzx (chunked xz / raw) payloads with bounded parallel xz lookahead."""

    def __init__(self, fp, length: int, max_workers: int | None = None):
        self.fp = fp
        self.left = length
        self.buf = b""
        self._buf_off = 0
        if fp.read(4) != b"pbzx":
            sys.exit("fetch-macos-sdk: Payload does not have pbzx header")
        fp.read(8)
        self.left -= 12
        workers = max_workers if max_workers is not None else min(4, max(1, os.cpu_count() or 2))
        self._workers = max(1, workers)
        self._lookahead = self._workers * 2
        self._pool: ThreadPoolExecutor | None = (
            ThreadPoolExecutor(max_workers=self._workers) if self._workers > 1 else None
        )
        self._pending: collections.deque = collections.deque()

    def readable(self) -> bool:
        return True

    def _read_next_raw_chunk(self) -> bytes:
        header = self.fp.read(16)
        if len(header) != 16 or self.left < 16:
            sys.exit("fetch-macos-sdk: truncated pbzx chunk header")
        _, chunk_len = struct.unpack(">QQ", header)
        if chunk_len > self.left - 16:
            sys.exit(f"fetch-macos-sdk: pbzx chunk of {chunk_len} bytes runs past the Payload")
        chunk = self.fp.read(chunk_len)
        if len(chunk) != chunk_len:
            sys.exit("fetch-macos-sdk: truncated pbzx chunk")
        self.left -= 16 + chunk_len
        return chunk

    def _fill_queue(self) -> None:
        if self._pool is None:
            return
        while self.left > 0 and len(self._pending) < self._lookahead:
            raw = self._read_next_raw_chunk()
            self._pending.append(self._pool.submit(_decode_pbzx_chunk, raw))

    def readinto(self, target) -> int:
        while self._buf_off >= len(self.buf):
            if self._pool is not None:
                self._fill_queue()
                if not self._pending:
                    return 0
                fut = self._pending.popleft()
                self.buf = fut.result()
                self._buf_off = 0
                self._fill_queue()
            else:
                if self.left <= 0:
                    return 0
                self.buf = _decode_pbzx_chunk(self._read_next_raw_chunk())
                self._buf_off = 0
        avail = len(self.buf) - self._buf_off
        count = min(len(target), avail)
        target[:count] = self.buf[self._buf_off : self._buf_off + count]
        self._buf_off += count
        if self._buf_off >= len(self.buf):
            self.buf = b""
            self._buf_off = 0
        return count

    def close(self) -> None:
        pool = self._pool
        self._pool = None
        self._pending.clear()
        if pool is not None:
            pool.shutdown(wait=True, cancel_futures=True)
        super().close()


def _win_long(path: str) -> str:
    """Prefix absolute Windows paths with \\\\?\\ to avoid MAX_PATH (260-char) failures."""
    if os.name != "nt":
        return path
    ap = os.path.abspath(path)
    if ap.startswith("\\\\?\\"):
        return ap
    if ap.startswith("\\\\"):
        return "\\\\?\\UNC\\" + ap[2:]
    return "\\\\?\\" + ap


_WIN_RESERVED_NAMES = frozenset({
    "CON", "PRN", "AUX", "NUL",
    *(f"COM{i}" for i in range(1, 10)),
    *(f"LPT{i}" for i in range(1, 10)),
})


def _validate_rel_parts(rel: str) -> list[str] | None:
    if rel.startswith("/") or "\\" in rel or "\0" in rel:
        sys.exit(f"fetch-macos-sdk: refusing unsafe cpio entry path: {rel!r}")
    parts = [part for part in rel.split("/") if part not in ("", ".")]
    for idx, part in enumerate(parts):
        if part == "..":
            sys.exit(f"fetch-macos-sdk: refusing cpio entry outside the extraction root: {rel!r}")
        if idx == 0 and ":" in part:
            sys.exit(f"fetch-macos-sdk: refusing drive-letter/colon root in cpio entry: {rel!r}")
        if os.name == "nt":
            if ":" in part:
                # On Windows, macOS SDK manpages contain Perl module names like APR::Base64.3pm which are
                # illegal NTFS filenames (colon = ADS) and unused by any compiler/linker; skip manpages safely,
                # while still refusing drive-letter roots or any non-manpage colon path.
                if "man" in parts[:idx]:
                    return None
                sys.exit(f"fetch-macos-sdk: refusing cpio entry with colon/ADS: {rel!r}")
            if any(ch in part for ch in ('*', '?', '"', '<', '>', '|')):
                if "man" in parts[:idx]:
                    return None
                sys.exit(f"fetch-macos-sdk: refusing Windows-illegal filename in cpio entry: {rel!r}")
            if part.endswith((" ", ".")):
                if "man" in parts[:idx]:
                    return None
                sys.exit(f"fetch-macos-sdk: refusing Windows trailing dot/space filename in cpio entry: {rel!r}")
            stem = part.split(".", 1)[0].rstrip(" ").upper()
            if stem in _WIN_RESERVED_NAMES:
                sys.exit(f"fetch-macos-sdk: refusing Windows reserved device name in cpio entry: {rel!r}")
    return parts


def _materialize_windows_symlinks(root: str, pending: list[tuple[str, str]]) -> None:
    """Resolve deferred symlinks on Windows (deepest-first multi-pass so chained framework symlinks
    like `Foundation.framework/Versions/Current -> C` exist before `Foundation.framework/Headers ->
    Versions/Current/Headers`, ensuring NTFS creates directory symlinks instead of file symlinks)."""
    real_root = os.path.realpath(root)

    # Sort deepest paths first so inner symlinks (e.g. Versions/Current) are materialized before outer ones
    remaining = sorted(pending, key=lambda item: (item[0].count(os.sep), item[0]), reverse=True)

    for pass_idx in range(4):
        if not remaining:
            break
        deferred: list[tuple[str, str]] = []
        progress = False
        for out_path, target in remaining:
            parent_dir = os.path.dirname(out_path)
            win_target = target.replace("/", "\\")
            resolved = os.path.normpath(os.path.join(parent_dir, win_target))
            long_resolved = _win_long(resolved)
            target_exists = os.path.lexists(long_resolved)
            # Defer unresolved targets on earlier passes so chained symlinks resolve first
            if not target_exists and pass_idx < 3:
                deferred.append((out_path, target))
                continue
            is_dir = os.path.isdir(long_resolved)
            long_out = _win_long(out_path)
            if os.path.lexists(long_out):
                replace_path(long_out)
            try:
                os.symlink(win_target, long_out, target_is_directory=is_dir)
                progress = True
                continue
            except OSError as exc:
                # WinError 1314: client lacks SeCreateSymbolicLinkPrivilege (non-Developer-Mode user PC)
                if getattr(exc, "winerror", None) != 1314:
                    raise
            # Unprivileged fallback: verify target stays inside extraction root before junction/copy
            norm_resolved = os.path.realpath(resolved)
            try:
                common = os.path.commonpath([real_root, norm_resolved])
            except ValueError:
                common = ""
            if common != real_root:
                continue
            if is_dir:
                # Use a relocatable directory copy rather than an NTFS junction (`mklink /J`),
                # because junctions store an absolute target path that breaks as soon as the
                # staging temp directory is renamed into `--out` or `--swift-out`.
                norm_out = os.path.normcase(os.path.abspath(out_path))
                norm_res = os.path.normcase(os.path.abspath(resolved))
                if norm_out != norm_res and not norm_res.startswith(norm_out + os.sep) and not norm_out.startswith(norm_res + os.sep):
                    shutil.copytree(long_resolved, long_out, symlinks=False, dirs_exist_ok=True)
                progress = True
            elif os.path.isfile(long_resolved):
                try:
                    os.link(long_resolved, long_out)
                except OSError:
                    shutil.copy2(long_resolved, long_out)
                progress = True
        if not progress and pass_idx < 3:
            # No further targets became resolvable; materialize any remaining dangling links on final pass
            remaining = deferred
            if remaining:
                for out_path, target in remaining:
                    win_target = target.replace("/", "\\")
                    long_out = _win_long(out_path)
                    if os.path.lexists(long_out):
                        replace_path(long_out)
                    try:
                        os.symlink(win_target, long_out, target_is_directory=False)
                    except OSError as exc:
                        if getattr(exc, "winerror", None) != 1314:
                            raise
            break
        remaining = deferred


def write_entry(dest_parent: str, rel: str, mode: int, nlink: int, key: tuple[int, int], payload: bytes,
                hardlinks: dict[tuple[int, int], str], skipped: set[tuple[int, int]],
                pending_symlinks: list[tuple[str, str]] | None = None) -> None:
    """Write one cpio entry under dest_parent, never outside it.

    rel must be a plain relative path (no absolute path, no `..`), and no directory on the way may
    be a symlink, so a planted link cannot redirect later entries. Symlink *entries* are created
    as-is (the SDK has relative ones such as MacOSX.sdk -> MacOSX27.2.sdk) but are never written
    through."""
    parts = _validate_rel_parts(rel)
    if not parts:
        return
    root = os.path.realpath(dest_parent)
    out_path = os.path.join(root, *parts)
    parent = root
    for part in parts[:-1]:
        parent = os.path.join(parent, part)
        if os.path.islink(_win_long(parent)):
            sys.exit(f"fetch-macos-sdk: refusing to write {rel!r} through the symlink {parent}")
    kind = mode & 0o170000
    long_out = _win_long(out_path)
    if kind == 0o040000:
        if os.path.islink(long_out):
            sys.exit(f"fetch-macos-sdk: directory entry {rel!r} is already a symlink")
        os.makedirs(long_out, exist_ok=True)
        return
    os.makedirs(_win_long(os.path.dirname(out_path)), exist_ok=True)
    if kind == 0o120000:
        target = payload.decode("utf-8", errors="surrogateescape")
        if os.name == "nt" and pending_symlinks is not None:
            pending_symlinks.append((out_path, target))
        else:
            if os.path.lexists(long_out):
                os.unlink(long_out)
            os.symlink(target, long_out)
    elif kind == 0o100000:
        if os.path.lexists(long_out):
            os.unlink(long_out)
        if nlink > 1 and not payload:
            if key in hardlinks:
                try:
                    os.link(_win_long(hardlinks[key]), long_out)
                except OSError:
                    shutil.copy2(_win_long(hardlinks[key]), long_out)
                return
            if key in skipped:
                sys.exit(f"fetch-macos-sdk: {rel!r} is a hard link to an entry outside the selection")
        with open(long_out, "wb") as out_fp:
            out_fp.write(payload)
        if os.name != "nt":
            os.chmod(long_out, (mode & 0o777) | 0o200)
        if nlink > 1:
            hardlinks[key] = out_path


def extract_tree(stream, dest_parent: str, select) -> None:
    """Extract the cpio entries for which select(name) returns a relative path; stream past the rest."""
    def read_exact(n: int) -> bytes:
        chunks = []
        remaining = n
        while remaining > 0:
            part = stream.read(remaining)
            if not part:
                sys.exit("fetch-macos-sdk: unexpected EOF while reading cpio stream")
            chunks.append(part)
            remaining -= len(part)
        return b"".join(chunks)

    def skip(n: int) -> None:
        while n > 0:
            n -= len(read_exact(min(n, 1 << 20)))

    hardlinks: dict[tuple[int, int], str] = {}
    skipped: set[tuple[int, int]] = set()
    pending_symlinks: list[tuple[str, str]] = []
    while True:
        hdr = read_exact(76)
        if hdr[:6] != b"070707":
            sys.exit("fetch-macos-sdk: unexpected cpio header format")
        dev = int(hdr[6:12], 8)
        ino = int(hdr[12:18], 8)
        mode = int(hdr[18:24], 8)
        nlink = int(hdr[36:42], 8)
        namesize = int(hdr[59:65], 8)
        filesize = int(hdr[65:76], 8)
        name = read_exact(namesize)[:-1].decode("utf-8", errors="surrogateescape")
        if name == "TRAILER!!!":
            break
        rel = select(name)
        if not rel:
            if nlink > 1 and filesize:
                skipped.add((dev, ino))
            skip(filesize)
            continue
        write_entry(
            dest_parent, rel, mode, nlink, (dev, ino), read_exact(filesize),
            hardlinks, skipped, pending_symlinks,
        )
    if os.name == "nt" and pending_symlinks:
        _materialize_windows_symlinks(dest_parent, pending_symlinks)


# Swift pieces of CommandLineTools/usr/lib that a Linux swiftc needs as its macOS -resource-dir.
SWIFT_KEEP = ("swift/macosx/", "swift/apinotes/", "swift/shims/", "swift/swiftToCxx/")


def select_clt_swift(name: str) -> str | None:
    marker = "/CommandLineTools/usr/lib/"
    idx = name.find(marker)
    if idx < 0:
        return None
    rel = name[idx + len(marker):]
    if rel in ("swift", "clang", "swift/clang") or rel.startswith(SWIFT_KEEP) or rel.rstrip("/") in (
        k.rstrip("/") for k in SWIFT_KEEP
    ):
        return rel
    parts = rel.split("/")
    # clang/<version>/include/... and clang/<version>/lib/darwin/libclang_rt.*osx*.a
    if parts[0] == "clang" and len(parts) >= 2:
        if len(parts) == 2 or parts[2] == "include":
            return rel
        if parts[2] == "lib" and (len(parts) <= 4 and (len(parts) == 3 or parts[3] == "darwin")):
            return rel
        if parts[2] == "lib" and len(parts) == 5 and parts[3] == "darwin" and "osx" in parts[4]:
            return rel
    return None


def swift_compiler_version(sdk_dir: str) -> tuple[str, str]:
    """(public version, swiftlang build) from the SDK stdlib's swiftinterface header."""
    import glob
    import re
    for path in sorted(glob.glob(os.path.join(sdk_dir, "usr/lib/swift/Swift.swiftmodule/*-apple-macos.swiftinterface"))):
        with open(path, encoding="utf-8", errors="replace") as fp:
            head = fp.read(4096)
        m = re.search(r"swift-compiler-version: Apple Swift version ([0-9]+(?:\.[0-9]+){1,2})\S*.*?\((swiftlang-[0-9.]+)", head)
        if m:
            return m.group(1), m.group(2)
    sys.exit(f"fetch-macos-sdk: cannot read the Swift compiler version from {sdk_dir}/usr/lib/swift/Swift.swiftmodule")


def fetch_payload(
    url: str,
    size: int,
    tmp: str,
    name: str,
    dest_parent: str,
    select,
    *,
    prefetched_pkg: str | None = None,
) -> None:
    if prefetched_pkg is not None:
        pkg_path = prefetched_pkg
    else:
        pkg_path = os.path.join(tmp, name)
        download_file(url, size, pkg_path)
    try:
        with open(pkg_path, "rb") as fp:
            off, length, (alg, expected_digest) = xar_payload_info(fp)
            verify_payload(fp, off, length, alg, expected_digest, name)
            fp.seek(off)
            os.makedirs(dest_parent, exist_ok=True)
            with PbzxReader(fp, length) as pbzx:
                extract_tree(io.BufferedReader(pbzx, 1 << 20), dest_parent, select)
    finally:
        if os.path.lexists(pkg_path):
            try:
                os.unlink(pkg_path)
            except OSError:
                pass


def extract_sdk_tree(stream, dest_parent: str) -> list[str]:
    def read_exact(n: int) -> bytes:
        chunks = []
        remaining = n
        while remaining > 0:
            part = stream.read(remaining)
            if not part:
                sys.exit("fetch-macos-sdk: unexpected EOF while reading cpio stream")
            chunks.append(part)
            remaining -= len(part)
        return b"".join(chunks)

    marker = "/CommandLineTools/SDKs/"
    sdk_names: set[str] = set()
    hardlinks: dict[tuple[int, int], str] = {}
    skipped: set[tuple[int, int]] = set()
    pending_symlinks: list[tuple[str, str]] = []
    while True:
        hdr = read_exact(76)
        if hdr[:6] != b"070707":
            sys.exit("fetch-macos-sdk: unexpected cpio header format")
        dev = int(hdr[6:12], 8)
        ino = int(hdr[12:18], 8)
        mode = int(hdr[18:24], 8)
        nlink = int(hdr[36:42], 8)
        namesize = int(hdr[59:65], 8)
        filesize = int(hdr[65:76], 8)
        name = read_exact(namesize)[:-1].decode("utf-8", errors="surrogateescape")
        if name == "TRAILER!!!":
            break
        payload = read_exact(filesize)
        idx = name.find(marker)
        rel = name[idx + len(marker):] if idx >= 0 else ""
        if not rel:
            if nlink > 1 and filesize:
                skipped.add((dev, ino))
            continue
        sdk_names.add(rel.split("/", 1)[0])
        write_entry(dest_parent, rel, mode, nlink, (dev, ino), payload, hardlinks, skipped, pending_symlinks)
    if os.name == "nt" and pending_symlinks:
        _materialize_windows_symlinks(dest_parent, pending_symlinks)
    return sorted(sdk_names)


def _is_windows_junction(path: str) -> bool:
    lp = _win_long(path)
    is_j = getattr(os.path, "isjunction", None)
    if is_j is not None:
        return bool(is_j(lp))
    if os.name == "nt":
        try:
            st = os.lstat(lp)
            return bool(getattr(st, "st_file_attributes", 0) & 0x400) and os.path.isdir(lp) and not os.path.islink(lp)
        except OSError:
            return False
    return False


def replace_path(path: str) -> None:
    """Remove an existing output (directory tree, junction, file or symlink, never a link's target)."""
    lp = _win_long(path)
    if _is_windows_junction(lp):
        os.rmdir(lp)
    elif os.path.islink(lp):
        os.unlink(lp)
    elif os.path.isdir(lp):
        shutil.rmtree(lp)
    elif os.path.lexists(lp):
        os.unlink(lp)


def main() -> int:
    parser = argparse.ArgumentParser(description="Fetch MacOSX.sdk from Apple's public CLT catalog.")
    parser.add_argument("--out", required=True, help="Output directory for MacOSX.sdk")
    parser.add_argument("--catalog", default=CATALOG, help="Override Apple software update catalog URL")
    parser.add_argument("--list", action="store_true", help="List available CLT SDK releases and exit")
    parser.add_argument("--force", action="store_true", help="Overwrite existing --out directory")
    parser.add_argument(
        "--swift-out",
        help="Also extract the CLT's macOS Swift resource directory (usr/lib/swift + clang resources) here",
    )
    parser.add_argument(
        "--accept-apple-clt-license",
        action="store_true",
        help="Required opt-in confirming acceptance of Apple's Xcode & Apple SDKs Agreement",
    )
    args = parser.parse_args()

    entries = list_releases(args.catalog)
    if not entries:
        sys.exit("fetch-macos-sdk: no Command Line Tools SDK package found in catalog")

    if args.list:
        for date, pid, url, size, _ in entries:
            print(f"{date}  {pid}  {size >> 20} MB  {url}")
        return 0

    if not args.accept_apple_clt_license:
        sys.exit(
            "fetch-macos-sdk: pass --accept-apple-clt-license to confirm acceptance of Apple's "
            "Xcode and Apple SDKs Agreement before fetching MacOSX.sdk from swcdn.apple.com."
        )

    out_dir = os.path.abspath(args.out)
    if os.path.lexists(out_dir) and not args.force:
        if args.swift_out and not os.path.lexists(os.path.abspath(args.swift_out)):
            # The Swift resources must come from the same CLT release as the SDK; the existing SDK's
            # release is unknown, so refetch both rather than pairing it with the latest executables.
            sys.exit(f"fetch-macos-sdk: {out_dir} exists but --swift-out {args.swift_out} does not; "
                     "pass --force to fetch both from one CLT release")
        print(f"fetch-macos-sdk: {out_dir} already exists (use --force to replace)", file=sys.stderr)
        return 0

    date, pid, url, size, pkgs = entries[-1]
    exec_pkg_info: tuple[str, str, int] | None = None
    if args.swift_out:
        exec_names = [n for n in EXECUTABLES_PKGS if n in pkgs]
        if not exec_names:
            sys.exit(f"fetch-macos-sdk: CLT {pid} has no {' or '.join(EXECUTABLES_PKGS)} for the Swift resources")
        exec_url, exec_size = pkgs[exec_names[0]]
        exec_pkg_info = (exec_names[0], exec_url, exec_size)

    print(f"fetch-macos-sdk: downloading Apple CLT {pid} ({date}, {size >> 20} MB)...", file=sys.stderr)
    os.makedirs(os.path.dirname(out_dir), exist_ok=True)
    with tempfile.TemporaryDirectory(dir=os.path.dirname(out_dir), prefix=".macos-sdk.") as tmp:
        # Overlap downloading CLTools_Executables.pkg (~330 MB) in the background while extracting the SDK pkg.
        prefetch_pool: ThreadPoolExecutor | None = None
        prefetch_fut = None
        prefetch_path: str | None = None
        if exec_pkg_info is not None:
            exec_name, exec_url, exec_size = exec_pkg_info
            prefetch_path = os.path.join(tmp, exec_name)
            print(
                f"fetch-macos-sdk: prefetching {exec_name} from CLT {pid} ({exec_size >> 20} MB) in background...",
                file=sys.stderr,
            )
            prefetch_pool = ThreadPoolExecutor(max_workers=1)
            prefetch_fut = prefetch_pool.submit(download_file, exec_url, exec_size, prefetch_path)

        try:
            pkg_path = os.path.join(tmp, SDK_PKG)
            download_file(url, size, pkg_path)
            with open(pkg_path, "rb") as fp:
                off, length, (alg, expected_digest) = xar_payload_info(fp)
                verify_payload(fp, off, length, alg, expected_digest, SDK_PKG)
                fp.seek(off)
                sdk_root_tmp = os.path.join(tmp, "SDKs")
                os.makedirs(sdk_root_tmp, exist_ok=True)
                with PbzxReader(fp, length) as pbzx:
                    names = extract_sdk_tree(io.BufferedReader(pbzx, 1 << 20), sdk_root_tmp)
            real_sdks = [
                s for s in names
                if os.path.isdir(os.path.join(sdk_root_tmp, s))
                and not os.path.islink(os.path.join(sdk_root_tmp, s))
                and s != "MacOSX.sdk"
            ]
            if not real_sdks:
                sys.exit(f"fetch-macos-sdk: no versioned MacOSX*.sdk extracted ({names})")
            best = max(real_sdks, key=lambda s: [int(x) for x in s[6:-4].split(".") if x.isdigit()])
            replace_path(out_dir)
            os.rename(os.path.join(sdk_root_tmp, best), out_dir)
            print(f"fetch-macos-sdk: extracted {best} -> {out_dir}", file=sys.stderr)
            if args.swift_out:
                if prefetch_fut is not None:
                    prefetch_fut.result()
                fetch_clt_swift(args.swift_out, pkgs, pid, str(date), out_dir, prefetched_pkg=prefetch_path)
        finally:
            if prefetch_pool is not None:
                prefetch_pool.shutdown(wait=True, cancel_futures=True)
    return 0


def fetch_clt_swift(
    swift_out: str,
    pkgs: dict[str, tuple[str, int]],
    pid: str,
    date: str,
    sdk_dir: str,
    *,
    prefetched_pkg: str | None = None,
) -> None:
    import json
    names = [n for n in EXECUTABLES_PKGS if n in pkgs]
    if not names:
        sys.exit(f"fetch-macos-sdk: CLT {pid} has no {' or '.join(EXECUTABLES_PKGS)} for the Swift resources")
    url, size = pkgs[names[0]]
    swift_out = os.path.abspath(swift_out)
    os.makedirs(os.path.dirname(swift_out), exist_ok=True)
    if prefetched_pkg is None:
        print(f"fetch-macos-sdk: downloading {names[0]} from CLT {pid} ({size >> 20} MB) for Swift resources...",
              file=sys.stderr)
    with tempfile.TemporaryDirectory(dir=os.path.dirname(swift_out), prefix=".clt-swift.") as tmp:
        staged = os.path.join(tmp, "lib")
        fetch_payload(url, size, tmp, names[0], staged, select_clt_swift, prefetched_pkg=prefetched_pkg)
        resource = os.path.join(staged, "swift")
        if not os.path.isdir(os.path.join(resource, "macosx")):
            sys.exit(f"fetch-macos-sdk: {names[0]} has no usr/lib/swift/macosx")
        clang = os.path.join(resource, "clang")
        if not os.path.isdir(os.path.join(clang, "include")):
            sys.exit(f"fetch-macos-sdk: {names[0]}: usr/lib/swift/clang does not lead to clang builtin headers")
        version, build = swift_compiler_version(sdk_dir)
        with open(os.path.join(staged, "clt-swift.json"), "w") as fp:
            json.dump({"clt_product": pid, "clt_date": date, "package": names[0],
                       "swift_version": version, "swiftlang": build,
                       "sdk": os.path.basename(os.path.realpath(sdk_dir))}, fp, indent=2)
            fp.write("\n")
        replace_path(swift_out)
        os.rename(staged, swift_out)
    print(f"fetch-macos-sdk: extracted CLT Swift {version} ({build}) resources -> {swift_out}/swift", file=sys.stderr)


if __name__ == "__main__":
    raise SystemExit(main())
