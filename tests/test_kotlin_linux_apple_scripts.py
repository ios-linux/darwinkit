"""Regression tests for kotlin-linux-apple ld wrapper (#74) and macho.py IOS_MIN (#75)."""
from __future__ import annotations

import json
import os
from pathlib import Path
import shutil
import stat
import struct
import subprocess
import sys
import tempfile
import unittest

REPO_ROOT = Path(__file__).resolve().parent.parent
SCRIPTS_DIR = REPO_ROOT / "integrations" / "kotlin-linux-apple" / "scripts"
sys.path.insert(0, str(SCRIPTS_DIR))

import ld_wrapper  # noqa: E402
import macho as macho_mod  # noqa: E402


def _make_thin_macho(
    path: Path,
    *,
    cpu: int = 0x0100000C,
    filetype: int = 1,
    platform: int = 7,
    minos_packed: int = 17 << 16,
    sdk_packed: int = 26 << 16,
) -> Path:
    # 32-byte mach_header_64 + 24-byte LC_BUILD_VERSION (0x32)
    lc = struct.pack("<6I", 0x32, 24, platform, minos_packed, sdk_packed, 0)
    hdr = struct.pack("<8I", 0xFEEDFACF, cpu, 0, filetype, 1, len(lc), 0, 0)
    path.write_bytes(hdr + lc)
    return path


class MachoIosMinTests(unittest.TestCase):
    def test_parse_ios_min_variants_and_errors(self) -> None:
        self.assertEqual(macho_mod.parse_ios_min("14.0")[0], 14 << 16)
        self.assertEqual(macho_mod.parse_ios_min("15.5")[0], (15 << 16) | (5 << 8))
        self.assertEqual(macho_mod.parse_ios_min("18.5.1")[0], (18 << 16) | (5 << 8) | 1)
        self.assertEqual(macho_mod.parse_ios_min("16")[0], 16 << 16)
        for bad in ("", "abc", "0.0", "14.256", "14.0.0.1", "-1.0"):
            with self.assertRaises(ValueError, msg=f"expected ValueError for {bad!r}"):
                macho_mod.parse_ios_min(bad)

    def test_macho_cli_honors_ios_min_env_and_flag(self) -> None:
        with tempfile.TemporaryDirectory(prefix="dk-macho75-") as td:
            root = Path(td)
            bin14 = _make_thin_macho(root / "ios14.o", platform=7, minos_packed=14 << 16)
            bin165 = _make_thin_macho(root / "ios165.o", platform=2, minos_packed=(16 << 16) | (5 << 8))
            bin17 = _make_thin_macho(root / "ios17.o", platform=7, minos_packed=17 << 16)

            base_env = {k: v for k, v in os.environ.items() if k != "IOS_MIN"}

            # Default IOS_MIN=17.0 accepts 17.0 and rejects 14.0
            ok17 = subprocess.run(
                [sys.executable, str(SCRIPTS_DIR / "macho.py"), str(bin17), "7", "1"],
                env=base_env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(ok17.returncode, 0, ok17.stderr)

            bad14_default = subprocess.run(
                [sys.executable, str(SCRIPTS_DIR / "macho.py"), str(bin14), "7", "1"],
                env=base_env,
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(bad14_default.returncode, 0)
            self.assertIn("17.0", bad14_default.stderr)

            # IOS_MIN=14.0 accepts 14.0 and rejects 17.0
            env14 = {**base_env, "IOS_MIN": "14.0"}
            ok14 = subprocess.run(
                [sys.executable, str(SCRIPTS_DIR / "macho.py"), str(bin14), "7", "1"],
                env=env14,
                capture_output=True,
                text=True,
            )
            self.assertEqual(ok14.returncode, 0, ok14.stderr)

            bad17_under_14 = subprocess.run(
                [sys.executable, str(SCRIPTS_DIR / "macho.py"), str(bin17), "7", "1"],
                env=env14,
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(bad17_under_14.returncode, 0)
            self.assertIn("14.0", bad17_under_14.stderr)

            # --ios-min overrides IOS_MIN env
            ok165 = subprocess.run(
                [sys.executable, str(SCRIPTS_DIR / "macho.py"), str(bin165), "2", "1", "--ios-min", "16.5"],
                env=env14,
                capture_output=True,
                text=True,
            )
            self.assertEqual(ok165.returncode, 0, ok165.stderr)

            # Invalid IOS_MIN fails cleanly
            bad_env = subprocess.run(
                [sys.executable, str(SCRIPTS_DIR / "macho.py"), str(bin14), "7", "1"],
                env={**base_env, "IOS_MIN": "bogus"},
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(bad_env.returncode, 0)
            self.assertIn("Invalid IOS_MIN", bad_env.stderr)


class LdWrapperTests(unittest.TestCase):
    def _make_fake_xcode(self, root: Path) -> tuple[Path, Path, Path, Path]:
        dev = root / "Xcode.app" / "Contents" / "Developer"
        apple_usr = dev / "Toolchains" / "XcodeDefault.xctoolchain" / "usr"
        sim_sdk = dev / "Platforms" / "iPhoneSimulator.platform" / "Developer" / "SDKs" / "iPhoneSimulator26.5.sdk"
        ios_sdk = dev / "Platforms" / "iPhoneOS.platform" / "Developer" / "SDKs" / "iPhoneOS26.5.sdk"
        tc_dest = root / "apple-tc"

        for d in (
            apple_usr / "lib" / "swift" / "iphonesimulator",
            apple_usr / "lib" / "swift" / "iphoneos",
            apple_usr / "lib" / "clang" / "18" / "include",
            sim_sdk / "usr" / "lib" / "swift",
            sim_sdk / "System" / "Library" / "Frameworks",
            ios_sdk / "usr" / "lib" / "swift",
            ios_sdk / "System" / "Library" / "Frameworks",
            tc_dest / "lib" / "swift" / "iphonesimulator",
            tc_dest / "lib" / "swift" / "iphoneos",
        ):
            d.mkdir(parents=True, exist_ok=True)
        return apple_usr, tc_dest, sim_sdk, ios_sdk

    def test_rewrites_xcode_paths_and_injects_swift_libs_direct_and_rsp(self) -> None:
        with tempfile.TemporaryDirectory(prefix="dk-ld74-") as td:
            root = Path(td)
            apple_usr, tc_dest, sim_sdk, _ = self._make_fake_xcode(root)
            rsp = root / "konan.rsp"
            rsp.write_text(
                "-L/Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift-5.0/iphonesimulator\n"
                "-F\n"
                "/Applications/Xcode.app/Contents/Developer/Platforms/iPhoneSimulator.platform/Developer/SDKs/iPhoneSimulator.sdk/System/Library/Frameworks\n",
                encoding="utf-8",
            )

            args = [
                "-arch", "arm64",
                "-platform_version", "ios-simulator", "17.0", "26.5",
                "-syslibroot", str(sim_sdk),
                "-L/Applications/Xcode_16.2.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift/iphoneos",
                f"@{rsp}",
            ]
            out, tmps = ld_wrapper.transform_linker_args(args, apple_usr, tc_dest)
            try:
                expanded = ld_wrapper._expand_tokens(out)
                self.assertIn(f"-L{apple_usr / 'lib' / 'swift' / 'iphoneos'}", expanded)
                self.assertIn(f"-L{tc_dest / 'lib' / 'swift' / 'iphonesimulator'}", expanded)
                self.assertIn(str(sim_sdk / "System" / "Library" / "Frameworks"), expanded)
                self.assertIn(f"-L{sim_sdk / 'usr' / 'lib' / 'swift'}", out)
                # Not duplicated when already satisfied via rewritten @rsp
                self.assertEqual(expanded.count(f"-L{tc_dest / 'lib' / 'swift' / 'iphonesimulator'}"), 1)
                self.assertFalse(any("/Applications/Xcode" in tok for tok in expanded))
                self.assertEqual(len(tmps), 1)
            finally:
                for tf in tmps:
                    tf.unlink(missing_ok=True)

    def test_injects_device_and_skips_relocatable_link(self) -> None:
        with tempfile.TemporaryDirectory(prefix="dk-ld74-dev-") as td:
            root = Path(td)
            apple_usr, tc_dest, _, ios_sdk = self._make_fake_xcode(root)
            out, tmps = ld_wrapper.transform_linker_args(
                ["-platform_version", "ios", "14.0", "26.5", "-syslibroot", str(ios_sdk), "a.o"],
                apple_usr,
                tc_dest,
            )
            self.assertEqual(tmps, [])
            self.assertIn(f"-L{ios_sdk / 'usr' / 'lib' / 'swift'}", out)
            self.assertIn(f"-L{tc_dest / 'lib' / 'swift' / 'iphoneos'}", out)

            reloc_out, _ = ld_wrapper.transform_linker_args(
                ["-r", "-platform_version", "ios", "14.0", "26.5", "-syslibroot", str(ios_sdk), "a.o"],
                apple_usr,
                tc_dest,
            )
            self.assertNotIn(f"-L{ios_sdk / 'usr' / 'lib' / 'swift'}", reloc_out)
            self.assertNotIn(f"-L{tc_dest / 'lib' / 'swift' / 'iphoneos'}", reloc_out)

    def test_nested_rsp_rewriting_and_cross_platform_sdk_isolation(self) -> None:
        with tempfile.TemporaryDirectory(prefix="dk-ld74-nested-") as td:
            root = Path(td)
            apple_usr, tc_dest, sim_sdk, ios_sdk = self._make_fake_xcode(root)
            inner_rsp = root / "inner.rsp"
            inner_rsp.write_text(
                "-L/Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift-5.0/iphonesimulator\n"
                "-F/Applications/Xcode.app/Contents/Developer/Platforms/iPhoneOS.platform/Developer/SDKs/iPhoneOS.sdk/System/Library/Frameworks\n",
                encoding="utf-8",
            )
            outer_rsp = root / "outer.rsp"
            outer_rsp.write_text(f"@{inner_rsp}\n", encoding="utf-8")

            out, tmps = ld_wrapper.transform_linker_args(
                [
                    "-platform_version", "ios-simulator", "17.0", "26.5",
                    "-syslibroot", str(sim_sdk),
                    f"@{outer_rsp}",
                ],
                apple_usr,
                tc_dest,
            )
            try:
                expanded = ld_wrapper._expand_tokens(out)
                self.assertEqual(len(tmps), 2)
                self.assertIn(f"-L{tc_dest / 'lib' / 'swift' / 'iphonesimulator'}", expanded)
                # Cross-platform iPhoneOS.sdk path must map to iPhoneOS26.5.sdk, NEVER iPhoneSimulator26.5.sdk
                self.assertIn(f"-F{ios_sdk / 'System' / 'Library' / 'Frameworks'}", expanded)
                self.assertNotIn(f"-F{sim_sdk / 'System' / 'Library' / 'Frameworks'}", expanded)
                self.assertFalse(any("/Applications/Xcode" in tok for tok in expanded))
            finally:
                for tf in tmps:
                    tf.unlink(missing_ok=True)

    @unittest.skipIf(os.name == "nt", "POSIX shell wrapper test")
    def test_toolchain_py_end_to_end_ld_invocation_on_linux(self) -> None:
        with tempfile.TemporaryDirectory(prefix="dk-tc74-") as td:
            root = Path(td)
            apple_usr, _, sim_sdk, _ = self._make_fake_xcode(root)
            llvm_bin = root / "llvm" / "bin"
            llvm_bin.mkdir(parents=True, exist_ok=True)
            capture_json = root / "captured_args.json"
            for tool in ("ld64.lld", "llvm-libtool-darwin", "llvm-strip", "dsymutil", "clang", "clang++"):
                p = llvm_bin / tool
                if tool == "ld64.lld":
                    p.write_text(
                        f"#!{sys.executable}\n"
                        "import json, pathlib, sys\n"
                        "expanded = []\n"
                        "for a in sys.argv[1:]:\n"
                        "    if a.startswith('@'):\n"
                        "        expanded.append(pathlib.Path(a[1:]).read_text())\n"
                        "    else:\n"
                        "        expanded.append(a)\n"
                        f"pathlib.Path({str(capture_json)!r}).write_text(json.dumps({{'argv': sys.argv[1:], 'expanded': expanded}}))\n",
                        encoding="utf-8",
                    )
                else:
                    p.write_text("#!/usr/bin/env bash\nexit 0\n", encoding="utf-8")
                p.chmod(p.stat().st_mode | stat.S_IXUSR)

            dest = root / "out-tc"
            subprocess.run(
                [sys.executable, str(SCRIPTS_DIR / "toolchain.py"), str(dest), str(root / "llvm"), str(apple_usr)],
                check=True,
                capture_output=True,
                text=True,
            )
            rsp = root / "in.rsp"
            rsp.write_text(
                "-L/Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift/iphonesimulator\n",
                encoding="utf-8",
            )
            subprocess.run(
                [
                    str(dest / "bin" / "ld"),
                    "-platform_version", "ios-simulator", "14.0", "26.5",
                    "-syslibroot", str(sim_sdk),
                    f"@{rsp}",
                ],
                check=True,
            )
            data = json.loads(capture_json.read_text(encoding="utf-8"))
            self.assertIn(f"-L{sim_sdk / 'usr' / 'lib' / 'swift'}", data["argv"])
            # Temp @rsp was cleaned up after child exit
            rsp_args = [a[1:] for a in data["argv"] if a.startswith("@")]
            self.assertEqual(len(rsp_args), 1)
            self.assertNotEqual(rsp_args[0], str(rsp))
            self.assertFalse(Path(rsp_args[0]).exists())
            self.assertIn(str(apple_usr / "lib" / "swift" / "iphonesimulator"), "\n".join(data["expanded"]))

    @unittest.skipIf(os.name == "nt", "POSIX multicall symlink test")
    def test_toolchain_py_preserves_multicall_ld64_lld_symlink_and_argv0(self) -> None:
        with tempfile.TemporaryDirectory(prefix="dk-tc74-mc-") as td:
            root = Path(td)
            apple_usr, _, sim_sdk, _ = self._make_fake_xcode(root)
            llvm_bin = root / "llvm" / "bin"
            llvm_bin.mkdir(parents=True, exist_ok=True)
            capture_json = root / "multicall.json"

            # Simulate Ubuntu /usr/bin/ld64.lld-18 -> /usr/lib/llvm-18/bin/ld64.lld -> lld
            # where multicall `lld` rejects argv[0] == ".../lld" and requires ld64.lld.
            lld_bin = llvm_bin / "lld"
            lld_bin.write_text(
                f"#!{sys.executable}\n"
                "import json, pathlib, sys\n"
                "base = pathlib.Path(sys.argv[0]).name\n"
                "if not base.startswith('ld64.lld'):\n"
                "    sys.stderr.write(f'lld generic driver error: bad argv0={sys.argv[0]}\\n')\n"
                "    raise SystemExit(1)\n"
                f"pathlib.Path({str(capture_json)!r}).write_text(json.dumps({{'argv0': sys.argv[0], 'args': sys.argv[1:]}}))\n",
                encoding="utf-8",
            )
            lld_bin.chmod(lld_bin.stat().st_mode | stat.S_IXUSR)
            os.symlink("lld", llvm_bin / "ld64.lld")
            ext_bin = root / "ext-bin"
            ext_bin.mkdir()
            ld64_override = ext_bin / "ld64.lld"
            os.symlink(llvm_bin / "ld64.lld", ld64_override)

            for tool in ("llvm-libtool-darwin", "llvm-strip", "dsymutil", "clang", "clang++"):
                p = llvm_bin / tool
                p.write_text("#!/usr/bin/env bash\nexit 0\n", encoding="utf-8")
                p.chmod(p.stat().st_mode | stat.S_IXUSR)

            dest = root / "out-tc"
            env = {**os.environ, "LD64_LLD": str(ld64_override)}
            subprocess.run(
                [sys.executable, str(SCRIPTS_DIR / "toolchain.py"), str(dest), str(root / "llvm"), str(apple_usr)],
                check=True,
                capture_output=True,
                text=True,
                env=env,
            )
            ld_script = (dest / "bin" / "ld").read_text(encoding="utf-8")
            self.assertIn(str(ld64_override), ld_script)
            self.assertNotIn(f"--real-ld {lld_bin}", ld_script)

            rsp = root / "in.rsp"
            rsp.write_text(
                "-L/Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift-5.0/iphonesimulator\n",
                encoding="utf-8",
            )
            subprocess.run(
                [
                    str(dest / "bin" / "ld"),
                    "-platform_version", "ios-simulator", "17.0", "26.5",
                    "-syslibroot", str(sim_sdk),
                    f"@{rsp}",
                ],
                check=True,
            )
            data = json.loads(capture_json.read_text(encoding="utf-8"))
            self.assertEqual(Path(data["argv0"]).name, "ld64.lld")
            self.assertIn(f"-L{sim_sdk / 'usr' / 'lib' / 'swift'}", data["args"])

            # Defense-in-depth: even if --real-ld points directly at multicall `lld`,
            # ld_wrapper.py passes argv[0] = .../ld64.lld with executable=real_ld.
            from unittest import mock

            captured_call: dict[str, object] = {}

            def _fake_run(cmd, **kwargs):
                captured_call["cmd"] = list(cmd)
                captured_call["executable"] = kwargs.get("executable")
                return subprocess.CompletedProcess(cmd, 0)

            with mock.patch.object(ld_wrapper.subprocess, "run", side_effect=_fake_run):
                rc = ld_wrapper.main([
                    "--real-ld", str(lld_bin),
                    "--apple-usr", str(apple_usr),
                    "--toolchain-dest", str(dest),
                    "--",
                    "-platform_version", "ios-simulator", "17.0", "26.5",
                    "-syslibroot", str(sim_sdk),
                    f"@{rsp}",
                ])
            self.assertEqual(rc, 0)
            self.assertEqual(captured_call["executable"], str(lld_bin))
            cmd_list = captured_call["cmd"]
            assert isinstance(cmd_list, list)
            self.assertEqual(Path(cmd_list[0]).name, "ld64.lld")
            self.assertIn(f"-L{sim_sdk / 'usr' / 'lib' / 'swift'}", cmd_list)

            # Live ELF multicall verification when system `lld` binary is installed:
            real_lld = next((p for p in ("/usr/lib/llvm-18/bin/lld", shutil.which("lld")) if p and Path(p).is_file()), None)
            if real_lld:
                live = subprocess.run(
                    [
                        sys.executable,
                        str(SCRIPTS_DIR / "ld_wrapper.py"),
                        "--real-ld", real_lld,
                        "--apple-usr", str(apple_usr),
                        "--toolchain-dest", str(dest),
                        "--",
                        "--version",
                    ],
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(live.returncode, 0, msg=live.stderr)
                self.assertIn("LLD", live.stdout)


if __name__ == "__main__":
    unittest.main()
