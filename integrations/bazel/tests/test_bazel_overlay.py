"""Static validation tests for DarwinKit Bazel rules_apple Bzlmod overlay templates."""
from __future__ import annotations

import ast
from pathlib import Path
import unittest

BAZEL_DIR = Path(__file__).resolve().parent.parent


class BazelOverlayTests(unittest.TestCase):
    def test_required_overlay_files_exist_and_parse_as_valid_starlark_subset(self) -> None:
        expected = [
            "README.md",
            "BUILD.bazel",
            "MODULE.bazel.template",
            ".bazelrc.darwinkit",
            "xcode_config.bzl",
            "darwinkit_toolchains.bzl",
        ]
        for fname in expected:
            path = BAZEL_DIR / fname
            self.assertTrue(path.is_file(), f"missing overlay file: {path}")

        # Starlark is syntactically a subset of Python 3 AST for these templates.
        for starlark in ("BUILD.bazel", "MODULE.bazel.template", "xcode_config.bzl", "darwinkit_toolchains.bzl"):
            src = (BAZEL_DIR / starlark).read_text(encoding="utf-8")
            ast.parse(src, filename=starlark)

    def test_bazelrc_wires_darwinkit_cache_explicit_modules_and_hot_reload(self) -> None:
        rc = (BAZEL_DIR / ".bazelrc.darwinkit").read_text(encoding="utf-8")
        self.assertIn("--xcode_version_config=@darwinkit_xcode_config//:host_xcodes", rc)
        self.assertIn("--remote_cache=http://127.0.0.1:9090", rc)
        self.assertIn("-explicit-module-build", rc)
        self.assertIn("-enable-implicit-dynamic", rc)
        self.assertIn("-enable-private-imports", rc)
        self.assertIn("DARWINKIT_METALC", rc)

    def test_module_template_pins_rules_apple_and_darwinkit_extensions(self) -> None:
        mod = (BAZEL_DIR / "MODULE.bazel.template").read_text(encoding="utf-8")
        self.assertIn('bazel_dep(name = "rules_apple"', mod)
        self.assertIn('bazel_dep(name = "rules_swift"', mod)
        self.assertIn('bazel_dep(name = "apple_support"', mod)
        self.assertIn("darwinkit_xcode_config", mod)
        self.assertIn("darwinkit_apple_toolchains", mod)

    def test_darwinkit_toolchains_bzl_generates_real_toolchain_targets(self) -> None:
        src = (BAZEL_DIR / "darwinkit_toolchains.bzl").read_text(encoding="utf-8")
        # Evaluate the pure Starlark template functions in an isolated namespace with stub Bazel globals.
        ns: dict[str, object] = {
            "repository_rule": lambda **kwargs: kwargs,
            "module_extension": lambda **kwargs: kwargs,
        }
        exec(compile(src, "darwinkit_toolchains.bzl", "exec"), ns)

        generated: dict[str, str] = {}

        class _FakeOs:
            environ = {
                "DARWIN_SDK_BUNDLE": "/opt/darwin-sdk",
                "DARWINKIT_METALC": "/usr/local/bin/darwinkit-metalc",
                "DARWINKIT_CACHE_URL": "http://127.0.0.1:9090",
            }

        class _FakeRepoCtx:
            os = _FakeOs()

            def file(self, path: str, content: str) -> None:
                generated[path] = content

        ns["_darwinkit_toolchains_repo_impl"](_FakeRepoCtx())
        self.assertIn("toolchain_info.bzl", generated)
        self.assertIn("BUILD.bazel", generated)

        # Both generated Starlark files must be syntactically valid.
        ast.parse(generated["toolchain_info.bzl"], filename="toolchain_info.bzl")
        ast.parse(generated["BUILD.bazel"], filename="BUILD.bazel")

        info_bzl = generated["toolchain_info.bzl"]
        self.assertIn("platform_common.ToolchainInfo", info_bzl)
        self.assertIn("darwinkit_apple_toolchain = rule(", info_bzl)
        self.assertIn("'/opt/darwin-sdk'", info_bzl)

        build_bazel = generated["BUILD.bazel"]
        self.assertIn('load(":toolchain_info.bzl", "darwinkit_apple_toolchain")', build_bazel)
        self.assertIn('toolchain_type(name = "apple_cross_toolchain_type")', build_bazel)
        self.assertIn("toolchain(\n", build_bazel)
        self.assertIn("exec_compatible_with =", build_bazel)
        self.assertIn("target_compatible_with =", build_bazel)
        self.assertIn('toolchain_type = ":apple_cross_toolchain_type"', build_bazel)
        # Verify Linux & Windows exec platforms x iOS & macOS target platforms are registered.
        for tc in (
            "linux_x86_64_to_ios_arm64",
            "linux_arm64_to_ios_arm64",
            "windows_x86_64_to_ios_arm64",
            "windows_arm64_to_macos_arm64",
        ):
            self.assertIn(f'name = "{tc}"', build_bazel)
            self.assertIn(f'toolchain = ":{tc}_impl"', build_bazel)


if __name__ == "__main__":
    unittest.main()
