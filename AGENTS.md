# Agent Quick-Reference & Operating Manual (`ios-linux/darwinkit`)

This repository is the **general-purpose platform and agent operating guide** for building iOS apps, running/testing iOS apps (`x86sim`), and building/signing/packaging macOS Desktop apps on free Linux (`ubuntu-24.04`) GitHub Actions runners.

## 1. Fast Decision Tree for Autonomous Coding Agents

1. **Consumer repo wants to build/sign/package/notarize a macOS Desktop app (`aarch64-apple-darwin` / `x86_64-apple-darwin`) on `ubuntu-24.04`:**
   - Load [`skills/macos-build-on-linux/SKILL.md`](skills/macos-build-on-linux/SKILL.md).
   - Use `ios-linux/darwinkit/actions/setup-toolchain@v1.2.3` (`install_packaging_tools: 'true'` for `hfsplus`/`dmg`/`mkbom`/`hfsprogs`) + `actions/setup-apple-sdk@v1.2.3` (`platform: macos`, `sdk_mode: apple-clt` with `accept_apple_clt_license: 'true'` for zero-secret full `MacOSX.sdk`, OR `sdk_mode: xcode-archive` with `secrets.XCODE_SDK_TAR_ZST_URL`; add `install_swift: 'true'` to `apple-clt` for Swift macOS targets via a Linux `swiftc`) + `actions/package-macos@v1.2.3` (genuine UDIF `UDZO` `.dmg` with zero `FinderInfo` + component/product `.pkg` with `Bom`/`Scripts`/`Distribution` + Developer ID signing) + `actions/notarize-macos@v1.2.3` (`rcodesign notary-submit --wait --staple`).
   - Never rely on `sdk_mode: nosdk` for `AppKit`, `Security`, `ServiceManagement`, `ApplicationServices`, or `libbsm` — check [`docs/nosdk-coverage.json`](docs/nosdk-coverage.json) first!
2. **Consumer repo wants to build, sign, and/or run an iOS app on `ubuntu-24.04`:**
   - Load [`skills/ios-build-and-run-on-linux/SKILL.md`](skills/ios-build-and-run-on-linux/SKILL.md).
   - Use `actions/setup-toolchain@v1.2.3` (`install_xtool: 'true'`, `install_x86sim: 'true'`) + `actions/setup-apple-sdk@v1.2.3` (`platform: ios-simulator` or `ios`, `sdk_mode: xcode-archive` with `secrets.XCODE_SDK_TAR_ZST_URL`), or call `.github/workflows/build-ios-linux.yml` and `.github/workflows/run-ios-x86sim.yml`.
3. **Consumer repo needs initial audit & CI setup:**
   - Load [`skills/ios-on-linux-setup/SKILL.md`](skills/ios-on-linux-setup/SKILL.md) and run `skills/ios-on-linux-setup/scripts/audit-apple-repo.py`.
   - Install all skills into any agent workspace with:
     ```bash
     ./scripts/install-skills.sh --dest .agents/skills
     ```
4. **Contributor working on the `ios-linux/*` core toolchain (Wave M+):**
   - Read [`docs/OPERATING_RULES.md`](docs/OPERATING_RULES.md), [`docs/CURRENT_STATE_MANIFEST.md`](docs/CURRENT_STATE_MANIFEST.md), and [`docs/NEXT_WAVES_ROADMAP.md`](docs/NEXT_WAVES_ROADMAP.md).

## 2. Hard Non-Negotiable Rules

1. **100% Free GitHub Actions Execution (`ubuntu-24.04` & `windows-2025`) — Zero Local Builds/Simulators:**
   - NEVER run local `cargo build`, `swift build`, `cmake`, Docker AppImage builds, or `x86sim` simulator boots on the agent host/Mac.
   - ALL builds, SDK extractions, AppImage/Windows bundle publications, skill validations, and end-to-end verifications MUST execute on standard free GitHub-hosted Linux or Windows runners (`ubuntu-24.04` / `ubuntu-24.04-arm` / `windows-2025`).
   - NEVER weaken [`scripts/check-free-runner-policy.py`](scripts/check-free-runner-policy.py).
   - For Windows host architecture, split bundles (`darwinkit-<ver>-windows-x86_64.zip` + `darwinkit-simrootfs`), `darwinkit doctor`/`setup`/`self-update`/`uninstall`, and `SimBackend` (`WhpxMicroVmBackend` + isolated `Wsl2Backend`), see [`docs/WINDOWS_ARCHITECTURE.md`](docs/WINDOWS_ARCHITECTURE.md).
2. **Strict `ios-linux/*` Organization Isolation:**
   - ALL forks, PRs, releases, and bug reports stay strictly inside `ios-linux/*` (file all consumer toolchain bug reports ONLY at `https://github.com/ios-linux/darwinkit/issues`).
   - NEVER file issues, comment, or push branches to external upstream repositories such as `xtool-org/xtool`.
3. **Public Zero-Auth Toolchain Distribution:**
   - External repositories MUST pull the pinned unified darwinkit release (`v1.2.3`: Linux `darwinkit-1.2.3-x86_64.AppImage` SHA-256 `714c3a6a4c4fd2932c50b710a339e6a6727550a2ea706e24c31311ab9068a2a7`, Windows `darwinkit-1.2.3-windows-x86_64.zip` SHA-256 `6b1ae4ddf8e91bbe62727d62a7bdf4b48ffb93a26d3e1bfda97b0daa4a4091e9`, Windows simulator runtime `darwinkit-simrootfs-1.2.3-x86_64.tar.zst` SHA-256 `d3cfcc3158654f574b86be347f1f0b7f0f21d9b7d849eb13da0a62554e2fdb8b`) from public GitHub Releases on `ios-linux/darwinkit` with cryptographic `SHA256SUMS` verification (the legacy standalone `xtool-280c93a8c` / `v0.11.0-wave-l.3` AppImages exist only on the frozen `ios-linux/ios-on-linux` and are superseded) — NEVER depend on org-private `ghcr.io/ios-linux/qualification-*-ci` packages in external workflows.
4. **Honest Evidence & Licensing Hygiene:**
   - NEVER commit or redistribute proprietary Apple SDK headers, Xcode archives, signing certificates, or private repository credentials.
   - NEVER claim a macOS-runner build as Linux-runner `ios-on-linux` qualification evidence.
   - Always scrub temporary SDK extracts and `.p12` signing files in `if: always()`.
5. **Benchmarking Discipline (Core Toolchain Changes):**
   - Evaluate `x86sim` performance changes strictly via `150s ABBA` paired benchmarks (`mtlvk-paired-ab.yml`) with `arm_b_direct_vkmtl=backboardd,Qualification` (never `all`), `mtlvk_diag=none`, matched-CPU `B - A` deltas, and a strict `0`-fault gate.
