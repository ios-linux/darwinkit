#!/usr/bin/env python3
"""Audit a repository and recommend the exact ios-on-linux SDK mode and Actions workflow."""
from __future__ import annotations

import json
import re
import sys
from pathlib import Path

MACOS_FRAMEWORKS = [
    "AppKit",
    "ApplicationServices",
    "Security",
    "ServiceManagement",
    "Cocoa",
    "IOKit",
    "SystemConfiguration",
    "CommonCrypto",
    "bsm/libbsm.h",
]
IOS_FRAMEWORKS = ["UIKit", "SwiftUI", "ARKit", "PassKit", "StoreKit", "WidgetKit"]


def scan_repo(root: Path) -> dict:
    stack: set[str] = set()
    macos_fw: set[str] = set()
    ios_fw: set[str] = set()

    for p in root.rglob("*"):
        if any(part in {".git", "target", "node_modules", ".build", "DerivedData"} for part in p.parts):
            continue
        name = p.name
        if name == "Package.swift":
            stack.add("swiftpm")
        elif name == "xtool.yml":
            stack.add("xtool")
        elif name.endswith(".xcodeproj") or name.endswith(".xcworkspace"):
            stack.add("xcode")
        elif name == "Cargo.toml":
            stack.add("rust-cargo")
        elif name == "tauri.conf.json":
            stack.add("tauri")
        elif name == "CMakeLists.txt":
            stack.add("cmake")
        elif name in {"build.gradle", "build.gradle.kts"}:
            stack.add("gradle-kmp")
        elif name == "pubspec.yaml":
            stack.add("flutter")

        if p.is_file() and p.suffix in {".m", ".mm", ".h", ".c", ".cpp", ".swift", ".rs", ".toml"}:
            try:
                text = p.read_text(encoding="utf-8", errors="ignore")
            except OSError:
                continue
            for fw in MACOS_FRAMEWORKS:
                if re.search(rf"\b{re.escape(fw)}\b", text):
                    macos_fw.add(fw)
            for fw in IOS_FRAMEWORKS:
                if re.search(rf"\b{re.escape(fw)}\b", text):
                    ios_fw.add(fw)

    needs_ios = bool(ios_fw or (stack & {"xtool", "xcode", "gradle-kmp", "flutter"}))
    macos_swift = "swiftpm" in stack and not needs_ios
    needs_macos_frameworks = bool(macos_fw)

    if needs_ios:
        recommended_mode = "xcode-archive"
        reason = "iOS / Xcode / KMP targets require XCODE_SDK_TAR_ZST_URL with xtool sdk install --slim."
    elif macos_swift:
        recommended_mode = "apple-clt + install_swift (or xcode-archive)"
        reason = (
            "Swift for macOS (SwiftPM without iOS frameworks): sdk_mode=apple-clt with accept_apple_clt_license=true "
            "and install_swift='true' in setup-apple-sdk needs no secret; XCODE_SDK_TAR_ZST_URL also works."
        )
    elif needs_macos_frameworks:
        recommended_mode = "apple-clt (or xcode-archive)"
        reason = (
            f"Detected macOS frameworks ({', '.join(sorted(macos_fw))}); nosdk does not cover these. "
            "Use sdk_mode=apple-clt (accept_apple_clt_license=true, zero secrets) or XCODE_SDK_TAR_ZST_URL."
        )
    else:
        recommended_mode = "nosdk"
        reason = "No proprietary Apple frameworks detected; zero-download nosdk sysroot is sufficient."

    return {
        "repo": str(root.resolve()),
        "detected_stacks": sorted(stack),
        "detected_macos_frameworks": sorted(macos_fw),
        "detected_ios_frameworks": sorted(ios_fw),
        "recommended_sdk_mode": recommended_mode,
        "reason": reason,
        "bug_report_url": "https://github.com/ios-linux/darwinkit/issues",
    }


def main() -> int:
    target = Path(sys.argv[1]) if len(sys.argv) > 1 else Path(".")
    print(json.dumps(scan_repo(target), indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
