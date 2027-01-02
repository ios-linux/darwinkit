#!/usr/bin/env python3
"""Supply-chain & CI security regression tests for Wave O0 PR 3 (Fixes #119).

Verifies:
  - SEC-4: Zero unpinned mutable third-party GitHub Actions, persist-credentials: false on all
    checkouts, zero raw ${{ ... }} expressions inside run: scripts, PR cache poisoning prevention
    in engine-ci.yml/engine-build.yml/release.yml, contents: write isolation, and SHA-256-verified
    actionlint covering all workflows.
  - SEC-5: fetch-macos-sdk.py enforces HTTPS, rejects MD5, and cryptographically verifies xar
    CMS and RSA signatures against pinned Root CA fingerprints.
  - SEC-13-CI: Fail-closed SHA-256 verification across setup-toolchain, x86sim-ci.sh,
    windows-kmp-parity.yml, windows-perf-parity.yml, and dual-os-e2e-benchmark.yml, plus
    fail-closed cleanup.py / cleanup.sh behavior.
  - Free-runner policy and repo contract checks pass cleanly.
"""
from __future__ import annotations

import base64
import contextlib
import hashlib
import importlib.util
import io
import os
from pathlib import Path
import re
import shutil
import stat
import struct
import subprocess
import sys
import tempfile
import unittest
from unittest import mock
import zlib

import yaml

REPO_ROOT = Path(__file__).resolve().parent.parent.parent


def _load_module(name: str, rel_path: str):
    spec = importlib.util.spec_from_file_location(name, REPO_ROOT / rel_path)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


fetch_sdk = _load_module("fetch_macos_sdk_sec", "scripts/fetch-macos-sdk.py")
cleanup_mod = _load_module("apple_inputs_cleanup_sec", "scripts/apple-inputs/cleanup.py")


def _all_workflow_files() -> list[Path]:
    wf_dir = REPO_ROOT / ".github" / "workflows"
    return sorted(list(wf_dir.glob("*.yml")) + list(wf_dir.glob("*.yaml")))


def _all_action_files() -> list[Path]:
    files = (
        sorted((REPO_ROOT / ".github" / "actions").glob("*/action.yml"))
        + sorted((REPO_ROOT / "actions").glob("*/action.yml"))
        + [REPO_ROOT / "engine" / "action.yml", REPO_ROOT / "engine" / "ci" / "cleanup" / "action.yml"]
    )
    return [p for p in files if p.is_file()]


def _iter_steps(data: dict):
    """Yield (context_label, step_dict) for every step in a workflow or composite action."""
    if not isinstance(data, dict):
        return
    jobs = data.get("jobs")
    if isinstance(jobs, dict):
        for jid, job in jobs.items():
            if isinstance(job, dict) and isinstance(job.get("steps"), list):
                for idx, step in enumerate(job["steps"]):
                    if isinstance(step, dict):
                        yield f"job:{jid}[{idx}]", step
    runs = data.get("runs")
    if isinstance(runs, dict) and isinstance(runs.get("steps"), list):
        for idx, step in enumerate(runs["steps"]):
            if isinstance(step, dict):
                yield f"composite[{idx}]", step


class TestGitHubActionsSupplyChain(unittest.TestCase):
    def test_zero_unpinned_third_party_actions(self) -> None:
        unpinned: list[str] = []
        sha_re = re.compile(r"^[^@]+@[0-9a-f]{40}$")
        for path in _all_workflow_files() + _all_action_files():
            data = yaml.safe_load(path.read_text(encoding="utf-8")) or {}
            # Check job-level reusable workflow `uses:`
            for jid, job in (data.get("jobs") or {}).items():
                if isinstance(job, dict) and isinstance(job.get("uses"), str):
                    u = job["uses"].strip()
                    if not u.startswith("./") and not u.startswith("docker://") and not sha_re.fullmatch(u):
                        unpinned.append(f"{path.relative_to(REPO_ROOT)} job:{jid} uses {u!r}")
            for ctx, step in _iter_steps(data):
                u = step.get("uses")
                if not isinstance(u, str):
                    continue
                u = u.strip()
                if u.startswith("./") or u.startswith("docker://"):
                    continue
                if not sha_re.fullmatch(u):
                    unpinned.append(f"{path.relative_to(REPO_ROOT)} {ctx} uses {u!r}")
        self.assertEqual(unpinned, [], f"Found unpinned third-party actions:\n" + "\n".join(unpinned))

    def test_all_checkouts_disable_persist_credentials(self) -> None:
        missing: list[str] = []
        for path in _all_workflow_files() + _all_action_files():
            data = yaml.safe_load(path.read_text(encoding="utf-8")) or {}
            for ctx, step in _iter_steps(data):
                u = step.get("uses")
                if isinstance(u, str) and u.startswith("actions/checkout@"):
                    w = step.get("with") or {}
                    if w.get("persist-credentials") is not False:
                        missing.append(f"{path.relative_to(REPO_ROOT)} {ctx}: persist-credentials={w.get('persist-credentials')!r}")
        self.assertEqual(missing, [], "Checkouts missing persist-credentials: false:\n" + "\n".join(missing))

    def test_no_raw_github_expressions_in_run_blocks(self) -> None:
        violations: list[str] = []
        expr_re = re.compile(r"\$\{\{[^}]+\}\}")
        for path in _all_workflow_files() + _all_action_files():
            data = yaml.safe_load(path.read_text(encoding="utf-8")) or {}
            for ctx, step in _iter_steps(data):
                run = step.get("run")
                if isinstance(run, str):
                    found = expr_re.findall(run)
                    if found:
                        violations.append(f"{path.relative_to(REPO_ROOT)} {ctx}: {found}")
        self.assertEqual(violations, [], "Raw ${{ ... }} inside run: blocks:\n" + "\n".join(violations))

    def test_engine_ci_pr_job_never_grants_packages_write(self) -> None:
        ci_data = yaml.safe_load((REPO_ROOT / ".github/workflows/engine-ci.yml").read_text(encoding="utf-8"))
        jobs = ci_data["jobs"]
        # Every job that grants packages: write MUST be restricted strictly to trusted main pushes/dispatches (never PRs).
        for jid, job in jobs.items():
            perms = job.get("permissions") or {}
            if perms.get("packages") == "write":
                cond = str(job.get("if") or "")
                self.assertIn("refs/heads/main", cond, f"engine-ci.yml job {jid} with packages:write must require refs/heads/main")
                self.assertIn("ios-linux/darwinkit", cond, f"engine-ci.yml job {jid} with packages:write must require ios-linux/darwinkit")
                self.assertNotIn("pull_request", cond, f"engine-ci.yml job {jid} with packages:write must not run on pull_request")
        # Trusted main build job must also verify GHCR cache provenance
        self.assertIs((jobs["build"].get("with") or {}).get("verify-ghcr-cache"), True)
        # Dedicated PR build job must exist with strictly read-only packages permission and publish-ghcr/seed-ghcr-cache false.
        self.assertIn("build-pr", jobs)
        pr_job = jobs["build-pr"]
        self.assertEqual((pr_job.get("permissions") or {}).get("packages"), "read")
        self.assertIs((pr_job.get("with") or {}).get("publish-ghcr"), False)
        self.assertIs((pr_job.get("with") or {}).get("seed-ghcr-cache"), False)
        self.assertIs((pr_job.get("with") or {}).get("verify-ghcr-cache"), True)

        # engine-build.yml must default seed-ghcr-cache to false, refuse seeding on pull_request,
        # pin GHCR pulls to the resolved immutable OCI digest (no TOCTOU), and verify ancestor provenance.
        eb_text = (REPO_ROOT / ".github/workflows/engine-build.yml").read_text(encoding="utf-8")
        eb_data = yaml.safe_load(eb_text)
        eb_on = eb_data.get("on") or eb_data.get(True)
        eb_inputs = eb_on["workflow_call"]["inputs"]
        self.assertIs(eb_inputs["seed-ghcr-cache"]["default"], False)
        self.assertIn("inputs.seed-ghcr-cache && github.event_name != 'pull_request'", eb_text)
        self.assertIn('oras resolve "$REF"', eb_text)
        self.assertIn('DIGEST_REF="${REPO_REF}@${digest}"', eb_text)
        self.assertIn('oras manifest fetch "$DIGEST_REF"', eb_text)
        self.assertIn('oras pull "$DIGEST_REF"', eb_text)
        self.assertIn('git merge-base --is-ancestor "$rev_anno" HEAD', eb_text)
        self.assertNotIn("git cat-file -e", eb_text)

        # release.yml build job must hold packages: read and enable verified GHCR cache provenance
        rel_data = yaml.safe_load((REPO_ROOT / ".github/workflows/release.yml").read_text(encoding="utf-8"))
        rel_build = rel_data["jobs"]["build"]
        self.assertEqual((rel_build.get("permissions") or {}).get("packages"), "read")
        self.assertIs((rel_build.get("with") or {}).get("seed-ghcr-cache"), False)
        self.assertIs((rel_build.get("with") or {}).get("verify-ghcr-cache"), True)

    def test_contents_write_jobs_never_run_on_pull_requests(self) -> None:
        for path in _all_workflow_files():
            data = yaml.safe_load(path.read_text(encoding="utf-8")) or {}
            on_block = data.get(True) or data.get("on") or {}
            has_pr_trigger = (
                ("pull_request" in on_block or "pull_request_target" in on_block)
                if isinstance(on_block, (dict, list))
                else str(on_block) in ("pull_request", "pull_request_target")
            )
            top_perms = data.get("permissions") or {}
            self.assertNotEqual(
                top_perms.get("contents"),
                "write",
                f"{path.name}: top-level permissions must not grant contents: write globally",
            )
            for jid, job in (data.get("jobs") or {}).items():
                if not isinstance(job, dict):
                    continue
                perms = job.get("permissions") or {}
                if perms.get("contents") != "write":
                    continue
                if path.name == "release.yml" and jid == "publish":
                    self.assertFalse(has_pr_trigger, "release.yml must never trigger on pull_request")
                    continue
                cond = str(job.get("if") or "")
                self.assertIn("ios-linux/darwinkit", cond, f"{path.name}:{jid} with contents:write must pin repo")
                self.assertIn("refs/heads/main", cond, f"{path.name}:{jid} with contents:write must pin main")
                if has_pr_trigger:
                    self.assertTrue(
                        "github.event_name == 'push'" in cond and "pull_request" not in cond,
                        f"{path.name}:{jid} with contents:write on a PR-triggered workflow must restrict event_name",
                    )

    def test_actionlint_is_sha256_verified_and_covers_all_workflows(self) -> None:
        for wf_name in ("engine-ci-action.yml", "starter-smoke.yml"):
            txt = (REPO_ROOT / ".github/workflows" / wf_name).read_text(encoding="utf-8")
            self.assertNotIn("download-actionlint.bash", txt, f"{wf_name} must not curl|bash download-actionlint.bash")
            self.assertIn("8aca8db96f1b94770f1b0d72b6dddcb1ebb8123cb3712530b08cc387b349a3d8", txt)
            self.assertIn(".github/workflows/*.yml", txt)

    def test_sec13_ci_sha256_pins_and_fail_closed_toolchain(self) -> None:
        # setup-toolchain must fail closed on missing pkg_tools_sha256 (no unpinned SHA256SUMS fallback)
        st_txt = (REPO_ROOT / "actions/setup-toolchain/action.yml").read_text(encoding="utf-8")
        self.assertIn('[[ "$PKG_TOOLS_SHA256" =~ ^[0-9a-f]{64}$ ]]', st_txt)
        self.assertNotIn("sha256sum --check SHA256SUMS", st_txt)

        # windows-kmp-parity.yml must verify pinned Swift 6.4.2 SHA-256 at both download sites
        kmp_txt = (REPO_ROOT / ".github/workflows/windows-kmp-parity.yml").read_text(encoding="utf-8")
        self.assertGreaterEqual(
            kmp_txt.count("8fe5d31ca1153dfe6be3a76de0b93347fd42a27599671e9f9ade23a3648e7184"),
            2,
            "windows-kmp-parity.yml must verify Swift 6.4.2 SHA-256 at both installer sites",
        )

        # windows-perf-parity.yml must pin LunarG version + SHA-256 + signer Subject (no /latest/)
        perf_txt = (REPO_ROOT / ".github/workflows/windows-perf-parity.yml").read_text(encoding="utf-8")
        self.assertNotIn("sdk/download/latest/", perf_txt)
        self.assertIn("VulkanRT-X64-1.4.370.0-Components.zip", perf_txt)
        self.assertIn("c6da9e9a9cd77302e93fa4d1c5e1bbe7587abad80108d5dbebebe0d9ee9dd82f", perf_txt)
        self.assertIn("LunarG, Inc.", perf_txt)

        # dual-os-e2e-benchmark.yml must verify v1.2.6 AppImage SHA-256
        bench_txt = (REPO_ROOT / ".github/workflows/dual-os-e2e-benchmark.yml").read_text(encoding="utf-8")
        self.assertIn("51436637dd8a847eedb2cfaa566b9da6fa26f3648dd79321f8affd10b47c3523", bench_txt)

        # windows-probe.yml must pin Swift 6.4.2 SHA-256 (no unpinned candidate fallback loop)
        probe_txt = (REPO_ROOT / ".github/workflows/windows-probe.yml").read_text(encoding="utf-8")
        self.assertIn("8fe5d31ca1153dfe6be3a76de0b93347fd42a27599671e9f9ade23a3648e7184", probe_txt)
        self.assertNotIn("'6.4.1', '6.4.0'", probe_txt)

        # setup-toolchain install_win and setup-apple-sdk XDG_CONFIG_HOME must guard against newline injection
        self.assertIn("function Assert-SafeGhVal", st_txt)
        self.assertIn("Assert-SafeGhVal 'RUNNER_TEMP'", st_txt)
        sdk_txt = (REPO_ROOT / "actions/setup-apple-sdk/action.yml").read_text(encoding="utf-8")
        self.assertIn('assert_safe_gh_val "XDG_CONFIG_HOME"', sdk_txt)
        self.assertIn("Assert-SafeGhVal 'XDG_CONFIG_HOME'", sdk_txt)

    @unittest.skipIf(os.name == "nt", "POSIX bash verification test")
    def test_x86sim_ci_sh_enforces_sha256sums_fail_closed(self) -> None:
        script = REPO_ROOT / "engine/ci/x86sim-ci.sh"
        txt = script.read_text(encoding="utf-8")
        self.assertIn("verify_appimage_sha256", txt)
        self.assertIn("refusing unverified AppImage download", txt)

        # Exercise verify_appimage_sha256 directly via bash
        with tempfile.TemporaryDirectory(prefix="dk-x86sim-ci-") as td:
            root = Path(td)
            img = root / "darwinkit-1.2.6-x86_64.AppImage"
            img.write_bytes(b"fake-appimage-bytes")
            good_sha = hashlib.sha256(b"fake-appimage-bytes").hexdigest()
            bad_sha = "0" * 64
            sums = root / "SHA256SUMS"
            sums.write_text(f"{good_sha}  darwinkit-1.2.6-x86_64.AppImage\n", encoding="utf-8")

            # Extract function definitions cleanly without executing dispatcher
            fn_snippet = (
                "set -euo pipefail\n"
                "say() { :; }\n"
                "die() { echo \"$*\" >&2; exit 1; }\n"
                + re.search(r"verify_appimage_sha256\(\) \{.*?\n\}", txt, re.S).group(0)
                + "\n"
            )
            # 1. Valid SHA256SUMS + matching pin passes
            r_ok = subprocess.run(
                ["bash", "-c", fn_snippet + 'verify_appimage_sha256 "$1" "$2" "$3" "$4"', "_", str(img), img.name, str(sums), good_sha],
                capture_output=True,
                text=True,
            )
            self.assertEqual(r_ok.returncode, 0, r_ok.stderr)

            # 2. Mismatched pin fails closed
            r_pin = subprocess.run(
                ["bash", "-c", fn_snippet + 'verify_appimage_sha256 "$1" "$2" "$3" "$4"', "_", str(img), img.name, str(sums), bad_sha],
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(r_pin.returncode, 0)

            # 3. Tampered file fails closed even without explicit pin
            img.write_bytes(b"tampered-appimage-bytes")
            r_tamp = subprocess.run(
                ["bash", "-c", fn_snippet + 'verify_appimage_sha256 "$1" "$2" "$3" ""', "_", str(img), img.name, str(sums)],
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(r_tamp.returncode, 0)


def _pem_to_der_b64(pem_path: Path) -> str:
    lines = [
        ln.strip()
        for ln in pem_path.read_text(encoding="ascii").splitlines()
        if ln.strip() and not ln.startswith("-----")
    ]
    return "".join(lines)


def _make_test_ca_and_leaf(
    td: Path, prefix: str, org: str = "Apple Inc.", leaf_subj: str | None = None
) -> tuple[Path, Path, Path, str]:
    """Generate a self-signed test Root CA and a leaf cert signed by it; return (ca_pem, leaf_pem, leaf_key, ca_sha256)."""
    ca_key = td / f"{prefix}_ca.key"
    ca_pem = td / f"{prefix}_ca.pem"
    ca_cfg = td / f"{prefix}_ca.cnf"
    ca_cfg.write_text(
        "[req]\n"
        "distinguished_name=dn\n"
        "x509_extensions=v3_ca\n"
        "prompt=no\n"
        "[dn]\n"
        f"CN={prefix} Test Root CA\n"
        f"O={org}\n"
        "C=US\n"
        "[v3_ca]\n"
        "basicConstraints=critical,CA:TRUE\n"
        "keyUsage=critical,keyCertSign,cRLSign\n"
        "subjectKeyIdentifier=hash\n",
        encoding="ascii",
    )
    subprocess.run(
        ["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout", str(ca_key), "-out", str(ca_pem),
         "-days", "1", "-config", str(ca_cfg)],
        check=True,
        capture_output=True,
    )

    leaf_key = td / f"{prefix}_leaf.key"
    leaf_csr = td / f"{prefix}_leaf.csr"
    leaf_pem = td / f"{prefix}_leaf.pem"
    leaf_ext = td / f"{prefix}_leaf.ext"
    leaf_ext.write_text(
        "basicConstraints=critical,CA:FALSE\n"
        "keyUsage=critical,digitalSignature\n",
        encoding="ascii",
    )
    subj = leaf_subj if leaf_subj is not None else f"/CN=Software Update/O={org}/C=US"
    subprocess.run(
        ["openssl", "req", "-newkey", "rsa:2048", "-nodes", "-keyout", str(leaf_key), "-out", str(leaf_csr),
         "-subj", subj],
        check=True,
        capture_output=True,
    )
    subprocess.run(
        ["openssl", "x509", "-req", "-in", str(leaf_csr), "-CA", str(ca_pem), "-CAkey", str(ca_key),
         "-CAcreateserial", "-out", str(leaf_pem), "-days", "1", "-extfile", str(leaf_ext)],
        check=True,
        capture_output=True,
    )
    ca_der = base64.b64decode(_pem_to_der_b64(ca_pem))
    ca_sha256 = hashlib.sha256(ca_der).hexdigest()
    return ca_pem, leaf_pem, leaf_key, ca_sha256


def _build_synthetic_xar(
    *,
    payload_bytes: bytes,
    cksum_alg_id: int,
    cksum_style: str,
    payload_style: str,
    sig_mode: str,  # "none", "cms", "rsa"
    sig_certs_b64: list[str] | None = None,
    signer_leaf_pem: Path | None = None,
    signer_leaf_key: Path | None = None,
    signer_ca_pem: Path | None = None,
    tamper_sig: bool = False,
    tamper_toc_ck: bool = False,
    cms_zero_pad: int = 128,
) -> bytes:
    """Construct a complete xar binary with optional CMS or RSA signature over the TOC checksum."""
    ck_size = len(hashlib.new(cksum_style, b"").digest())
    payload_digest = hashlib.new(payload_style, payload_bytes).hexdigest()

    def _make_toc_xml(sig_len: int, payload_off: int) -> bytes:
        sig_xml = ""
        if sig_mode == "cms":
            certs_xml = "".join(f"<X509Certificate>{c}</X509Certificate>" for c in (sig_certs_b64 or []))
            sig_xml = (
                f'<x-signature style="CMS"><offset>{ck_size}</offset><size>{sig_len}</size>'
                f'<KeyInfo xmlns="http://www.w3.org/2000/09/xmldsig#"><X509Data>{certs_xml}</X509Data></KeyInfo>'
                f"</x-signature>"
            )
        elif sig_mode == "rsa":
            certs_xml = "".join(f"<X509Certificate>{c}</X509Certificate>" for c in (sig_certs_b64 or []))
            sig_xml = (
                f'<signature style="RSA"><offset>{ck_size}</offset><size>{sig_len}</size>'
                f'<KeyInfo xmlns="http://www.w3.org/2000/09/xmldsig#"><X509Data>{certs_xml}</X509Data></KeyInfo>'
                f"</signature>"
            )
        return (
            f'<?xml version="1.0" encoding="UTF-8"?>'
            f"<xar><toc>"
            f'<checksum style="{cksum_style}"><offset>0</offset><size>{ck_size}</size></checksum>'
            f"{sig_xml}"
            f'<file id="1"><name>Payload</name><type>file</type><data>'
            f"<offset>{payload_off}</offset><length>{len(payload_bytes)}</length>"
            f"<size>{len(payload_bytes)}</size>"
            f'<archived-checksum style="{payload_style}">{payload_digest}</archived-checksum>'
            f"</data></file></toc></xar>"
        ).encode("utf-8")

    if sig_mode == "none":
        toc_xml = _make_toc_xml(0, ck_size)
        tocz = zlib.compress(toc_xml)
        toc_ck = hashlib.new(cksum_style, tocz).digest()
        if tamper_toc_ck:
            toc_ck = bytes([toc_ck[0] ^ 0xFF]) + toc_ck[1:]
        hdr = struct.pack(">4sHHQQI", b"xar!", 28, 1, len(tocz), len(toc_xml), cksum_alg_id)
        return hdr + tocz + toc_ck + payload_bytes

    # Two-pass slot reservation (identical to real xar/pkgbuild): reserve fixed sig slot size so TOC XML is fixed before signing
    slot_size = 4096 if sig_mode == "cms" else 256
    toc_xml = _make_toc_xml(slot_size, ck_size + slot_size)
    tocz = zlib.compress(toc_xml)
    toc_ck = hashlib.new(cksum_style, tocz).digest()

    with tempfile.TemporaryDirectory(prefix="dk-xar-sign-") as td:
        tdp = Path(td)
        digest_file = tdp / "toc.digest"
        digest_file.write_bytes(toc_ck)
        if sig_mode == "cms":
            sig_der_file = tdp / "sig.der"
            cmd = [
                "openssl", "cms", "-sign", "-binary", "-outform", "DER",
                "-in", str(digest_file),
                "-signer", str(signer_leaf_pem),
                "-inkey", str(signer_leaf_key),
                "-out", str(sig_der_file),
            ]
            if signer_ca_pem is not None:
                cmd.extend(["-certfile", str(signer_ca_pem)])
            subprocess.run(cmd, check=True, capture_output=True)
            sig_raw = sig_der_file.read_bytes()
            assert len(sig_raw) + cms_zero_pad <= slot_size
            # Re-encode TOC XML with exact slot_size = len(sig_raw) + cms_zero_pad? Wait: slot_size is already fixed at 4096,
            # so pad with zeros up to slot_size (exact same pattern as Apple CLT 9216-byte slot!).
            sig_blob = sig_raw + b"\x00" * (slot_size - len(sig_raw))
        else:
            sig_bin_file = tdp / "sig.bin"
            subprocess.run(
                ["openssl", "pkeyutl", "-sign", "-inkey", str(signer_leaf_key),
                 "-in", str(digest_file), "-out", str(sig_bin_file),
                 "-pkeyopt", f"digest:{cksum_style}"],
                check=True,
                capture_output=True,
            )
            sig_blob = sig_bin_file.read_bytes()
            assert len(sig_blob) == slot_size

    if tamper_sig:
        # Flip a byte inside the signature bytes (not the zero padding)
        pos = min(64, len(sig_blob) - 1)
        sig_blob = sig_blob[:pos] + bytes([sig_blob[pos] ^ 0xFF]) + sig_blob[pos + 1:]
    if tamper_toc_ck:
        toc_ck = bytes([toc_ck[0] ^ 0xFF]) + toc_ck[1:]

    hdr = struct.pack(">4sHHQQI", b"xar!", 28, 1, len(tocz), len(toc_xml), cksum_alg_id)
    return hdr + tocz + toc_ck + sig_blob + payload_bytes


class TestFetchMacosSdkSecurity(unittest.TestCase):
    def test_rejects_plaintext_http_and_non_https_urls(self) -> None:
        for bad_url in (
            "http://swcdn.apple.com/content/downloads/foo.pkg",
            "http://example.invalid/catalog.gz",
            "file:///etc/passwd",
            "ftp://swcdn.apple.com/foo.pkg",
        ):
            with self.assertRaises(SystemExit):
                fetch_sdk.validate_https_url(bad_url)
            with self.assertRaises(SystemExit):
                fetch_sdk.fetch_bytes(bad_url)
            with tempfile.TemporaryDirectory() as td:
                with self.assertRaises(SystemExit):
                    fetch_sdk.download_file(bad_url, 10, os.path.join(td, "out.pkg"))

        # Legacy Apple catalog HTTP URLs are upgraded strictly for swcdn.apple.com / *.apple.com; other hosts rejected
        self.assertEqual(
            fetch_sdk.upgrade_apple_catalog_url("http://swcdn.apple.com/content/CLTools_macOSNMOS_SDK.pkg"),
            "https://swcdn.apple.com/content/CLTools_macOSNMOS_SDK.pkg",
        )
        with self.assertRaises(SystemExit):
            fetch_sdk.upgrade_apple_catalog_url("http://evil.example/CLTools_macOSNMOS_SDK.pkg")

    def test_rejects_md5_payload_checksum(self) -> None:
        self.assertNotIn("md5", fetch_sdk.XAR_CHECKSUMS)
        data = b"payload-data"
        md5_hex = hashlib.md5(data).hexdigest()
        with self.assertRaises(SystemExit) as cm:
            fetch_sdk.verify_payload(io.BytesIO(data), 0, len(data), "md5", md5_hex, "test.pkg")
        self.assertIn("unsupported xar checksum style", str(cm.exception))

        # SHA-256 and SHA-512 succeed
        fetch_sdk.verify_payload(io.BytesIO(data), 0, len(data), "sha256", hashlib.sha256(data).hexdigest(), "test.pkg")
        fetch_sdk.verify_payload(io.BytesIO(data), 0, len(data), "sha512", hashlib.sha512(data).hexdigest(), "test.pkg")

    def test_xar_signature_verification_cms_rsa_unsigned_and_tampered(self) -> None:
        payload = b"synthetic-pbzx-payload"
        with tempfile.TemporaryDirectory(prefix="dk-xar-test-") as td:
            tdp = Path(td)
            good_ca, good_leaf, good_key, good_ca_sha = _make_test_ca_and_leaf(tdp, "apple", org="Apple Inc.")
            rogue_ca, rogue_leaf, rogue_key, _rogue_sha = _make_test_ca_and_leaf(tdp, "rogue", org="Apple Inc.")
            nonapple_ca, nonapple_leaf, nonapple_key, nonapple_sha = _make_test_ca_and_leaf(tdp, "other", org="Evil Corp")

            good_certs = [_pem_to_der_b64(good_leaf), _pem_to_der_b64(good_ca)]
            trusted = frozenset({good_ca_sha})

            # 1. Unsigned xar must fail closed
            unsigned = _build_synthetic_xar(
                payload_bytes=payload, cksum_alg_id=3, cksum_style="sha256", payload_style="sha256", sig_mode="none"
            )
            with self.assertRaises(SystemExit) as cm:
                fetch_sdk.xar_payload_info(io.BytesIO(unsigned), label="unsigned.pkg", trusted_root_sha256s=trusted)
            self.assertIn("unsigned xar", str(cm.exception))

            # 2. MD5 xar header (alg id 2) must fail closed
            md5_xar = _build_synthetic_xar(
                payload_bytes=payload, cksum_alg_id=2, cksum_style="md5", payload_style="md5", sig_mode="none"
            )
            with self.assertRaises(SystemExit) as cm:
                fetch_sdk.xar_payload_info(io.BytesIO(md5_xar), label="md5.pkg", trusted_root_sha256s=trusted)
            self.assertIn("unsupported/weak xar header checksum", str(cm.exception))

            # 3. Valid CMS-signed xar anchored to pinned Root CA passes!
            valid_cms = _build_synthetic_xar(
                payload_bytes=payload,
                cksum_alg_id=3,
                cksum_style="sha256",
                payload_style="sha256",
                sig_mode="cms",
                sig_certs_b64=good_certs,
                signer_leaf_pem=good_leaf,
                signer_leaf_key=good_key,
                signer_ca_pem=good_ca,
            )
            off, length, (alg, digest) = fetch_sdk.xar_payload_info(
                io.BytesIO(valid_cms), label="valid-cms.pkg", trusted_root_sha256s=trusted
            )
            self.assertEqual(alg, "sha256")
            self.assertEqual(length, len(payload))
            fetch_sdk.verify_payload(io.BytesIO(valid_cms), off, length, alg, digest, "valid-cms.pkg")

            # 4. Tampered CMS signature fails closed
            bad_cms_sig = _build_synthetic_xar(
                payload_bytes=payload,
                cksum_alg_id=3,
                cksum_style="sha256",
                payload_style="sha256",
                sig_mode="cms",
                sig_certs_b64=good_certs,
                signer_leaf_pem=good_leaf,
                signer_leaf_key=good_key,
                signer_ca_pem=good_ca,
                tamper_sig=True,
            )
            with self.assertRaises(SystemExit):
                fetch_sdk.xar_payload_info(io.BytesIO(bad_cms_sig), label="tampered-cms.pkg", trusted_root_sha256s=trusted)

            # 5. Tampered TOC checksum fails closed
            bad_cms_ck = _build_synthetic_xar(
                payload_bytes=payload,
                cksum_alg_id=3,
                cksum_style="sha256",
                payload_style="sha256",
                sig_mode="cms",
                sig_certs_b64=good_certs,
                signer_leaf_pem=good_leaf,
                signer_leaf_key=good_key,
                signer_ca_pem=good_ca,
                tamper_toc_ck=True,
            )
            with self.assertRaises(SystemExit) as cm:
                fetch_sdk.xar_payload_info(io.BytesIO(bad_cms_ck), label="tampered-ck.pkg", trusted_root_sha256s=trusted)
            self.assertIn("TOC checksum mismatch", str(cm.exception))

            # 6. Rogue CA CMS signature fails closed even if trusted Root CA cert is stuffed into KeyInfo!
            rogue_cms = _build_synthetic_xar(
                payload_bytes=payload,
                cksum_alg_id=3,
                cksum_style="sha256",
                payload_style="sha256",
                sig_mode="cms",
                sig_certs_b64=[_pem_to_der_b64(rogue_leaf), _pem_to_der_b64(good_ca)],
                signer_leaf_pem=rogue_leaf,
                signer_leaf_key=rogue_key,
                signer_ca_pem=rogue_ca,
            )
            with self.assertRaises(SystemExit):
                fetch_sdk.xar_payload_info(io.BytesIO(rogue_cms), label="rogue-cms.pkg", trusted_root_sha256s=trusted)

            # 7. Non-Apple subject fails closed when require_apple_org=True
            nonapple_cms = _build_synthetic_xar(
                payload_bytes=payload,
                cksum_alg_id=3,
                cksum_style="sha256",
                payload_style="sha256",
                sig_mode="cms",
                sig_certs_b64=[_pem_to_der_b64(nonapple_leaf), _pem_to_der_b64(nonapple_ca)],
                signer_leaf_pem=nonapple_leaf,
                signer_leaf_key=nonapple_key,
                signer_ca_pem=nonapple_ca,
            )
            with self.assertRaises(SystemExit) as cm:
                fetch_sdk.xar_payload_info(
                    io.BytesIO(nonapple_cms),
                    label="nonapple.pkg",
                    trusted_root_sha256s=frozenset({nonapple_sha}),
                    require_apple_org=True,
                )
            self.assertIn("non-Apple subject", str(cm.exception))

            # 8. Valid RSA-signed xar passes, tampered RSA fails closed
            valid_rsa = _build_synthetic_xar(
                payload_bytes=payload,
                cksum_alg_id=3,
                cksum_style="sha256",
                payload_style="sha256",
                sig_mode="rsa",
                sig_certs_b64=good_certs,
                signer_leaf_pem=good_leaf,
                signer_leaf_key=good_key,
            )
            off_r, len_r, (alg_r, dig_r) = fetch_sdk.xar_payload_info(
                io.BytesIO(valid_rsa), label="valid-rsa.pkg", trusted_root_sha256s=trusted
            )
            fetch_sdk.verify_payload(io.BytesIO(valid_rsa), off_r, len_r, alg_r, dig_r, "valid-rsa.pkg")

            bad_rsa = _build_synthetic_xar(
                payload_bytes=payload,
                cksum_alg_id=3,
                cksum_style="sha256",
                payload_style="sha256",
                sig_mode="rsa",
                sig_certs_b64=good_certs,
                signer_leaf_pem=good_leaf,
                signer_leaf_key=good_key,
                tamper_sig=True,
            )
            with self.assertRaises(SystemExit):
                fetch_sdk.xar_payload_info(io.BytesIO(bad_rsa), label="bad-rsa.pkg", trusted_root_sha256s=trusted)

    def test_signer_subject_rejects_spoofed_rdns_and_multi_signer_pem(self) -> None:
        openssl = fetch_sdk._find_openssl()
        with tempfile.TemporaryDirectory(prefix="dk-subj-test-") as td:
            tdp = Path(td)
            _, good_leaf, _, _ = _make_test_ca_and_leaf(tdp, "good", org="Apple Inc.")
            _, spoof_cn_leaf, _, _ = _make_test_ca_and_leaf(
                tdp, "spoof_cn", org="Evil LLC", leaf_subj="/CN=Evil O = Apple Inc./O=Evil LLC/C=US"
            )
            _, spoof_prefix_leaf, _, _ = _make_test_ca_and_leaf(
                tdp, "spoof_prefix", org="Evil LLC", leaf_subj="/CN=Evil/O=Apple Inc. Evil Corp/C=US"
            )
            _, attacker_leaf, _, _ = _make_test_ca_and_leaf(
                tdp, "attacker2", org="Evil Corp", leaf_subj="/CN=Attacker/O=Evil Corp/C=US"
            )

            # Genuine Apple Inc. RDN passes
            fetch_sdk._check_apple_signer_subject(openssl, str(good_leaf), "good.pkg")

            # Spoofed CN containing "O = Apple Inc." must fail closed
            with self.assertRaises(SystemExit) as cm1:
                fetch_sdk._check_apple_signer_subject(openssl, str(spoof_cn_leaf), "spoof-cn.pkg")
            self.assertIn("non-Apple subject", str(cm1.exception))

            # Spoofed O with prefix "Apple Inc. Evil Corp" must fail closed
            with self.assertRaises(SystemExit) as cm2:
                fetch_sdk._check_apple_signer_subject(openssl, str(spoof_prefix_leaf), "spoof-prefix.pkg")
            self.assertIn("non-Apple subject", str(cm2.exception))

            # Multi-signer PEM where 1st cert is Apple Inc. and 2nd cert is attacker must fail closed
            multi_pem = tdp / "multi-signer.pem"
            multi_pem.write_text(
                good_leaf.read_text(encoding="ascii") + "\n" + attacker_leaf.read_text(encoding="ascii"),
                encoding="ascii",
            )
            with self.assertRaises(SystemExit) as cm3:
                fetch_sdk._check_apple_signer_subject(openssl, str(multi_pem), "multi.pkg")
            self.assertIn("signer #1", str(cm3.exception))

            # Empty PEM must fail closed
            empty_pem = tdp / "empty.pem"
            empty_pem.write_text("", encoding="ascii")
            with self.assertRaises(SystemExit) as cm4:
                fetch_sdk._check_apple_signer_subject(openssl, str(empty_pem), "empty.pkg")
            self.assertIn("no X.509 certificate", str(cm4.exception))

    def test_xar_toc_zip_bomb_exits_cleanly_via_system_exit(self) -> None:
        # 65 MiB of zeros compresses to ~65 KiB, exceeding MAX_TOC_UNCOMPRESSED (64 MiB).
        # Declare toc_u = 1024 in the xar header so the header check passes and bounded zlib catches the bomb!
        bomb_raw = b"\x00" * (fetch_sdk.MAX_TOC_UNCOMPRESSED + (1 << 20))
        bomb_z = zlib.compress(bomb_raw, level=9)
        self.assertLess(len(bomb_z), 1 << 20)
        hdr = struct.pack(">4sHHQQI", b"xar!", 28, 1, len(bomb_z), 1024, 3)
        with self.assertRaises(SystemExit) as cm:
            fetch_sdk.verify_xar_toc_and_signature(io.BytesIO(hdr + bomb_z), label="zipbomb.pkg")
        self.assertIn("exceeds safety limit", str(cm.exception))


class TestAppleInputsCleanupFailClosed(unittest.TestCase):
    def test_cleanup_py_exits_nonzero_on_exception_or_surviving_path(self) -> None:
        with tempfile.TemporaryDirectory(prefix="dk-clean-py-") as td:
            root = Path(td)
            home = root / "home"
            home.mkdir()
            target = root / "staged-sdk"
            target.mkdir()
            (target / "MacOSX.sdk").write_text("sdk", encoding="utf-8")

            env_override = {
                "HOME": str(home),
                "XDG_CONFIG_HOME": str(home / ".config"),
                "XDG_CACHE_HOME": str(home / ".cache"),
            }
            # 1. When secure_rmtree raises PermissionError, cleanup.py must fail closed (rc=1)
            with mock.patch.dict(os.environ, env_override, clear=False), \
                 mock.patch.object(Path, "home", return_value=home), \
                 mock.patch.object(cleanup_mod, "secure_rmtree", side_effect=PermissionError("locked")):
                err = io.StringIO()
                with contextlib.redirect_stderr(err):
                    rc = cleanup_mod.main([str(target)])
                self.assertEqual(rc, 1)
                self.assertIn("failed to remove", err.getvalue())

            # 2. When secure_rmtree returns silently without deleting an existing path, cleanup.py still fails closed (rc=1)
            with mock.patch.dict(os.environ, env_override, clear=False), \
                 mock.patch.object(Path, "home", return_value=home), \
                 mock.patch.object(cleanup_mod, "secure_rmtree", return_value=None):
                err = io.StringIO()
                with contextlib.redirect_stderr(err):
                    rc = cleanup_mod.main([str(target)])
                self.assertEqual(rc, 1)
                self.assertIn("still exists", err.getvalue())

            # 3. Real removal succeeds and exits 0
            with mock.patch.dict(os.environ, env_override, clear=False), \
                 mock.patch.object(Path, "home", return_value=home):
                rc = cleanup_mod.main([str(target)])
                self.assertEqual(rc, 0)
                self.assertFalse(target.exists())

    @unittest.skipIf(os.name == "nt", "POSIX bash cleanup test")
    def test_cleanup_sh_exits_nonzero_when_target_cannot_be_removed(self) -> None:
        script = REPO_ROOT / "scripts/apple-inputs/cleanup.sh"
        with tempfile.TemporaryDirectory(prefix="dk-clean-sh-") as td:
            root = Path(td)
            home = root / "home"
            home.mkdir()
            target = root / "undeletable-sdk"
            target.mkdir()
            (target / "secret.p12").write_text("cert", encoding="utf-8")

            # Shadow `rm` and `sudo` in a temporary bin dir so the test works even when running as uid=0.
            fake_bin = root / "bin"
            fake_bin.mkdir()
            fake_rm = fake_bin / "rm"
            fake_rm.write_text("#!/usr/bin/env bash\nexit 1\n", encoding="utf-8")
            fake_rm.chmod(0o755)
            fake_sudo = fake_bin / "sudo"
            fake_sudo.write_text("#!/usr/bin/env bash\nexit 1\n", encoding="utf-8")
            fake_sudo.chmod(0o755)

            env = {
                "PATH": f"{fake_bin}:{os.environ.get('PATH', '/usr/bin:/bin')}",
                "HOME": str(home),
                "XDG_CONFIG_HOME": str(home / ".config"),
                "XDG_CACHE_HOME": str(home / ".cache"),
            }
            res_fail = subprocess.run([str(script), str(target)], env=env, capture_output=True, text=True)
            self.assertNotEqual(res_fail.returncode, 0)
            self.assertIn("failed to scrub", res_fail.stderr)
            self.assertTrue(target.exists())

            # With real PATH, cleanup.sh removes the target and exits 0
            env_real = {
                "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
                "HOME": str(home),
                "XDG_CONFIG_HOME": str(home / ".config"),
                "XDG_CACHE_HOME": str(home / ".cache"),
            }
            res_ok = subprocess.run([str(script), str(target)], env=env_real, capture_output=True, text=True)
            self.assertEqual(res_ok.returncode, 0, res_ok.stderr)
            self.assertFalse(target.exists())


class TestPolicyAndContracts(unittest.TestCase):
    def test_free_runner_policy_and_repo_contracts_pass(self) -> None:
        r1 = subprocess.run(
            [sys.executable, str(REPO_ROOT / "scripts/check-free-runner-policy.py")],
            cwd=str(REPO_ROOT),
            capture_output=True,
            text=True,
        )
        self.assertEqual(r1.returncode, 0, r1.stdout + r1.stderr)
        self.assertIn("Free-runner policy OK", r1.stdout)

        r2 = subprocess.run(
            [sys.executable, str(REPO_ROOT / "scripts/validate-repo-contracts.py")],
            cwd=str(REPO_ROOT),
            capture_output=True,
            text=True,
        )
        self.assertEqual(r2.returncode, 0, r2.stdout + r2.stderr)
        self.assertIn("Repo contracts OK", r2.stdout)

    def test_free_runner_policy_allows_arm64_and_rejects_paid_or_macos(self) -> None:
        policy_mod = _load_module("free_runner_policy_test", "scripts/check-free-runner-policy.py")
        self.assertEqual(
            policy_mod.ALLOWED_RUNNERS,
            {"ubuntu-24.04", "ubuntu-24.04-arm", "windows-2025", "windows-11-arm"},
        )
        # Verify disallowed runners fail closed via real policy script execution
        for bad_runner in (
            "macos-15",
            "macos-latest",
            "ubuntu-24.04-xl",
            "ubuntu-latest-large",
            "self-hosted",
            "${{ matrix.os }}",
            ["ubuntu-24.04"],
        ):
            with tempfile.TemporaryDirectory(prefix="dk-policy-neg-") as td:
                wf_dir = Path(td) / ".github" / "workflows"
                wf_dir.mkdir(parents=True)
                wf_data = {
                    "name": "bad",
                    "on": "workflow_dispatch",
                    "jobs": {"j": {"runs-on": bad_runner, "steps": [{"run": "echo hi"}]}},
                }
                (wf_dir / "bad.yml").write_text(yaml.safe_dump(wf_data), encoding="utf-8")
                res = subprocess.run(
                    [sys.executable, str(REPO_ROOT / "scripts/check-free-runner-policy.py")],
                    cwd=td,
                    capture_output=True,
                    text=True,
                )
                self.assertNotEqual(res.returncode, 0, f"Policy failed to reject disallowed runner {bad_runner!r}")

        # Verify all 4 official free runners pass
        with tempfile.TemporaryDirectory(prefix="dk-policy-pos-") as td:
            wf_dir = Path(td) / ".github" / "workflows"
            wf_dir.mkdir(parents=True)
            wf_data = {
                "name": "good",
                "on": "workflow_dispatch",
                "jobs": {
                    f"j{i}": {"runs-on": r, "steps": [{"run": "echo ok"}]}
                    for i, r in enumerate(sorted(policy_mod.ALLOWED_RUNNERS))
                },
            }
            (wf_dir / "good.yml").write_text(yaml.safe_dump(wf_data), encoding="utf-8")
            res = subprocess.run(
                [sys.executable, str(REPO_ROOT / "scripts/check-free-runner-policy.py")],
                cwd=td,
                capture_output=True,
                text=True,
            )
            self.assertEqual(res.returncode, 0, res.stdout + res.stderr)


class TestMegaWaveM8CIAndSupplyChain(unittest.TestCase):
    def test_zero_cache_key_collisions_and_no_always_cache_poisoning(self) -> None:
        save_keys: dict[str, list[str]] = {}
        always_poison: list[str] = []
        for path in _all_workflow_files():
            data = yaml.safe_load(path.read_text(encoding="utf-8")) or {}
            for ctx, step in _iter_steps(data):
                u = str(step.get("uses") or "")
                if u.startswith("actions/cache@") or u.startswith("actions/cache/save@"):
                    key = str((step.get("with") or {}).get("key") or "")
                    save_keys.setdefault(key, []).append(f"{path.name}:{ctx}")
                    cond = str(step.get("if") or "")
                    if u.startswith("actions/cache/save@") and "always()" in cond and "github.run_id" not in key:
                        always_poison.append(f"{path.name}:{ctx} key={key!r} if={cond!r}")
        collisions = {k: v for k, v in save_keys.items() if len(v) > 1}
        self.assertEqual(collisions, {}, f"Found CI cache save key collisions: {collisions}")
        self.assertEqual(always_poison, [], f"Found cache/save using always() on immutable key: {always_poison}")

    def test_mtlvk_diag_hygiene(self) -> None:
        allowed_bench = {
            "benchmark-abba.yml",
            "sim-smoothness-bench.yml",
            "windows-perf-parity.yml",
            "dual-os-e2e-benchmark.yml",
        }
        for path in _all_workflow_files() + _all_action_files():
            txt = path.read_text(encoding="utf-8")
            self.assertNotIn("MTLVK_DIAGNOSTICS", txt, f"{path.name} must not reference dead MTLVK_DIAGNOSTICS")
            for ln, line in enumerate(txt.splitlines(), 1):
                if "MTLVK_DIAG" in line:
                    self.assertIn(
                        path.name,
                        allowed_bench,
                        f"{path.name}:{ln} sets MTLVK_DIAG outside benchmark workflows: {line.strip()}",
                    )
                    self.assertNotRegex(
                        line,
                        r"MTLVK_DIAG\s*[:=]\s*['\"]?(?!none\b)[A-Za-z0-9_-]+",
                        f"{path.name}:{ln} sets non-none MTLVK_DIAG: {line.strip()}",
                    )

    def test_release_pipeline_atomic_slsa_cosign_sbom_signpath_and_parallelism(self) -> None:
        rel_txt = (REPO_ROOT / ".github/workflows/release.yml").read_text(encoding="utf-8")
        rel = yaml.safe_load(rel_txt)
        jobs = rel["jobs"]

        # Parallel release jobs (Wave P + Wave Q)
        for jid in (
            "build",
            "build-darwinkit-cli",
            "build-windows-bundle",
            "build-windows-arm64",
            "build-windows-simrootfs",
            "publish",
        ):
            self.assertIn(jid, jobs, f"release.yml missing expected job {jid!r}")
        self.assertEqual(jobs["build-windows-arm64"]["runs-on"], "windows-11-arm")
        # build-darwinkit-cli consumes xtool-appdir + x86sim from build (B1), while Windows jobs run in parallel
        self.assertEqual(jobs["build-darwinkit-cli"].get("needs"), ["build"])
        self.assertNotIn("needs", jobs["build-windows-bundle"])
        self.assertNotIn("needs", jobs["build-windows-arm64"])
        # SignPath submission requires actions: read on Windows release jobs (H6)
        self.assertEqual((jobs["build-windows-bundle"].get("permissions") or {}).get("actions"), "read")
        self.assertEqual((jobs["build-windows-arm64"].get("permissions") or {}).get("actions"), "read")

        # engine-build.yml parallelizes xtool and engine-parts
        eb = yaml.safe_load((REPO_ROOT / ".github/workflows/engine-build.yml").read_text(encoding="utf-8"))
        self.assertNotIn("needs", eb["jobs"]["xtool"])
        self.assertNotIn("needs", eb["jobs"]["engine-parts"])
        self.assertEqual(set(eb["jobs"]["appimage"]["needs"]), {"xtool", "engine-parts"})

        # Supply chain permissions & pinned tools in release.yml
        pub_perms = jobs["publish"]["permissions"]
        self.assertEqual(pub_perms.get("id-token"), "write")
        self.assertEqual(pub_perms.get("attestations"), "write")
        self.assertEqual(pub_perms.get("contents"), "write")

        for required_token in (
            "actions/attest-build-provenance@4d101475d8b20a2381f78447822ac1eab6504dd8",
            "actions/attest@1e69f48acb82d1966a394da916b4c1698aa569d6",
            "sigstore/cosign-installer@881c63bd87e38389154debd8331404ce7ca8a3ab",
            "anchore/sbom-action@dfcb83b97731532d72be422cbc51ee64adb6fd56",
            "signpath/github-action-submit-signing-request@f6fab66967157cd0cb21458b70a4dcf0d0c273eb",
            "vars.SIGNPATH_PROJECT_SLUG != ''",
            "artifact-configuration-slug:",
            "windows-portable-zip",
            "SOURCE_DATE_EPOCH",
            "cargo auditable build",
            "engine/build/release/cli-bundle.sh",
            "--xtool-appdir",
            "--x86sim-bin",
            "engine/build/release/release-manifest.py generate",
            "engine/build/release/release-manifest.py verify-local",
            "engine/build/release/release-manifest.py verify-urls",
            "packaging/generate-sbom.py",
            "-source.cdx.json",
            "-source.spdx.json",
            "engine/tools/win-tools/Cargo.toml",
            "engine/tools/win-kernel/build-kernel.sh",
            "release-manifest.json",
            "darwinkit-release-published",
            "Post-publish HTTP-200 CDN visibility verification",
        ):
            self.assertIn(required_token, rel_txt, f"release.yml missing required Wave P/Q token: {required_token!r}")
        # Deprecated actions/attest-sbom replaced by unified actions/attest (L15)
        self.assertNotIn("actions/attest-sbom@", rel_txt)
        # SignPath must not set skip-decompress: 'true' on GitHub-wrapped artifact zips & must verify Authenticode (MEDIUM-1)
        self.assertNotIn("skip-decompress: 'true'", rel_txt)
        self.assertGreaterEqual(rel_txt.count("Get-AuthenticodeSignature"), 2)
        # Cosign must sign SHA256SUMS BEFORE release-manifest.py generate so cosign_bundle_url is populated (LOW-1)
        idx_cosign_sums = rel_txt.index("cosign sign-blob --yes --bundle dist/SHA256SUMS.sigstore.json dist/SHA256SUMS")
        idx_manifest_gen = rel_txt.index("engine/build/release/release-manifest.py generate")
        idx_cosign_manifest = rel_txt.index(
            "cosign sign-blob --yes --bundle dist/release-manifest.json.sigstore.json dist/release-manifest.json"
        )
        self.assertLess(idx_cosign_sums, idx_manifest_gen)
        self.assertLess(idx_manifest_gen, idx_cosign_manifest)

    def test_wave_o2_to_t_workflows_actions_and_seam_d_contracts(self) -> None:
        # benchmark-abba.yml unified 150s ABBA + real fault/crash/oscillation/M3 env scrub + 0-fault gate (B3, L16)
        abba_txt = (REPO_ROOT / ".github/workflows/benchmark-abba.yml").read_text(encoding="utf-8")
        abba_data = yaml.safe_load(abba_txt)
        abba_on = abba_data.get("on") or abba_data.get(True)
        fid_opts = abba_on["workflow_dispatch"]["inputs"]["fidelity"]["options"]
        self.assertNotIn("standard", fid_opts, "benchmark-abba.yml must not mislabel fast (2x) as standard (3x)")
        for tok in (
            "arm_b_direct_vkmtl=all",
            "MTLVK_DIAG: none",
            "B - A",
            "STRICT 0-FAULT GATE",
            "oscillation_events",
            "LP_NATIVE_VECTOR_WIDTH",
            "LP_NUM_THREADS",
            "MTLVK_VRAM_TARGETS",
            "MTLVK_DRAW_STATS",
            "MTLVK_LOG_PASSES",
            "MTLVK_QUAD_DIAG",
            "SIMFB_RING_LINUX",
            "X86SIM_METAL",
            "count_dmesg_faults",
            'data.get("guest_crashes"',
        ):
            self.assertIn(tok, abba_txt, f"benchmark-abba.yml missing {tok!r}")

        # Verify bench-sim-smoothness.py collects pre-delete guest CrashReporter logs (HIGH-2)
        bench_mod = _load_module("bench_sim_smoothness_test", "scripts/bench-sim-smoothness.py")
        with tempfile.TemporaryDirectory(prefix="dk-bench-crash-") as td:
            crash_dir = Path(td) / "var" / "device-a64-abba-a1" / "data" / "Library" / "Logs" / "DiagnosticReports"
            crash_dir.mkdir(parents=True)
            (crash_dir / "SpringBoard-2026-01-01.ips").write_text('{"bug_type":"309"}\n', encoding="utf-8")
            (crash_dir / "ignored.txt").write_text("not a crash\n", encoding="utf-8")
            with mock.patch.dict(os.environ, {"X86SIM_DATA": td}, clear=False):
                found = bench_mod.collect_guest_crashes("abba-a1")
            self.assertEqual(len(found), 1)
            self.assertTrue(found[0].endswith("SpringBoard-2026-01-01.ips"))

        # setup-toolchain supports cli-only, multi-tier cache with old-archive pruning, fail-closed xtool on Linux & Windows, and windows-11-arm detection (M12, LOW-2)
        st_data = yaml.safe_load((REPO_ROOT / "actions/setup-toolchain/action.yml").read_text(encoding="utf-8"))
        st_inputs = st_data["inputs"]
        for inp in (
            "install_mode",
            "enable_cache",
            "darwinkit_cli_name",
            "darwinkit_cli_sha256",
            "darwinkit_windows_arm64_zip_name",
            "darwinkit_windows_arm64_sha256",
        ):
            self.assertIn(inp, st_inputs, f"setup-toolchain missing input {inp!r}")
        st_txt = (REPO_ROOT / "actions/setup-toolchain/action.yml").read_text(encoding="utf-8")
        self.assertIn("actions/cache@0057852bfaa89a56745cba8c7296529d2fc39830", st_txt)
        self.assertIn("windows-11-arm", st_txt)
        self.assertIn("has no xtool binary", st_txt)
        self.assertIn(r"has no bin\xtool.exe binary", st_txt)
        self.assertIn('rm -f "$cache_dir"/darwinkit-cli-*.tar.zst', st_txt)

        # windows-release-ux.yml triggers on shim, pkgtools & win-tools (H7, PR #145 parity)
        w6_txt = (REPO_ROOT / ".github/workflows/windows-release-ux.yml").read_text(encoding="utf-8")
        w6_data = yaml.safe_load(w6_txt)
        w6_on = w6_data.get("on") or w6_data.get(True)
        for ev in ("push", "pull_request"):
            paths = w6_on[ev]["paths"]
            self.assertIn("engine/tools/shim/**", paths)
            self.assertIn("engine/tools/pkgtools/**", paths)
            self.assertIn("engine/tools/win-tools/**", paths)
        self.assertIn("engine/tools/win-tools/Cargo.toml", w6_txt)

        # build-guest-shims.yml includes simstubd/simhw/libsimml/hotreload/simswt, skips simswt under all without swiftc (HIGH-1) & scopes --stamp (H8)
        shims_txt = (REPO_ROOT / ".github/workflows/build-guest-shims.yml").read_text(encoding="utf-8")
        self.assertIn("engine/build/release/check-shim-freshness.py --stamp", shims_txt)
        self.assertIn("ios tvos watchos xros", shims_txt)
        for shim_name in ("simstubd", "simhw", "libsimml", "hotreload", "simswt"):
            self.assertIn(shim_name, shims_txt)
        self.assertIn('[[ "$SHIMS" == "all" && "$t" == "simswt" && ! -x engine/sdks/swift-6.4.2/usr/bin/swiftc ]]', shims_txt)
        self.assertIn('--shims "${built_targets[@]}" --platforms "${built_platforms[@]}"', shims_txt)

        # engine-ci.yml wires M1/M4/M5/M6 Seam D Rust & C/C++ suites (H7, MEDIUM-2, LOW-3)
        eci_txt = (REPO_ROOT / ".github/workflows/engine-ci.yml").read_text(encoding="utf-8")
        eci_data = yaml.safe_load(eci_txt)
        self.assertIn("cpp-frontier-tests", eci_data["jobs"])
        for tok in (
            "engine/build/release/check-shim-freshness.py --check",
            "engine/tools/metalc/Cargo.toml",
            "engine/tools/cache-sidecar/Cargo.toml",
            "engine/linux/mlrt/Cargo.toml",
            "engine/tools/win-tools/Cargo.toml",
            "engine/tests/fuzz/Cargo.toml",
            "engine/tests/arm64jit",
            "engine/tests/ipc_bench",
            "engine/tests/fuzz",
            "engine/linux/a64native",
            "engine/tests/simhw/storekit_jws_test.c",
            "engine/host/simhw/simhw_jws.c",
        ):
            self.assertIn(tok, eci_txt, f"engine-ci.yml missing Seam D path {tok!r}")

        ss_txt = (REPO_ROOT / ".github/workflows/starter-smoke.yml").read_text(encoding="utf-8")
        self.assertIn("engine/build/release/check-shim-freshness.py --check", ss_txt)

        # windows-arm64-plane1.yml (H7)
        wa_txt = (REPO_ROOT / ".github/workflows/windows-arm64-plane1.yml").read_text(encoding="utf-8")
        wa_data = yaml.safe_load(wa_txt)
        self.assertEqual(wa_data["jobs"]["windows-arm64-plane1"]["runs-on"], "windows-11-arm")
        self.assertIn("engine/tools/win-tools/Cargo.toml", wa_txt)

        # windows-sim-parity.yml & windows-perf-parity.yml support unified win-kernel/build-kernel.sh (M14)
        w4_txt = (REPO_ROOT / ".github/workflows/windows-sim-parity.yml").read_text(encoding="utf-8")
        w5_txt = (REPO_ROOT / ".github/workflows/windows-perf-parity.yml").read_text(encoding="utf-8")
        self.assertIn("engine/tools/win-kernel/build-kernel.sh", w4_txt)
        self.assertIn("engine/tools/win-kernel/build-kernel.sh", w5_txt)

        # arm64-silicon-verify.yml (E16 + E3 + E13 on ubuntu-24.04-arm + ubuntu-24.04) (B4, M10, HIGH-3)
        a64_txt = (REPO_ROOT / ".github/workflows/arm64-silicon-verify.yml").read_text(encoding="utf-8")
        a64_data = yaml.safe_load(a64_txt)
        self.assertEqual(a64_data["jobs"]["e16-a64diff-arm64-oracle"]["runs-on"], "ubuntu-24.04-arm")
        self.assertEqual(a64_data["jobs"]["e16-a64diff-x86-dynarmic"]["runs-on"], "ubuntu-24.04")
        self.assertEqual(a64_data["jobs"]["e3-a64native-micro-runner"]["runs-on"], "ubuntu-24.04-arm")
        self.assertEqual(a64_data["jobs"]["e13-metalc-arm64-native"]["runs-on"], "ubuntu-24.04-arm")
        self.assertNotRegex(
            a64_txt,
            r"submodules\.sh[^\n]*engine/external/dynarmic",
            "submodules.sh already cds into engine/; pass external/dynarmic",
        )
        for tok in (
            "engine/build/submodules.sh --depth 1 --jobs 8 external/dynarmic",
            "-DA64DIFF_WITH_DYNARMIC=ON",
            "^A64DIFF_WITH_DYNARMIC:BOOL=ON$",
            "oracle.bin",
            "--require-dynarmic",
            "diff-report-canonical.json",
            "diff-report-strict.json",
            "engine/tools/a64diff",
            "engine/linux/a64native",
            "a64native_microbench",
            '--json --out "$out_dir/e3-summary.json"',
            "sud_gate_lt_3us",
            "speedup_gate_ge_5x",
            "checksum_match",
            "engine/tools/metalc/Cargo.toml",
            "darwinkit-metalc",
            "DKSV",
            "180",
        ):
            self.assertIn(tok, a64_txt, f"arm64-silicon-verify.yml missing {tok!r}")

        # canary-farm.yml explicit M2 flags & cli-only vs live handling (H9)
        cf_txt = (REPO_ROOT / ".github/workflows/canary-farm.yml").read_text(encoding="utf-8")
        cf_data = yaml.safe_load(cf_txt)
        cf_on = cf_data.get("on") or cf_data.get(True)
        self.assertIn("schedule", cf_on)
        self.assertIn("workflow_dispatch", cf_on)
        self.assertEqual(cf_data["jobs"]["canary-farm"]["runs-on"], "ubuntu-24.04")
        for tok in (
            "tests/canary/run-canary.py --self-test",
            "--tier",
            "--timeout",
            "--json-out",
            "--junit-out",
            "--filter",
            "--validate-only",
            "--dry-run",
        ):
            self.assertIn(tok, cf_txt, f"canary-farm.yml missing {tok!r}")
        self.assertNotIn('if "--tier" in help_out', cf_txt)


if __name__ == "__main__":
    unittest.main()
