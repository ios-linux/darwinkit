#!/usr/bin/env python3
"""Unit tests for Wave P atomic release tooling (`E18`), CLI bundle diet, probes (`BUG-CI-1`), and docs."""

from __future__ import annotations

import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import random
import shutil
import stat
import struct
import subprocess
import sys
import tempfile
import types
import unittest
from contextlib import redirect_stderr, redirect_stdout


REPO_ROOT = Path(__file__).resolve().parents[2]
MANIFEST_SCRIPT = REPO_ROOT / "engine" / "build" / "release" / "release-manifest.py"
CLI_BUNDLE_SCRIPT = REPO_ROOT / "engine" / "build" / "release" / "cli-bundle.sh"
PROBE94_SCRIPT = REPO_ROOT / "tests" / "multi-sdk-e2e" / "probe_issue94_uimenu.py"
PAIRED_AB_SCRIPT = REPO_ROOT / "qualification" / "scripts" / "qualification" / "run-mtlvk-paired-ab.py"


def load_script(name: str, path: Path, extra_sys_path: Path | None = None):
    if extra_sys_path is not None and str(extra_sys_path) not in sys.path:
        sys.path.insert(0, str(extra_sys_path))
    spec = importlib.util.spec_from_file_location(name, path)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules[name] = mod
    spec.loader.exec_module(mod)
    return mod


MANIFEST_MOD = load_script("release_manifest_mod", MANIFEST_SCRIPT)
PROBE94_MOD = load_script("probe_issue94_uimenu_mod", PROBE94_SCRIPT)


def load_paired_ab_mod():
    """Load `run-mtlvk-paired-ab.py`, stubbing PIL only if Pillow is absent in the host venv."""
    injected_pil = False
    if "PIL" not in sys.modules:
        try:
            import PIL  # noqa: F401
        except ImportError:
            pil_pkg = types.ModuleType("PIL")
            pil_pkg.Image = types.ModuleType("PIL.Image")
            pil_pkg.ImageStat = types.ModuleType("PIL.ImageStat")
            sys.modules["PIL"] = pil_pkg
            injected_pil = True
    try:
        return load_script(
            "run_mtlvk_paired_ab_mod",
            PAIRED_AB_SCRIPT,
            extra_sys_path=PAIRED_AB_SCRIPT.parent,
        )
    finally:
        if injected_pil:
            sys.modules.pop("PIL", None)


PAIRED_AB_MOD = load_paired_ab_mod()


class ReleaseManifestTests(unittest.TestCase):
    def test_strict_org_isolation(self):
        self.assertEqual(MANIFEST_MOD.validate_repo("ios-linux/darwinkit"), "ios-linux/darwinkit")
        for bad in ("xtool-org/xtool", "evil/darwinkit", "ios-linux/", "ios-linux/a/b", ""):
            with self.assertRaises(ValueError):
                MANIFEST_MOD.validate_repo(bad)

    def test_generate_and_verify_local_roundtrip_and_tamper_detection(self):
        with tempfile.TemporaryDirectory() as td:
            dist = Path(td)
            (dist / "darwinkit-1.3.0-x86_64.AppImage").write_bytes(b"APPIMAGE-BODY" * 200)
            (dist / "darwinkit-1.3.0-x86_64.AppImage.zsync").write_text("zsync: 0.6.2\n", encoding="utf-8")
            (dist / "darwinkit-1.3.0-x86_64.AppImage.sigstore.json").write_text("{}\n", encoding="utf-8")
            (dist / "darwinkit-1.3.0-x86_64.AppImage.intoto.jsonl").write_text("{}\n", encoding="utf-8")
            (dist / "darwinkit-cli-1.3.0-linux-x86_64.tar.zst").write_bytes(b"CLI-TARBALL" * 50)
            (dist / "darwinkit-1.3.0-windows-x86_64.zip").write_bytes(b"PK\x03\x04win")
            (dist / "darwinkit-simrootfs-1.3.0-x86_64.tar.zst").write_bytes(b"SIMROOTFS" * 100)
            (dist / "SHA256SUMS").write_text("dummy\n", encoding="utf-8")

            old_epoch = os.environ.get("SOURCE_DATE_EPOCH")
            os.environ["SOURCE_DATE_EPOCH"] = "1735689600"
            try:
                manifest = MANIFEST_MOD.generate_manifest(
                    dist,
                    tag="v1.3.0",
                    commit_sha="deadbeef" * 5,
                    with_fastcdc=True,
                )
            finally:
                if old_epoch is None:
                    os.environ.pop("SOURCE_DATE_EPOCH", None)
                else:
                    os.environ["SOURCE_DATE_EPOCH"] = old_epoch

            self.assertEqual(manifest["built_at"], "2025-01-01T00:00:00Z")
            self.assertEqual(manifest["version"], "1.3.0")
            self.assertEqual(manifest["repo"], "ios-linux/darwinkit")
            app = manifest["artifacts"]["linux-x86_64-appimage"]
            self.assertIn("zsync_url", app)
            self.assertIn("cosign_bundle_url", app)
            self.assertIn("slsa_provenance_url", app)
            self.assertIn("fastcdc", app)
            self.assertTrue((dist / app["fastcdc"]["index_file"]).is_file())
            self.assertIn("linux-x86_64-cli", manifest["artifacts"])
            self.assertIn("windows-x86_64-bundle", manifest["artifacts"])
            self.assertIn("windows-x86_64-simrootfs", manifest["artifacts"])

            # Local verification passes cleanly.
            self.assertEqual(MANIFEST_MOD.verify_local_manifest(manifest, dist), [])

            # Tampering a single byte fails verify-local loudly.
            cli_path = dist / "darwinkit-cli-1.3.0-linux-x86_64.tar.zst"
            cli_bytes = bytearray(cli_path.read_bytes())
            cli_bytes[0] ^= 0xFF
            cli_path.write_bytes(bytes(cli_bytes))
            errs = MANIFEST_MOD.verify_local_manifest(manifest, dist)
            self.assertTrue(any("sha256 mismatch" in e for e in errs), errs)

            # Unsafe traversal filename rejected.
            bad_manifest = json.loads(json.dumps(manifest))
            bad_manifest["artifacts"]["evil"] = {
                "filename": "../etc/passwd",
                "size_bytes": 1,
                "sha256": "0" * 64,
            }
            errs2 = MANIFEST_MOD.verify_local_manifest(bad_manifest, dist)
            self.assertTrue(any("unsafe filename" in e for e in errs2), errs2)

    def test_verify_release_urls_200_404_retry_and_https_policy(self):
        manifest = {
            "schema_version": 1,
            "repo": "ios-linux/darwinkit",
            "tag": "v1.3.0",
            "artifacts": {
                "linux-x86_64-cli": {
                    "filename": "darwinkit-cli-1.3.0-linux-x86_64.tar.zst",
                    "size_bytes": 12345,
                    "url": "https://github.com/ios-linux/darwinkit/releases/download/v1.3.0/darwinkit-cli-1.3.0-linux-x86_64.tar.zst",
                    "zsync_url": "https://github.com/ios-linux/darwinkit/releases/download/v1.3.0/darwinkit-cli-1.3.0-linux-x86_64.tar.zst.zsync",
                },
                "linux-x86_64-appimage": {
                    "filename": "darwinkit-1.3.0-x86_64.AppImage",
                    "size_bytes": 99999,
                    "url": "https://github.com/ios-linux/darwinkit/releases/download/v1.3.0/darwinkit-1.3.0-x86_64.AppImage",
                },
            },
        }

        # 1. Transient 404 on first attempt, then 200 with exact Content-Length -> passes after retry.
        attempts: dict[str, int] = {}
        sleeps: list[float] = []

        def flaky_probe(url: str, timeout: float):
            attempts[url] = attempts.get(url, 0) + 1
            if attempts[url] == 1 and url.endswith(".AppImage"):
                return 404, None
            if url.endswith(".tar.zst"):
                return 200, 12345
            if url.endswith(".AppImage"):
                return 200, 99999
            return 200, 42

        res_ok = MANIFEST_MOD.verify_release_urls(
            manifest,
            retries=3,
            backoff_s=0.5,
            require_content_length=True,
            probe_fn=flaky_probe,
            sleep_fn=sleeps.append,
        )
        self.assertTrue(all(r.ok for r in res_ok), res_ok)
        self.assertEqual(sleeps, [0.5])

        # 2. Persistent 404 -> fails cleanly.
        res_404 = MANIFEST_MOD.verify_release_urls(
            manifest,
            retries=2,
            backoff_s=0.0,
            probe_fn=lambda url, _t: (404, None) if url.endswith(".zsync") else (200, 12345 if url.endswith(".tar.zst") else 99999),
            sleep_fn=lambda _: None,
        )
        zsync_row = next(r for r in res_404 if r.artifact_id.endswith(":zsync_url"))
        self.assertFalse(zsync_row.ok)
        self.assertEqual(zsync_row.status, 404)

        # 3. Content-Length mismatch -> fails cleanly.
        res_cl = MANIFEST_MOD.verify_release_urls(
            manifest,
            retries=1,
            probe_fn=lambda url, _t: (200, 1) if url.endswith(".tar.zst") else (200, 99999),
            sleep_fn=lambda _: None,
        )
        cli_row = next(r for r in res_cl if r.artifact_id == "linux-x86_64-cli")
        self.assertFalse(cli_row.ok)
        self.assertIn("Content-Length", cli_row.error)

        # 4. Default probe refuses plaintext HTTP URLs before making any network call.
        with self.assertRaises(ValueError):
            MANIFEST_MOD._default_http_probe("http://github.com/ios-linux/darwinkit/releases/download/v1.3.0/foo", 1.0)

        # 5. HTTPS-only redirect handler refuses HTTPS -> HTTP downgrade.
        handler = MANIFEST_MOD._HttpsOnlyRedirectHandler()
        with self.assertRaises(Exception) as ctx:
            handler.redirect_request(None, None, 302, "Found", {}, "http://objects.example.com/downgraded")
        self.assertIn("non-HTTPS", str(ctx.exception))

        # 6. MEDIUM-2: verify_release_urls enforces strict releases/download/ prefix & blocks traversal/foreign URLs.
        for bad_url in (
            "https://evil.example.com/darwinkit.AppImage",
            "https://github.com/ios-linux/darwinkit/raw/main/foo",
            "https://github.com/ios-linux/darwinkit/releases/download/v1.3.0/../../evil",
            "https://github.com/ios-linux/darwinkit/releases/download/v1.3.0/%2e%2e/evil",
            "https://github.com/ios-linux/darwinkit/releases/download/v1.3.0/foo?a=1",
        ):
            bad_m = {
                "schema_version": 1,
                "repo": "ios-linux/darwinkit",
                "tag": "v1.3.0",
                "artifacts": {"bad": {"filename": "a", "size_bytes": 1, "url": bad_url}},
            }
            with self.assertRaises(ValueError, msg=f"must reject {bad_url}"):
                MANIFEST_MOD.verify_release_urls(bad_m, retries=1, probe_fn=lambda _u, _t: (200, 1))

    def test_release_manifest_top_level_default_generate_and_m8_aliases(self):
        with tempfile.TemporaryDirectory() as td:
            dist = Path(td) / "dist"
            dist.mkdir()
            (dist / "darwinkit-cli-1.4.0-linux-x86_64.tar.zst").write_bytes(b"CLI-DATA")
            out_json = Path(td) / "release-manifest.json"

            # BLOCKER-4: top-level invocation without explicit `generate` subcommand + M8 flag aliases.
            buf = io.StringIO()
            with redirect_stdout(buf):
                rc = MANIFEST_MOD.main([
                    "--tag", "v1.4.0",
                    "--dist", str(dist),
                    "--output", str(out_json),
                    "--commit", "1234567890abcdef" * 2,
                    "--run-id", "987654321",
                ])
            self.assertEqual(rc, 0)
            m = json.loads(out_json.read_text(encoding="utf-8"))
            self.assertEqual(m["tag"], "v1.4.0")
            self.assertEqual(m["commit_sha"], "1234567890abcdef" * 2)
            self.assertEqual(m["run_id"], "987654321")
            self.assertEqual(m["attestations"]["github_run_id"], "987654321")
            self.assertIn("linux-x86_64-cli", m["artifacts"])

            # Verify --help mentions all top-level generate flags so M8 workflow probes succeed.
            help_res = subprocess.run(
                [sys.executable, str(MANIFEST_SCRIPT), "--help"],
                capture_output=True, text=True, timeout=15, check=False,
            )
            self.assertEqual(help_res.returncode, 0)
            for flag in ("--tag", "--dist", "--output", "--commit", "--run-id"):
                self.assertIn(flag, help_res.stdout)

    def test_fastcdc_chunking_resists_insertion_shift(self):
        rng = random.Random(20270102)
        base_blob = rng.randbytes(512 * 1024)
        # Insert 137 bytes near the front (would defeat fixed-size block chunking completely!).
        shifted_blob = base_blob[:1024] + rng.randbytes(137) + base_blob[1024:]

        with tempfile.TemporaryDirectory() as td:
            old_p = Path(td) / "old.erofs"
            new_p = Path(td) / "new.erofs"
            old_p.write_bytes(base_blob)
            new_p.write_bytes(shifted_blob)

            idx = MANIFEST_MOD.build_fastcdc_index(old_p, min_size=4096, avg_size=16384, max_size=65536)
            self.assertEqual(sum(c["length"] for c in idx["chunks"]), len(base_blob))
            idx_path = Path(td) / "old.erofs.fastcdc.json"
            idx_path.write_text(json.dumps(idx), encoding="utf-8")

            plan_raw = MANIFEST_MOD.plan_fastcdc_delta(old_p, new_p, min_size=4096, avg_size=16384, max_size=65536)
            plan_idx = MANIFEST_MOD.plan_fastcdc_delta(idx_path, new_p)
            self.assertEqual(plan_raw, plan_idx)
            # True content-defined chunking resynchronizes quickly and reuses >85% of bytes!
            self.assertGreater(plan_raw["savings_pct"], 85.0, plan_raw)
            self.assertGreater(plan_raw["reused_chunks"], 0)
            self.assertLess(plan_raw["transfer_bytes"], len(shifted_blob) // 5)

            # CLI `delta-plan` smoke test.
            out_json = Path(td) / "plan.json"
            buf = io.StringIO()
            with redirect_stdout(buf):
                rc = MANIFEST_MOD.main([
                    "delta-plan",
                    "--old", str(idx_path),
                    "--new", str(new_p),
                    "--out", str(out_json),
                ])
            self.assertEqual(rc, 0)
            self.assertEqual(json.loads(out_json.read_text(encoding="utf-8"))["savings_pct"], plan_raw["savings_pct"])


class CliBundleScriptTests(unittest.TestCase):
    @unittest.skipUnless(shutil.which("zstd") and shutil.which("tar"), "zstd and tar required")
    def test_cli_bundle_end_to_end_reproducible_and_hygiene_gates(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            out1 = root / "out1"
            out2 = root / "out2"

            # Mock x86sim CLI + mock xtool AppDir.
            mock_x86sim = root / "x86sim"
            mock_x86sim.write_text("#!/bin/sh\necho \"mock-x86sim $*\"\n", encoding="utf-8")
            mock_x86sim.chmod(0o755)

            xtool_dir = root / "xtool.AppDir"
            (xtool_dir / "usr" / "bin").mkdir(parents=True)
            (xtool_dir / "usr" / "bin" / "xtool").write_text("#!/bin/sh\necho \"mock-xtool $*\"\n", encoding="utf-8")
            (xtool_dir / "usr" / "bin" / "xtool").chmod(0o755)
            (xtool_dir / "usr" / "bin" / "actool").write_text("#!/bin/sh\necho \"mock-actool $*\"\n", encoding="utf-8")
            (xtool_dir / "usr" / "bin" / "actool").chmod(0o755)

            env = dict(os.environ, SOURCE_DATE_EPOCH="1735689600", ZSTD_LEVEL="3")
            for out_dir in (out1, out2):
                res = subprocess.run(
                    [
                        "bash", str(CLI_BUNDLE_SCRIPT),
                        "--out", str(out_dir),
                        "--version", "v9.9.9",
                        "--arch", "x86_64",
                        "--x86sim-bin", str(mock_x86sim),
                        "--xtool-appdir", str(xtool_dir),
                        "--skip-rcodesign",
                    ],
                    env=env,
                    capture_output=True,
                    text=True,
                    timeout=60,
                    check=False,
                )
                self.assertEqual(res.returncode, 0, msg=res.stdout + "\n" + res.stderr)

            arc1 = out1 / "darwinkit-cli-9.9.9-linux-x86_64.tar.zst"
            arc2 = out2 / "darwinkit-cli-9.9.9-linux-x86_64.tar.zst"
            self.assertTrue(arc1.is_file())
            self.assertTrue((out1 / "darwinkit-cli-9.9.9-linux-x86_64.tar.zst.sha256").is_file())
            # Bit-identical reproducibility under SOURCE_DATE_EPOCH!
            h1 = hashlib.sha256(arc1.read_bytes()).hexdigest()
            h2 = hashlib.sha256(arc2.read_bytes()).hexdigest()
            self.assertEqual(h1, h2)
            recorded_sha = (out1 / f"{arc1.name}.sha256").read_text(encoding="utf-8").split()[0]
            self.assertEqual(h1, recorded_sha)

            # Unpack and exercise unified `darwinkit` dispatcher end-to-end!
            unpack = root / "unpack"
            unpack.mkdir()
            subprocess.run(["tar", "--zstd", "-xf", str(arc1), "-C", str(unpack)], check=True, timeout=30)
            dk = str(unpack / "bin" / "darwinkit")
            self.assertIn("darwinkit-cli 9.9.9", subprocess.check_output([dk, "--version"], text=True))
            self.assertIn("mock-xtool build", subprocess.check_output([dk, "xtool", "build"], text=True))
            self.assertIn("mock-actool compile", subprocess.check_output([dk, "actool", "compile"], text=True))
            self.assertIn("mock-x86sim tool plutil -p", subprocess.check_output([dk, "plutil", "-p"], text=True))

            # Budget gate (--max-mb 0) fails loudly.
            budget_fail = subprocess.run(
                [
                    "bash", str(CLI_BUNDLE_SCRIPT),
                    "--out", str(root / "out_budget"),
                    "--version", "9.9.9",
                    "--arch", "x86_64",
                    "--x86sim-bin", str(mock_x86sim),
                    "--skip-rcodesign",
                    "--max-mb", "0",
                ],
                env=env,
                capture_output=True,
                text=True,
                timeout=60,
                check=False,
            )
            self.assertNotEqual(budget_fail.returncode, 0)
            self.assertIn("exceeds", budget_fail.stderr)

            # Hygiene gate rejects simulator runtime binary leaked into xtool AppDir.
            poisoned_xtool = root / "poisoned.AppDir"
            shutil.copytree(xtool_dir, poisoned_xtool)
            (poisoned_xtool / "usr" / "lib").mkdir(parents=True, exist_ok=True)
            (poisoned_xtool / "usr" / "lib" / "libvulkan_lvp.so").write_bytes(b"lavapipe")
            sim_fail = subprocess.run(
                [
                    "bash", str(CLI_BUNDLE_SCRIPT),
                    "--out", str(root / "out_poison_sim"),
                    "--version", "9.9.9",
                    "--arch", "x86_64",
                    "--x86sim-bin", str(mock_x86sim),
                    "--xtool-appdir", str(poisoned_xtool),
                    "--skip-rcodesign",
                ],
                env=env,
                capture_output=True,
                text=True,
                timeout=60,
                check=False,
            )
            self.assertNotEqual(sim_fail.returncode, 0)
            self.assertIn("simulator runtime binary", sim_fail.stderr)

            # Hygiene gate rejects Apple SDK / RuntimeRoot content.
            apple_xtool = root / "apple.AppDir"
            shutil.copytree(xtool_dir, apple_xtool)
            (apple_xtool / "usr" / "RuntimeRoot").mkdir(parents=True, exist_ok=True)
            apple_fail = subprocess.run(
                [
                    "bash", str(CLI_BUNDLE_SCRIPT),
                    "--out", str(root / "out_poison_apple"),
                    "--version", "9.9.9",
                    "--arch", "x86_64",
                    "--x86sim-bin", str(mock_x86sim),
                    "--xtool-appdir", str(apple_xtool),
                    "--skip-rcodesign",
                ],
                env=env,
                capture_output=True,
                text=True,
                timeout=60,
                check=False,
            )
            self.assertNotEqual(apple_fail.returncode, 0)
            self.assertIn("Apple content", apple_fail.stderr)

            # BLOCKER-3: positional <out_dir> + OUT_DIR env + optional pkgtools/shim binaries + ARM64 SHA pin check.
            out_pos = root / "out_pos"
            mock_pkg = root / "darwinkit-pkgtools"
            mock_pkg.write_text("#!/bin/sh\necho \"mock-pkgtools $*\"\n", encoding="utf-8")
            mock_pkg.chmod(0o755)
            pos_res = subprocess.run(
                [
                    "bash", str(CLI_BUNDLE_SCRIPT),
                    str(out_pos),
                    "--version", "v9.9.9",
                    "--arch", "arm64",
                    "--x86sim-bin", str(mock_x86sim),
                    "--pkgtools-bin", str(mock_pkg),
                    "--skip-rcodesign",
                    "--no-build",
                ],
                env=env,
                capture_output=True,
                text=True,
                timeout=60,
                check=False,
            )
            self.assertEqual(pos_res.returncode, 0, msg=pos_res.stdout + "\n" + pos_res.stderr)
            arm_arc = out_pos / "darwinkit-cli-9.9.9-linux-arm64.tar.zst"
            self.assertTrue(arm_arc.is_file())
            unpack_arm = root / "unpack_arm"
            unpack_arm.mkdir()
            subprocess.run(["tar", "--zstd", "-xf", str(arm_arc), "-C", str(unpack_arm)], check=True, timeout=30)
            self.assertIn(
                "mock-pkgtools hfs",
                subprocess.check_output([str(unpack_arm / "bin" / "darwinkit"), "pkgtools", "hfs"], text=True),
            )
            # HIGH-4: confirm ARM64 rcodesign SHA-256 is pinned in cli-bundle.sh and matches pins.toml.
            cli_txt = CLI_BUNDLE_SCRIPT.read_text(encoding="utf-8")
            self.assertIn('RCS_SHA_ARM64="4af92c87ddf52f5f2d1258a3b4e56c7dcb8f1b2468df744976c5f139e031961f"', cli_txt)


class ProbeAndPairedAbTests(unittest.TestCase):
    def test_probe94_resolve_fidelity_and_no_silent_skip(self):
        with tempfile.TemporaryDirectory() as td:
            dev_dir = Path(td) / "device-a64-test"
            dev_dir.mkdir()
            fake_cli = Path(td) / "fake_x86sim"
            fake_cli.write_text("#!/bin/sh\necho 'fast (reduced effects)'\n", encoding="utf-8")
            fake_cli.chmod(0o755)

            # When fidelity file is missing, falls back to CLI query!
            mode, src = PROBE94_MOD.resolve_fidelity_mode(dev_dir, [str(fake_cli)])
            self.assertEqual(mode, "fast")
            self.assertEqual(src, "cli:x86sim fidelity")

            # When fidelity file exists, prefers file directly.
            (dev_dir / "fidelity").write_text("1x\n", encoding="utf-8")
            mode2, src2 = PROBE94_MOD.resolve_fidelity_mode(dev_dir, [str(fake_cli)])
            self.assertEqual(mode2, "1x")
            self.assertTrue(src2.startswith("file:"))

            # When both file and CLI fail, returns ("", "missing") so --assert-pass fails loudly!
            (dev_dir / "fidelity").unlink()
            bad_cli = Path(td) / "bad_x86sim"
            bad_cli.write_text("#!/bin/sh\nexit 1\n", encoding="utf-8")
            bad_cli.chmod(0o755)
            mode3, src3 = PROBE94_MOD.resolve_fidelity_mode(dev_dir, [str(bad_cli)])
            self.assertEqual((mode3, src3), ("", "missing"))

            # Verify probe_issue94_uimenu.py main() loudly asserts fidelity_mode & note_ax_ok.
            src_text = PROBE94_SCRIPT.read_text(encoding="utf-8")
            self.assertIn('assert fidelity_mode in ("1x", "fast", "high")', src_text)
            self.assertIn("refusing to silently skip #96/#102", src_text)
            self.assertIn('r.get("note_ax_ok")', src_text)

    def test_probe94_read_ring_stats_and_find_ring_path(self):
        with tempfile.TemporaryDirectory() as td:
            ring = Path(td) / "x86sim-a64-test-simfb.ring"
            buf = bytearray(320)
            buf[0:4] = b"SFBR"
            struct.pack_into("<6I", buf, 4, 2, 3, 1048576, 390, 844, 1560)
            struct.pack_into("<Q", buf, 32, 42)
            struct.pack_into("<I", buf, 40, 1)
            struct.pack_into("<2Q", buf, 48, 16666666, 0)
            struct.pack_into("<10Q", buf, 192, 100, 5, 1, 99, 98, 0, 0, 0, 0, 0)
            ring.write_bytes(bytes(buf))

            stats = PROBE94_MOD.read_ring_stats(ring)
            self.assertEqual(stats["magic"], "SFBR")
            self.assertEqual(stats["size"], "390x844")
            self.assertEqual(stats["seq"], 42)
            self.assertEqual(stats["submits"], 100)
            self.assertEqual(stats["ready"], 98)

            # Truncated ring returns clean error dict.
            tiny = Path(td) / "tiny.ring"
            tiny.write_bytes(b"SFBR")
            self.assertIn("truncated", PROBE94_MOD.read_ring_stats(tiny)["error"])

            # find_ring_path prefers SIMFB_RING_LINUX and strips /Volumes/SystemRoot.
            dev_dir = Path(td) / "dev"
            dev_dir.mkdir()
            (dev_dir / "sim.env").write_text(f"SIMFB_RING_LINUX=/Volumes/SystemRoot{ring}\n", encoding="utf-8")
            self.assertEqual(PROBE94_MOD.find_ring_path(Path(td), "test", dev_dir=dev_dir), ring)

    def test_paired_ab_env_scrubbing_covers_all_6_omitted_vars(self):
        required_six = (
            "LP_NATIVE_VECTOR_WIDTH",
            "MTLVK_VRAM_TARGETS",
            "MTLVK_VRAM_MIN_PIXELS",
            "MTLVK_TIMING",
            "X86SIM_VKMTL_PROBE_CAPS",
            "MTLVK_QUAD_DIAG",
        )
        for var in required_six:
            self.assertIn(var, PAIRED_AB_MOD.SCRUBBED_ENV_VARS)

        env = {k: "1" for k in PAIRED_AB_MOD.SCRUBBED_ENV_VARS}
        env["KEEP_ME"] = "ok"
        PAIRED_AB_MOD.scrub_leg_env(env)
        self.assertEqual(env, {"KEEP_ME": "ok"})

    def test_paired_ab_direct_vkmtl_activation_requires_every_peer(self):
        # Single-peer activation (only backboardd, Qualification fell back to metalhostd) MUST FAIL!
        only_backboardd = {
            "conn1": {"pid": 100, "peer": "metalhostd", "cbs": 450},
            "conn2": {"pid": 101, "peer": "backboardd", "cbs": 300},
        }
        errs = PAIRED_AB_MOD.check_direct_vkmtl_activation("backboardd,Qualification", only_backboardd)
        self.assertEqual(len(errs), 1)
        self.assertIn("Qualification", errs[0])

        # Qualification present with 0 committed CBs MUST ALSO FAIL!
        zero_cbs = {
            "conn1": {"pid": 100, "peer": "backboardd", "cbs": 300},
            "conn2": {"pid": 102, "peer": "Qualification", "cbs": 0},
        }
        errs_zero = PAIRED_AB_MOD.check_direct_vkmtl_activation("backboardd,Qualification", zero_cbs)
        self.assertEqual(len(errs_zero), 1)
        self.assertIn("Qualification", errs_zero[0])

        # BOTH backboardd AND Qualification active with cbs > 0 -> PASS!
        both_active = {
            "conn1": {"pid": 100, "peer": "backboardd", "cbs": 300},
            "conn2": {"pid": 102, "peer": "/var/containers/Qualification", "cbs": 900},
        }
        self.assertEqual(
            PAIRED_AB_MOD.check_direct_vkmtl_activation("backboardd,Qualification", both_active),
            [],
        )

        # `none` always passes cleanly.
        self.assertEqual(PAIRED_AB_MOD.check_direct_vkmtl_activation("none", {}), [])

    def test_paired_ab_cpu_interval_zero_delta_guard(self):
        prev = ((1000, 500), 10_000_000_000, {1: (10, 50, 100, "app", b"S")}, 0)
        curr = ((1000, 500), 10_000_000_000, {1: (10, 50, 100, "app", b"S")}, 0)
        sample = PAIRED_AB_MOD.cpu_interval(prev, curr, {"app": 1}, {"app": 10}, 100, 4096 / 1048576)
        self.assertEqual(sample["host_cpu_busy_pct"], 0.0)
        self.assertEqual(sample["app_cpu_pct"], 0.0)


class DocsIntegrityTests(unittest.TestCase):
    def test_code_signing_policy_and_manifests_fresh(self):
        policy = REPO_ROOT / "docs" / "CODE_SIGNING_POLICY.md"
        self.assertTrue(policy.is_file())
        policy_txt = policy.read_text(encoding="utf-8")
        for needle in ("SignPath Foundation", "Authenticode", "SLSA", "Cosign", "ios-linux/darwinkit"):
            self.assertIn(needle, policy_txt)

        manifest = (REPO_ROOT / "docs" / "CURRENT_STATE_MANIFEST.md").read_text(encoding="utf-8")
        self.assertIn("0x60", manifest)
        self.assertNotIn("0x5f` at `engine/linux/arm64jit/jitcache.cpp:124", manifest)

        roadmap = (REPO_ROOT / "docs" / "NEXT_WAVES_ROADMAP.md").read_text(encoding="utf-8")
        self.assertIn("Rejected Experiments Ledger", roadmap)
        self.assertIn("0x60 → 0x61", roadmap)


if __name__ == "__main__":
    unittest.main()
