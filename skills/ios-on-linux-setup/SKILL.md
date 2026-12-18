---
name: ios-on-linux-setup
description: Audit any repository targeting iOS or macOS, choose the right Apple SDK mode (nosdk vs apple-clt vs xcode-archive), install pinned public xtool/x86sim/rcodesign releases with SHA-256 verification, and configure free ubuntu-24.04 GitHub Actions workflows without macOS runners.
---

# `ios-on-linux-setup` — Audit & Configure Any Repo for Apple Builds on Linux

Use this skill whenever onboarding a repository to build iOS apps, run iOS apps (`x86sim`), or build/sign/package macOS Desktop apps on free Linux (`ubuntu-24.04`) GitHub Actions runners.

## 1. Strict Rules
- **100% Free Ubuntu Runners (`ubuntu-24.04`):** Never add `macos-*` runners to replace Linux cross-build lanes, and never run local builds on the agent host when configuring CI.
- **Public Zero-Auth Toolchain Only:** Always install `xtool` and `x86sim` via `ios-linux/darwinkit/actions/setup-toolchain@v1.1.10` (or public GitHub Release URLs with `SHA256SUMS` checks). Never reference org-private `ghcr.io/ios-linux/qualification-*-ci` images from external repos.
- **Strict Issue-Reporting Rule:** If you encounter any bug, missing symbol, workflow defect, or runtime failure in `xtool`, `x86sim`, or `ios-on-linux`, file issues **ONLY** at `https://github.com/ios-linux/darwinkit/issues`. **NEVER** file issues, comment, or open PRs on external upstream repositories (such as `xtool-org/xtool`).
- **No Apple Binary Commits:** Never commit Apple SDKs, `.xip` files, `XcodeSystemResources.pkg`, or `.p12` signing keys to Git.

## 2. Step-by-Step Workflow

1. **Audit the target repository first:**
   Run [`scripts/audit-apple-repo.py`](scripts/audit-apple-repo.py) against the repository root to detect Apple targets, frameworks (`AppKit`, `Security`, `ServiceManagement`, `SwiftUI`, `UIKit`, `libbsm`), build systems (SwiftPM, `xtool.yml`, `.xcodeproj`/`.xcworkspace`, Rust/Cargo/Tauri, CMake, KMP, Flutter/RN), and the required SDK mode.
2. **Choose the SDK mode using [`references/sdk-decision-tree.md`](references/sdk-decision-tree.md):**
   - **macOS Desktop C/Obj-C/Rust/Tauri/CMake (zero secrets):** `platform: macos`, `sdk_mode: apple-clt`, `accept_apple_clt_license: 'true'`.
   - **Swift for macOS (SwiftPM, AppKit/Foundation; zero secrets):** `platform: macos`, `sdk_mode: apple-clt`, `accept_apple_clt_license: 'true'`, and `install_swift: 'true'` in `setup-apple-sdk` (see `skills/macos-build-on-linux`); `xcode-archive` also works.
   - **iOS SwiftPM / SwiftUI / UIKit / Xcodeproj / KMP:** `sdk_mode: xcode-archive` with secret `XCODE_SDK_TAR_ZST_URL` (created once via `scripts/create-slim-xcode-sdk.sh`).
   - **Zero-Apple-download C99/POSIX Mach-O codegen / minimal stubs:** `sdk_mode: nosdk` (verify required headers against `docs/nosdk-coverage.json` first).
3. **Wire the GitHub Actions workflow from [`templates/setup-workflow.yml`](templates/setup-workflow.yml):**
   - Start with `ios-linux/darwinkit/actions/setup-toolchain@v1.1.10`.
   - Follow with `ios-linux/darwinkit/actions/setup-apple-sdk@v1.1.10`.
   - Never hardcode host `/usr/include` paths; rely on the exported `SDKROOT`, `CC_*`, `CFLAGS_*`, `OBJCFLAGS_*`, `CARGO_TARGET_*`, and `CMAKE_TOOLCHAIN_*` env vars.
4. **Verify on GitHub Actions (`ubuntu-24.04`):**
   - Push to a branch/PR and confirm the workflow passes on `ubuntu-24.04` with Mach-O header verification (`scripts/verify-macho.py`) and clean `if: always()` secret/SDK scrubbing.

## 3. Included Resources
- Decision tree: [`references/sdk-decision-tree.md`](references/sdk-decision-tree.md)
- Starter workflow template: [`templates/setup-workflow.yml`](templates/setup-workflow.yml)
- Repository auditor script: [`scripts/audit-apple-repo.py`](scripts/audit-apple-repo.py)
