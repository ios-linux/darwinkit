#!/usr/bin/env python3
"""Unit tests for fetch-macos-sdk.py, setup-macos-swift.py, age.py, and x86sim crash collectors."""
from __future__ import annotations

import hashlib
import importlib.util
import io
import lzma
import os
from pathlib import Path
import shutil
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
zip_app = _load_module("zip_app_bundle", "scripts/zip-app-bundle.py")
notary_log = _load_module("parse_notary_log", "scripts/parse-notary-log.py")
norm_tbd = _load_module("normalize_apple_tbd", "scripts/normalize-apple-tbd.py")
check_swift_bin = _load_module("check_swift_macos_binary", "scripts/check-swift-macos-binary.py")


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


class TestNotaryLogTbdAndAppZipHelpers(unittest.TestCase):
    def test_parse_notary_log_rejects_false_positive_accepted_and_excludes_issuer_uuid(self) -> None:
        issuer = "11111111-2222-3333-4444-555555555555"
        real_sub = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"

        # HTTP 202 Accepted + issuer UUID printed first + status: Invalid MUST NOT false-positive as Accepted!
        bad_log = (
            f"authenticating with issuer {issuer}\n"
            "HTTP 202 Accepted (upload accepted)\n"
            f"created submission ID: {real_sub}\n"
            "notarization status: In Progress\n"
            "notarization status: Invalid\n"
        )
        sub_id, status = notary_log.parse_notary_log(bad_log, issuer_id=issuer)
        self.assertEqual(sub_id, real_sub)
        self.assertEqual(status, "Invalid")

        # Multi-poll log transitioning In Progress -> quoted "Accepted" picks the LAST status
        good_log = (
            f"issuer={issuer}\n"
            f"created submission ID: {real_sub}\n"
            "status: In Progress\n"
            'status: "Accepted"\n'
        )
        sub_id, status = notary_log.parse_notary_log(good_log, issuer_id=issuer)
        self.assertEqual(sub_id, real_sub)
        self.assertEqual(status, "Accepted")

        # Bare "expected Accepted" error without status line must return Failed (never Accepted!)
        err_log = f"issuer {issuer}: error expected Accepted but server returned 500\n"
        sub_id, status = notary_log.parse_notary_log(err_log, issuer_id=issuer)
        self.assertEqual(sub_id, "")
        self.assertEqual(status, "Failed")

    def test_normalize_apple_tbd_stamps_and_skips_repeat_runs_and_handles_readonly(self) -> None:
        with tempfile.TemporaryDirectory(prefix="dk-tbd-") as td:
            sdk = Path(td) / "MacOSX27.2.sdk"
            lib = sdk / "usr" / "lib"
            lib.mkdir(parents=True)
            (sdk / "SDKSettings.json").write_text(
                '{"CanonicalName": "macosx27.2", "Version": "27.2", "ProductBuildVersion": "24B8117"}',
                encoding="utf-8",
            )
            tbd = lib / "libSystem.tbd"
            tbd.write_text("targets: [ arm64-macos, arm64e-macos, arm64e.x1-macos ]\n", encoding="utf-8")
            os.chmod(tbd, 0o444)

            patched1, skipped1 = norm_tbd.normalize_sdk_roots([str(sdk)])
            self.assertEqual((patched1, skipped1), (1, 0))
            self.assertNotIn("arm64e.x1", tbd.read_text(encoding="utf-8"))
            self.assertTrue((sdk / norm_tbd.STAMP_NAME).is_file())

            # Second run hits stamp immediately and skips walking the SDK
            patched2, skipped2 = norm_tbd.normalize_sdk_roots([str(sdk)])
            self.assertEqual((patched2, skipped2), (0, 1))

            # Updating SDKSettings.json ProductBuildVersion invalidates the stamp
            (sdk / "SDKSettings.json").write_text(
                '{"CanonicalName": "macosx27.3", "Version": "27.3", "ProductBuildVersion": "24C9999"}',
                encoding="utf-8",
            )
            tbd.write_text("targets: [ arm64e.x2-macos ]\n", encoding="utf-8")
            patched3, skipped3 = norm_tbd.normalize_sdk_roots([str(sdk)])
            self.assertEqual((patched3, skipped3), (1, 0))
            self.assertIn("[ arm64e-macos ]", tbd.read_text(encoding="utf-8"))

    def test_zip_app_bundle_preserves_posix_exec_and_symlink_modes(self) -> None:
        import zipfile

        with tempfile.TemporaryDirectory(prefix="dk-zipapp-") as td:
            root = Path(td)
            app = root / "Sample.app"
            (app / "Contents/MacOS").mkdir(parents=True)
            (app / "Contents/Resources").mkdir(parents=True)
            # Write Mach-O magic WITHOUT +x on disk to prove magic/path detection sets 0100755
            exe = app / "Contents/MacOS/Sample"
            exe.write_bytes(b"\xcf\xfa\xed\xfe" + b"\x00" * 64)
            os.chmod(exe, 0o644)
            plist = app / "Contents/Info.plist"
            plist.write_text("<plist/>", encoding="utf-8")
            os.chmod(plist, 0o644)
            if os.name != "nt":
                os.symlink("Info.plist", app / "Contents/InfoLink.plist")

            out_zip = root / "Sample.app.zip"
            zip_app.zip_app_bundle(app, out_zip)
            with zipfile.ZipFile(out_zip) as zf:
                exe_info = zf.getinfo("Sample.app/Contents/MacOS/Sample")
                self.assertEqual((exe_info.external_attr >> 16) & 0o777777, 0o100755)
                pl_info = zf.getinfo("Sample.app/Contents/Info.plist")
                self.assertEqual((pl_info.external_attr >> 16) & 0o777777, 0o100644)
                if os.name != "nt":
                    sl_info = zf.getinfo("Sample.app/Contents/InfoLink.plist")
                    self.assertEqual((sl_info.external_attr >> 16) & 0o777777, 0o120777)
                    self.assertEqual(zf.read("Sample.app/Contents/InfoLink.plist"), b"Info.plist")


def _build_synthetic_macos_macho(
    *,
    signed: bool = False,
    flags: int = 0x2,
    identifier: str = "com.example.App",
    minos: tuple[int, int, int] = (13, 0, 0),
    duplicate_build_version: bool = False,
) -> bytes:
    """Build a minimal valid 64-bit arm64 macOS MH_EXECUTE Mach-O (optionally SHA-256 signed)."""
    ver_u32 = (minos[0] << 16) | (minos[1] << 8) | minos[2]
    # LC_BUILD_VERSION: cmd(4), cmdsize(4)=24, platform(4)=1(macOS), minos(4), sdk(4), ntools(4)=0
    lc_bv = struct.pack("<IIIIII", 0x32, 24, 1, ver_u32, ver_u32, 0)
    # LC_LOAD_DYLIB for /usr/lib/swift/libswiftCore.dylib
    dylib_name = b"/usr/lib/swift/libswiftCore.dylib\x00"
    dylib_cmdsize = (24 + len(dylib_name) + 7) & ~7
    lc_dylib = struct.pack("<IIIIII", 0x0C, dylib_cmdsize, 24, 0, 0, 0) + dylib_name.ljust(dylib_cmdsize - 24, b"\x00")

    cmds = [lc_bv, lc_dylib]
    if duplicate_build_version:
        cmds.append(lc_bv)

    if not signed:
        load_cmds = b"".join(cmds)
        hdr = struct.pack("<IiiIIIII", 0xFEEDFACF, 0x0100000C, 0, 2, len(cmds), len(load_cmds), 0, 0)
        return hdr + load_cmds + b"\x00" * 64

    # Reserve LC_CODE_SIGNATURE (16 bytes) and compute exact SHA-256 CodeDirectory over preceding bytes.
    placeholder_cs = struct.pack("<IIII", 0x1D, 16, 0, 0)
    cmds_with_cs = cmds + [placeholder_cs]
    sizeofcmds = sum(len(c) for c in cmds_with_cs)
    code_limit = 32 + sizeofcmds + 64
    page_shift = 12
    page_size = 1 << page_shift
    n_code = (code_limit + page_size - 1) // page_size

    ident_bytes = identifier.encode("utf-8") + b"\x00"
    ident_offset = 44  # right after CD_HEADER
    hash_offset = ident_offset + len(ident_bytes)
    cd_length = hash_offset + n_code * 32
    sb_length = 12 + 8 + cd_length

    lc_cs = struct.pack("<IIII", 0x1D, 16, code_limit, sb_length)
    load_cmds = b"".join(cmds + [lc_cs])
    hdr = struct.pack("<IiiIIIII", 0xFEEDFACF, 0x0100000C, 0, 2, len(cmds) + 1, len(load_cmds), 0, 0)
    prefix = hdr + load_cmds + b"\x00" * 64
    assert len(prefix) == code_limit

    hashes = b"".join(
        hashlib.sha256(prefix[i * page_size : min((i + 1) * page_size, code_limit)]).digest()
        for i in range(n_code)
    )
    # Build exact 44-byte CD header (8-byte blob hdr + 32-byte fields + 4-byte spare2)
    cd = (
        struct.pack(">II", 0xFADE0C02, cd_length)
        + struct.pack(">IIIIIIIBBBBI", 0x20100, flags, hash_offset, ident_offset, 0, n_code, code_limit, 32, 2, 0, page_shift, 0)
        + ident_bytes
        + hashes
    )
    assert len(cd) == cd_length
    sb = struct.pack(">IIIII", 0xFADE0CC0, sb_length, 1, 0, 20) + cd
    assert len(sb) == sb_length
    return prefix + sb


class TestWaveO0PR2SecurityRegressions(unittest.TestCase):
    def test_check_swift_macos_binary_hardened_runtime_and_identifier_imply_signed(self) -> None:
        with tempfile.TemporaryDirectory(prefix="dk-sec13-bin-") as td:
            root = Path(td)
            unsigned_bin = root / "unsigned"
            unsigned_bin.write_bytes(_build_synthetic_macos_macho(signed=False))

            # Unsigned passes when no signature flags are requested.
            out_buf, err_buf = io.StringIO(), io.StringIO()
            with mock.patch("sys.stdout", out_buf), mock.patch("sys.stderr", err_buf):
                rc = check_swift_bin.main([str(unsigned_bin), "--arch", "arm64", "--minos", "13.0"])
            self.assertEqual(rc, 0, err_buf.getvalue())
            self.assertNotIn("hardened runtime", out_buf.getvalue())

            # SEC-13 regression: --hardened-runtime without --signed MUST fail closed on unsigned binary.
            out_buf, err_buf = io.StringIO(), io.StringIO()
            with mock.patch("sys.stdout", out_buf), mock.patch("sys.stderr", err_buf):
                rc = check_swift_bin.main([str(unsigned_bin), "--arch", "arm64", "--minos", "13.0", "--hardened-runtime"])
            self.assertEqual(rc, 1)
            self.assertIn("no LC_CODE_SIGNATURE", err_buf.getvalue())
            self.assertNotIn("OK:", out_buf.getvalue())

            # SEC-13 regression: --identifier without --signed MUST fail closed on unsigned binary.
            out_buf, err_buf = io.StringIO(), io.StringIO()
            with mock.patch("sys.stdout", out_buf), mock.patch("sys.stderr", err_buf):
                rc = check_swift_bin.main([str(unsigned_bin), "--arch", "arm64", "--minos", "13.0", "--identifier", "com.example.App"])
            self.assertEqual(rc, 1)
            self.assertIn("no LC_CODE_SIGNATURE", err_buf.getvalue())

            # Signed without CS_RUNTIME fails --hardened-runtime even when --signed is omitted.
            signed_no_rt = root / "signed-nort"
            signed_no_rt.write_bytes(_build_synthetic_macos_macho(signed=True, flags=0x2, identifier="com.example.App"))
            out_buf, err_buf = io.StringIO(), io.StringIO()
            with mock.patch("sys.stdout", out_buf), mock.patch("sys.stderr", err_buf):
                rc = check_swift_bin.main([str(signed_no_rt), "--arch", "arm64", "--minos", "13.0", "--hardened-runtime"])
            self.assertEqual(rc, 1)
            self.assertIn("lack the hardened runtime", err_buf.getvalue())

            # Signed with wrong identifier fails --identifier even when --signed is omitted.
            out_buf, err_buf = io.StringIO(), io.StringIO()
            with mock.patch("sys.stdout", out_buf), mock.patch("sys.stderr", err_buf):
                rc = check_swift_bin.main([str(signed_no_rt), "--arch", "arm64", "--minos", "13.0", "--identifier", "com.other.App"])
            self.assertEqual(rc, 1)
            self.assertIn("expected 'com.other.App'", err_buf.getvalue())

            # Signed WITH CS_RUNTIME and matching identifier passes --hardened-runtime --identifier without needing --signed.
            signed_rt = root / "signed-rt"
            signed_rt.write_bytes(_build_synthetic_macos_macho(signed=True, flags=0x10002, identifier="com.example.App"))
            out_buf, err_buf = io.StringIO(), io.StringIO()
            with mock.patch("sys.stdout", out_buf), mock.patch("sys.stderr", err_buf):
                rc = check_swift_bin.main([
                    str(signed_rt), "--arch", "arm64", "--minos", "13.0",
                    "--hardened-runtime", "--identifier", "com.example.App",
                ])
            self.assertEqual(rc, 0, err_buf.getvalue())
            self.assertIn("OK:", out_buf.getvalue())
            self.assertIn("hardened runtime", out_buf.getvalue())

            # Duplicate LC_BUILD_VERSION is rejected.
            dup_bv = root / "dup-bv"
            dup_bv.write_bytes(_build_synthetic_macos_macho(signed=False, duplicate_build_version=True))
            out_buf, err_buf = io.StringIO(), io.StringIO()
            with mock.patch("sys.stdout", out_buf), mock.patch("sys.stderr", err_buf):
                rc = check_swift_bin.main([str(dup_bv), "--arch", "arm64", "--minos", "13.0"])
            self.assertEqual(rc, 1)
            self.assertIn("duplicate LC_BUILD_VERSION", err_buf.getvalue())

    def test_setup_macos_swift_windows_wrapper_never_emits_cmd_batch_file(self) -> None:
        with tempfile.TemporaryDirectory(prefix="dk-sec13-wrap-") as td:
            root = Path(td)
            out_ps1 = root / "out-ps1"
            out_ps1.mkdir()
            # Without darwinkit-shim.exe: emits PowerShell .ps1 launcher (never .cmd with %*).
            with mock.patch.object(setup_swift.os, "name", "nt"), \
                 mock.patch.object(setup_swift, "_find_windows_shim_exe", return_value=None):
                wrapper = setup_swift.write_build_wrapper(str(out_ps1), str(root / "tc"), str(root / "tools"))
            self.assertTrue(wrapper.endswith("swift-build-macos.ps1"), wrapper)
            self.assertFalse((out_ps1 / "swift-build-macos.cmd").exists())
            ps1_body = Path(wrapper).read_text(encoding="utf-8")
            self.assertIn("@args", ps1_body)
            self.assertNotIn("%*", ps1_body)

            # With darwinkit-shim.exe available: emits native PE64 swift-build-macos.exe + .shim sidecar.
            fake_shim = root / "darwinkit-shim.exe"
            fake_shim.write_bytes(b"MZ-fake-shim")
            out_exe = root / "out-exe"
            out_exe.mkdir()
            with mock.patch.object(setup_swift.os, "name", "nt"), \
                 mock.patch.object(setup_swift, "_find_windows_shim_exe", return_value=str(fake_shim)):
                wrapper_exe = setup_swift.write_build_wrapper(str(out_exe), str(root / "tc"), str(root / "tools"))
            self.assertTrue(wrapper_exe.endswith("swift-build-macos.exe"), wrapper_exe)
            self.assertFalse((out_exe / "swift-build-macos.cmd").exists())
            shim_text = (out_exe / "swift-build-macos.shim").read_text(encoding="utf-8")
            self.assertIn("mode=passthrough", shim_text)
            self.assertIn("swift-build-macos.py", shim_text)

    @unittest.skipIf(os.name == "nt", "POSIX shell config.sh test")
    def test_config_sh_blocks_eval_injection_and_handles_spaces(self) -> None:
        config_sh = REPO_ROOT / "engine/cli/lib/config.sh"
        with tempfile.TemporaryDirectory(prefix="dk-sec6-cfgsh-") as td:
            root = Path(td)
            pwn = root / "pwned"
            lim = root / "limits.env"
            lim.write_text('X86SIM_IO_MAX="/dev/sda 400M"\n', encoding="utf-8")
            cfg = root / "x86sim.env"
            cfg.write_text("", encoding="utf-8")
            env = {
                "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
                "HOME": str(root),
                "X86SIM_ROOT": str(root),
                "X86SIM_STATE": str(root / "run"),
                "X86SIM_SCRATCH": str(root / "scratch"),
                "X86SIM_LIMITS_CONFIG": str(lim),
                "X86SIM_CONFIG": str(cfg),
                "X86SIM_LIMITS_FROM_FILE": f"x}};touch {pwn};true=1",
            }
            res = subprocess.run(
                ["sh", "-eu", "-c", f'. "{config_sh}"; printf "%s\\n" "$X86SIM_IO_MAX"; printf "%s" "$X86SIM_LIMITS_FROM_FILE"'],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertFalse(pwn.exists(), "config.sh eval injection executed attacker command!")
            lines = res.stdout.splitlines()
            self.assertEqual(lines[0], "/dev/sda 400M")

            # Re-source with the recorded X86SIM_LIMITS_FROM_FILE after clearing limits.env:
            # space-containing value must be cleanly dropped without Bad substitution.
            recorded = "\n".join(lines[1:])
            lim.write_text("", encoding="utf-8")
            env2 = dict(env, X86SIM_IO_MAX="/dev/sda 400M", X86SIM_LIMITS_FROM_FILE=recorded)
            res2 = subprocess.run(
                ["sh", "-eu", "-c", f'. "{config_sh}"; printf "%s" "${{X86SIM_IO_MAX-unset}}"'],
                env=env2,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(res2.returncode, 0, res2.stderr)
            self.assertEqual(res2.stdout, "unset")

    @unittest.skipIf(os.name == "nt", "POSIX install-helper.sh test")
    def test_install_helper_rejects_symlinks_and_bad_manifest_before_suid(self) -> None:
        helper = REPO_ROOT / "engine/build/release/install-helper.sh"

        # Support root, unprivileged userns (`unshare -r`), or passwordless `sudo -n` (ubuntu-24.04 CI runners).
        mode = None
        if os.geteuid() == 0:
            mode = "root"
        elif shutil.which("unshare") and subprocess.run(
            ["unshare", "-r", "true"], capture_output=True, check=False
        ).returncode == 0:
            mode = "unshare"
        elif shutil.which("sudo") and subprocess.run(
            ["sudo", "-n", "true"], capture_output=True, check=False
        ).returncode == 0:
            mode = "sudo"
        else:
            self.skipTest("requires root, unshare -r, or passwordless sudo -n")

        with tempfile.TemporaryDirectory(prefix="dk-sec13-ih-") as td:
            os.chmod(td, 0o755)
            root = Path(td)
            opt_dir = root / "opt"
            src = root / "stage"
            (src / "bin").mkdir(parents=True)
            victim = root / "victim-bin"
            victim.write_bytes(b"\x7fELF" + b"\x00" * 60)
            os.chmod(victim, 0o755)
            # Symlink at bin/darling must be rejected and victim must NEVER become setuid!
            os.symlink(victim, src / "bin/darling")
            (src / "bin/darlingserver").write_bytes(b"\x7fELF" + b"\x00" * 60)

            def run_helper(*args: str) -> subprocess.CompletedProcess[str]:
                if mode == "root":
                    return subprocess.run(
                        ["sh", str(helper), *args],
                        env=dict(os.environ, X86SIM_OPT=str(opt_dir)),
                        capture_output=True,
                        text=True,
                        check=False,
                    )
                if mode == "unshare":
                    return subprocess.run(
                        ["unshare", "-r", "sh", str(helper), *args],
                        env=dict(os.environ, X86SIM_OPT=str(opt_dir)),
                        capture_output=True,
                        text=True,
                        check=False,
                    )
                return subprocess.run(
                    ["sudo", "-n", "env", f"X86SIM_OPT={opt_dir}", "sh", str(helper), *args],
                    capture_output=True,
                    text=True,
                    check=False,
                )

            try:
                res = run_helper("install", str(src), "0123456789abcdef")
                self.assertNotEqual(res.returncode, 0)
                self.assertEqual(stat.S_IMODE(victim.stat().st_mode) & 0o4000, 0, "victim binary must never gain setuid bit")

                # Real ELF files with wrong SHA-256 manifest must be rejected.
                (src / "bin/darling").unlink()
                (src / "bin/darling").write_bytes(b"\x7fELF" + b"\x01" * 60)
                os.chmod(src / "bin/darling", 0o755)
                os.chmod(src / "bin/darlingserver", 0o755)
                bad_manifest = root / "bad.sha256"
                bad_manifest.write_text(f"{'0' * 64}  bin/darling\n{'0' * 64}  bin/darlingserver\n", encoding="utf-8")
                res_bad = run_helper("install", str(src), "0123456789abcdef", str(bad_manifest))
                self.assertNotEqual(res_bad.returncode, 0)
                self.assertFalse((opt_dir / "darling-0123456789abcdef").exists())

                # Multi-segment manifest path whose parent directory is a symlink must be rejected.
                outside_dir = root / "outside-dir"
                outside_dir.mkdir()
                outside_file = outside_dir / "extra.bin"
                outside_file.write_bytes(b"extra")
                os.symlink(outside_dir, src / "sub")
                d_sha = hashlib.sha256((src / "bin/darling").read_bytes()).hexdigest()
                s_sha = hashlib.sha256((src / "bin/darlingserver").read_bytes()).hexdigest()
                e_sha = hashlib.sha256(outside_file.read_bytes()).hexdigest()
                sym_parent_manifest = root / "sym-parent.sha256"
                sym_parent_manifest.write_text(
                    f"{d_sha}  bin/darling\n{s_sha}  bin/darlingserver\n{e_sha}  sub/extra.bin\n",
                    encoding="utf-8",
                )
                res_sym_parent = run_helper("install", str(src), "0123456789abcdef", str(sym_parent_manifest))
                self.assertNotEqual(res_sym_parent.returncode, 0)
                self.assertIn("symlink", res_sym_parent.stderr.lower())
                (src / "sub").unlink()

                # Real ELF files with matching SHA-256 manifest succeed and set 4755 on bin/darling.
                good_manifest = root / "good.sha256"
                good_manifest.write_text(f"{d_sha}  bin/darling\n{s_sha}  bin/darlingserver\n", encoding="utf-8")
                res_ok = run_helper("install", str(src), "0123456789abcdef", str(good_manifest))
                self.assertEqual(res_ok.returncode, 0, res_ok.stderr)
                installed_darling = opt_dir / "darling-0123456789abcdef/bin/darling"
                self.assertEqual(stat.S_IMODE(installed_darling.stat().st_mode), 0o4755)
            finally:
                if mode == "sudo" and opt_dir.exists():
                    subprocess.run(["sudo", "-n", "rm", "-rf", str(opt_dir)], capture_output=True, check=False)


if __name__ == "__main__":
    unittest.main()
