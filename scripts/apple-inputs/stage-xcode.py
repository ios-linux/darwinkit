#!/usr/bin/env python3
"""Cross-platform Apple Xcode SDK subset staging for Linux & Windows CI runners."""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import zipfile
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(SCRIPTS_DIR))
sys.path.insert(0, str(Path(__file__).resolve().parent))

from receive import receive_inputs  # noqa: E402
from win_acl import lock_owner_only  # noqa: E402


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as fp:
        for chunk in iter(lambda: fp.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def verify_sha_file(sha_path: Path, expected_name: str, target_file: Path) -> None:
    text = sha_path.read_text(encoding="utf-8").strip()
    m = re.fullmatch(rf"([0-9a-f]{{64}})  (?:\./)?{re.escape(expected_name)}", text)
    if not m:
        sys.exit(f"stage-xcode.py: malformed {sha_path.name}: {text!r}")
    actual = sha256_file(target_file)
    if actual != m.group(1):
        sys.exit(f"stage-xcode.py: SHA-256 mismatch for {expected_name}: got {actual}, expected {m.group(1)}")


def default_xcode_app() -> Path:
    if os.name == "nt":
        if Path("D:\\").exists():
            return Path(r"D:\dk\Xcode.app")
        base = os.environ.get("RUNNER_TEMP") or os.environ.get("TEMP") or r"C:\Temp"
        return Path(base) / "darwinkit" / "Xcode.app"
    return Path("/mnt/darwinkit/Xcode.app")


def fix_windows_symlinks(root: Path) -> None:
    """Repair file-typed NTFS symlinks pointing to directories created by bsdtar forward references.

    bsdtar extracts tar entries sequentially; when a POSIX symlink appears before its target
    directory is extracted, Windows creates a file-typed symlink, which later raises WinError 5
    (ACCESS_DENIED) when opened as a directory by Swift/Python. Two passes handle chained links
    (e.g. Headers -> Versions/Current/Headers where Current -> A).
    """
    if os.name != "nt":
        return
    fixed = 0
    for _pass in range(2):
        links: list[Path] = []
        for dirpath, dirnames, filenames in os.walk(root, followlinks=False):
            dp = Path(dirpath)
            for name in list(dirnames) + list(filenames):
                p = dp / name
                if os.path.islink(p):
                    links.append(p)
        changed_this_pass = 0
        for link in links:
            try:
                raw_target = os.readlink(link)
            except OSError:
                continue
            target_norm = raw_target.replace("\\", "/")
            if target_norm.startswith("/") or (len(target_norm) >= 2 and target_norm[1] == ":"):
                continue
            resolved = (link.parent / target_norm)
            try:
                resolved_real = resolved.resolve()
                root_real = root.resolve()
                if not resolved_real.is_relative_to(root_real):
                    continue
                is_dir = resolved_real.exists() and resolved_real.is_dir()
            except OSError:
                is_dir = False
            if not is_dir:
                continue
            # Check if link is already usable as a directory (no WinError 5 on os.stat)
            try:
                st = os.stat(link)
                import stat as _stat
                if _stat.S_ISDIR(st.st_mode):
                    continue
            except OSError:
                pass
            try:
                os.unlink(link)
            except OSError:
                try:
                    os.rmdir(link)
                except OSError:
                    continue
            win_target = target_norm.replace("/", "\\")
            try:
                os.symlink(win_target, link, target_is_directory=True)
                fixed += 1
                changed_this_pass += 1
            except OSError:
                # Non-Developer-Mode fallback: NTFS directory junction (requires absolute target)
                mk = subprocess.run(
                    ["cmd", "/c", "mklink", "/J", str(link), str(resolved_real)],
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                    check=False,
                )
                if mk.returncode == 0:
                    fixed += 1
                    changed_this_pass += 1
        if changed_this_pass == 0:
            break
    if fixed:
        print(f"stage-xcode.py: repaired {fixed} Windows directory symlinks in {root}", file=sys.stderr)


def _safe_extract_zip(zf: zipfile.ZipFile, dest: Path) -> None:
    root = dest.resolve()
    for info in zf.infolist():
        name = info.filename.replace("\\", "/")
        if name.startswith("/") or (len(name) >= 2 and name[1] == ":"):
            sys.exit(f"stage-xcode.py: unsafe absolute path in archive: {info.filename!r}")
        out = (root / name).resolve()
        if out != root and not out.is_relative_to(root):
            sys.exit(f"stage-xcode.py: path traversal in archive: {info.filename!r}")
    zf.extractall(dest)


def main() -> int:
    ap = argparse.ArgumentParser(description="Stage Apple Xcode SDK subset for Linux & Windows CI")
    ap.add_argument("--tag", default=None, help="Optional release tag override (sets DARWINKIT_APPLE_INPUTS)")
    ap.add_argument("--dest", default=None, help="Optional destination Xcode.app path (overrides XCODE_APP)")
    args = ap.parse_args()

    if args.tag:
        os.environ["DARWINKIT_APPLE_INPUTS"] = args.tag
    xcode_app = Path(args.dest or os.environ.get("XCODE_APP") or str(default_xcode_app()))
    root = xcode_app.parent
    root.mkdir(parents=True, exist_ok=True)
    lock_owner_only(root)

    inputs = root / "inputs"
    receive_inputs(inputs)

    artifact_zip = inputs / "artifact.zip"
    with zipfile.ZipFile(artifact_zip) as zf:
        _safe_extract_zip(zf, inputs)
    artifact_zip.unlink(missing_ok=True)

    sdk_tar = inputs / "xcode-sdk-input.tar.zst"
    sys_pkg = inputs / "XcodeSystemResources.pkg"
    verify_sha_file(inputs / "sdk.sha256", "xcode-sdk-input.tar.zst", sdk_tar)
    verify_sha_file(inputs / "package.sha256", "XcodeSystemResources.pkg", sys_pkg)

    xcode_app.mkdir(parents=True, exist_ok=True)
    lock_owner_only(xcode_app)

    if os.name == "nt":
        # Windows 11/Server 2025 bsdtar (C:\Windows\System32\tar.exe) supports --zstd natively;
        # fall back to 7z/zstd if needed.
        tar_exe = shutil.which("tar.exe") or shutil.which("tar") or "tar.exe"
        res = subprocess.run([tar_exe, "--zstd", "-xf", str(sdk_tar), "-C", str(xcode_app)])
        if res.returncode != 0:
            sys.exit(f"stage-xcode.py: tar --zstd extraction failed with exit code {res.returncode}")
        fix_windows_symlinks(xcode_app)
    else:
        subprocess.run(
            ["tar", "--warning=no-unknown-keyword", "--zstd", "-xf", str(sdk_tar), "-C", str(xcode_app)],
            check=True,
        )
    sdk_tar.unlink(missing_ok=True)

    if os.environ.get("KEEP_SYSTEM_RESOURCES", "false").lower() != "true":
        sys_pkg.unlink(missing_ok=True)

    gh_env = os.environ.get("GITHUB_ENV")
    if gh_env:
        with open(gh_env, "a", encoding="utf-8") as fp:
            fp.write(f"XCODE_APP={xcode_app}\n")
            fp.write(f"DARWINKIT_INPUTS_DIR={inputs}\n")

    manifest = json.loads((inputs / "manifest.json").read_text(encoding="utf-8"))
    print(json.dumps(manifest, separators=(",", ":")))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
