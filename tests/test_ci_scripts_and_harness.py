#!/usr/bin/env python3
"""Unit tests for fetch-macos-sdk.py, setup-macos-swift.py, age.py, and x86sim crash collectors."""
from __future__ import annotations

import hashlib
import importlib.util
import io
import lzma
import os
from pathlib import Path
import stat
import struct
import subprocess
import tarfile
import tempfile
import time
import unittest
from unittest import mock
import urllib.error

REPO_ROOT = Path(__file__).resolve().parent.parent


def _load_module(name: str, rel_path: str):
    spec = importlib.util.spec_from_file_location(name, REPO_ROOT / rel_path)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


fetch_sdk = _load_module("fetch_macos_sdk", "scripts/fetch-macos-sdk.py")
setup_swift = _load_module("setup_macos_swift", "scripts/setup-macos-swift.py")
age_mod = _load_module("apple_inputs_age", "scripts/apple-inputs/age.py")
crash_py = _load_module("collect_x86sim_crashes", "skills/ios-build-and-run-on-linux/scripts/collect-x86sim-crashes.py")


class _FakeResp:
    def __init__(self, data: bytes):
        self._bio = io.BytesIO(data)

    def read(self, n: int = -1) -> bytes:
        return self._bio.read(n)

    def __enter__(self):
        return self

    def __exit__(self, *args):
        return False


class TestFetchMacosSdkAndRetries(unittest.TestCase):
    def test_pbzx_reader_parallel_matches_serial_exactly(self) -> None:
        # Build a synthetic multi-chunk pbzx payload mixing xz-compressed and raw chunks.
        plain_chunks = [
            (f"chunk-{i}-" * 5000).encode("utf-8") for i in range(10)
        ]
        buf = io.BytesIO()
        buf.write(b"pbzx")
        buf.write(struct.pack(">Q", 1 << 24))
        for idx, raw in enumerate(plain_chunks):
            encoded = lzma.compress(raw) if idx % 3 != 0 else raw
            buf.write(struct.pack(">QQ", len(raw), len(encoded)))
            buf.write(encoded)
        payload = buf.getvalue()
        expected = b"".join(plain_chunks)

        with fetch_sdk.PbzxReader(io.BytesIO(payload), len(payload), max_workers=1) as r1:
            serial_out = io.BufferedReader(r1, 4096).read()
        with fetch_sdk.PbzxReader(io.BytesIO(payload), len(payload), max_workers=4) as r4:
            parallel_out = io.BufferedReader(r4, 4096).read()

        self.assertEqual(serial_out, expected)
        self.assertEqual(parallel_out, expected)

    def test_http_retry_on_transient_errors_for_sdk_swift_and_age(self) -> None:
        payload = b"hello-darwinkit-retry-payload"
        expected_sha = hashlib.sha256(payload).hexdigest()

        with tempfile.TemporaryDirectory(prefix="dk-retry-") as td:
            root = Path(td)

            # fetch-macos-sdk download_file retries 503 and writes atomically
            calls = {"n": 0}

            def _flaky_open(url, timeout=60):
                calls["n"] += 1
                if calls["n"] < 3:
                    raise urllib.error.HTTPError(url, 503, "Service Unavailable", {}, None)
                return _FakeResp(payload)

            dst_sdk = root / "sdk.pkg"
            with mock.patch.object(fetch_sdk.urllib.request, "urlopen", side_effect=_flaky_open), \
                 mock.patch.object(fetch_sdk.time, "sleep"):
                fetch_sdk.download_file("https://example.invalid/sdk.pkg", len(payload), str(dst_sdk))
            self.assertEqual(calls["n"], 3)
            self.assertEqual(dst_sdk.read_bytes(), payload)
            self.assertEqual(list(root.glob("*.part")), [])

            # setup-macos-swift download retries 429 and returns exact SHA-256 while streaming
            calls["n"] = 0
            dst_swift = root / "swift.tar.gz"
            with mock.patch.object(setup_swift.urllib.request, "urlopen", side_effect=_flaky_open), \
                 mock.patch.object(setup_swift.time, "sleep"):
                got_sha = setup_swift.download("https://example.invalid/swift.tar.gz", str(dst_swift))
            self.assertEqual(calls["n"], 3)
            self.assertEqual(got_sha, expected_sha)
            self.assertEqual(dst_swift.read_bytes(), payload)

            # age.py _download_with_retry retries 503 and returns exact SHA-256
            calls["n"] = 0
            dst_age = root / "age.tar.gz"
            with mock.patch.object(age_mod.urllib.request, "urlopen", side_effect=_flaky_open), \
                 mock.patch.object(age_mod.time, "sleep"):
                got_age_sha = age_mod._download_with_retry("https://example.invalid/age.tar.gz", dst_age)
            self.assertEqual(calls["n"], 3)
            self.assertEqual(got_age_sha, expected_sha)
            self.assertEqual(dst_age.read_bytes(), payload)


class TestSetupMacosSwiftStreamingExtract(unittest.TestCase):
    def test_streaming_extract_handles_readonly_dirs_symlinks_hardlinks_and_blocks_traversal(self) -> None:
        with tempfile.TemporaryDirectory(prefix="dk-swift-tar-") as td:
            root = Path(td)
            good_tar = root / "swift.tar.gz"
            with tarfile.open(good_tar, "w:gz") as tf:
                # Top-level dir
                d_top = tarfile.TarInfo("swift-6.2-RELEASE")
                d_top.type = tarfile.DIRTYPE
                d_top.mode = 0o755
                tf.addfile(d_top)

                # Read-only directory (0o555) with a file, symlink, and hardlink inside it!
                d_ro = tarfile.TarInfo("swift-6.2-RELEASE/usr/rodir")
                d_ro.type = tarfile.DIRTYPE
                d_ro.mode = 0o555
                tf.addfile(d_ro)

                data = b"swift-binary-bytes"
                f1 = tarfile.TarInfo("swift-6.2-RELEASE/usr/rodir/swiftc")
                f1.size = len(data)
                f1.mode = 0o755
                tf.addfile(f1, io.BytesIO(data))

                hl = tarfile.TarInfo("swift-6.2-RELEASE/usr/rodir/swift")
                hl.type = tarfile.LNKTYPE
                hl.linkname = "swift-6.2-RELEASE/usr/rodir/swiftc"
                tf.addfile(hl)

                sl = tarfile.TarInfo("swift-6.2-RELEASE/usr/rodir/swift-link")
                sl.type = tarfile.SYMTYPE
                sl.linkname = "swiftc"
                tf.addfile(sl)

            staged = root / "staged"
            staged.mkdir()
            try:
                setup_swift.extract_toolchain_tar_streaming(str(good_tar), str(staged))
                rodir = staged / "usr" / "rodir"
                self.assertEqual((rodir / "swiftc").read_bytes(), data)
                self.assertEqual((rodir / "swift").read_bytes(), data)
                self.assertTrue((rodir / "swift-link").is_symlink())
                if os.name != "nt":
                    self.assertEqual((rodir / "swiftc").stat().st_ino, (rodir / "swift").stat().st_ino)
                    self.assertEqual(stat.S_IMODE(rodir.stat().st_mode), 0o555)
            finally:
                # Make read-only dir writable so TemporaryDirectory cleanup succeeds
                ro = staged / "usr" / "rodir"
                if ro.exists():
                    os.chmod(ro, 0o755)

            # Malicious traversal member (including ./../escape) must be rejected
            for bad_name in ("../escape.txt", "./../escape.txt", "swift-6.2-RELEASE/../../escape.txt"):
                bad_tar = root / "bad-member.tar.gz"
                with tarfile.open(bad_tar, "w:gz") as tf:
                    ti = tarfile.TarInfo(bad_name)
                    ti.size = 1
                    tf.addfile(ti, io.BytesIO(b"x"))
                out_bad = root / "out-bad"
                out_bad.mkdir(exist_ok=True)
                with self.assertRaises(SystemExit):
                    setup_swift.extract_toolchain_tar_streaming(str(bad_tar), str(out_bad))

            # Malicious hardlink escaping root must be rejected
            bad_hl_tar = root / "bad-hl.tar.gz"
            with tarfile.open(bad_hl_tar, "w:gz") as tf:
                f_ok = tarfile.TarInfo("swift-6.2-RELEASE/usr/a")
                f_ok.size = 1
                tf.addfile(f_ok, io.BytesIO(b"a"))
                hl = tarfile.TarInfo("swift-6.2-RELEASE/usr/b")
                hl.type = tarfile.LNKTYPE
                hl.linkname = "swift-6.2-RELEASE/../etc/passwd"
                tf.addfile(hl)
            out_bad_hl = root / "out-bad-hl"
            out_bad_hl.mkdir()
            with self.assertRaises(SystemExit):
                setup_swift.extract_toolchain_tar_streaming(str(bad_hl_tar), str(out_bad_hl))


class TestCrashCollectors(unittest.TestCase):
    @unittest.skipIf(os.name == "nt", "POSIX bash crash collector test")
    def test_collect_x86sim_crashes_sh_strips_trailing_slash_and_prunes_large_trees(self) -> None:
        script = REPO_ROOT / "skills/ios-build-and-run-on-linux/scripts/collect-x86sim-crashes.sh"
        with tempfile.TemporaryDirectory(prefix="dk-crash-sh-") as td:
            root = Path(td)
            data = root / "data"
            for sub in ("runtimes/ios27", "applesim/sub", "downloads", "cache", "devices/ci/Logs"):
                (data / sub).mkdir(parents=True)
            marker = root / "marker"
            marker.write_text("", encoding="utf-8")
            old_t = time.time() - 10
            os.utime(marker, (old_t, old_t))

            # Plant .ips files inside every pruned directory (must NEVER be collected!)
            for sub in ("runtimes/ios27", "applesim/sub", "downloads", "cache"):
                (data / sub / "ignored.ips").write_text(
                    '{"app_name":"Target","bundleID":"org.ioslinux.demo"}\n', encoding="utf-8"
                )
            # Plant a real app crash under devices/
            (data / "devices/ci/Logs/Demo.ips").write_text(
                '{"app_name":"Demo","bundleID":"org.ioslinux.demo"}\n', encoding="utf-8"
            )

            out = root / "out"
            # Pass --data WITH trailing slashes to test normalization!
            res = subprocess.run(
                [
                    str(script),
                    "--since", str(marker),
                    "--bundle-id", "org.ioslinux.demo",
                    "--out", str(out),
                    "--data", f"{data}//",
                    "--fail-on-app-crash",
                ],
                capture_output=True,
                text=True,
            )
            self.assertEqual(res.returncode, 1)
            summary = (out / "crash-reports/summary.tsv").read_text(encoding="utf-8")
            lines = summary.splitlines()
            self.assertEqual(len(lines), 2, summary)
            self.assertIn("app\tdevices/ci/Logs/Demo.ips\tdevices__ci__Logs__Demo.ips", lines[1])
            for pruned in ("runtimes", "applesim", "downloads", "cache"):
                self.assertNotIn(pruned, summary)

    def test_collect_x86sim_crashes_py_wsl_uses_relative_age_without_extra_slack(self) -> None:
        with tempfile.TemporaryDirectory(prefix="dk-crash-py-") as td:
            root = Path(td)
            marker = root / "marker"
            marker.write_text("", encoding="utf-8")
            now = 1_750_000_100.5
            os.utime(marker, (now - 12.25, now - 12.25))

            captured_cmd: list[str] = []

            def _fake_run(cmd, **kwargs):
                captured_cmd.extend(cmd)
                return subprocess.CompletedProcess(cmd, 0, '{"skipped": 0, "found": []}', "")

            args = mock.MagicMock(
                since=str(marker),
                bundle_id="org.ioslinux.demo",
                out=str(root / "out"),
                data="",
                fail_on_app_crash=False,
            )
            with mock.patch.object(crash_py, "find_wsl_exe", return_value="wsl.exe"), \
                 mock.patch.object(crash_py.time, "time", return_value=now), \
                 mock.patch.object(crash_py.subprocess, "run", side_effect=_fake_run):
                rc = crash_py.collect_via_wsl(args)
            self.assertEqual(rc, 0)
            age_arg = float(captured_cmd[-1])
            self.assertAlmostEqual(age_arg, 12.25, places=3)
            self.assertIn("cutoff = time.time() - float(sys.argv[2])", captured_cmd[-3])


if __name__ == "__main__":
    unittest.main()
