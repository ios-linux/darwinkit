#!/usr/bin/env python3
"""Unit & regression tests for Issue #60 (multi-target KMP Apple cinterop & publishing)."""
import io
import json
import os
from pathlib import Path
import re
import sys
import tarfile
import tempfile
import unittest

REPO_ROOT = Path(__file__).resolve().parent.parent
KLA_ROOT = REPO_ROOT / "integrations/kotlin-linux-apple"
sys.path.insert(0, str(KLA_ROOT / "scripts"))

import native_tool  # noqa: E402
import prepare  # noqa: E402
import sdk  # noqa: E402


def _make_fake_sdk(root: Path, canonical: str, version: str = "27.2", with_subframeworks: bool = True) -> Path:
    root.mkdir(parents=True, exist_ok=True)
    (root / "SDKSettings.json").write_text(
        json.dumps({"CanonicalName": canonical, "Version": version}),
        encoding="utf-8",
    )
    (root / "System/Library/Frameworks").mkdir(parents=True, exist_ok=True)
    if with_subframeworks:
        (root / "System/Library/SubFrameworks").mkdir(parents=True, exist_ok=True)
    return root


def _make_fake_toolchain(root: Path) -> Path:
    (root / "bin").mkdir(parents=True, exist_ok=True)
    (root / "lib/swift/clang/include").mkdir(parents=True, exist_ok=True)
    (root / "lib/swift/clang/include/float.h").write_text("/* float.h */\n", encoding="utf-8")
    (root / "lib/swift/clang/include/stddef.h").write_text("/* stddef.h */\n", encoding="utf-8")
    return root


class TestSdkTargetParsingAndResolution(unittest.TestCase):
    def test_parse_targets_single_multi_all_ios_and_precedence(self) -> None:
        self.assertEqual(sdk.parse_targets(env={"XTOOL_KONAN_TARGET": "ios_arm64"}), ["ios_arm64"])
        self.assertEqual(
            sdk.parse_targets(env={"XTOOL_KONAN_TARGET": "ios_arm64, ios_simulator_arm64 , ios_arm64"}),
            ["ios_arm64", "ios_simulator_arm64"],
        )
        self.assertEqual(
            sdk.parse_targets(env={"XTOOL_KONAN_TARGETS": "ios_arm64,ios_simulator_arm64", "XTOOL_KONAN_TARGET": "ios_x64"}),
            ["ios_arm64", "ios_simulator_arm64"],
        )
        self.assertEqual(
            sdk.parse_targets(env={"XTOOL_KONAN_TARGETS": "all_ios"}),
            ["ios_arm64", "ios_simulator_arm64", "ios_x64"],
        )
        self.assertEqual(
            sdk.parse_targets(env={"XTOOL_KONAN_TARGETS": "  ", "XTOOL_KONAN_TARGET": "ios_x64"}),
            ["ios_x64"],
        )

    def test_parse_targets_rejects_empty_and_unknown(self) -> None:
        with self.assertRaises(ValueError):
            sdk.parse_targets(env={})
        with self.assertRaises(ValueError):
            sdk.parse_targets(env={"XTOOL_KONAN_TARGET": " , "})
        with self.assertRaises(ValueError):
            sdk.parse_targets(env={"XTOOL_KONAN_TARGETS": "ios_arm64,macos_arm64"})

    def test_resolve_sdk_per_platform_and_refuse_mixed_single_sdkroot(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            base = Path(td)
            ios_sdk = _make_fake_sdk(base / "iPhoneOS27.2.sdk", "iphoneos27.2")
            sim_sdk = _make_fake_sdk(base / "iPhoneSimulator27.2.sdk", "iphonesimulator27.2")

            env_multi = {
                "XTOOL_KONAN_TARGETS": "ios_arm64,ios_simulator_arm64",
                "IPHONEOS_SDKROOT": str(ios_sdk),
                "IPHONESIMULATOR_SDKROOT": str(sim_sdk),
            }
            self.assertEqual(
                sdk.resolve_sdk_for_target("ios_arm64", ["ios_arm64", "ios_simulator_arm64"], env=env_multi),
                ios_sdk.resolve(),
            )
            self.assertEqual(
                sdk.resolve_sdk_for_target("ios_simulator_arm64", ["ios_arm64", "ios_simulator_arm64"], env=env_multi),
                sim_sdk.resolve(),
            )
            self.assertEqual(sdk.validate_sdk(ios_sdk, "ios_arm64", env={}), "27.2")
            self.assertEqual(sdk.validate_sdk(sim_sdk, "ios_simulator_arm64", env={}), "27.2")
            with self.assertRaises(ValueError):
                sdk.validate_sdk(sim_sdk, "ios_arm64", env={})
            with self.assertRaises(ValueError):
                sdk.validate_sdk(ios_sdk, "ios_simulator_arm64", env={})

            # Mixed platforms with ONLY SDKROOT must fail loudly for BOTH platforms
            env_mixed_only_sdkroot = {
                "XTOOL_KONAN_TARGETS": "ios_arm64,ios_simulator_arm64",
                "SDKROOT": str(ios_sdk),
            }
            with self.assertRaises(ValueError):
                sdk.resolve_sdk_for_target("ios_arm64", ["ios_arm64", "ios_simulator_arm64"], env=env_mixed_only_sdkroot)
            with self.assertRaises(ValueError):
                sdk.resolve_sdk_for_target("ios_simulator_arm64", ["ios_arm64", "ios_simulator_arm64"], env=env_mixed_only_sdkroot)

            # Single-platform multi-target (ios_simulator_arm64 + ios_x64) CAN share SDKROOT
            env_sim_pair = {
                "XTOOL_KONAN_TARGETS": "ios_simulator_arm64,ios_x64",
                "SDKROOT": str(sim_sdk),
            }
            self.assertEqual(
                sdk.resolve_sdk_for_target("ios_simulator_arm64", ["ios_simulator_arm64", "ios_x64"], env=env_sim_pair),
                sim_sdk.resolve(),
            )
            self.assertEqual(
                sdk.resolve_sdk_for_target("ios_x64", ["ios_simulator_arm64", "ios_x64"], env=env_sim_pair),
                sim_sdk.resolve(),
            )

            # Windows Swift Export: XTOOL_APPLE_SDKROOT overrides Windows SDKROOT
            win_sdk = base / "Windows.sdk"
            win_sdk.mkdir()
            env_win_se = {
                "XTOOL_KONAN_TARGET": "ios_simulator_arm64",
                "SDKROOT": str(win_sdk),
                "XTOOL_APPLE_SDKROOT": str(sim_sdk),
            }
            self.assertEqual(
                sdk.resolve_sdk_for_target("ios_simulator_arm64", ["ios_simulator_arm64"], env=env_win_se),
                sim_sdk.resolve(),
            )

    def test_resolve_sdk_xcode_app_autodiscovery(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            xcode = Path(td) / "Xcode.app"
            # Verify numeric version comparison (18.0 > 9.0, 27.2 > 18.0) rather than lexicographic
            _make_fake_sdk(xcode / "Contents/Developer/Platforms/iPhoneOS.platform/Developer/SDKs/iPhoneOS9.0.sdk", "iphoneos9.0", "9.0")
            _make_fake_sdk(xcode / "Contents/Developer/Platforms/iPhoneOS.platform/Developer/SDKs/iPhoneOS18.0.sdk", "iphoneos18.0", "18.0")
            ios_new = _make_fake_sdk(xcode / "Contents/Developer/Platforms/iPhoneOS.platform/Developer/SDKs/iPhoneOS27.2.sdk", "iphoneos27.2", "27.2")
            sim_unver = _make_fake_sdk(xcode / "Contents/Developer/Platforms/iPhoneSimulator.platform/Developer/SDKs/iPhoneSimulator.sdk", "iphonesimulator27.2", "27.2")
            env = {
                "XTOOL_KONAN_TARGETS": "ios_arm64,ios_simulator_arm64",
                "XCODE_APP": str(xcode),
            }
            self.assertEqual(sdk.resolve_sdk_for_target("ios_arm64", ["ios_arm64", "ios_simulator_arm64"], env=env), ios_new.resolve())
            self.assertEqual(sdk.resolve_sdk_for_target("ios_simulator_arm64", ["ios_arm64", "ios_simulator_arm64"], env=env), sim_unver.resolve())

    def test_resolve_single_target_precedence_and_narrowing(self) -> None:
        # Single-target XTOOL_KONAN_TARGETS wins over a stale leftover XTOOL_KONAN_TARGET
        self.assertEqual(
            sdk.resolve_single_target("clang", env={"XTOOL_KONAN_TARGETS": "ios_arm64", "XTOOL_KONAN_TARGET": "ios_x64"}),
            "ios_arm64",
        )
        # Multi-target XTOOL_KONAN_TARGETS allows trimming/narrowing with XTOOL_KONAN_TARGET inside the set
        self.assertEqual(
            sdk.resolve_single_target(
                "clang",
                env={"XTOOL_KONAN_TARGETS": "ios_arm64,ios_simulator_arm64", "XTOOL_KONAN_TARGET": " ios_arm64 "},
            ),
            "ios_arm64",
        )
        # Narrowing to a target OUTSIDE XTOOL_KONAN_TARGETS must fail loudly
        with self.assertRaises(ValueError):
            sdk.resolve_single_target(
                "cinterop",
                env={"XTOOL_KONAN_TARGETS": "ios_arm64,ios_simulator_arm64", "XTOOL_KONAN_TARGET": "ios_x64"},
            )
        # Whitespace-only XTOOL_KONAN_TARGET with multi-target XTOOL_KONAN_TARGETS must fail loudly
        with self.assertRaises(ValueError):
            sdk.resolve_single_target(
                "cinterop",
                env={"XTOOL_KONAN_TARGETS": "ios_arm64,ios_simulator_arm64", "XTOOL_KONAN_TARGET": "   "},
            )


class TestPrepareAndNativeToolMultiTarget(unittest.TestCase):
    def test_overlay_darwin_targets_from_tar_and_konan_properties(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            base = Path(td)
            tar_path = base / "kotlin-native-prebuilt-macos-aarch64-2.4.20.tar.gz"
            with tarfile.open(tar_path, "w:gz") as tf:
                for rel in (
                    "kn/konan/targets/ios_arm64/included/a.txt",
                    "kn/klib/platform/ios_arm64/Foundation/manifest",
                    "kn/klib/common/stdlib/default/targets/ios_arm64/included/b.txt",
                    "kn/konan/targets/ios_simulator_arm64/included/a.txt",
                    "kn/klib/platform/ios_simulator_arm64/UIKit/manifest",
                    "kn/klib/common/stdlib/default/targets/ios_simulator_arm64/included/b.txt",
                    "kn/konan/targets/macos_arm64/should_not_extract.txt",
                ):
                    data = f"payload:{rel}".encode("utf-8")
                    info = tarfile.TarInfo(name=rel)
                    info.size = len(data)
                    tf.addfile(info, io.BytesIO(data))

            dest_kn = base / "kn"
            dest_kn.mkdir()
            prepare.overlay_darwin_targets_from_tar(tar_path, dest_kn, ["ios_arm64", "ios_simulator_arm64"])
            self.assertTrue((dest_kn / "konan/targets/ios_arm64/included/a.txt").is_file())
            self.assertTrue((dest_kn / "klib/platform/ios_simulator_arm64/UIKit/manifest").is_file())
            self.assertFalse((dest_kn / "konan/targets/macos_arm64/should_not_extract.txt").exists())

            # Backwards-compatible single-target wrapper still works
            dest_single = base / "kn_single"
            dest_single.mkdir()
            prepare.overlay_darwin_target_from_tar(tar_path, dest_single, "ios_arm64")
            self.assertTrue((dest_single / "klib/platform/ios_arm64/Foundation/manifest").is_file())
            self.assertFalse((dest_single / "klib/platform/ios_simulator_arm64/UIKit/manifest").exists())

            # konan.properties writes additionalToolsDir once and per-target blocks for each target
            ios_sdk = base / "iPhoneOS27.2.sdk"
            sim_sdk = base / "iPhoneSimulator27.2.sdk"
            tc = base / "apple-tc"
            for d in (ios_sdk, sim_sdk, tc):
                d.mkdir()
            props = prepare.build_konan_properties_addition(
                host_key="linux_x64",
                apple_tc=tc,
                targets=["ios_arm64", "ios_simulator_arm64"],
                sdk_roots={"ios_arm64": ios_sdk, "ios_simulator_arm64": sim_sdk},
                sdk_versions={"ios_arm64": "27.2", "ios_simulator_arm64": "27.2"},
                ios_min="17.0",
            )
            self.assertEqual(props.count("additionalToolsDir.linux_x64="), 1)
            self.assertIn(f"targetSysRoot.ios_arm64={prepare.prop_path(ios_sdk)}", props)
            self.assertIn(f"targetSysRoot.ios_simulator_arm64={prepare.prop_path(sim_sdk)}", props)
            self.assertIn("targetToolchain.linux_x64-ios_arm64=", props)
            self.assertIn("targetToolchain.linux_x64-ios_simulator_arm64=", props)
            self.assertNotIn("\\", props)

    def test_native_tool_multi_target_gradle_and_single_target_clang(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            base = Path(td)
            ios_sdk = _make_fake_sdk(base / "iPhoneOS27.2.sdk", "iphoneos27.2")
            sim_sdk = _make_fake_sdk(base / "iPhoneSimulator27.2.sdk", "iphonesimulator27.2")
            tc = _make_fake_toolchain(base / "apple-tc")
            llvm = base / "llvm"
            (llvm / "bin").mkdir(parents=True)
            work = base / "work"
            work.mkdir()

            base_env = {
                "XTOOL_KONAN_TARGETS": "ios_arm64,ios_simulator_arm64",
                "IPHONEOS_SDKROOT": str(ios_sdk),
                "IPHONESIMULATOR_SDKROOT": str(sim_sdk),
                "APPLE_TOOLCHAIN": str(tc),
                "LLVM_HOME": str(llvm),
                "XTOOL_WORK": str(work),
                "KOTLIN_VERSION": "2.4.21",
                "PATH": os.environ.get("PATH", ""),
            }

            # gradle accepts multi-target with NO SDKROOT set and respects is_win PATH separator
            cmd, out_env = native_tool.build_command(
                ["native_tool.py", "gradle", "./gradlew", "stageVerificationPublications"],
                env=base_env,
                is_win=False,
            )
            self.assertEqual(cmd[0], "./gradlew")
            self.assertIn("stageVerificationPublications", cmd)
            self.assertIn("CLANG_RESOURCE_DIR", out_env)
            self.assertTrue(out_env["PATH"].startswith(f"{tc.resolve() / 'bin'}:"))

            _, out_env_win = native_tool.build_command(
                ["native_tool.py", "gradle", "gradlew.bat", "stageVerificationPublications"],
                env=base_env,
                is_win=True,
            )
            self.assertTrue(out_env_win["PATH"].startswith(f"{tc.resolve() / 'bin'};"))

            # clang/cinterop rejects ambiguous multi-target when XTOOL_KONAN_TARGET is not narrowed
            with self.assertRaises(ValueError):
                native_tool.build_command(["native_tool.py", "clang", "-c", "foo.m"], env=base_env, is_win=False)

            # clang succeeds when XTOOL_KONAN_TARGET narrows to a single target even if XTOOL_KONAN_TARGETS is multi
            narrow_env = dict(base_env, XTOOL_KONAN_TARGET="ios_arm64")
            cmd_c, _ = native_tool.build_command(["native_tool.py", "clang", "-c", "foo.m"], env=narrow_env, is_win=False)
            self.assertIn("arm64-apple-ios17.0", cmd_c)
            self.assertIn(str(ios_sdk.resolve()), cmd_c)

            narrow_sim = dict(base_env, XTOOL_KONAN_TARGET="ios_simulator_arm64")
            cmd_s, _ = native_tool.build_command(["native_tool.py", "cinterop", "-def", "a.def"], env=narrow_sim, is_win=False)
            self.assertIn("ios_simulator_arm64", cmd_s)
            self.assertIn(str(sim_sdk.resolve()), cmd_s)

    def test_native_tool_gradle_validates_kotlin_version(self) -> None:
        import subprocess

        with tempfile.TemporaryDirectory() as td:
            base = Path(td)
            sim_sdk = _make_fake_sdk(base / "iPhoneSimulator27.2.sdk", "iphonesimulator27.2")
            tc = _make_fake_toolchain(base / "apple-tc")
            llvm = base / "llvm"
            (llvm / "bin").mkdir(parents=True)
            work = base / "work"
            work.mkdir()

            base_env = {
                "XTOOL_KONAN_TARGETS": "ios_simulator_arm64",
                "IPHONESIMULATOR_SDKROOT": str(sim_sdk),
                "APPLE_TOOLCHAIN": str(tc),
                "LLVM_HOME": str(llvm),
                "XTOOL_WORK": str(work),
                "PATH": os.environ.get("PATH", ""),
            }

            # Missing, blank, or malformed KOTLIN_VERSION must fail clearly for gradle
            for bad in (None, "", "   ", "not-a-version", "2.4"):
                env = dict(base_env)
                if bad is not None:
                    env["KOTLIN_VERSION"] = bad
                with self.assertRaises(ValueError) as ctx:
                    native_tool.build_command(["native_tool.py", "gradle", "./gradlew", "help"], env=env, is_win=False)
                self.assertIn("KOTLIN_VERSION", str(ctx.exception))

            # Valid semver (including 2.2.21 and pre-release) succeeds
            for good in ("2.2.21", "2.4.21", "2.5.0-Beta2"):
                cmd, _ = native_tool.build_command(
                    ["native_tool.py", "gradle", "./gradlew", "help"],
                    env=dict(base_env, KOTLIN_VERSION=good),
                    is_win=False,
                )
                self.assertEqual(cmd[0], "./gradlew")

            # Non-gradle subcommands do not require KOTLIN_VERSION
            cmd_c, _ = native_tool.build_command(["native_tool.py", "clang", "-c", "a.m"], env=base_env, is_win=False)
            self.assertIn("-resource-dir", cmd_c)

            # Verify bash native-tool wrapper directly on POSIX hosts (without requiring GITHUB_ACTIONS=true,
            # and with spaces in XTOOL_WORK / APPLE_TOOLCHAIN paths)
            if os.name == "posix":
                spaced_root = base / "space dir"
                spaced_tc = _make_fake_toolchain(spaced_root / "apple tc")
                spaced_work = spaced_root / "work dir"
                spaced_work.mkdir(parents=True)
                wrapper = spaced_root / "fake gradlew"
                wrapper.write_text("#!/usr/bin/env bash\necho OK_GRADLE:$*\n", encoding="utf-8")
                wrapper.chmod(0o755)
                nt_sh = str(KLA_ROOT / "scripts/native-tool")
                spaced_env = {
                    "XTOOL_KONAN_TARGETS": "ios_simulator_arm64",
                    "IPHONESIMULATOR_SDKROOT": str(sim_sdk),
                    "APPLE_TOOLCHAIN": str(spaced_tc),
                    "XTOOL_WORK": str(spaced_work),
                    "PATH": os.environ.get("PATH", ""),
                }
                for bad in (None, "", "   ", "not-a-version"):
                    env = dict(spaced_env)
                    if bad is not None:
                        env["KOTLIN_VERSION"] = bad
                    res = subprocess.run([nt_sh, "gradle", str(wrapper), "help"], env=env, capture_output=True, text=True)
                    self.assertNotEqual(res.returncode, 0, f"expected failure for KOTLIN_VERSION={bad!r}")
                    self.assertIn("KOTLIN_VERSION", res.stderr)

                ok_res = subprocess.run(
                    [nt_sh, "gradle", str(wrapper), "help"],
                    env=dict(spaced_env, KOTLIN_VERSION="2.2.21"),
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(ok_res.returncode, 0, ok_res.stderr)
                self.assertIn("OK_GRADLE:", ok_res.stdout)

    def test_win_bat_cmdline_formatting_env_hygiene_and_sdk_validation(self) -> None:
        import qualify as qualify_mod  # noqa: E402

        # Windows cmd.exe /d /s /c "..." quoting with spaces in both cmd[0] and trailing -P arg + forward slashes + quotes
        cmdline = native_tool.format_win_bat_cmdline([
            r"C:\Users\Darwin User\proj\gradlew.bat",
            "-I",
            r"C:\Users\Darwin User\repos.init.gradle",
            '-Pmsg=hello "world"',
            "-Pkotlin.native.binary.enableDebugTransparentStepping=false",
        ])
        self.assertTrue(cmdline.startswith('cmd.exe /d /s /c "'))
        self.assertTrue(cmdline.endswith('"'))
        self.assertIn(r'"C:\Users\Darwin User\proj\gradlew.bat"', cmdline)
        self.assertIn('"-Pkotlin.native.binary.enableDebugTransparentStepping=false"', cmdline)
        self.assertIn(r'"-Pmsg=hello \"world\""', cmdline)

        rel_cmdline = native_tool.format_win_bat_cmdline(["./gradlew.bat", "help"])
        self.assertIn("gradlew.bat", rel_cmdline)
        self.assertNotIn("./gradlew.bat", rel_cmdline)

        # qualify.py JAVA_OPTS quotes spaced nativeHome paths
        self.assertEqual(
            qualify_mod._format_java_opt_native_home(Path("/tmp/my work/kn")),
            '"-Dkotlin.internal.native.test.nativeHome=/tmp/my work/kn"',
        )
        self.assertEqual(
            qualify_mod._format_java_opt_native_home(Path("/tmp/work/kn")),
            "-Dkotlin.internal.native.test.nativeHome=/tmp/work/kn",
        )

        # native_tool.py gradle does NOT require LLVM_HOME, defaults blank IOS_MIN, and rejects blank APPLE_TOOLCHAIN/XTOOL_WORK
        with tempfile.TemporaryDirectory() as td:
            base = Path(td)
            sim_sdk = _make_fake_sdk(base / "iPhoneSimulator27.2.sdk", "iphonesimulator27.2")
            tc = _make_fake_toolchain(base / "apple-tc")
            work = base / "work"
            work.mkdir()
            no_llvm_env = {
                "XTOOL_KONAN_TARGETS": "ios_simulator_arm64",
                "IPHONESIMULATOR_SDKROOT": str(sim_sdk),
                "APPLE_TOOLCHAIN": str(tc),
                "XTOOL_WORK": str(work),
                "KOTLIN_VERSION": "2.4.21",
                "IOS_MIN": "   ",
                "PATH": os.environ.get("PATH", ""),
            }
            cmd, _ = native_tool.build_command(["native_tool.py", "gradle", "./gradlew", "help"], env=no_llvm_env, is_win=False)
            self.assertEqual(cmd[0], "./gradlew")

            cmd_ci, _ = native_tool.build_command(["native_tool.py", "cinterop", "-def", "a.def"], env=no_llvm_env, is_win=False)
            self.assertIn("arm64-apple-ios17.0-simulator", cmd_ci)

            with self.assertRaises(ValueError) as ctx_llvm:
                native_tool.build_command(["native_tool.py", "clang", "-c", "a.m"], env=no_llvm_env, is_win=False)
            self.assertIn("LLVM_HOME", str(ctx_llvm.exception))

            for blank_key in ("APPLE_TOOLCHAIN", "XTOOL_WORK"):
                bad_env = dict(no_llvm_env, **{blank_key: "  "})
                with self.assertRaises(ValueError) as ctx:
                    native_tool.build_command(["native_tool.py", "gradle", "./gradlew", "help"], env=bad_env, is_win=False)
                self.assertIn(blank_key, str(ctx.exception))

            # sdk.validate_sdk rejects malformed JSON cleanly with ValueError and trims whitespace EXPECTED_SDK_VERSION
            self.assertEqual(sdk.validate_sdk(sim_sdk, "ios_simulator_arm64", env={"EXPECTED_SDK_VERSION": "   "}), "27.2")
            bad_sdk = base / "Broken.sdk"
            bad_sdk.mkdir()
            (bad_sdk / "SDKSettings.json").write_text("{not valid json", encoding="utf-8")
            with self.assertRaises(ValueError):
                sdk.validate_sdk(bad_sdk, "ios_simulator_arm64", env={})
            (bad_sdk / "SDKSettings.json").write_text('{"Version": "27.2"}', encoding="utf-8")
            with self.assertRaises(ValueError):
                sdk.validate_sdk(bad_sdk, "ios_simulator_arm64", env={})

    def test_maven_cache_atomic_download_and_prepare_hardening(self) -> None:
        import hashlib
        import subprocess
        from unittest import mock

        sys.path.insert(0, str(KLA_ROOT / "patch-compiler"))
        import compile as compile_mod  # noqa: E402

        with tempfile.TemporaryDirectory() as td:
            base = Path(td)
            cache = base / "maven-cache"
            dest = base / "out" / "sample.jar"
            payload = b"PK\x03\x04dummy-jar-bytes"
            good_sha = hashlib.sha256(payload).hexdigest()

            class _FakeResp:
                def __init__(self, data: bytes):
                    self._bio = io.BytesIO(data)
                def read(self, n: int = -1) -> bytes:
                    return self._bio.read(n)
                def __enter__(self):
                    return self
                def __exit__(self, *args):
                    return False

            # 1. Cold fetch populates cache atomically
            calls = []
            def _fake_urlopen(req, timeout=60):
                calls.append(req.full_url)
                return _FakeResp(payload)

            with mock.patch.object(compile_mod.urllib.request, "urlopen", side_effect=_fake_urlopen):
                compile_mod.fetch_maven("org/example/sample/1.0/sample.jar", dest, expected_sha256=good_sha, cache_dir=cache)
            self.assertEqual(len(calls), 1)
            self.assertEqual(dest.read_bytes(), payload)
            self.assertTrue((cache / "org/example/sample/1.0/sample.jar").is_file())

            # 2. Second fetch to a different dest hits cache with ZERO HTTP calls
            dest2 = base / "out2" / "sample.jar"
            with mock.patch.object(compile_mod.urllib.request, "urlopen", side_effect=AssertionError("should not fetch")):
                compile_mod.fetch_maven("org/example/sample/1.0/sample.jar", dest2, expected_sha256=good_sha, cache_dir=cache)
            self.assertEqual(dest2.read_bytes(), payload)

            # 3. Corrupt cache entry is evicted and re-fetched; SHA mismatch leaves no partial file
            (cache / "org/example/sample/1.0/sample.jar").write_bytes(b"corrupt")
            dest3 = base / "out3" / "sample.jar"
            with mock.patch.object(compile_mod.urllib.request, "urlopen", side_effect=_fake_urlopen):
                compile_mod.fetch_maven("org/example/sample/1.0/sample.jar", dest3, expected_sha256=good_sha, cache_dir=cache)
            self.assertEqual(len(calls), 2)
            self.assertEqual(dest3.read_bytes(), payload)

            dest_bad = base / "out_bad" / "sample.jar"
            with mock.patch.object(compile_mod.urllib.request, "urlopen", side_effect=_fake_urlopen):
                with self.assertRaises(ValueError):
                    compile_mod.fetch_maven("org/example/sample/1.0/sample.jar", dest_bad, expected_sha256="0" * 64, cache_dir=cache)
            self.assertFalse(dest_bad.exists())
            self.assertEqual(list(dest_bad.parent.glob("*.part")), [])

            # 4. prepare.py fails fast when patched-utils.jar is missing (no archive download)
            sim_sdk = _make_fake_sdk(base / "iPhoneSimulator27.2.sdk", "iphonesimulator27.2")
            tc = _make_fake_toolchain(base / "apple-tc")
            work = base / "work-missing-jar"
            prep_env = {
                k: v for k, v in os.environ.items()
                if not k.startswith(("XTOOL_", "IPHONE", "SDKROOT", "LLVM_HOME", "APPLE_TOOLCHAIN", "KOTLIN_", "IOS_MIN"))
            }
            prep_env.update({
                "XTOOL_WORK": str(work),
                "KOTLIN_VERSION": "2.4.21",
                "XTOOL_KONAN_TARGET": "ios_simulator_arm64",
                "SDKROOT": str(sim_sdk),
                "APPLE_TOOLCHAIN": str(tc),
            })
            fail_res = subprocess.run(
                [sys.executable, str(KLA_ROOT / "scripts/prepare.py")],
                env=prep_env,
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(fail_res.returncode, 0)
            self.assertIn("patched-utils.jar", fail_res.stderr)

            # 5. extract_host_archive cleans up PID-scoped temp dir on corrupt archive
            corrupt_tar = base / "corrupt.tar.gz"
            corrupt_tar.write_bytes(b"not a gzip stream")
            with self.assertRaises(Exception):
                prepare.extract_host_archive(corrupt_tar, base / "kn-corrupt")
            self.assertEqual(list(base.glob("_host_extract.*")), [])

            # 6. overlay_darwin_targets_from_tar copies symlink target when os.symlink raises OSError (Windows fallback)
            sym_tar = base / "darwin-sym.tar.gz"
            with tarfile.open(sym_tar, "w:gz") as tf:
                # Place symlink BEFORE target file to verify deferred materialization too!
                s_info = tarfile.TarInfo(name="kn/konan/targets/ios_arm64/included/link.txt")
                s_info.type = tarfile.SYMTYPE
                s_info.linkname = "real.txt"
                tf.addfile(s_info)
                f_data = b"hello-from-target"
                f_info = tarfile.TarInfo(name="kn/konan/targets/ios_arm64/included/real.txt")
                f_info.size = len(f_data)
                tf.addfile(f_info, io.BytesIO(f_data))
            dest_sym = base / "kn-sym"
            dest_sym.mkdir()
            with mock.patch.object(os, "symlink", side_effect=OSError("WinError 1314")):
                prepare.overlay_darwin_targets_from_tar(sym_tar, dest_sym, ["ios_arm64"])
            self.assertEqual((dest_sym / "konan/targets/ios_arm64/included/link.txt").read_bytes(), b"hello-from-target")


class TestKotlinPatchHunkCounts(unittest.TestCase):
    def test_all_patch_hunk_headers_match_actual_line_counts(self) -> None:
        hunk_re = re.compile(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@")
        patches = sorted(KLA_ROOT.glob("*.patch"))
        self.assertGreaterEqual(len(patches), 6)
        for patch_path in patches:
            lines = patch_path.read_text(encoding="utf-8").splitlines()
            i = 0
            hunks = 0
            file_delta = 0
            while i < len(lines):
                if lines[i].startswith("--- "):
                    file_delta = 0
                    i += 1
                    continue
                m = hunk_re.match(lines[i])
                if not m:
                    i += 1
                    continue
                hunks += 1
                old_start = int(m.group(1))
                exp_old = int(m.group(2)) if m.group(2) is not None else 1
                new_start = int(m.group(3))
                exp_new = int(m.group(4)) if m.group(4) is not None else 1
                self.assertEqual(
                    new_start,
                    old_start + file_delta,
                    f"{patch_path.name} hunk #{hunks} cumulative +new_start offset mismatch",
                )
                got_old = 0
                got_new = 0
                i += 1
                while i < len(lines) and not lines[i].startswith(("@@ ", "--- ", "+++ ")):
                    ln = lines[i]
                    if ln.startswith("-"):
                        got_old += 1
                    elif ln.startswith("+"):
                        got_new += 1
                    elif ln.startswith(" ") or ln == "":
                        got_old += 1
                        got_new += 1
                    i += 1
                self.assertEqual(
                    (got_old, got_new),
                    (exp_old, exp_new),
                    f"{patch_path.name} hunk #{hunks} count mismatch",
                )
                file_delta += got_new - got_old
            self.assertGreater(hunks, 0, f"{patch_path.name} contained no hunks")

    def test_supported_kotlin_versions_have_complete_pins_and_manifests(self) -> None:
        import build_fast  # type: ignore[import-not-found]

        self.assertIn("2.2.21", build_fast.COMMITS)
        build_fast_sh = (KLA_ROOT / "scripts/build-fast.sh").read_text(encoding="utf-8")
        build_patch_sh = (KLA_ROOT / "scripts/build-patch.sh").read_text(encoding="utf-8")
        release_maven = (KLA_ROOT / "release-maven.sha256").read_text(encoding="utf-8")
        compiler_deps = (KLA_ROOT / "patch-compiler/dependencies.sha256").read_text(encoding="utf-8")
        sha_line_re = re.compile(r"^[0-9a-f]{64}  https://github\.com/JetBrains/kotlin/releases/download/v")

        for ver, (commit, file_hashes) in build_fast.COMMITS.items():
            self.assertRegex(commit, r"^[0-9a-f]{40}$")
            self.assertEqual(set(file_hashes), {"ClangArgs.kt", "Apple.kt", "HostManager.kt"})
            self.assertTrue((KLA_ROOT / f"kotlin-{ver}.patch").is_file(), f"missing kotlin-{ver}.patch")
            self.assertIn(f"{ver}) commit={commit} ;;", build_fast_sh)
            self.assertIn(f"{ver}) rev={commit} ;;", build_patch_sh)
            for h in file_hashes.values():
                self.assertIn(h, build_fast_sh)
            for suffix in ("", "-windows"):
                mf = KLA_ROOT / "public-tool-inputs" / f"kotlin-{ver}{suffix}.sha256"
                self.assertTrue(mf.is_file(), f"missing {mf}")
                lines = [ln for ln in mf.read_text(encoding="utf-8").splitlines() if ln.strip()]
                self.assertEqual(len(lines), 2, f"{mf.name} should pin host + macos-aarch64 archives")
                for ln in lines:
                    self.assertRegex(ln, sha_line_re)
            for comp in ("kotlin-compiler-embeddable", "kotlin-native-utils"):
                for ext in ("jar", "pom"):
                    self.assertIn(f"  {comp}-{ver}.{ext}", release_maven)
            for dep in (
                "kotlin-build-tools-api",
                "kotlin-stdlib",
                "kotlin-script-runtime",
                "kotlin-daemon-embeddable",
                "kotlin-util-io",
                "kotlin-util-klib",
            ):
                self.assertIn(f"  {dep}-{ver}.jar", compiler_deps)


if __name__ == "__main__":
    unittest.main()
