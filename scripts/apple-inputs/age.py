#!/usr/bin/env python3
"""Download and SHA-256-verify pinned `age` v1.4.0 binary on Linux, macOS, or Windows."""
from __future__ import annotations

import hashlib
import http.client
import os
import platform
import random
import sys
import tarfile
import time
import urllib.error
import urllib.request
import zipfile
from pathlib import Path

VERSION = "1.4.0"
RETRYABLE_HTTP_CODES = frozenset({408, 429, 500, 502, 503, 504})

PINNED = {
    ("Darwin", "arm64"): (
        "darwin-arm64.tar.gz",
        "4df1e454ac5385da12332df159e74c1c834cd59aac80dc084d0dcac3a9ce4876",
    ),
    ("Linux", "x86_64"): (
        "linux-amd64.tar.gz",
        "63d2f666efd5456eff86c956449ecb322f2b6eb6c5a5af4714ebb318650867cd",
    ),
    ("Linux", "aarch64"): (
        "linux-arm64.tar.gz",
        "2d6f8a8c3eb30f365103993601a71fce71e57eeccf6a4c43c42192f899eab436",
    ),
    ("Windows", "AMD64"): (
        "windows-amd64.zip",
        "127128b0b996b289f83515cf623665c720260cbfbb3546fbf5954e5f50b7b45f",
    ),
}


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as fp:
        for chunk in iter(lambda: fp.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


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


def _download_with_retry(url: str, dest: Path) -> str:
    part = dest.with_name(f"{dest.name}.{os.getpid()}.part")
    last_err: BaseException | None = None
    for attempt in range(1, 5):
        h = hashlib.sha256()
        try:
            with urllib.request.urlopen(url, timeout=60) as resp, open(part, "wb") as out:
                while True:
                    chunk = resp.read(1 << 20)
                    if not chunk:
                        break
                    out.write(chunk)
                    h.update(chunk)
            os.replace(part, dest)
            return h.hexdigest()
        except Exception as exc:
            last_err = exc
            part.unlink(missing_ok=True)
            if attempt < 4 and _is_retryable_exc(exc):
                delay = (2 ** attempt) + random.uniform(0.0, 0.5)
                print(
                    f"age.py: transient download error (attempt {attempt}/4): {exc}; retrying...",
                    file=sys.stderr,
                )
                time.sleep(delay)
                continue
            raise
    raise RuntimeError(f"age.py: failed to download {url}: {last_err}")


def install_age(directory: Path) -> Path:
    sys_name = platform.system()
    mach = platform.machine()
    if mach.lower() in ("amd64", "x86_64"):
        mach = "AMD64" if sys_name == "Windows" else "x86_64"
    elif mach.lower() in ("arm64", "aarch64"):
        mach = "arm64" if sys_name == "Darwin" else "aarch64"

    entry = PINNED.get((sys_name, mach))
    if not entry:
        sys.exit(f"age.py: no pinned age v{VERSION} build for {sys_name}/{mach}")
    suffix, expected_sha = entry
    archive_name = f"age-v{VERSION}-{suffix}"
    url = f"https://github.com/FiloSottile/age/releases/download/v{VERSION}/{archive_name}"

    directory.mkdir(parents=True, exist_ok=True)
    archive_path = directory / archive_name
    try:
        actual = _download_with_retry(url, archive_path)
        if actual != expected_sha:
            sys.exit(f"age.py: {archive_name} SHA-256 mismatch: got {actual}, expected {expected_sha}")
        if archive_name.endswith(".zip"):
            with zipfile.ZipFile(archive_path) as zf:
                for member in zf.namelist():
                    if member in ("age/age.exe", "age/age-keygen.exe"):
                        zf.extract(member, directory)
            age_bin = directory / "age" / "age.exe"
        else:
            with tarfile.open(archive_path, "r:gz") as tf:
                for member in tf.getmembers():
                    if member.name in ("age/age", "age/age-keygen"):
                        tf.extract(member, directory, filter="tar")
            age_bin = directory / "age" / "age"
            os.chmod(age_bin, 0o755)
    finally:
        archive_path.unlink(missing_ok=True)

    if not age_bin.is_file():
        sys.exit(f"age.py: extracted binary missing at {age_bin}")
    return age_bin


def main() -> int:
    if len(sys.argv) != 2:
        sys.exit("Usage: age.py <dest-dir>")
    age_bin = install_age(Path(sys.argv[1]))
    print(age_bin)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
