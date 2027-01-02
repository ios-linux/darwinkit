"""Unit tests for staged KMP static klib caches (E12, #134)."""
from __future__ import annotations

import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

KMP_ROOT = Path(__file__).resolve().parent.parent
SCRIPTS_DIR = KMP_ROOT / "scripts"
sys.path.insert(0, str(SCRIPTS_DIR))

import native_tool  # noqa: E402
import prepare  # noqa: E402
import sdk as sdk_mod  # noqa: E402


def _make_fake_kn(root: Path, *, kotlin_version: str = "2.4.21", is_win: bool = False) -> Path:
    kn = root / "kn"
    (kn / "bin").mkdir(parents=True, exist_ok=True)
    (kn / "konan").mkdir(parents=True, exist_ok=True)
    (kn / "klib" / "common" / "stdlib" / "default").mkdir(parents=True, exist_ok=True)
    (kn / "klib" / "platform" / "ios_simulator_arm64" / "Foundation").mkdir(parents=True, exist_ok=True)
    (kn / "konan" / "konan.properties").write_text(
        f"compilerVersion={kotlin_version}\n", encoding="utf-8"
    )
    (kn / "klib" / "common" / "stdlib" / "default" / "manifest").write_text(
        f"unique_name=stdlib\ncompiler_version={kotlin_version}\n", encoding="utf-8"
    )
    konanc = kn / "bin" / ("konanc.bat" if is_win else "konanc")
    konanc.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    return kn


def _make_fake_sdk(root: Path, *, platform: str, version: str = "26.5") -> Path:
    sdk_dir = root / f"{platform}{version}.sdk"
    sdk_dir.mkdir(parents=True, exist_ok=True)
    (sdk_dir / "SDKSettings.json").write_text(
        json.dumps({"Version": version, "CanonicalName": f"{platform.lower()}{version}"}),
        encoding="utf-8",
    )
    return sdk_dir


def _make_fake_apple_tc(root: Path) -> Path:
    tc = root / "apple-tc"
    (tc / "bin").mkdir(parents=True, exist_ok=True)
    (tc / "lib" / "swift" / "clang" / "include").mkdir(parents=True, exist_ok=True)
    (tc / "lib" / "swift" / "clang" / "include" / "float.h").write_text("/* fake */\n", encoding="utf-8")
    return tc


def _fake_konanc_runner(
    recorded_cmds: list[list[str]],
    *,
    recorded_envs: list[dict[str, str]] | None = None,
    fail: bool = False,
    write_artifact: bool = True,
):
    def _runner(cmd: list[str], env=None, check: bool = False):  # noqa: ARG001
        recorded_cmds.append(list(cmd))
        if recorded_envs is not None:
            recorded_envs.append(dict(env or {}))
        if fail:
            return subprocess.CompletedProcess(cmd, returncode=1)
        cache_dir = None
        for arg in cmd:
            if arg.startswith("-Xcache-directory="):
                cache_dir = Path(arg.split("=", 1)[1])
        if write_artifact and cache_dir is not None:
            stdlib_out = cache_dir / "stdlib-cache" / "bin"
            stdlib_out.mkdir(parents=True, exist_ok=True)
            (stdlib_out / "libstdlib-cache.a").write_bytes(b"!<arch>\nfake-static-cache")
        return subprocess.CompletedProcess(cmd, returncode=0)

    return _runner


class StagedKmpStaticCacheTests(unittest.TestCase):
    def test_disabled_by_default_and_fail_open_when_unstaged(self) -> None:
        with tempfile.TemporaryDirectory(prefix="dk-kmp-cache-") as td:
            root = Path(td)
            kn = _make_fake_kn(root, kotlin_version="2.4.21")

            # Disabled env -> cacheKind=none
            kind, _ = sdk_mod.resolve_cache_kind(
                kn, ["ios_simulator_arm64"], "2.4.21", env={}, host_key="linux_x64"
            )
            self.assertEqual(kind, "none")

            # Enabled env WITHOUT staged caches -> MUST fail open to cacheKind=none (never break Linux/Windows!)
            kind_missing, reason = sdk_mod.resolve_cache_kind(
                kn,
                ["ios_simulator_arm64"],
                "2.4.21",
                env={"DARWINKIT_KMP_STATIC_CACHE": "1"},
                host_key="linux_x64",
            )
            self.assertEqual(kind_missing, "none")
            self.assertIn("missing staged cache directory", reason)

    def test_build_stage_verify_and_idempotency_linux_and_windows(self) -> None:
        for host_key, is_win in (("linux_x64", False), ("mingw_x64", True)):
            with self.subTest(host_key=host_key):
                with tempfile.TemporaryDirectory(prefix=f"dk-kmp-{host_key}-") as td:
                    root = Path(td)
                    kn = _make_fake_kn(root, kotlin_version="2.4.21", is_win=is_win)
                    tc = _make_fake_apple_tc(root)
                    recorded: list[list[str]] = []
                    recorded_envs: list[dict[str, str]] = []
                    caller_konan_data = str(root / "external-konan-data")

                    staged = prepare.stage_static_klib_caches(
                        kn,
                        ["ios_simulator_arm64", "ios_arm64"],
                        kotlin_version="2.4.21",
                        host_key=host_key,
                        apple_tc=tc,
                        env={
                            "DARWINKIT_KMP_STATIC_CACHE": "1",
                            "DARWINKIT_KMP_STATIC_CACHE_PLATFORM_LIBS": "Foundation",
                            "KONAN_DATA_DIR": caller_konan_data,
                        },
                        runner=_fake_konanc_runner(recorded, recorded_envs=recorded_envs),
                    )
                    self.assertEqual(sorted(staged.keys()), ["ios_arm64", "ios_simulator_arm64"])
                    # ios_simulator_arm64 caches stdlib + Foundation (2 calls); ios_arm64 caches stdlib (1 call).
                    self.assertEqual(len(recorded), 3)
                    expected_exe = "konanc.bat" if is_win else "konanc"
                    for cmd in recorded:
                        self.assertTrue(cmd[0].endswith(expected_exe), cmd)
                        self.assertIn("-target", cmd)
                        self.assertIn("-p", cmd)
                        p_idx = cmd.index("-p")
                        self.assertEqual(cmd[p_idx + 1], "static_cache")
                        add_caches = [a for a in cmd if a.startswith("-Xadd-cache=")]
                        self.assertEqual(len(add_caches), 1, f"expected single -Xadd-cache per konanc call: {cmd}")
                        self.assertFalse(any(a.startswith("-Xmake-cache=") for a in cmd), cmd)
                        self.assertTrue(any(a.startswith("-Xcache-directory=") for a in cmd), cmd)
                    # Caller's KONAN_DATA_DIR MUST be preserved, never clobbered to kn_root!
                    for cenv in recorded_envs:
                        self.assertEqual(cenv.get("KONAN_DATA_DIR"), caller_konan_data)
                    # Windows .bat quoting keeps `=` inside `-Xadd-cache=...` and `-Xcache-directory=...` quoted.
                    if is_win:
                        bat_cmdline = native_tool.format_win_bat_cmdline(recorded[0])
                        self.assertIn('"-Xadd-cache=', bat_cmdline)
                        self.assertIn('"-Xcache-directory=', bat_cmdline)

                    # Verification passes for matching version + host.
                    ok, _ = sdk_mod.verify_all_staged_static_caches(
                        kn, ["ios_simulator_arm64", "ios_arm64"], "2.4.21", host_key=host_key
                    )
                    self.assertTrue(ok)

                    # Idempotent second call does NOT re-invoke konanc.
                    recorded.clear()
                    prepare.stage_static_klib_caches(
                        kn,
                        ["ios_simulator_arm64", "ios_arm64"],
                        kotlin_version="2.4.21",
                        host_key=host_key,
                        apple_tc=tc,
                        env={"DARWINKIT_KMP_STATIC_CACHE": "1"},
                        runner=_fake_konanc_runner(recorded),
                    )
                    self.assertEqual(recorded, [])

    def test_version_host_empty_and_partial_mismatch_reject_static_cache(self) -> None:
        with tempfile.TemporaryDirectory(prefix="dk-kmp-mismatch-") as td:
            root = Path(td)
            kn = _make_fake_kn(root, kotlin_version="2.4.21")
            recorded: list[list[str]] = []

            # Stage ONLY ios_simulator_arm64 for 2.4.21 on linux_x64
            prepare.build_static_klib_cache(
                kn,
                "ios_simulator_arm64",
                "2.4.21",
                "linux_x64",
                runner=_fake_konanc_runner(recorded),
            )

            # Matching single target -> static
            kind_ok, _ = sdk_mod.resolve_cache_kind(
                kn,
                ["ios_simulator_arm64"],
                "2.4.21",
                env={"DARWINKIT_KMP_STATIC_CACHE": "1"},
                host_key="linux_x64",
            )
            self.assertEqual(kind_ok, "static")

            # Mismatched Kotlin version -> rejected -> cacheKind=none
            kind_ver, reason_ver = sdk_mod.resolve_cache_kind(
                kn,
                ["ios_simulator_arm64"],
                "2.5.0",
                env={"DARWINKIT_KMP_STATIC_CACHE": "1"},
                host_key="linux_x64",
            )
            self.assertEqual(kind_ver, "none")
            self.assertIn("kotlin_version mismatch", reason_ver)

            # Mismatched host_key -> rejected -> cacheKind=none
            kind_host, reason_host = sdk_mod.resolve_cache_kind(
                kn,
                ["ios_simulator_arm64"],
                "2.4.21",
                env={"DARWINKIT_KMP_STATIC_CACHE": "1"},
                host_key="mingw_x64",
            )
            self.assertEqual(kind_host, "none")
            self.assertIn("host mismatch", reason_host)

            # Multi-target request where ios_arm64 is missing -> rejected -> cacheKind=none
            kind_partial, _ = sdk_mod.resolve_cache_kind(
                kn,
                ["ios_simulator_arm64", "ios_arm64"],
                "2.4.21",
                env={"DARWINKIT_KMP_STATIC_CACHE": "1"},
                host_key="linux_x64",
            )
            self.assertEqual(kind_partial, "none")

            # Empty cache dir (delete .a artifact) -> rejected
            artifact = sdk_mod.static_cache_dir(kn, "ios_simulator_arm64") / "stdlib-cache" / "bin" / "libstdlib-cache.a"
            artifact.unlink()
            kind_empty, reason_empty = sdk_mod.resolve_cache_kind(
                kn,
                ["ios_simulator_arm64"],
                "2.4.21",
                env={"DARWINKIT_KMP_STATIC_CACHE": "1"},
                host_key="linux_x64",
            )
            self.assertEqual(kind_empty, "none")
            self.assertIn("no compiled artifacts", reason_empty)

    def test_failed_konanc_cleans_up_staging_dir_without_leaving_corrupt_cache(self) -> None:
        with tempfile.TemporaryDirectory(prefix="dk-kmp-fail-") as td:
            root = Path(td)
            kn = _make_fake_kn(root, kotlin_version="2.4.21")
            recorded: list[list[str]] = []

            with self.assertRaises(RuntimeError):
                prepare.build_static_klib_cache(
                    kn,
                    "ios_simulator_arm64",
                    "2.4.21",
                    "linux_x64",
                    runner=_fake_konanc_runner(recorded, fail=True),
                )
            cache_parent = kn / "klib" / "cache"
            self.assertFalse(sdk_mod.static_cache_dir(kn, "ios_simulator_arm64").exists())
            leftovers = list(cache_parent.glob("*.staging.*"))
            self.assertEqual(leftovers, [])

    def test_native_tool_gradle_emits_static_only_when_verified(self) -> None:
        with tempfile.TemporaryDirectory(prefix="dk-kmp-native-tool-") as td:
            root = Path(td)
            kn = _make_fake_kn(root, kotlin_version="2.4.21")
            tc = _make_fake_apple_tc(root)
            sim_sdk = _make_fake_sdk(root, platform="iPhoneSimulator", version="26.5")
            base_env = {
                "APPLE_TOOLCHAIN": str(tc),
                "XTOOL_WORK": str(root),
                "KOTLIN_VERSION": "2.4.21",
                "XTOOL_KONAN_TARGETS": "ios_simulator_arm64",
                "IPHONESIMULATOR_SDKROOT": str(sim_sdk),
                "DARWINKIT_KMP_STATIC_CACHE": "1",
            }

            # Before staging -> native_tool emits cacheKind=none
            cmd_before, _ = native_tool.build_command(
                ["native_tool.py", "gradle", "./gradlew", "linkDebugFrameworkIosSimulatorArm64"],
                env=base_env,
                is_win=False,
            )
            self.assertIn("-Pkotlin.native.cacheKind=none", cmd_before)
            self.assertNotIn("-Pkotlin.native.cacheKind=static", cmd_before)

            # After staging -> native_tool emits cacheKind=static
            recorded: list[list[str]] = []
            prepare.build_static_klib_cache(
                kn,
                "ios_simulator_arm64",
                "2.4.21",
                "linux_x64",
                apple_tc=tc,
                runner=_fake_konanc_runner(recorded),
            )
            cmd_after, _ = native_tool.build_command(
                ["native_tool.py", "gradle", "./gradlew", "linkDebugFrameworkIosSimulatorArm64"],
                env=base_env,
                is_win=False,
            )
            self.assertIn("-Pkotlin.native.cacheKind=static", cmd_after)
            self.assertNotIn("-Pkotlin.native.cacheKind=none", cmd_after)

            # konan.properties helper preserves host_key alongside staged Apple targets
            props = prepare.build_konan_properties_addition(
                host_key="linux_x64",
                apple_tc=tc,
                targets=["ios_simulator_arm64"],
                sdk_roots={"ios_simulator_arm64": sim_sdk},
                sdk_versions={"ios_simulator_arm64": "26.5"},
                ios_min="17.0",
                static_cache_targets=["ios_simulator_arm64"],
            )
            self.assertIn("cacheableTargets.linux_x64=linux_x64 ios_simulator_arm64", props)

    def test_merge_cacheable_targets_preserves_existing_host_targets(self) -> None:
        initial = (
            "compilerVersion=2.4.21\n"
            "cacheableTargets.linux_x64 = linux_x64\n"
            "cacheableTargets.mingw_x64 = mingw_x64\n"
        )
        merged_linux = prepare.merge_cacheable_targets_property(
            initial, "linux_x64", ["ios_simulator_arm64", "ios_arm64"]
        )
        self.assertIn(
            "cacheableTargets.linux_x64 = linux_x64 ios_simulator_arm64 ios_arm64\n",
            merged_linux,
        )
        # Re-merging is idempotent and does not duplicate targets.
        merged_again = prepare.merge_cacheable_targets_property(
            merged_linux, "linux_x64", ["ios_simulator_arm64"]
        )
        self.assertEqual(merged_again, merged_linux)
        self.assertIn("cacheableTargets.mingw_x64 = mingw_x64\n", merged_linux)

        merged_win = prepare.merge_cacheable_targets_property(
            "compilerVersion=2.4.21\n", "mingw_x64", ["ios_simulator_arm64"]
        )
        self.assertIn("cacheableTargets.mingw_x64=mingw_x64 ios_simulator_arm64\n", merged_win)


if __name__ == "__main__":
    unittest.main()
