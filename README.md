# iOS & macOS on Linux (`ios-linux/darwinkit`)

**Build iOS apps, run/test iOS apps headlessly (`x86sim`), and build/sign/package macOS Desktop apps directly on standard free Linux (`ubuntu-24.04`) GitHub Actions runners — zero macOS runners required.**

This repository is the **general-purpose platform, composite Actions library, reusable workflows, agent skills (`skills/`), and operational handbook** for any repository or autonomous coding agent targeting Apple platforms on Linux.

> **Bug Reports & Support Policy:** Report all toolchain, workflow, SDK-wiring, or runtime issues strictly at **[`ios-linux/darwinkit/issues`](https://github.com/ios-linux/darwinkit/issues)**. Do **not** file issues against external upstream repositories.

---

## 1. Architecture & Capability Overview

### Public Zero-Auth Toolchain Releases (Usable from Any External Repository)

All Linux toolchain binaries are published as **public GitHub Release assets with cryptographic `SHA256SUMS`** — any external GitHub repository can pull and verify them on `ubuntu-24.04` with zero org-private tokens or GHCR credentials:

| Tool | Public Release Tag | Asset & Download URL | Pinned SHA-256 | Source Revision |
|---|---|---|---|---|
| **`darwinkit` (Linux)** *(unified AppImage: x86Sim engine + xtool CLI; what `actions/setup-toolchain` installs on Ubuntu)* | [`v1.1.12`](https://github.com/ios-linux/darwinkit/releases/tag/v1.1.12) | [`darwinkit-1.1.12-x86_64.AppImage`](https://github.com/ios-linux/darwinkit/releases/download/v1.1.12/darwinkit-1.1.12-x86_64.AppImage) + [`SHA256SUMS`](https://github.com/ios-linux/darwinkit/releases/download/v1.1.12/SHA256SUMS) | `ccd5708ede1447d24ddec057c3856d44cceae430eac00763ccaeb1aca3b5e259` | `engine/` of this repository |
| **`darwinkit` (Windows)** *(portable native bundle: `darwinkit.exe`, `x86sim.exe`, `xtool.exe`, `actool.exe`, `darwinkit-pkgtools.exe`, `mtlvk.exe`)* | [`v1.1.12`](https://github.com/ios-linux/darwinkit/releases/tag/v1.1.12) | [`darwinkit-1.1.12-windows-x86_64.zip`](https://github.com/ios-linux/darwinkit/releases/download/v1.1.12/darwinkit-1.1.12-windows-x86_64.zip) + [`SHA256SUMS`](https://github.com/ios-linux/darwinkit/releases/download/v1.1.12/SHA256SUMS) | `40355f3d746698c183e3d86ffde54a22d7523b56b542602b3f3ac40f9a30c6d5` | `engine/` of this repository (`windows-2025`) |
| **`darwinkit-simrootfs` (Windows)** *(on-demand simulator runtime + unified Linux 6.12.28 `bzImage` + bundled Mesa 26.2.5 Lavapipe)* | [`v1.1.12`](https://github.com/ios-linux/darwinkit/releases/tag/v1.1.12) | [`darwinkit-simrootfs-1.1.12-x86_64.tar.zst`](https://github.com/ios-linux/darwinkit/releases/download/v1.1.12/darwinkit-simrootfs-1.1.12-x86_64.tar.zst) + [`SHA256SUMS`](https://github.com/ios-linux/darwinkit/releases/download/v1.1.12/SHA256SUMS) | `e482f8a119feaf56a954c8d2f35c9579f73871fe5806dca640defbed7e40307f` | `engine/build/release/simrootfs.sh` |
| **`xtool`** *(legacy standalone AppImage, superseded by `darwinkit` v1.0.0; published on the frozen `ios-linux/ios-on-linux`)* | [`xtool-280c93a8c`](https://github.com/ios-linux/ios-on-linux/releases/tag/xtool-280c93a8c) | [`xtool-x86_64.AppImage`](https://github.com/ios-linux/ios-on-linux/releases/download/xtool-280c93a8c/xtool-x86_64.AppImage) + [`SHA256SUMS`](https://github.com/ios-linux/ios-on-linux/releases/download/xtool-280c93a8c/SHA256SUMS) | `1284b002e34b00788b5929f49d836d69dc8c92c39ff02deb9bc387f78a15c7c2` | `ios-linux/xtool@280c93a8c2` |
| **`x86sim`** *(legacy standalone AppImage, superseded by `darwinkit` v1.0.0; published on the frozen `ios-linux/ios-on-linux`)* | [`v0.11.0-wave-l.3`](https://github.com/ios-linux/ios-on-linux/releases/tag/v0.11.0-wave-l.3) | [`x86sim-0.11.0-279-g1938d6aa-x86_64.AppImage`](https://github.com/ios-linux/ios-on-linux/releases/download/v0.11.0-wave-l.3/x86sim-0.11.0-279-g1938d6aa-x86_64.AppImage) + [`SHA256SUMS`](https://github.com/ios-linux/ios-on-linux/releases/download/v0.11.0-wave-l.3/SHA256SUMS) | `f367ba354f276716f21f2559b3674176104b773133eda95317026f0c9803e46b` | `ios-linux/x86sim@1938d6aa55` *(kCodegen `0x5f`)* |
| **`rcodesign`** *(Mach-O / `.app` / `.dmg` / `.pkg` signer & notarizer)* | `apple-codesign/0.29.0` | `apple-codesign-0.29.0-x86_64-unknown-linux-musl.tar.gz` | `dbe85cedd8ee4217b64e9a0e4c2aef92ab8bcaaa41f20bde99781ff02e600002` | `0.29.0` |
| **`macos-pkg-tools`** *(HFS+ UDIF `UDZO` & `Bom`: `hfsplus`, `dmg`, `mkbom`, `dumpbom`)* | [`macos-pkg-tools-v1`](https://github.com/ios-linux/darwinkit/releases/tag/macos-pkg-tools-v1) | [`macos-pkg-tools-x86_64.tar.gz`](https://github.com/ios-linux/darwinkit/releases/download/macos-pkg-tools-v1/macos-pkg-tools-x86_64.tar.gz) + [`SHA256SUMS`](https://github.com/ios-linux/darwinkit/releases/download/macos-pkg-tools-v1/SHA256SUMS) | `2243e9de48ef5c12e7b467323529878be1a6498766830a60d98dab389129d407` | `libdmg-hfsplus@3e5fd3fb` + `bomutils@c247002e` |

*(Org-internal OCI digest for `ios-linux/ios-linux-qualification`: `ghcr.io/ios-linux/qualification-x86sim-ci@sha256:1fc9eeb9c36081adb191e9e7a7c3e3df074e0e00a87d2578eb0e470536606481` — bit-identical to `v0.11.0-wave-l.3`.)*

### Capability Matrix: `nosdk` vs `apple-clt` vs Full Slim SDK (`XCODE_SDK_TAR_ZST_URL`)

`ios-on-linux` never commits or redistributes proprietary Apple SDK headers. Choose one of three explicit SDK modes in [`actions/setup-apple-sdk`](actions/setup-apple-sdk/action.yml) (full matrix in [`docs/NOSDK_COVERAGE.md`](docs/NOSDK_COVERAGE.md) and machine-readable [`docs/nosdk-coverage.json`](docs/nosdk-coverage.json)):

| Capability on `ubuntu-24.04` | `nosdk` *(0 secrets, 0 Apple downloads)* | `apple-clt` *(0 secrets, opt-in `accept_apple_clt_license: true`)* | `xcode-archive` *(`XCODE_SDK_TAR_ZST_URL` secret)* |
|---|---|---|---|
| **macOS C / C++ / POSIX Mach-O** (`arm64` + `x86_64`) | **Supported** (`sysroot/nosdk-darwin` + `libSystem.tbd` / `libobjc.tbd`) | **Full official `MacOSX.sdk`** | **Full official `MacOSX.sdk`** |
| **macOS Objective-C / Rust / Tauri / CMake** (`AppKit`, `Security`, `ServiceManagement`, `ApplicationServices`, `libbsm`, `sys/acl.h`, `sys/xattr.h`) | Not covered *(see [`nosdk-coverage.json`](docs/nosdk-coverage.json))* | **Supported** *(fetches official ~70 MB `CLTools_macOSNMOS_SDK.pkg` directly from `swcdn.apple.com` at CI time)* | **Supported** |
| **macOS Universal (`llvm-lipo`), `.app`, `rcodesign`, `.dmg`, `.pkg`** | **Supported** | **Supported** | **Supported** |
| **macOS Swift (`swiftc` / SwiftPM)** | Not covered | **Supported** with `install_swift: 'true'` *(CLT Swift runtime/modules + matching swift.org Linux `swiftc`, ~1.4 GB extra; AppKit/Foundation, `@Observable`; no `#Predicate`/`#Expression`/`#Preview`)* | **Supported** (`xtool sdk install --slim`) |
| **iOS ARM64 C/Obj-C Mach-O Codegen** | **Supported** (`.o` / minimal stubs) | N/A (`MacOSX.sdk` only) | **Supported** (full `.app` / `.ipa`) |
| **iOS SwiftPM / SwiftUI / UIKit / Xcodeproj / KMP / Flutter / RN Build** | Not covered | N/A | **Supported** (`xtool` / `x86sim tool xcodebuild`) |
| **iOS Headless Simulator Boot, Run, Test & Screenshot (`x86sim`)** | N/A *(needs `XCODE_SYSTEM_RESOURCES_PKG_URL`)* | N/A | **Supported** (with `XCODE_SYSTEM_RESOURCES_PKG_URL`) |

### Reusable Building Blocks in This Repo

| Component | Path | Purpose |
|---|---|---|
| **Composite Action: Toolchain** | [`actions/setup-toolchain`](actions/setup-toolchain/action.yml) | Installs public `xtool`, `x86sim`, `rcodesign`, `clang-18`, `lld-18`, `llvm-lipo`, `hfsprogs`, and `macos-pkg-tools-v1` (`hfsplus`, `dmg`, `mkbom`) with SHA-256 verification. |
| **Composite Action: Apple SDK** | [`actions/setup-apple-sdk`](actions/setup-apple-sdk/action.yml) | Provisions `xcode-archive`, `apple-clt`, or `nosdk` and exports all Clang, Cargo, Swift, CMake, and `pkg-config` cross variables to `$GITHUB_ENV`. |
| **Composite Action: macOS Packager** | [`actions/package-macos`](actions/package-macos/action.yml) | Builds universal Mach-O (`llvm-lipo`), assembles `.app`, signs via `rcodesign`, creates genuine UDIF `UDZO` `.dmg` (zero `FinderInfo`) and component/product `.pkg` (`Bom`, `Scripts`, `Distribution`, Developer ID Installer signing), and verifies all binary contracts. |
| **Composite Action: macOS Notarizer** | [`actions/notarize-macos`](actions/notarize-macos/action.yml) | Submits signed `.app` (auto-zipped), UDIF `.dmg`, or `.pkg` to Apple Notary Service via `rcodesign notary-submit --wait --staple` with an App Store Connect API key, prints `notary-log` on rejection, and scrubs keys `if: always()`. |
| **Composite Action: xtool Build** | [`actions/xtool-build-app`](actions/xtool-build-app/action.yml) | `xtool dev build` of an app directory, rcodesign signing (ad hoc or `.p12`) and `app-bundle.zip`; stops at once with a clear error when no Darwin Swift SDK is installed. |
| **Reusable Workflow: iOS Build** | [`.github/workflows/build-ios-linux.yml`](.github/workflows/build-ios-linux.yml) | Cross-builds & signs iOS Simulator or Device `.app` on `ubuntu-24.04`. Needs an Xcode SDK (`XCODE_SDK_TAR_ZST_URL`): xtool builds against the Darwin Swift SDK made from Xcode. Verified by [`verify-build-ios-linux.yml`](.github/workflows/verify-build-ios-linux.yml). |
| **Reusable Workflow: macOS Build** | [`.github/workflows/build-macos-linux.yml`](.github/workflows/build-macos-linux.yml) | Cross-builds, signs, and packages macOS `.app` + `.dmg` + `.pkg` (`aarch64`, `x86_64`, or `universal`) on `ubuntu-24.04`. |
| **Reusable Workflow: iOS Run** | [`.github/workflows/run-ios-x86sim.yml`](.github/workflows/run-ios-x86sim.yml) | Boots iOS Simulator in `x86sim`, installs/launches `.app`, captures stdout/stderr/`os_log`/crash reports/screenshots. |
| **Agent Skills** | [`skills/`](skills/) | Drop-in `SKILL.md` skills for Codex, Claude Code, Gemini, T3, and Cursor. |

---

## 2. Playbook 1 — Building an iOS App on Linux (`ubuntu-24.04`)

### Option A: Call the Reusable Workflow (SwiftPM / `xtool.yml`)

```yaml
jobs:
  build-ios:
    uses: ios-linux/darwinkit/.github/workflows/build-ios-linux.yml@v1.1.12
    with:
      app_path: examples/HelloIOSLinux
      platform: ios-simulator   # or 'ios' for arm64-apple-ios device builds
      sdk_mode: xcode-archive   # required: xtool needs Xcode's SDK (without it the job stops with a clear error)
      sign_mode: adhoc          # or 'p12' with APPLE_P12_BASE64 / APPLE_P12_PASSWORD
    secrets:
      XCODE_SDK_TAR_ZST_URL: ${{ secrets.XCODE_SDK_TAR_ZST_URL }}
```

xtool needs a Linux `swiftc` (`xtool sdk install` and `xtool dev build` run it). When none is on `PATH`,
`setup-apple-sdk` uses the `ubuntu-24.04` image's Swift (`/usr/share/swift/usr/bin`). Put a swift.org toolchain that
matches your Xcode's Swift on `PATH` before it to use that one instead.

### Option B: Compose Directly in Any Job (SwiftPM, Xcodeproj, KMP, Flutter/RN, C/Obj-C/Rust)

```yaml
jobs:
  ios-custom:
    runs-on: ubuntu-24.04
    steps:
      - uses: actions/checkout@f548e57e544e1ff5a4c46bf1e1b8685f8e4a348a

      - uses: ios-linux/darwinkit/actions/setup-toolchain@v1.1.12
        with:
          install_xtool: 'true'
          install_x86sim: 'false'   # set 'true' if using x86sim tool xcodebuild
          install_rcodesign: 'true'

      - uses: ios-linux/darwinkit/actions/setup-apple-sdk@v1.1.12
        with:
          platform: ios-simulator   # or 'ios' / 'all'
          sdk_mode: xcode-archive
          xcode_sdk_url: ${{ secrets.XCODE_SDK_TAR_ZST_URL }}

      - name: Build & sign iOS app
        run: |
          # 1) SwiftPM / xtool.yml app:
          (cd MyApp && TERM=dumb xtool dev build --triple arm64-apple-ios-simulator)

          # 2) Xcode .xcodeproj / .xcworkspace (with install_x86sim: 'true'):
          # x86sim dev setup swiftbuild && x86sim tool xcodebuild -workspace App.xcworkspace -scheme App -sdk iphonesimulator build

          # 3) Kotlin / Compose Multiplatform (iosSimulatorArm64 / iosArm64 / iosX64):
          # One XTOOL_KONAN_TARGET per invocation; iosX64 (Intel simulator) is link/Mach-O only, not executed by x86sim.
          # Build KMP framework with kotlin-linux-apple, then link via xtool
          # (export XTOOL_CASE_INSENSITIVE_SOURCESETS=1 if Gradle sources mix case).

          # 4) C / Objective-C / CMake / Rust staticlib for iOS:
          # clang-18 --target=arm64-apple-ios17.0-simulator -isysroot "$IPHONESIMULATOR_SDKROOT" -fobjc-arc -c src.m -o src.o
          # cmake -S . -B build -DCMAKE_TOOLCHAIN_FILE="$CMAKE_TOOLCHAIN_IOS_SIM"

          # 5) Sign .app or .ipa on Linux with rcodesign:
          rcodesign sign MyApp/xtool/*.app
          # For Developer ID / Apple Distribution (.p12):
          # rcodesign sign --p12-file cert.p12 --p12-password "$APPLE_P12_PASSWORD" MyApp/xtool/*.app
```

**Flutter & React Native notes:** Build the Dart/AOT or Metro JS bundle on Ubuntu (`flutter` / `node`), then compile and link the iOS Runner shell (`.xcodeproj` or SwiftPM host) using `xtool` or `x86sim tool xcodebuild` with `XCODE_SDK_TAR_ZST_URL`.

---

## 3. Playbook 2 — Running & Testing an iOS App on Linux (`x86sim`)

### Option A: Call the Reusable Workflow

```yaml
jobs:
  run-ios:
    needs: build-ios
    uses: ios-linux/darwinkit/.github/workflows/run-ios-x86sim.yml@v1.1.12
    with:
      app_artifact_name: ios-app-bundle
      bundle_id: org.ioslinux.hello-ios-linux
      fidelity: 1x              # '1x' (402x874 Fast CI) or 'fast' (804x1748 2x Retina)
      enable_passkit: false     # true sets X86SIM_ENABLE_PASSKIT=1 (passd/financed active)
      keep_daemons: ''          # e.g. 'passd,financed,cloudd'
      post_launch_script: |
        x86sim --phone ci-device tap 200 320
        sleep 2
    secrets:
      XCODE_SYSTEM_RESOURCES_PKG_URL: ${{ secrets.XCODE_SYSTEM_RESOURCES_PKG_URL }}
```

### Option B: Direct Headless CI Commands (`ubuntu-24.04`)

```bash
# 1. Host prep (Vulkan software Lavapipe + unprivileged user namespaces on Ubuntu 24.04)
sudo install -d -o "$(id -u)" -g "$(id -g)" /mnt/x86sim
sudo apt-get update -qq && sudo apt-get install -y --no-install-recommends mesa-vulkan-drivers
sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0

# 2. Required headless CI environment
export X86SIM_DATA=/mnt/x86sim/data
export X86SIM_CACHE=/mnt/x86sim/cache
export X86SIM_APPLESIM=/mnt/x86sim/data/applesim
export X86SIM_NO_AUTO_AOT=1
export X86SIM_APP_AOT=0
export A64_BOOTWATCH=0
export A64_DROP=com.apple.PosterBoard
# Optional daemon controls (passd/financed are paused by default for lower CI CPU):
# export X86SIM_ENABLE_PASSKIT=1           # or: x86sim start ci-dev --passkit
# export X86SIM_KEEP_DAEMONS=passd,financed

# 3. Stage Apple simulator support once & fetch iOS 27.2 runtime (24B8117)
x86sim ctl xip applesim ./XcodeSystemResources.pkg --out "$X86SIM_APPLESIM"
x86sim runtime fetch 24B8117

# 4. Create, boot, install, launch, interact & collect artifacts
x86sim device create --model "iPhone 17 Pro" --ios 24B8117 ci-dev
x86sim --phone ci-dev fidelity 1x          # or fast (2x); applied at the next boot
x86sim start ci-dev > sim-boot.log 2>&1
x86sim --phone ci-dev wait home 600
x86sim --phone ci-dev install ./HelloIOSLinux.app
touch launch.marker                        # crash reports older than this are not from this run
x86sim --phone ci-dev launch org.ioslinux.hello-ios-linux > app-stdout.log 2>&1
sleep 5
x86sim --phone ci-dev tap 200 320
x86sim --phone ci-dev screenshot ./screen.png
x86sim --phone ci-dev logs org.ioslinux.hello-ios-linux --lines 2000 > os_log.txt || true   # app os_log + last crash, symbolicated
x86sim --phone ci-dev ps | grep -F org.ioslinux.hello-ios-linux   # still running?
# Not a bare `find "$X86SIM_DATA" -name '*.ips'`: the x86sim release ships fixture DemoApp .ips files there.
skills/ios-build-and-run-on-linux/scripts/collect-x86sim-crashes.sh --since launch.marker \
  --bundle-id org.ioslinux.hello-ios-linux --out . --fail-on-app-crash   # -> crash-reports/summary.tsv

# 5. Clean shutdown & wipe temporary Apple support files
x86sim stop ci-dev
rm -rf /mnt/x86sim/data/applesim
```

---

## 4. Playbook 3 — Building, Signing & Packaging a macOS App on Linux (`ubuntu-24.04`)

Supports **`aarch64-apple-darwin` (Apple Silicon)**, **`x86_64-apple-darwin` (Intel)**, and **Universal (fat) Mach-O** across **Rust/Tauri**, **Objective-C / C / C++**, **CMake**, and **Swift** — including full macOS native frameworks (`AppKit`, `Security`, `Security/AuthSession.h`, `ServiceManagement`, `ApplicationServices`, `CommonCrypto`, `libbsm`).

### Option A: Call the Reusable Workflow (Zero Secrets with `apple-clt`, or Owner `XCODE_SDK_TAR_ZST_URL`)

```yaml
jobs:
  build-macos:
    uses: ios-linux/darwinkit/.github/workflows/build-macos-linux.yml@v1.1.12
    with:
      app_name: HelloMacOSLinux
      bundle_id: org.ioslinux.hello-macos-linux
      version: 1.0.0
      project_path: examples/HelloMacOSLinux
      build_system: rust-cargo          # 'rust-cargo', 'cmake', or 'custom'
      binary_name: hello-macos-linux
      targets: universal                # 'universal', 'aarch64-apple-darwin', or 'x86_64-apple-darwin'
      sdk_mode: apple-clt               # or 'xcode-archive' (with XCODE_SDK_TAR_ZST_URL) or 'nosdk'
      accept_apple_clt_license: true    # required opt-in for apple-clt (accepts Apple SDK agreement)
      macos_deployment_target: '15.0'
      sign_mode: adhoc                  # or 'p12' with APPLE_P12_BASE64 / APPLE_P12_PASSWORD
      make_dmg: true
      make_pkg: true
```

### Option B: Compose Directly in Any Repository (Rust/Tauri, C/Obj-C, CMake, Swift)

```yaml
jobs:
  macos-on-ubuntu:
    runs-on: ubuntu-24.04
    steps:
      - uses: actions/checkout@f548e57e544e1ff5a4c46bf1e1b8685f8e4a348a

      - uses: ios-linux/darwinkit/actions/setup-toolchain@v1.1.12
        with:
          install_xtool: 'false'        # set 'true' if building Swift with xcode-archive
          install_rcodesign: 'true'
          install_packaging_tools: 'true'

      - uses: ios-linux/darwinkit/actions/setup-apple-sdk@v1.1.12
        with:
          platform: macos
          sdk_mode: apple-clt           # or 'xcode-archive' with xcode_sdk_url: ${{ secrets.XCODE_SDK_TAR_ZST_URL }}
          accept_apple_clt_license: 'true'
          macos_deployment_target: '15.0'
          # install_swift: 'true'       # apple-clt only: Linux swiftc + Swift SDK for *-apple-macosx

      # All CC_*, CXX_*, AR_*, CFLAGS_*, CXXFLAGS_*, OBJCFLAGS_*, BINDGEN_EXTRA_CLANG_ARGS_*,
      # CARGO_TARGET_*_LINKER, CARGO_TARGET_*_RUSTFLAGS, SDKROOT, MACOSX_SDKROOT,
      # CMAKE_TOOLCHAIN_MACOS_*, SWIFT_MACOS_*_FLAGS, and PKG_CONFIG_* are now exported in $GITHUB_ENV!
      - name: Build ARM64 & x86_64 macOS binaries (Rust/Tauri + native Obj-C frameworks)
        run: |
          rustup target add aarch64-apple-darwin x86_64-apple-darwin
          cargo build --release --target aarch64-apple-darwin
          cargo build --release --target x86_64-apple-darwin
          # CMake alternative:
          # cmake -S . -B build-arm64 -DCMAKE_TOOLCHAIN_FILE="$CMAKE_TOOLCHAIN_MACOS_ARM64" && cmake --build build-arm64
          # Raw Clang / Obj-C alternative:
          # clang-18 $OBJCFLAGS_aarch64_apple_darwin -fobjc-arc -fuse-ld=lld main.m -framework AppKit -framework Security -o out-arm64
          # Swift alternative (apple-clt + install_swift: 'true'):
          # "$SWIFTC" $SWIFT_MACOS_ARM64_FLAGS -O main.swift -o out-arm64
          # "$SWIFT_BUILD_MACOS" arm64-apple-macosx -c release   # SwiftPM via the darwin-clt Swift SDK

      - name: Assemble Universal .app, sign with rcodesign, package UDIF .dmg & product .pkg
        id: pkg
        uses: ios-linux/darwinkit/actions/package-macos@v1.1.12
        with:
          app_name: MyDesktopApp
          volume_name: MyDesktopApp     # optional; defaults to app_name[:27]
          bundle_id: com.example.MyDesktopApp
          version: 1.0.0
          arm64_binary: target/aarch64-apple-darwin/release/my-app
          x86_64_binary: target/x86_64-apple-darwin/release/my-app
          out_dir: dist/macos
          sign_mode: p12                # 'adhoc' or 'p12' (signs both .app and UDIF .dmg)
          p12_base64: ${{ secrets.APPLE_P12_BASE64 }}
          p12_password: ${{ secrets.APPLE_P12_PASSWORD }}
          make_dmg: 'true'
          make_pkg: 'true'
          pkg_kind: product             # 'component' or 'product' (with Distribution + Bom + Scripts)
          install_location: '/'
          scripts_dir: packaging/scripts
          installer_p12_base64: ${{ secrets.APPLE_INSTALLER_P12_BASE64 }}
          installer_p12_password: ${{ secrets.APPLE_INSTALLER_P12_PASSWORD }}

      - name: Notarize & staple UDIF .dmg on Linux (zero macOS runners!)
        uses: ios-linux/darwinkit/actions/notarize-macos@v1.1.12
        with:
          path: ${{ steps.pkg.outputs.dmg_path }}   # supports .app, UDIF .dmg, or .pkg
          api_key_p8_base64: ${{ secrets.ASC_API_KEY_P8_BASE64 }}
          api_key_id: ${{ secrets.ASC_API_KEY_ID }}
          api_issuer_id: ${{ secrets.ASC_API_ISSUER_ID }}
          staple: 'true'
          wait_timeout_minutes: '30'
```

### Standardized Variables Exported by `actions/setup-apple-sdk`

- **SDK roots & targets:** `APPLE_SDK_MODE`, `SDKROOT`, `MACOSX_SDKROOT`, `IPHONEOS_SDKROOT`, `IPHONESIMULATOR_SDKROOT`, `MACOSX_DEPLOYMENT_TARGET`, `IPHONEOS_DEPLOYMENT_TARGET`
- **C / C++ / Objective-C / bindgen (`cc-rs`, `bindgen`, Makefiles):** `CC_aarch64_apple_darwin`, `CXX_aarch64_apple_darwin`, `AR_aarch64_apple_darwin`, `CFLAGS_aarch64_apple_darwin`, `CXXFLAGS_aarch64_apple_darwin`, `OBJCFLAGS_aarch64_apple_darwin`, `BINDGEN_EXTRA_CLANG_ARGS_aarch64_apple_darwin` (plus identical `*_x86_64_apple_darwin` set)
- **Rust / Cargo / Tauri:** `CARGO_TARGET_AARCH64_APPLE_DARWIN_LINKER`, `CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS`, `CARGO_TARGET_X86_64_APPLE_DARWIN_LINKER`, `CARGO_TARGET_X86_64_APPLE_DARWIN_RUSTFLAGS`
- **Swift & CMake:** `SWIFT_MACOS_ARM64_FLAGS`, `SWIFT_MACOS_X86_64_FLAGS`, `SWIFT_IOS_SIM_FLAGS`, `SWIFT_IOS_DEVICE_FLAGS`, `CMAKE_TOOLCHAIN_MACOS_ARM64`, `CMAKE_TOOLCHAIN_MACOS_X86_64`, `CMAKE_TOOLCHAIN_IOS_SIM`, `CMAKE_TOOLCHAIN_IOS_DEVICE`
- **Swift for macOS (`sdk_mode: apple-clt` + `install_swift: 'true'`):** `SWIFTC`, `SWIFT_TOOLCHAIN_DIR`, `SWIFT_VERSION_MACOS`, `SWIFT_RESOURCE_DIR_MACOS`, `SWIFT_SDK_BUNDLE_MACOS`, `SWIFT_SDKS_PATH_MACOS`, `SWIFT_BUILD_MACOS` (SwiftPM wrapper); `SWIFT_MACOS_ARM64_FLAGS` / `SWIFT_MACOS_X86_64_FLAGS` then also carry `-resource-dir` and the `ld64.lld` link flags. See [Swift for macOS from `apple-clt`](#swift-for-macos-from-apple-clt).
- **`pkg-config` isolation:** `PKG_CONFIG_ALLOW_CROSS=1`, `PKG_CONFIG_SYSROOT_DIR="$SDKROOT"`, `PKG_CONFIG_LIBDIR="$SDKROOT/usr/lib/pkgconfig"`

### Swift for macOS from `apple-clt`

`install_swift: 'true'` (with `sdk_mode: apple-clt`) builds Swift macOS programs for `arm64` and `x86_64` without an Xcode archive:

- **What it fetches:** `fetch-macos-sdk.py --swift-out` takes the Swift pieces of the CLT's `CLTools_Executables.pkg`: `usr/lib/swift/macosx` (compatibility and back-deployment archives), the Swift shims/API notes, and the clang resource headers. These are about 30 MB extracted, and come under the same `accept_apple_clt_license` consent. `setup-macos-swift.py` then installs the swift.org Ubuntu toolchain with the **same compiler version** that wrote the SDK's `.swiftinterface` files (read from the SDK, e.g. Swift 6.4.2). It checks the toolchain's swift.org PGP signature against the committed [`scripts/swift-org-keys.asc`](scripts/swift-org-keys.asc), or a `swift_toolchain_sha256` pin. The signature must be good, unexpired and made by the Swift 6.x Release Signing Key (`52BB7E3D…A981F`); snapshot and expired keys in that file are refused, and `--key-fingerprint` overrides the allowlist. It and downloads about 1.4 GB.
- **Linking:** links go through Ubuntu's `ld64.lld-18` (swift.org's `lld` refuses Mach-O), against the SDK `.tbd` stubs. The result links only `/usr/lib/swift`, `/usr/lib` and `/System/Library`. Overlay dylibs that older macOS releases may lack are weak-linked, and the CLT's `macosx/` compatibility archives are on the link line, so the load commands match an older `macos_deployment_target` (CI checks `minos 13.0`). APIs newer than the target still need `if #available`. CI does not launch the binary on an older macOS.
- **SwiftPM:** `$SWIFT_SDKS_PATH_MACOS` holds `darwin-clt.artifactbundle` (`swift-sdk.json` + `toolset.json`, with `llvm-libtool-darwin-18` as the librarian). Build with `"$SWIFT_BUILD_MACOS" arm64-apple-macosx -c release` (or `x86_64-apple-macosx`). The wrapper runs `swift build --build-system native --swift-sdks-path "$SWIFT_SDKS_PATH_MACOS" --swift-sdk <triple>` with `SDKROOT` unset, for two reasons:
  - SwiftPM 6.4's default Swift Build engine needs Xcode's `MacOSX.platform` specs, which the CLT does not ship. SwiftPM marks the `native` build system as deprecated.
  - SwiftPM compiles `Package.swift` for the Linux host. The Linux `swiftc` would otherwise use the `MacOSX.sdk` that the action exports as `SDKROOT` for clang.
- **Macros:** the Linux toolchain's host plugins run. `@Observable` and the stdlib macros work. Foundation's `#Predicate`/`#Expression` don't: they expand to `FoundationEssentials`, which Apple's SDK does not export under that name. SwiftUI `#Preview` has no Linux plugin.
- **SwiftPM rpath:** as on a Mac, SwiftPM adds an `LC_RPATH` to its toolchain's back-deployment directory. It has no effect at runtime: every dylib loads by absolute `/usr/lib/swift`/`/System` path, and nothing loads through `@rpath`. To drop it before signing, run `llvm-install-name-tool-18 -delete_rpath <path> BIN`.
- **x86_64 note:** `ld64.lld` warns that it ignores `libswiftCompatibilityPacks.a` for x86_64: this CLT ships it only for `arm64`/`arm64e`. That is harmless unless code needs it, which means parameter packs (variadic generics) with a deployment target below macOS 14. Such code is expected to fail to link for x86_64; set `macos_deployment_target: '14.0'` for it.
- **Acceptance CI:** [`swift-macos-linux.yml`](.github/workflows/swift-macos-linux.yml) runs these steps on `ubuntu-24.04`:
  - compiles the single-file AppKit + Foundation [`examples/HelloSwiftMacOS`](examples/HelloSwiftMacOS) (`NSAlert` + `NSTask`) for `arm64-apple-macos13.0` and `x86_64-apple-macos13.0`, then runs `llvm-lipo`;
  - signs it ad hoc with `rcodesign` and the hardened runtime, under one identifier for both slices (`--binary-identifier`);
  - checks every slice with [`scripts/check-swift-macos-binary.py`](scripts/check-swift-macos-binary.py) (platform, minos/sdk, system-only dylibs including weak/upward/lazy loads, CodeDirectory page hashes over everything before the signature, identical identifiers, and the hardened-runtime flag);
  - builds the package with `swift build --swift-sdk` (`@Observable`, static library product);
  - uploads the universal binary.

  On-Mac checks (`codesign --verify --strict`, `--version`) are not part of CI, because this repo runs only free Ubuntu runners.

---

## 5. SDK Provisioning & Secrets Guide

1. **Zero-secret macOS Desktop builds (`sdk_mode: apple-clt`):**
   - Set `sdk_mode: apple-clt` and `accept_apple_clt_license: true`.
   - Runs [`scripts/fetch-macos-sdk.py`](scripts/fetch-macos-sdk.py), fetching Apple's public ~70 MB `CLTools_macOSNMOS_SDK.pkg` directly from `swscan.apple.com` / `swcdn.apple.com` at CI time (verifies `xar` Payload checksum, extracts `MacOSX<ver>.sdk` into `$RUNNER_TEMP`, never committed or redistributed).
2. **Owner Unified Slim Xcode SDK (`sdk_mode: xcode-archive`, required for iOS apps and SwiftUI; macOS Swift with AppKit/Foundation also works from `apple-clt` + `install_swift`):**
   - Generate a compact archive once from your authorized `Xcode.app`:
     ```bash
     # Unified iPhoneOS + iPhoneSimulator + MacOSX + Swift resources:
     ./scripts/create-slim-xcode-sdk.sh /Applications/Xcode.app ./xcode-sdk-slim.tar.zst

     # Or macOS-only compact archive:
     ./scripts/create-slim-xcode-sdk.sh --macos-only /Applications/Xcode.app ./macosx-sdk-slim.tar.zst
     ```
   - Upload to private object storage / pre-signed URL (NEVER commit to Git) and wire the secret:
     ```bash
     gh secret set XCODE_SDK_TAR_ZST_URL --repo <owner>/<repo> --body '<private-url>'
     ```
3. **iOS Simulator Runtime Support (`run-ios-x86sim.yml`):**
   - Wire your authorized `XcodeSystemResources.pkg` URL as `XCODE_SYSTEM_RESOURCES_PKG_URL`.
4. **Signing & Notarization Secrets (Developer ID via `rcodesign`):**
   - `APPLE_P12_BASE64` / `APPLE_P12_PASSWORD`: Developer ID Application `.p12` (signs `.app` and UDIF `.dmg`).
   - `APPLE_INSTALLER_P12_BASE64` / `APPLE_INSTALLER_P12_PASSWORD`: Developer ID Installer `.p12` (signs flat component and product `.pkg`).
   - `ASC_API_KEY_P8_BASE64`, `ASC_API_KEY_ID`, `ASC_API_ISSUER_ID`: App Store Connect API key for `actions/notarize-macos@v1.1.12`.
   - Always scrub temporary `.p12`, `.p8`, `.json`, and SDK staging directories in `if: always()`.

---

## 6. Reusable Agent Skills (`skills/`)

Autonomous coding agents (Codex, Claude Code, Gemini, T3, Cursor) can install all three operational skills in one command:

```bash
# Install into ~/.codex/skills, ~/.claude/skills, or a project's .agents/skills:
curl -fsSL https://raw.githubusercontent.com/ios-linux/darwinkit/main/scripts/install-skills.sh | bash -s -- --dest .agents/skills
```

| Skill | Directory | What It Teaches an Agent |
|---|---|---|
| **`ios-on-linux-setup`** | [`skills/ios-on-linux-setup/SKILL.md`](skills/ios-on-linux-setup/SKILL.md) | Audit any repo, pick `nosdk` vs `apple-clt` vs `xcode-archive`, install SHA-256-verified public `xtool` & `x86sim`, and wire free `ubuntu-24.04` Actions workflows. |
| **`macos-build-on-linux`** | [`skills/macos-build-on-linux/SKILL.md`](skills/macos-build-on-linux/SKILL.md) | Cross-compile, link, sign (`rcodesign`), and package (`.app`/`.dmg`/`.pkg`) macOS apps (`aarch64` & `x86_64`) across Rust/Tauri, Obj-C/C/C++, CMake, and Swift. |
| **`ios-build-and-run-on-linux`** | [`skills/ios-build-and-run-on-linux/SKILL.md`](skills/ios-build-and-run-on-linux/SKILL.md) | Cross-build & sign iOS apps and run/verify them headlessly inside `x86sim` on `ubuntu-24.04` (logs, screenshots, crash reports, PassKit/daemon controls). |

---

## 7. Troubleshooting & Error-to-Fix Reference

| Symptom / Exact Error | Root Cause | Exact Fix |
|---|---|---|
| `/usr/include/stdint.h:26:10: fatal error: 'bits/libc-header-start.h' file not found` | Clang fell back to Ubuntu host glibc `/usr/include` because `-isysroot` / `--sysroot` was missing or lacked `stdint.h`. | Run `actions/setup-apple-sdk` (always passes both `-isysroot "$SDKROOT" --sysroot="$SDKROOT"` and includes `stdint.h` even in `nosdk` mode). |
| `fatal error: 'Security/Security.h' file not found` (or `AppKit/AppKit.h`, `ServiceManagement/ServiceManagement.h`) | Using `sdk_mode: nosdk`, which intentionally excludes proprietary macOS frameworks. | Switch to `sdk_mode: apple-clt` + `accept_apple_clt_license: 'true'` (zero secrets!) or `sdk_mode: xcode-archive` (`XCODE_SDK_TAR_ZST_URL`). Check [`docs/nosdk-coverage.json`](docs/nosdk-coverage.json). |
| `ld64.lld: error: could not load TAPI file ... unknown architecture arm64e.x1-macos` | Xcode 26/27 `.tbd` files include `arm64e.x1-*` sub-arch tokens unknown to Ubuntu 24.04 `lld-18`. | Use `actions/setup-apple-sdk@v1.1.12`, which automatically normalizes `arm64e.x*` tokens in staged `.tbd` stubs for `lld-18`. |
| `ld64.lld: error: unable to find library -lSystem` or `-lbsm` / `-framework Security` | Missing Darwin `.tbd` link stubs in sysroot, or Cargo linker not forwarding `-isysroot` + `-fuse-ld=lld`. | Use `actions/setup-apple-sdk` (exports `CARGO_TARGET_*_LINKER` wrapper with `-isysroot "$MACOSX_SDKROOT" -fuse-ld=lld` and `AR_*=llvm-ar-18`). |
| `error: 'ARC' / '@autoreleasepool' undeclared` in `.m` build | Objective-C ARC flag omitted in `cc-rs` / Clang. | Pass `-fobjc-arc` (`cc::Build::new().flag("-fobjc-arc")`). |
| `ghcr.io/ios-linux/qualification-xtool-ci: not found` | Legacy private org GHCR package reference used from an external repository. | Use `actions/setup-toolchain@v1.1.12`, or the public release asset `https://github.com/ios-linux/darwinkit/releases/download/v1.1.12/darwinkit-1.1.12-x86_64.AppImage` (`AppRun xtool …`). |
| `git` or `curl` fails with TLS/HTTP2 symbol error inside `xtool` steps | The legacy standalone `xtool` AppImage put its bundled `libnghttp2` in `LD_LIBRARY_PATH`, which leaked into child host `git`/`curl`. | Use darwinkit's `actions/setup-toolchain`: its `xtool` runs from the unified AppImage through its `$ORIGIN` RUNPATH and leaves `LD_LIBRARY_PATH` untouched, so no wrappers are needed. |
| `x86sim` fails to start on `ubuntu-24.04` (`Operation not permitted` / userns) | Ubuntu 24.04 AppArmor restricts unprivileged user namespaces by default. | Run `sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0` before `x86sim start` (and restore in `if: always()`). |
| `x86sim wait home` times out or app exits with `SIGKILL` | Default boot watchdog fired during cold JIT boot or `LP_NUM_THREADS` oversubscribed 4-vCPU runner. | Export `A64_BOOTWATCH=0 X86SIM_NO_AUTO_AOT=1 X86SIM_APP_AOT=0 A64_DROP=com.apple.PosterBoard`; keep default Lavapipe threads (`LP_NUM_THREADS=1` for multi-device). |

---

## 8. Performance Progression (`x86sim`, Baseline → Wave L Golden)

Canonical **`150s ABBA` paired Compose + real on-screen software keyboard benchmarks** (`arm_b_direct_vkmtl=backboardd,Qualification`, `0` bad/black/corrupt/renderer/guest faults) on free 4-vCPU `ubuntu-24.04` runners vs immutable Arm A baseline (`x86sim@1190fd96`):

- **Steady-State Rendering:** **`~59 Hz`** (`p50 = 16.67 ms`, 60 Hz vsync-locked) between keyboard typing bursts on both `1x` and `2x`.
- **Wave L Final Golden (`v0.11.0-wave-l`, `x86sim@93913fcabd`):**
  - **`2x` Retina (`804×1748`, AMD EPYC 9V45, `48390231427`) — All-Time `2x` World Record:** `46.041 →` **`53.325 Hz` (`+7.284 Hz`)**, `simfb` **`54.723 Hz` (`+8.380 Hz`)**, `p95` **`26.55 ms`**, `p99` **`66.69 ms` (`-65.6 ms`)**, `51.9%` host CPU busy (`48.1%` idle!), `385.1 MiB` peak RSS (`-177.2 MiB`), `0` faults, `0` unobserved frames.
  - **`1x` Fast CI (`402×874`, AMD EPYC 7763, `48390260012`) — All-Time EPYC 7763 `1x` Record:** `37.813 →` **`48.684 Hz` (`+10.871 Hz`)**, `simfb` **`49.660 Hz` (`+11.840 Hz`)**, `p95 33.33 ms`, `p99 103.97 ms (-103.4 ms)`, `darlingserver` CPU `-61.3%`, `iosurfaced` `-70.5%`, `0` faults.
  - **Best `1x` Xeon 6975P-C (Wave G+H / I+J, `48334988335` / `48357513664`):** `54.066 Hz` (`+5.821 Hz` Xeon `B−A`), `simfb 55.437 Hz`, `p95 23.69 ms`, `p99 60.62 ms`, `29.1%` host CPU busy (`70.9%` idle!), `380.0 MiB` peak RSS.

*(Full Wave A → Wave L per-SKU benchmark archive: [`docs/CURRENT_STATE_MANIFEST.md`](docs/CURRENT_STATE_MANIFEST.md).)*

---

## 9. Honest Verified Compatibility & Qualification Matrix

Every Linux-runner verdict below reflects **actual `ubuntu-24.04` GitHub Actions evidence** (never conflating macOS-runner workflows with `ios-on-linux`):

| # | Application | Target & Stack | Linux-Runner (`ubuntu-24.04`) Evidence | Verdict |
|---:|---|---|---|---|
| **01** | **Kira Manga** (`kira-manga/kira-app`) | iOS · KMP + Compose Multiplatform + UIKit | Built 139 MB ARM64 `.app` on Ubuntu; launched & rendered onboarding/theme in `x86sim` | **iOS Linux-Qualified** |
| **02** | **Mobile Release Kit** (`Apdelrahman1911/mobile-release-kit`) | macOS Desktop · Rust/Tauri 2 + Obj-C (`Security`, `AppKit`, `ServiceManagement`, `libbsm`) | MRK's production signed/notarized `.app`/`.dmg` is built on **macOS runners** (`macOS / main-release-build`), not by `ios-on-linux`. On `ubuntu-24.04`, `ios-on-linux` qualifies the general macOS cross-build + signing + `.app`/`.dmg`/`.pkg` pipeline (`aarch64` & `x86_64`) against all required MRK frameworks (`Security`, `AuthSession`, `AppKit`, `ApplicationServices`, `ServiceManagement`, `libbsm`, `sys/acl.h`, `sys/xattr.h`) via `sdk_mode: apple-clt` or `xcode-archive` (see [`examples/HelloMacOSLinux`](examples/HelloMacOSLinux/) & `starter-smoke.yml`) | **macOS Linux Pipeline Ready** *(MRK prod release still on macOS runners)* |
| **03** | **App 03** *(private KMP/CMP iOS app)* | iOS · Kotlin + Compose Multiplatform | Built Debug sim `.app` on Ubuntu; passed 10/10 lifecycle checks in `x86sim` | **iOS Linux-Qualified** |
| **04** | **App 04** *(private Android-only app)* | Android · Gradle (no Apple target) | N/A | **Out of Scope** |
| **05** | **Ice Cubes** (`Dimillian/IceCubesApp`) | iOS · SwiftUI + SwiftPM (13 pkgs, 4 `.appex`) | Built 269 MB `.app` + `.ipa` + `.dSYM` on Ubuntu (63/64 tests); passed install, launch, AX & UI journeys in `x86sim` | **iOS Linux-Qualified** |
| **06** | **NetNewsWire** (`Ranchero-Software/NetNewsWire`) | iOS · Swift/UIKit + SwiftPM (18 pkgs) | Built Debug/Release `.app` + `.ipa` + `.dSYM` on Ubuntu; passed feed add, timeline parse, star & persistence in `x86sim` | **iOS Linux-Qualified** |
| **07** | **PeopleInSpace** (`joreilly/PeopleInSpace`) | iOS · KMP + SwiftUI + Compose + MapKit + SQLDelight | Built ARM64 `.app` on Ubuntu; passed astronauts, ISS MapKit tab & persistence (`1x`/`2x`) in `x86sim` | **iOS Linux-Qualified** |
| **08** | **Firefox for iOS** (`mozilla-mobile/firefox-ios`) | iOS · Swift/ObjC workspace + 6 `.appex` | Built 385 MB `Client.app` (`xcodebuild` rc=0) on Ubuntu; passed install, launch & onboarding UI in `x86sim` | **iOS Linux-Qualified** |
| **09** | **VLC for iOS** (`videolan/vlc-ios`) | iOS · ObjC/Swift + CocoaPods (86 targets) + VLCKit | Built 168 MB `.app` on Ubuntu & installed; `SIGABRT` in VLCKit dyld init (tracked) | **Build Qualified** |
| **10** | **Organic Maps** (`organicmaps/organicmaps`) | iOS · 43 Xcode projects, C++23/ObjC++/Swift + 13 Metal shaders | Built ~210 MB `.app` + 596 KB `.metallib` on Ubuntu; rendered live Metal Paris/Seine map with GPS & pan/pinch (`1x`/`2x`) in `x86sim` | **iOS Linux-Qualified** |
| **11** | **WireGuard** (`WireGuard/wireguard-apple`) | iOS · Swift + Go + NetworkExtension | Built `.app` + `.ipa` + `.dSYM` on Ubuntu; faithfully hits iOS 27.2 mandatory `UIScene` assertion | **Build Qualified** |
| **12** | **Nextcloud** (`nextcloud/ios`) | iOS · Swift/ObjC workspace + File Provider + Share | Built 392 MB `.app`, 103 MB `.ipa`, `.xcarchive` on Ubuntu; passed login, browse, preview & File Provider in `x86sim` | **iOS Linux-Qualified** |
| **13** | **Home Assistant** (`home-assistant/iOS`) | iOS · 61-target workspace + SwiftGen | Platform fixes verified; app's `Run SwiftGen` phase invokes a macOS host binary | **App-Owned Blocker** |
| **14** | **Wikipedia** (`wikimedia/wikipedia-ios`) | iOS · Workspace + 4 SwiftPM pkgs + CoreData + Rive | Built package stack (`14.6 MB Assets.car`, CoreData, 117 `.lproj`) on Ubuntu; passed runtime/AX/CoreData/Rive in `x86sim` | **Package Layer Qualified** |

Also verified on `ubuntu-24.04`: **5/5 Production KMP/CMP Release `.ipa` + `.dSYM` builds** (`Veyra`, `Parlor`, `NativeCmpKit`, `PassVault`, `KiraBot`), `ui-test-actions` end-to-end automation suites, and **2/3/4-device `Parlor` multiplayer** over Noise XX v2 (`48226093577`).

---

## 10. Maintainer & Engineering Handoff Docs

- [`AGENTS.md`](AGENTS.md) — Agent cold-start rules, quick-reference commands, and skills index
- [`docs/NOSDK_COVERAGE.md`](docs/NOSDK_COVERAGE.md) & [`docs/nosdk-coverage.json`](docs/nosdk-coverage.json) — Exact SDK mode & `nosdk` coverage matrix
- [`docs/OPERATING_RULES.md`](docs/OPERATING_RULES.md) — Free-runner policy, isolation, benchmarking, and codegen rules
- [`docs/CURRENT_STATE_MANIFEST.md`](docs/CURRENT_STATE_MANIFEST.md) — Exact SHAs, public releases, OCI digests, and Wave A → L changelog
- [`docs/NEXT_WAVES_ROADMAP.md`](docs/NEXT_WAVES_ROADMAP.md) — Ready-to-implement Wave M blueprint & Rejected Experiments Ledger
- [`docs/WINDOWS_ARCHITECTURE.md`](docs/WINDOWS_ARCHITECTURE.md) — First-class Windows 10/11 & `windows-2025` host architecture, native `darwinkit-pkgtools.exe`, `xtool.exe`, `actool.exe`, `x86sim.exe`, `mtlvk.exe`, KMP `mingw_x64`, `SimBackend`, and workstation UX (`scripts/install.ps1`, `darwinkit doctor`, `darwinkit setup`, `winget`/`scoop` manifests)

---

## 11. Windows Host Support (`windows-2025` CI & Windows 10/11 Workstations)

All composite actions (`setup-toolchain`, `setup-apple-sdk`, `package-macos`, `notarize-macos`, `xtool-build-app`) and native tools (`darwinkit-pkgtools.exe`, `x86sim.exe`, `xtool.exe`, `actool.exe`, `mtlvk.exe`, KMP `mingw_x64`) also run natively on Windows 10 (1903+)/11 workstations and free `windows-2025` GitHub-hosted runners:

- **One-line zero-UAC workstation installer:**
  ```powershell
  irm https://raw.githubusercontent.com/ios-linux/darwinkit/main/scripts/install.ps1 | iex
  darwinkit doctor
  darwinkit setup --macos --ios --kmp --simulator
  ```
- **Package manager manifests:** [`packaging/winget/ios-linux.darwinkit.yaml`](packaging/winget/ios-linux.darwinkit.yaml) & [`packaging/scoop/darwinkit.json`](packaging/scoop/darwinkit.json).
- **Non-destructive coexistence:** Never modifies `%USERPROFILE%\.wslconfig`, never runs `wsl --shutdown`, and never mutates `C:\Program Files\Git` on user PCs. Full design in [`docs/WINDOWS_ARCHITECTURE.md`](docs/WINDOWS_ARCHITECTURE.md).
