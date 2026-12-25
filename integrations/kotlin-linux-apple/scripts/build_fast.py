#!/usr/bin/env python3
"""Fetch, SHA-256-verify, strictly patch (zero-fuzz), and compile Kotlin native-utils overlay (Linux + Windows)."""
import hashlib
import os
from pathlib import Path
import re
import subprocess
import sys
import time
import urllib.request

COMMITS = {
    "2.2.21": (
        "2146684dcba708e5a304758b41a9e4ec9c7eff71",
        {
            "ClangArgs.kt": "1db87b65c6ebaebb18fe9a0cedecc15e567effb424970b0e4fafdbff57de2adb",
            "Apple.kt": "5bfe25797857c6f751ff21d37bb89dfacb25a0c91dfd31722ed2d92cfa16d0ff",
            "HostManager.kt": "8d5abc69b03e1854a856670e903066797db7cbc23e491ce65fab4ef57749bd24",
        },
    ),
    "2.4.10": (
        "5687445832cd835b4509b9fbc264cdf1a8201093",
        {
            "ClangArgs.kt": "fd48656faaf5d2c2c665d928cea2d0860b43a37de75ec7997e5e4950eea04eca",
            "Apple.kt": "79c1fd6f37c9b83cb9dd643a1a30d262532cfebfd143e474f9d47cd62797ed62",
            "HostManager.kt": "acc6c767c189f8989ccf24d5623239e051bc670d01772a048958a42fd96192f2",
        },
    ),
    "2.4.20": (
        "890ac1d94fdb80eb85f0eeb5be5e4352df987b2f",
        {
            "ClangArgs.kt": "81daa6cd6d0b4b9ca6864c4b38cbb0bc29ab43e564753585426181861a63e77d",
            "Apple.kt": "79c1fd6f37c9b83cb9dd643a1a30d262532cfebfd143e474f9d47cd62797ed62",
            "HostManager.kt": "acc6c767c189f8989ccf24d5623239e051bc670d01772a048958a42fd96192f2",
        },
    ),
    "2.4.21": (
        "9180ce6a7a7d3627f88b424717583f28ddca052d",
        {
            "ClangArgs.kt": "81daa6cd6d0b4b9ca6864c4b38cbb0bc29ab43e564753585426181861a63e77d",
            "Apple.kt": "79c1fd6f37c9b83cb9dd643a1a30d262532cfebfd143e474f9d47cd62797ed62",
            "HostManager.kt": "acc6c767c189f8989ccf24d5623239e051bc670d01772a048958a42fd96192f2",
        },
    ),
    "2.5.0-Beta2": (
        "071abf683c83fa8b2a7d1f9ebf4675ae05f7dfd5",
        {
            "ClangArgs.kt": "6415eb395f1b5be710b333b353271749d70ee6dda1790934f140b23caf991b70",
            "Apple.kt": "bb92a130baca891f43348625738e49891e752f36aacf805010e3308d4402693d",
            "HostManager.kt": "5c70bf62fa03b3cb1428acc6810e27cba082b6f1f792ed05105095499e88d6b7",
        },
    ),
    "2.5.0": (
        "9e595e8c8769c928d75875e38cf9daa27f10105e",
        {
            "ClangArgs.kt": "6415eb395f1b5be710b333b353271749d70ee6dda1790934f140b23caf991b70",
            "Apple.kt": "bb92a130baca891f43348625738e49891e752f36aacf805010e3308d4402693d",
            "HostManager.kt": "5c70bf62fa03b3cb1428acc6810e27cba082b6f1f792ed05105095499e88d6b7",
        },
    ),
}

HUNK_RE = re.compile(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@")


def download(url: str, dest: Path) -> None:
    dest.parent.mkdir(parents=True, exist_ok=True)
    tmp = dest.with_name(f"{dest.name}.{os.getpid()}.part")
    last_err = None
    for attempt in range(1, 5):
        try:
            req = urllib.request.Request(url, headers={"User-Agent": "darwinkit-kmp/1.0"})
            with urllib.request.urlopen(req, timeout=60) as resp, tmp.open("wb") as out:
                while True:
                    chunk = resp.read(1 << 16)
                    if not chunk:
                        break
                    out.write(chunk)
            os.replace(tmp, dest)
            return
        except Exception as exc:
            last_err = exc
            try:
                tmp.unlink(missing_ok=True)
            except OSError:
                pass
            if attempt < 4:
                time.sleep(attempt * 2)
    raise RuntimeError(f"Failed to download {url}: {last_err}")


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def apply_unified_patch_strict(root: Path, patch_file: Path) -> None:
    """Apply a -p1 unified diff with strict zero-fuzz line-and-context matching."""
    lines = patch_file.read_text(encoding="utf-8").splitlines()
    i = 0
    while i < len(lines):
        if not lines[i].startswith("--- "):
            i += 1
            continue
        if i + 1 >= len(lines) or not lines[i + 1].startswith("+++ "):
            raise ValueError(f"Malformed patch header in {patch_file} at line {i + 1}")
        target_rel = lines[i + 1][4:].split("\t", 1)[0].strip()
        if target_rel.startswith("b/"):
            target_rel = target_rel[2:]
        target_path = root / target_rel
        orig_raw = target_path.read_text(encoding="utf-8")
        ending = "\r\n" if "\r\n" in orig_raw else "\n"
        had_trailing_nl = orig_raw.endswith("\n")
        src_lines = orig_raw.splitlines()
        out_lines = []
        src_idx = 0
        i += 2
        while i < len(lines) and not lines[i].startswith("--- "):
            m = HUNK_RE.match(lines[i])
            if not m:
                i += 1
                continue
            old_start = int(m.group(1))
            old_count = int(m.group(2)) if m.group(2) is not None else 1
            new_count = int(m.group(4)) if m.group(4) is not None else 1
            i += 1

            hunk_old = []
            hunk_new = []
            seen_old = 0
            seen_new = 0
            while i < len(lines) and (seen_old < old_count or seen_new < new_count):
                hline = lines[i]
                if hline == r"\ No newline at end of file":
                    i += 1
                    continue
                if not hline:
                    tag, body = " ", ""
                else:
                    tag, body = hline[0], hline[1:]
                if tag == " ":
                    hunk_old.append(body)
                    hunk_new.append(body)
                    seen_old += 1
                    seen_new += 1
                elif tag == "-":
                    hunk_old.append(body)
                    seen_old += 1
                elif tag == "+":
                    hunk_new.append(body)
                    seen_new += 1
                else:
                    raise ValueError(f"Unexpected diff tag {tag!r} in {patch_file} line {i + 1}")
                i += 1

            # Strict zero-fuzz matching (all context + deletion lines must match verbatim),
            # allowing line-number offset just like `patch --batch --fuzz=0 -p1`.
            hint = max(src_idx, old_start - 1)
            n_old = len(hunk_old)
            match_pos = None
            max_delta = max(len(src_lines) - hint, hint - src_idx) + 1
            for delta in range(max_delta):
                for cand in (hint + delta, hint - delta) if delta > 0 else (hint,):
                    if cand < src_idx or cand + n_old > len(src_lines):
                        continue
                    if src_lines[cand : cand + n_old] == hunk_old:
                        match_pos = cand
                        break
                if match_pos is not None:
                    break
            if match_pos is None:
                raise ValueError(
                    f"Zero-fuzz hunk match failed in {patch_file} ({target_rel} near line {old_start}): "
                    f"expected {hunk_old[0]!r}"
                )
            out_lines.extend(src_lines[src_idx:match_pos])
            out_lines.extend(hunk_new)
            src_idx = match_pos + n_old
        out_lines.extend(src_lines[src_idx:])
        patched_text = ending.join(out_lines) + (ending if had_trailing_nl else "")
        target_path.write_text(patched_text, encoding="utf-8", newline="")


def main() -> None:
    base = Path(__file__).resolve().parent.parent
    version = (os.environ.get("KOTLIN_VERSION") or "").strip()
    if not version:
        sys.exit("build_fast.py: KOTLIN_VERSION environment variable must be set and non-empty")
    if version not in COMMITS:
        sys.exit(f"Unsupported KOTLIN_VERSION: {version}")
    work_raw = (os.environ.get("XTOOL_WORK") or "").strip()
    if not work_raw:
        sys.exit("build_fast.py: XTOOL_WORK environment variable must be set and non-empty")
    work = Path(work_raw).resolve()
    commit, hashes = COMMITS[version]
    sources = work / "src/native/utils/src/org/jetbrains/kotlin/konan/target"
    sources.mkdir(parents=True, exist_ok=True)
    raw = f"https://raw.githubusercontent.com/JetBrains/kotlin/{commit}/native/utils/src/org/jetbrains/kotlin/konan/target"

    for fname, expected in hashes.items():
        dst = sources / fname
        download(f"{raw}/{fname}", dst)
        actual = sha256_file(dst)
        if actual != expected:
            try:
                dst.unlink(missing_ok=True)
            except OSError:
                pass
            sys.exit(f"SHA-256 mismatch for {fname}: expected {expected}, got {actual}")

    apply_unified_patch_strict(work / "src", base / f"kotlin-{version}.patch")
    apply_unified_patch_strict(work / "src", base / "xtool-libclang.patch")
    subprocess.run([sys.executable, str(base / "patch-compiler/compile.py")], check=True)
    print(f"Built {work / 'patched-utils.jar'} for Kotlin {version}", flush=True)


if __name__ == "__main__":
    main()
