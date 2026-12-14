#!/usr/bin/env python3
"""Guest-side verification helpers for Wave W4 Windows SimBackend E2E CI.

Runs inside the isolated `darwinkit-runtime` guest via `wsl.exe -- python3 ...`
so PowerShell never interpolates `$1/$2` or injects CRLF into inline bash blocks.
"""
from __future__ import annotations

import glob
import os
from pathlib import Path
import re
import sys


def cmd_post_boot(dev: str) -> int:
    # 1. Print guest memory summary and assert zero swap used.
    mem: dict[str, int] = {}
    with open("/proc/meminfo", "r", encoding="utf-8") as mf:
        for line in mf:
            parts = line.split()
            if len(parts) >= 2:
                key = parts[0].rstrip(":")
                if key in ("MemAvailable", "AnonPages", "SwapTotal", "SwapFree"):
                    mem[key] = int(parts[1]) // 1024

    swap_used = max(0, mem.get("SwapTotal", 0) - mem.get("SwapFree", 0))
    print("Guest meminfo after boot:")
    for k in ("MemAvailable", "AnonPages", "SwapTotal", "SwapFree"):
        print(f"  {k}: {mem.get(k, 0)}M")
    print(f"  SwapUsed: {swap_used}M")
    if swap_used > 0:
        print(f"ERROR: guest swap used ({swap_used}M) > 0", file=sys.stderr)
        return 1

    # 2. Locate the device boot log and verify native dyldcache XPC extraction.
    candidates: list[str] = []
    for base in ("/var/lib/darwinkit/cache", "/var/lib/darwinkit/data"):
        for depth_pat in (f"*boot*{dev}*.log", f"*/*boot*{dev}*.log", f"*/*/*boot*{dev}*.log"):
            candidates.extend(glob.glob(os.path.join(base, depth_pat)))
    candidates = sorted(set(candidates))
    if not candidates:
        print(f"ERROR: boot log for '{dev}' not found under /var/lib/darwinkit/{{cache,data}}", file=sys.stderr)
        return 1

    log_path = candidates[0]
    print(f"Checking boot log: {log_path}")
    text = Path(log_path).read_text(encoding="utf-8", errors="replace")

    interesting_re = re.compile(r"extracted |extracting |falling back to ipsw|XPC frameworks|mtlvk up")
    for ln in text.splitlines():
        if interesting_re.search(ln):
            print(f"  {ln}")

    needle = "extracted /System/Library/Frameworks/Metal.framework/Metal from the dyld cache"
    if needle not in text:
        print(f"ERROR: expected native dyldcache line missing: {needle}", file=sys.stderr)
        return 1
    if "falling back to ipsw" in text:
        print("ERROR: boot fell back to ipsw instead of native dyldcache extraction", file=sys.stderr)
        return 1

    print("Post-boot memory & native dyldcache XPC verification: PASS")
    return 0


def _version_key(path: str) -> tuple[int, ...]:
    nums = re.findall(r"\d+", os.path.basename(path))
    return tuple(int(n) for n in nums)


def cmd_link_metal_sdks(xcode_guest_root: str) -> int:
    platforms = [
        ("MacOSX.platform", "MacOSX[0-9]*.sdk", "MacOSX.sdk"),
        ("iPhoneSimulator.platform", "iPhoneSimulator[0-9]*.sdk", "iPhoneSimulator.sdk"),
    ]
    bundle_root = Path("/var/lib/darwinkit/xdg-config/swiftpm/swift-sdks/darwin.artifactbundle/Developer/Platforms")
    for plat, pat, link_name in platforms:
        sdk_dir = os.path.join(xcode_guest_root, "Contents/Developer/Platforms", plat, "Developer/SDKs")
        matches = sorted(glob.glob(os.path.join(sdk_dir, pat)), key=_version_key)
        if not matches:
            print(f"ERROR: no SDK matching {pat} found under {sdk_dir}", file=sys.stderr)
            return 1
        target = matches[-1]
        dst_dir = bundle_root / plat / "Developer/SDKs"
        dst_dir.mkdir(parents=True, exist_ok=True)
        link_path = dst_dir / link_name
        if link_path.is_symlink() or link_path.exists():
            link_path.unlink()
        link_path.symlink_to(target)
        print(f"Linked {link_path} -> {target}")
    return 0


def main() -> int:
    if len(sys.argv) < 2:
        print("usage: w4-guest-checks.py <post-boot <dev> | link-metal-sdks <xcode_guest_root>>", file=sys.stderr)
        return 2
    cmd = sys.argv[1]
    if cmd == "post-boot":
        return cmd_post_boot(sys.argv[2] if len(sys.argv) > 2 else "ci-dev")
    if cmd == "link-metal-sdks":
        root = sys.argv[2] if len(sys.argv) > 2 else "/mnt/d/dk/Xcode.app"
        return cmd_link_metal_sdks(root)
    print(f"unknown subcommand: {cmd}", file=sys.stderr)
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
