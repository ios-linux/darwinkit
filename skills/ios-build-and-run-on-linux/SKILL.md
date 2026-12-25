---
name: ios-build-and-run-on-linux
description: Build iOS applications (SwiftPM/xtool, Xcodeproj, KMP/Compose Multiplatform, Objective-C/C/Rust), sign .app/.ipa bundles with rcodesign, and boot/run/test/screenshot them headlessly inside x86sim on ubuntu-24.04 GitHub Actions runners.
---

# `ios-build-and-run-on-linux` — Build, Sign & Run iOS Apps Headlessly on Linux

Use this skill whenever building an iOS app (`arm64-apple-ios-simulator` or `arm64-apple-ios`), signing it on Linux, or booting/running/testing it headlessly inside `x86sim` on `ubuntu-24.04`.

## 1. Strict Rules
- **100% Free Ubuntu Runners (`ubuntu-24.04`):** Execute all iOS cross-builds and `x86sim` simulator runs on `ubuntu-24.04` — zero macOS runners and zero local host builds/simulators.
- **Public Zero-Auth Toolchain Only:** Pull `xtool` and `x86sim` via `ios-linux/darwinkit/actions/setup-toolchain@v1.1.13` (public GitHub Releases with `SHA256SUMS` verification — never org-private GHCR packages).
- **Strict Issue-Reporting Rule:** Report all `xtool`, `x86sim`, `mtlvk`, or workflow issues **ONLY** at `https://github.com/ios-linux/darwinkit/issues`. **NEVER** file issues on external upstream repositories (such as `xtool-org/xtool`).
- **Scrub Apple Inputs:** Always wipe temporary `Xcode.app` / `XcodeSystemResources.pkg` / `applesim` directories and `.p12` files in `if: always()`.

## 2. Step-by-Step Workflow

### A. Build & Sign iOS App on Ubuntu 24.04
1. Install `xtool` + `rcodesign` (and `x86sim` if using `x86sim tool xcodebuild` or running tests) via `actions/setup-toolchain@v1.1.13`.
2. Provision the slim Xcode SDK (`actions/setup-apple-sdk@v1.1.13`, `platform: ios-simulator` or `ios`, `sdk_mode: xcode-archive`, `xcode_sdk_url: ${{ secrets.XCODE_SDK_TAR_ZST_URL }}`).
3. Build for your stack:
   - **SwiftPM / `xtool.yml`:** `TERM=dumb xtool dev build --triple arm64-apple-ios-simulator` (or `arm64-apple-ios`).
   - **Xcode `.xcodeproj` / `.xcworkspace`:** `x86sim dev setup swiftbuild` once, then `x86sim tool xcodebuild -workspace App.xcworkspace -scheme App -sdk iphonesimulator build`.
   - **KMP / Compose Multiplatform:** Build `iosSimulatorArm64` / `iosArm64` / `iosX64` framework or publish multi-target KMP artifacts via `kotlin-linux-apple` (set `XTOOL_KONAN_TARGET` for a single destination with `SDKROOT`, or `XTOOL_KONAN_TARGETS=ios_arm64,ios_simulator_arm64` / `all_ios` with per-platform `IPHONEOS_SDKROOT` and `IPHONESIMULATOR_SDKROOT` to run custom Apple cinterops and full-matrix KMP publishing in a single Gradle invocation; `ios_x64` uses the iPhoneSimulator SDK and is verified at link/Mach-O level only, since x86sim executes arm64 simulator binaries), then link/package via `xtool` (`export XTOOL_CASE_INSENSITIVE_SOURCESETS=1` if source sets mix case).
4. Sign with `rcodesign sign MyApp.app` (ad-hoc) or `rcodesign sign --p12-file cert.p12 --p12-password "$APPLE_P12_PASSWORD" MyApp.app`.

### B. Boot & Run Headlessly in `x86sim` on Ubuntu 24.04
1. Prepare the Ubuntu host: install `mesa-vulkan-drivers` (Lavapipe) and temporarily allow unprivileged user namespaces (`sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0`, restore in `if: always()`).
2. Export headless CI flags:
   - `X86SIM_DATA=/mnt/x86sim/data`, `X86SIM_CACHE=/mnt/x86sim/cache`, `X86SIM_APPLESIM=/mnt/x86sim/data/applesim`
   - `X86SIM_NO_AUTO_AOT=1`, `X86SIM_APP_AOT=0`, `A64_BOOTWATCH=1` (with `A64_STALL_NOFRAME=240`, `A64_STALL_HOME=300`, `A64_STALL_IDLE=45` for automatic fresh-boot stall recovery & diagnostics), `A64_DROP=com.apple.PosterBoard`
   - Optional PassKit / daemon flags: `X86SIM_ENABLE_PASSKIT=1` (or `x86sim start <device> --passkit`), `X86SIM_KEEP_DAEMONS=passd,financed`.
3. Stage Apple simulator support (`x86sim ctl xip applesim XcodeSystemResources.pkg --out "$X86SIM_APPLESIM"`) and fetch the runtime (`x86sim runtime fetch 24B8117`).
4. Run [`scripts/run-x86sim-ci.sh`](scripts/run-x86sim-ci.sh) (or invoke `ios-linux/darwinkit/.github/workflows/run-ios-x86sim.yml@v1.1.13`) to boot (`1x` Fast CI or `fast` `2x` Retina), install, launch, run taps/assertions, capture stdout/stderr/`os_log`/screenshots plus this run's crash reports, and shut down cleanly. Crash reports go through [`scripts/collect-x86sim-crashes.sh`](scripts/collect-x86sim-crashes.sh): only reports newer than a marker touched before `launch`, never x86sim's bundled DemoApp fixtures, classified as `app` or `other` in `crash-reports/summary.tsv`. Set `X86SIM_FAIL_ON_APP_CRASH=1` (or the workflow's `fail_on_app_crash: true`) to fail on an app crash.

## 3. Included Resources
- Full `x86sim` CLI & debugging reference: [`references/x86sim-cli-reference.md`](references/x86sim-cli-reference.md)
- End-to-end build + run workflow template: [`templates/ios-build-and-run.yml`](templates/ios-build-and-run.yml)
- Headless CI runner script: [`scripts/run-x86sim-ci.sh`](scripts/run-x86sim-ci.sh)
- Windows host (`windows-2025` & Windows 10/11) parity: native `xtool.exe`, `actool.exe`, `x86sim.exe tool xcodebuild` (with per-user MSYS2 `posix-root` for `/bin/sh` Run Scripts), KMP `mingw_x64` + Swift Export, `SimBackend` (`WhpxMicroVmBackend` + isolated `darwinkit-runtime` WSL2), short-path Win32 `AF_UNIX` bridge (`scripts/win_af_unix.py`), and `collect-x86sim-crashes.py`. See `docs/WINDOWS_ARCHITECTURE.md`.
