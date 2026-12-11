"""Materialize an allowlisted bundle of public archives for the Actions cache."""

import hashlib
import os
from pathlib import Path
import re
import subprocess
import sys
from urllib.parse import urlsplit


def verify_file(path, digest):
    if path.is_symlink() or not path.is_file() or path.stat().st_nlink != 1:
        raise ValueError(f"Expected a regular, unlinked download: {path.name}")
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest() == digest


def main(bundle):
    if not re.fullmatch(r"[a-zA-Z0-9][a-zA-Z0-9.\-]*", bundle):
        raise ValueError("Invalid public bundle name")
    manifest = Path("integrations/kotlin-linux-apple/public-tool-inputs") / f"{bundle}.sha256"
    expected = {}
    for line in manifest.read_text().splitlines():
        digest, url = line.split()
        source = urlsplit(url)
        name = source.path.rsplit("/", 1)[-1]
        if (
            source.scheme != "https"
            or source.netloc not in ("services.gradle.org", "download.jetbrains.com", "github.com")
            or source.query
            or source.fragment
            or not re.fullmatch(r"[a-zA-Z0-9][a-zA-Z0-9_.\-]*\.(zip|tar\.gz)", name)
            or not re.fullmatch(r"[0-9a-f]{64}", digest)
            or name in expected
        ):
            raise ValueError(f"Invalid archive pin in {manifest}")
        expected[name] = (digest, url)
    if not expected:
        raise ValueError(f"Empty public input manifest: {manifest}")

    root = Path(os.environ["RUNNER_TEMP"]).resolve() / "public-tool-inputs"
    directory = root / bundle
    if root.is_symlink() or directory.is_symlink():
        raise ValueError("Public bundle directories must not be symlinks")
    directory.mkdir(parents=True, exist_ok=True)
    unexpected = {path.name for path in directory.iterdir()} - expected.keys()
    if unexpected:
        raise ValueError("Unexpected files in the public input bundle")

    for name, (digest, url) in expected.items():
        path = directory / name
        if path.exists() or path.is_symlink():
            if verify_file(path, digest):
                print(f"Verified restored input {name}", flush=True)
                continue
            path.unlink()
        # Keep partial downloads outside the directory that the save action reads.
        temporary = root / f".{bundle}-{name}.partial"
        temporary.unlink(missing_ok=True)
        try:
            subprocess.run(
                [
                    "curl", "-q", "-fsSL", "--proto", "=https", "--proto-redir", "=https",
                    "--retry", "5", "--retry-all-errors", "--connect-timeout", "15",
                    "--max-time", "360", "--output", str(temporary), url,
                ],
                check=True,
            )
            if not verify_file(temporary, digest):
                raise ValueError(f"Public archive hash mismatch: {name}")
            temporary.replace(path)
            print(f"Verified downloaded input {name}", flush=True)
        finally:
            temporary.unlink(missing_ok=True)


if __name__ == "__main__":
    main(sys.argv[1])
