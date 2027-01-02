#!/usr/bin/env python3
"""Unit tests for Wave O2 guest shim `.src.sha256` freshness gate (`BUG-SHM-1`, #127)."""

from __future__ import annotations

import importlib.util
import io
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout


REPO_ROOT = Path(__file__).resolve().parents[2]
SCRIPT_PATH = REPO_ROOT / "engine" / "build" / "release" / "check-shim-freshness.py"


def load_module():
    spec = importlib.util.spec_from_file_location("check_shim_freshness", SCRIPT_PATH)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = mod
    spec.loader.exec_module(mod)
    return mod


MOD = load_module()


def build_synthetic_repo(root: Path, *, include_simstubd_binary: bool = False) -> list[MOD.ShimSpec]:
    """Create a realistic 4-platform shim tree (`ios`, `tvos`, `watchos`, `xros`)."""
    specs = [
        MOD.ShimSpec(
            name="simnet",
            base_dir="engine/host/simnet",
            sources=("engine/host/simnet/*.c", "engine/host/simnet/*.h"),
            outputs=("libsimnet.dylib",),
            platforms=MOD.ALL_PLATFORMS,
        ),
        MOD.ShimSpec(
            name="metalhostd",
            base_dir="engine/host/metalhostd",
            sources=(
                "engine/host/metalhostd/*.m",
                "engine/host/metalhostd/*.h",
                "engine/host/iosurfaced/iosurfaced_shm.h",
            ),
            outputs=("metalhostd",),
            platforms=MOD.ALL_PLATFORMS,
            platform_extra_outputs={"ios": ("libvkmtl.dylib",)},
            optional_outputs=("libvkmtl.dylib",),
        ),
        MOD.ShimSpec(
            name="simstubd",
            base_dir="engine/host/simstubd",
            sources=("engine/host/simstubd/*.m",),
            outputs=("simstubd",),
            platforms=MOD.ALL_PLATFORMS,
            prebuilt_optional=True,
        ),
    ]

    files = {
        "engine/host/simnet/simnet.c": b"int simnet_init(void) { return 1; }\n",
        "engine/host/simnet/simnet.h": b"#define SIMNET_ABI 1\n",
        "engine/host/metalhostd/metalhostd.m": b"int main(void) { return 0; }\n",
        "engine/host/metalhostd/vkmtl_proto.h": b"#define VKMTL_VER 10\n",
        "engine/host/iosurfaced/iosurfaced_shm.h": b"#define IOSURFACE_SHM_VER 3\n",
        "engine/host/simstubd/simstubd.m": b"int main(void) { return 0; }\n",
    }
    for rel, content in files.items():
        p = root / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_bytes(content)

    for plat, pdir in MOD.PLATFORMS.items():
        b1 = root / "engine/host/simnet" / pdir / "libsimnet.dylib"
        b1.parent.mkdir(parents=True, exist_ok=True)
        b1.write_bytes(b"\xcf\xfa\xed\xfe" + plat.encode("ascii"))

        b2 = root / "engine/host/metalhostd" / pdir / "metalhostd"
        b2.parent.mkdir(parents=True, exist_ok=True)
        b2.write_bytes(b"\xcf\xfa\xed\xfe" + plat.encode("ascii"))

        if plat == "ios":
            b3 = root / "engine/host/metalhostd" / pdir / "libvkmtl.dylib"
            b3.write_bytes(b"\xcf\xfa\xed\xfevkmtl")

        if include_simstubd_binary:
            b4 = root / "engine/host/simstubd" / pdir / "simstubd"
            b4.parent.mkdir(parents=True, exist_ok=True)
            b4.write_bytes(b"\xcf\xfa\xed\xfestub")

    return specs


class ShimFreshnessUnitTests(unittest.TestCase):
    def test_compute_sources_sha256_deterministic_and_sensitive(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            a = root / "a.c"
            b = root / "b.h"
            a.write_bytes(b"int a = 1;\n")
            b.write_bytes(b"#define B 2\n")

            h1 = MOD.compute_sources_sha256(root, [a, b])
            h2 = MOD.compute_sources_sha256(root, [b, a])
            self.assertEqual(h1, h2)
            self.assertRegex(h1, r"^[0-9a-f]{64}$")

            # Editing one byte changes digest.
            b.write_bytes(b"#define B 3\n")
            h3 = MOD.compute_sources_sha256(root, [a, b])
            self.assertNotEqual(h1, h3)

            # Empty list must fail loudly.
            with self.assertRaises(ValueError):
                MOD.compute_sources_sha256(root, [])

    def test_sidecar_roundtrip_and_malformed_rejection(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            bin_path = root / "engine/host/simnet/arm64/libsimnet.dylib"
            bin_path.parent.mkdir(parents=True)
            bin_path.write_bytes(b"macho")
            digest = "a" * 64

            sc = MOD.write_sidecar(bin_path, digest, root, "simnet", "ios")
            self.assertEqual(sc.name, "libsimnet.dylib.src.sha256")
            self.assertEqual(MOD.read_sidecar(sc), digest)

            # Malformed sidecar returns None so --check flags MISSING_SIDECAR.
            sc.write_text("not-a-sha256\n", encoding="utf-8")
            self.assertIsNone(MOD.read_sidecar(sc))

            with self.assertRaises(ValueError):
                MOD.write_sidecar(bin_path, "deadbeef", root, "simnet", "ios")

    def test_check_stamp_and_stale_detection_across_all_4_platforms(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            specs = build_synthetic_repo(root)

            # Before stamping: all 9 present non-optional binaries fail with MISSING_SIDECAR;
            # 4 simstubd targets are SKIPPED_OPTIONAL.
            res = MOD.evaluate_shims(root, mode="check", specs=specs)
            statuses = {(r.shim, r.platform, Path(r.binary).name): r.status for r in res}
            for plat in MOD.ALL_PLATFORMS:
                self.assertEqual(statuses[("simnet", plat, "libsimnet.dylib")], "MISSING_SIDECAR")
                self.assertEqual(statuses[("metalhostd", plat, "metalhostd")], "MISSING_SIDECAR")
                self.assertEqual(statuses[("simstubd", plat, "simstubd")], "SKIPPED_OPTIONAL")
            self.assertEqual(statuses[("metalhostd", "ios", "libvkmtl.dylib")], "MISSING_SIDECAR")

            # Stamp all present binaries.
            stamped = MOD.evaluate_shims(root, mode="stamp", specs=specs)
            stamped_count = sum(1 for r in stamped if r.status == "STAMPED")
            self.assertEqual(stamped_count, 9)

            # Check now succeeds for every target.
            after_stamp = MOD.evaluate_shims(root, mode="check", specs=specs)
            failures = [r for r in after_stamp if r.status in ("STALE", "MISSING_SIDECAR", "MISSING_BINARY")]
            self.assertEqual(failures, [])

            # Mutate shared cross-directory header used by metalhostd -> ALL 4 metalhostd platforms
            # + ios libvkmtl.dylib MUST flip to STALE while simnet stays OK!
            (root / "engine/host/iosurfaced/iosurfaced_shm.h").write_bytes(b"#define IOSURFACE_SHM_VER 4\n")
            after_edit = MOD.evaluate_shims(root, mode="check", specs=specs)
            by_key = {(r.shim, r.platform, Path(r.binary).name): r.status for r in after_edit}
            for plat in MOD.ALL_PLATFORMS:
                self.assertEqual(by_key[("simnet", plat, "libsimnet.dylib")], "OK")
                self.assertEqual(by_key[("metalhostd", plat, "metalhostd")], "STALE")
            self.assertEqual(by_key[("metalhostd", "ios", "libvkmtl.dylib")], "STALE")

    def test_missing_binary_and_strict_optional_modes(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            specs = build_synthetic_repo(root)
            MOD.evaluate_shims(root, mode="stamp", specs=specs)

            # Removing watchos binary causes MISSING_BINARY unless allow_missing_binaries=True.
            (root / "engine/host/simnet/arm64-watchos/libsimnet.dylib").unlink()
            res_strict = MOD.evaluate_shims(root, mode="check", specs=specs)
            watch_row = next(r for r in res_strict if r.shim == "simnet" and r.platform == "watchos")
            self.assertEqual(watch_row.status, "MISSING_BINARY")

            res_allow = MOD.evaluate_shims(root, mode="check", specs=specs, allow_missing_binaries=True)
            watch_row_allow = next(r for r in res_allow if r.shim == "simnet" and r.platform == "watchos")
            self.assertEqual(watch_row_allow.status, "SKIPPED_OPTIONAL")

            # --strict-optional turns missing simstubd binaries into MISSING_BINARY.
            res_opt = MOD.evaluate_shims(root, mode="check", specs=specs, strict_optional=True)
            stub_statuses = [r.status for r in res_opt if r.shim == "simstubd"]
            self.assertEqual(stub_statuses, ["MISSING_BINARY"] * 4)

    def test_discover_unlisted_shims(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            (root / "engine/host/customshim/custom.c").parent.mkdir(parents=True)
            (root / "engine/host/customshim/custom.c").write_text("int main(){return 0;}\n", encoding="utf-8")
            (root / "engine/host/customshim/arm64").mkdir(parents=True)
            (root / "engine/host/customshim/arm64/customshim").write_bytes(b"\xcf\xfa\xed\xfe")
            (root / "engine/host/customshim/arm64-tvos").mkdir(parents=True)
            (root / "engine/host/customshim/arm64-tvos/customshim").write_bytes(b"\xcf\xfa\xed\xfe")

            extra = MOD.discover_unlisted_shims(root, MOD.default_shim_specs())
            self.assertEqual(len(extra), 1)
            self.assertEqual(extra[0].name, "customshim")
            self.assertEqual(extra[0].platforms, ("ios", "tvos"))
            self.assertEqual(extra[0].outputs, ("customshim",))

    def test_cli_exit_codes_and_json_output(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            # Populate just simnet (already in default_shim_specs) so default CLI works with --shims simnet.
            build_synthetic_repo(root)

            # 1. --check fails with exit 1 before stamping.
            out, err = io.StringIO(), io.StringIO()
            with redirect_stdout(out), redirect_stderr(err):
                rc = MOD.main(["--check", "--root", str(root), "--shims", "simnet", "--json"])
            self.assertEqual(rc, 1)
            payload = json.loads(out.getvalue())
            self.assertFalse(payload["ok"])
            self.assertEqual(payload["failures"], 4)

            # 2. --stamp exits 0.
            out, err = io.StringIO(), io.StringIO()
            with redirect_stdout(out), redirect_stderr(err):
                rc = MOD.main(["--stamp", "--root", str(root), "--shims", "simnet", "--json"])
            self.assertEqual(rc, 0)
            payload = json.loads(out.getvalue())
            self.assertTrue(payload["ok"])
            self.assertEqual(payload["total"], 4)

            # 3. --check exits 0 after stamp.
            out, err = io.StringIO(), io.StringIO()
            with redirect_stdout(out), redirect_stderr(err):
                rc = MOD.main(["--check", "--root", str(root), "--shims", "simnet", "--platforms", "ios", "xros", "--json"])
            self.assertEqual(rc, 0)
            payload = json.loads(out.getvalue())
            self.assertTrue(payload["ok"])
            self.assertEqual(payload["total"], 2)

            # 4. Unknown shim exits 2.
            out, err = io.StringIO(), io.StringIO()
            with redirect_stdout(out), redirect_stderr(err):
                rc = MOD.main(["--check", "--root", str(root), "--shims", "nonexistent_shim"])
            self.assertEqual(rc, 2)

            # 5. MEDIUM-6: --shims simstubd skips optional prebuilt cleanly by default, fails with
            # --strict-optional, and stamps/checks cleanly once built.
            out, err = io.StringIO(), io.StringIO()
            with redirect_stdout(out), redirect_stderr(err):
                rc = MOD.main(["--check", "--root", str(root), "--shims", "simstubd", "--json"])
            self.assertEqual(rc, 0)
            self.assertEqual(json.loads(out.getvalue())["failures"], 0)

            out, err = io.StringIO(), io.StringIO()
            with redirect_stdout(out), redirect_stderr(err):
                rc = MOD.main(["--check", "--root", str(root), "--shims", "simstubd", "--strict-optional", "--json"])
            self.assertEqual(rc, 1)
            self.assertEqual(json.loads(out.getvalue())["failures"], 4)

    def test_real_repo_list_inventory(self):
        proc = subprocess.run(
            [sys.executable, str(SCRIPT_PATH), "--list", "--root", str(REPO_ROOT), "--json"],
            capture_output=True,
            text=True,
            timeout=30,
            check=False,
        )
        self.assertEqual(proc.returncode, 0, msg=proc.stderr)
        data = json.loads(proc.stdout)
        self.assertEqual(data["mode"], "list")
        platforms = {r["platform"] for r in data["results"]}
        self.assertEqual(platforms, {"ios", "tvos", "watchos", "xros"})
        shims = {r["shim"] for r in data["results"]}
        for expected_shim in ("simshim", "simnet", "simax", "metalhostd", "iosurfaced", "simstubd"):
            self.assertIn(expected_shim, shims)
        present = [r for r in data["results"] if r["status"] != "SKIPPED_OPTIONAL"]
        self.assertGreaterEqual(len(present), 75)


if __name__ == "__main__":
    unittest.main()
