#!/usr/bin/env python3
"""Zip a macOS/iOS .app bundle preserving POSIX executable bits (0100755) and symlinks (0120777).

Streams file bytes in 1 MiB chunks and inspects only the first 4 bytes for Mach-O / shebang magic,
avoiding full-binary RAM reads on large .app bundles (especially on Windows where tar/Compress-Archive
strip POSIX executable and symlink attributes).
"""
from __future__ import annotations

import os
from pathlib import Path
import shutil
import sys
import zipfile

MACHO_MAGICS = (
    b"\xcf\xfa\xed\xfe",
    b"\xfe\xed\xfa\xcf",
    b"\xce\xfa\xed\xfe",
    b"\xfe\xed\xfa\xce",
    b"\xca\xfe\xba\xbe",
    b"\xbe\xba\xfe\xca",
    b"\xca\xfe\xba\xbf",
    b"\xbf\xba\xfe\xca",
)


def is_executable_bundle_file(path: Path, rel_posix: str) -> bool:
    if os.name != "nt":
        try:
            if path.stat().st_mode & 0o111:
                return True
        except OSError:
            pass
    norm = f"/{rel_posix.lstrip('/')}"
    if "/Contents/MacOS/" in norm or path.suffix.lower() in (".sh", ".command"):
        return True
    try:
        with path.open("rb") as fp:
            hdr = fp.read(4)
        return hdr in MACHO_MAGICS or hdr.startswith(b"#!")
    except OSError:
        return False


def zip_app_bundle(src_app: Path, dst_zip: Path) -> None:
    src = src_app.resolve()
    if not src.is_dir():
        sys.exit(f"zip-app-bundle: bundle directory not found: {src}")
    base = src.parent
    dst_zip.parent.mkdir(parents=True, exist_ok=True)
    with zipfile.ZipFile(dst_zip, "w", compression=zipfile.ZIP_DEFLATED) as zf:
        top_zi = zipfile.ZipInfo(src.name + "/")
        top_zi.create_system = 3
        top_zi.external_attr = 0o040755 << 16
        zf.writestr(top_zi, b"")
        for root, dirs, files in os.walk(src, followlinks=False):
            dirs.sort()
            files.sort()
            rp = Path(root)
            for name in dirs + files:
                p = rp / name
                arc = p.relative_to(base).as_posix()
                if p.is_symlink():
                    zi = zipfile.ZipInfo(arc)
                    zi.create_system = 3
                    zi.external_attr = 0o120777 << 16
                    zf.writestr(zi, os.readlink(p).replace("\\", "/").encode("utf-8"))
                elif p.is_dir():
                    zi = zipfile.ZipInfo(arc + "/")
                    zi.create_system = 3
                    zi.external_attr = 0o040755 << 16
                    zf.writestr(zi, b"")
                else:
                    mode = 0o100755 if is_executable_bundle_file(p, arc) else 0o100644
                    zi = zipfile.ZipInfo(arc)
                    zi.create_system = 3
                    zi.external_attr = mode << 16
                    zi.compress_type = zipfile.ZIP_DEFLATED
                    with p.open("rb") as inp, zf.open(zi, "w") as out:
                        shutil.copyfileobj(inp, out, 1 << 20)


def main(argv: list[str] | None = None) -> int:
    args = list(sys.argv[1:] if argv is None else argv)
    if len(args) != 2:
        sys.exit("Usage: zip-app-bundle.py <App.app> <out.zip>")
    zip_app_bundle(Path(args[0]), Path(args[1]))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
