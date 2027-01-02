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


if __name__ == "__main__":
    unittest.main()
