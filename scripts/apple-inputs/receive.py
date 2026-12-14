#!/usr/bin/env python3
"""Cross-platform read-only receiver for private draft-release Apple inputs (Linux & Windows).

Strictly performs read-only GET requests against the draft release named by
`DARWINKIT_APPLE_INPUTS`, refuses non-draft releases, locks temporary files to
owner-only ACLs (NTFS `icacls` on Windows / `chmod 0700`/`0600` on POSIX),
decrypts with pinned `age` v1.4.0, verifies SHA-256 of every chunk and the
decrypted `artifact.zip`, and scrubs temporary identity/ciphertext files.
"""
from __future__ import annotations

import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(SCRIPTS_DIR))
sys.path.insert(0, str(Path(__file__).resolve().parent))

from age import install_age  # noqa: E402
from win_acl import lock_owner_only, secure_rmtree  # noqa: E402


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as fp:
        for chunk in iter(lambda: fp.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def receive_inputs(dest: Path) -> dict:
    tag = os.environ.get("DARWINKIT_APPLE_INPUTS", "").strip()
    identity = os.environ.pop("DARWINKIT_AGE_IDENTITY", "").strip()
    gh_token = os.environ.get("GH_TOKEN", "").strip()
    repo = os.environ.get("GITHUB_REPOSITORY", "").strip()

    if not tag or not re.fullmatch(r"apple-inputs-[0-9A-Za-z._-]+", tag):
        sys.exit(f"receive.py: invalid or missing DARWINKIT_APPLE_INPUTS ({tag!r})")
    if not identity:
        sys.exit("receive.py: missing DARWINKIT_AGE_IDENTITY")
    if not gh_token or not repo:
        sys.exit("receive.py: missing GH_TOKEN or GITHUB_REPOSITORY")

    dest.mkdir(parents=True, exist_ok=True)
    lock_owner_only(dest)
    work = Path(tempfile.mkdtemp(prefix=".receive.", dir=str(dest)))
    lock_owner_only(work)

    try:
        id_file = work / "identity.txt"
        id_file.write_text(identity + "\n", encoding="utf-8")
        lock_owner_only(id_file)
        del identity

        # Strictly read-only GET to enumerate draft release metadata
        rels_json = subprocess.run(
            ["gh", "api", "--paginate", f"repos/{repo}/releases?per_page=100"],
            capture_output=True,
            text=True,
            check=True,
        ).stdout
        releases = json.loads(rels_json)
        rel = next((r for r in releases if r.get("tag_name") == tag), None)
        if not rel:
            sys.exit(f"receive.py: no release {tag!r} (draft releases require contents: write)")
        if rel.get("draft") is not True:
            sys.exit(f"receive.py: {tag!r} is NOT a draft release; refusing published Apple inputs")

        dl_dir = work / "dl"
        dl_dir.mkdir(parents=True, exist_ok=True)
        lock_owner_only(dl_dir)

        allowed_re = re.compile(r"^(inputs\.zip\.age\.part[0-9]{3}|SHA256SUMS|inputs\.json)$")
        for asset in rel.get("assets", []):
            name = asset["name"]
            aid = asset["id"]
            if not allowed_re.fullmatch(name):
                sys.exit(f"receive.py: unexpected draft release asset {name!r}")
            out_file = dl_dir / name
            with open(out_file, "wb") as out_fp:
                subprocess.run(
                    [
                        "gh",
                        "api",
                        "-H",
                        "Accept: application/octet-stream",
                        f"repos/{repo}/releases/assets/{aid}",
                    ],
                    stdout=out_fp,
                    check=True,
                )

        # Verify SHA256SUMS against downloaded encrypted chunks
        sums_lines = [
            ln.strip()
            for ln in (dl_dir / "SHA256SUMS").read_text(encoding="utf-8").splitlines()
            if ln.strip()
        ]
        expected_chunks: dict[str, str] = {}
        for ln in sums_lines:
            m = re.fullmatch(r"([0-9a-f]{64})  (inputs\.zip\.age\.part[0-9]{3})", ln)
            if not m:
                sys.exit(f"receive.py: malformed SHA256SUMS line: {ln!r}")
            expected_chunks[m.group(2)] = m.group(1)

        parts = sorted(p.name for p in dl_dir.glob("inputs.zip.age.part*"))
        if set(parts) != set(expected_chunks.keys()) or not parts:
            sys.exit("receive.py: chunk set does not match SHA256SUMS")

        for part_name in parts:
            actual = sha256_file(dl_dir / part_name)
            if actual != expected_chunks[part_name]:
                sys.exit(f"receive.py: chunk {part_name} SHA-256 mismatch")

        meta = json.loads((dl_dir / "inputs.json").read_text(encoding="utf-8"))
        expected_zip_sha = str(meta.get("artifact_sha256", "")).strip().lower()
        if not re.fullmatch(r"[0-9a-f]{64}", expected_zip_sha):
            sys.exit("receive.py: inputs.json missing valid artifact_sha256")

        age_bin = install_age(work / "tools")
        combined = work / "inputs.zip.age"
        with open(combined, "wb") as out_fp:
            for part_name in parts:
                p = dl_dir / part_name
                with open(p, "rb") as in_fp:
                    shutil.copyfileobj(in_fp, out_fp, 1 << 20)
                p.unlink(missing_ok=True)

        partial_zip = work / "artifact.zip.partial"
        res = subprocess.run(
            [
                str(age_bin),
                "--decrypt",
                "--identity",
                str(id_file),
                "--output",
                str(partial_zip),
                str(combined),
            ]
        )
        combined.unlink(missing_ok=True)
        id_file.unlink(missing_ok=True)
        if res.returncode != 0:
            sys.exit(74)

        actual_zip_sha = sha256_file(partial_zip)
        if actual_zip_sha != expected_zip_sha:
            sys.exit(75)

        final_zip = dest / "artifact.zip"
        if final_zip.exists():
            final_zip.unlink()
        shutil.move(str(partial_zip), str(final_zip))
        lock_owner_only(final_zip)
        shutil.copy2(dl_dir / "inputs.json", dest / "inputs.json")
        lock_owner_only(dest / "inputs.json")

        public_meta = {k: v for k, v in meta.items() if k != "artifact_sha256"}
        return public_meta
    finally:
        secure_rmtree(work)


def main() -> int:
    if len(sys.argv) != 2:
        sys.exit("Usage: receive.py <dest-dir>")
    meta = receive_inputs(Path(sys.argv[1]))
    print(json.dumps(meta, separators=(",", ":")))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
