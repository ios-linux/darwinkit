---
name: macos-build-on-linux
description: Cross-compile, link, sign (rcodesign), and package (.app, universal Mach-O via llvm-lipo, .dmg, .pkg) macOS applications (aarch64-apple-darwin and x86_64-apple-darwin) across Rust/Tauri, Objective-C, C/C++, CMake, and Swift directly on ubuntu-24.04 GitHub Actions runners.
---

# `macos-build-on-linux` — Build, Sign & Package macOS Desktop Apps on Linux

Use this skill whenever building, linking, signing, or packaging macOS Desktop executables or bundles (`aarch64-apple-darwin`, `x86_64-apple-darwin`, or universal) on free Linux (`ubuntu-24.04`) GitHub Actions runners.

## 1. Strict Rules
- **100% Free Ubuntu Runners (`ubuntu-24.04`):** Execute all builds, signing, and packaging on `ubuntu-24.04` — zero macOS runners and zero local host builds.
- **Choose the Right SDK Mode First:**
  - Any project using `AppKit`, `Security`, `Security/AuthSession.h`, `ServiceManagement`, `ApplicationServices`, `CommonCrypto`, `libbsm`, `sys/acl.h`, or `sys/xattr.h` **CANNOT** use `nosdk`.
  - Use **`sdk_mode: apple-clt`** with **`accept_apple_clt_license: 'true'`** (zero secrets! Fetches official ~70 MB `MacOSX.sdk` from Apple's public CLT CDN at CI time), **OR** **`sdk_mode: xcode-archive`** with **`secrets.XCODE_SDK_TAR_ZST_URL`**. Swift macOS builds work with either: `apple-clt` + `install_swift: 'true'` (Linux `swiftc` + CLT Swift runtime, ~1.4 GB extra), or `xcode-archive` + xtool.
- **Strict Issue-Reporting Rule:** Report all toolchain, SDK, linker, or action bugs **ONLY** at `https://github.com/ios-linux/darwinkit/issues`. **NEVER** file issues on external upstream repos (`xtool-org/xtool`, etc.).

## 2. Step-by-Step Workflow

1. **Install public Linux cross-toolchain (`actions/setup-toolchain@v1.1.13`):**
   - Set `install_rcodesign: 'true'` and `install_packaging_tools: 'true'` (provisions `clang-18`, `lld-18`, `llvm-lipo`, `llvm-ar`, `rcodesign`, `hfsprogs`, and `macos-pkg-tools-v1` (`hfsplus`, `dmg`, `mkbom`, `dumpbom`); set `install_xtool: 'true'` if compiling Swift with `xcode-archive`).
2. **Provision `MacOSX.sdk` & export cross-compilation env (`actions/setup-apple-sdk@v1.1.13`):**
   - Pass `platform: macos`, `sdk_mode: apple-clt` (with `accept_apple_clt_license: 'true'`) or `sdk_mode: xcode-archive` (with `xcode_sdk_url: ${{ secrets.XCODE_SDK_TAR_ZST_URL }}`), and `macos_deployment_target: '15.0'`.
   - This automatically exports `SDKROOT`, `MACOSX_SDKROOT`, `CC_*`, `CXX_*`, `AR_*`, `CFLAGS_*`, `CXXFLAGS_*`, `OBJCFLAGS_*`, `BINDGEN_EXTRA_CLANG_ARGS_*`, `CARGO_TARGET_*_LINKER`, `CARGO_TARGET_*_RUSTFLAGS`, `CMAKE_TOOLCHAIN_MACOS_*`, `SWIFT_MACOS_*_FLAGS`, and isolated `PKG_CONFIG_*` into `$GITHUB_ENV` (full table in [`references/darwin-flags-reference.md`](references/darwin-flags-reference.md)).
3. **Compile target binaries (`aarch64-apple-darwin` & `x86_64-apple-darwin`):**
   - **Rust / Tauri (`cc-rs`, `bindgen`, native `.m` crates):** Add targets (`rustup target add aarch64-apple-darwin x86_64-apple-darwin`) and run `cargo build --release --target <triple>`. Ensure Objective-C `build.rs` sets `.flag("-fobjc-arc")` if using ARC.
   - **CMake:** `cmake -S . -B build -DCMAKE_TOOLCHAIN_FILE="$CMAKE_TOOLCHAIN_MACOS_ARM64"` (or `CMAKE_TOOLCHAIN_MACOS_X86_64`).
   - **Raw Clang / Obj-C:** `clang-18 $OBJCFLAGS_aarch64_apple_darwin -fobjc-arc -fuse-ld=lld main.m -framework AppKit -framework Security -o out-arm64`.
   - **Swift (`apple-clt` + `install_swift: 'true'`):**
     - `"$SWIFTC" $SWIFT_MACOS_ARM64_FLAGS -O main.swift -o out-arm64` (and `$SWIFT_MACOS_X86_64_FLAGS`).
     - Or SwiftPM: `"$SWIFT_BUILD_MACOS" arm64-apple-macosx -c release`. This wrapper runs `swift build --build-system native` against the `darwin-clt` Swift SDK with `SDKROOT` unset. Swift Build, SwiftPM's default engine, needs Xcode platform specs, which the CLT lacks.
     - `@Observable` works. `#Predicate`/`#Expression`/`#Preview` don't. Check outputs with `python3 scripts/check-swift-macos-binary.py BIN --arch arm64 --arch x86_64 --minos 13.0 --signed --hardened-runtime`.
   - **Swift (`xcode-archive` mode):** `xtool dev build --triple arm64-apple-macosx` or `swiftc $SWIFT_MACOS_ARM64_FLAGS ...`.
4. **Assemble Universal `.app`, Sign (`rcodesign`), and Package Genuine UDIF `.dmg` & `.pkg` (`actions/package-macos@v1.1.13`):**
   - Pass `arm64_binary` and/or `x86_64_binary` (or an existing `app_bundle`), optional `volume_name` (defaults to `app_name[:27]`, supporting `app_name > 32` chars), `sign_mode: adhoc` or `p12` (signs BOTH `.app` and UDIF `.dmg` with `p12_base64`/`p12_password`), `make_dmg: 'true'` (genuine HFS+ UDIF `UDZO` with `koly` trailer and ZERO `com.apple.FinderInfo` / resource-fork detritus), `make_pkg: 'true'`, `pkg_kind: product` (or `component`), optional `scripts_dir` (`preinstall`/`postinstall`), `distribution_xml`, and `installer_p12_base64`/`installer_p12_password` for Developer ID Installer signing.
   - Automatically verifies Mach-O slices, UDIF `koly` + HFS+ zero-`FinderInfo` detritus, and `xar!` + `BOMStore` + `Payload` + `Scripts` contracts via `scripts/verify-macos-artifacts.py`.
5. **Notarize & Staple on Linux (`actions/notarize-macos@v1.1.13`):**
   - Pass `path` (`.app`, UDIF `.dmg`, or `.pkg`), `api_key_p8_base64`, `api_key_id`, `api_issuer_id`, `staple: 'true'`, and `wait_timeout_minutes: '30'`.
   - Submits via `rcodesign notary-submit --wait --staple`, prints `rcodesign notary-log` automatically on rejection, and scrubs all temporary key material in `if: always()`.
6. **Scrub temporary Apple SDK & signing staging in `if: always()`.**

## 3. Fast Error Recovery
- **`bits/libc-header-start.h` not found:** Clang fell back to Ubuntu host `/usr/include`. Ensure both `-isysroot "$MACOSX_SDKROOT"` and `--sysroot="$MACOSX_SDKROOT"` are set (automatic via `actions/setup-apple-sdk@v1.1.13`).
- **`Security/Security.h` or `AppKit/AppKit.h` not found:** You are in `nosdk` mode. Switch to `sdk_mode: apple-clt` (`accept_apple_clt_license: 'true'`) or `xcode-archive`.
- **`ld64.lld` / `libtool` errors in `cc-rs`:** Ensure `AR_aarch64_apple_darwin=llvm-ar-18` and `CARGO_TARGET_*_LINKER` wrapper are active (automatic via `actions/setup-apple-sdk@v1.1.13`).

## 4. Included Resources
- Complete compiler/linker env table: [`references/darwin-flags-reference.md`](references/darwin-flags-reference.md)
- Reusable workflow call template: [`templates/macos-build.yml`](templates/macos-build.yml)
- Rust/Tauri multi-crate native macOS template: [`templates/macos-rust-tauri.yml`](templates/macos-rust-tauri.yml)
- Windows host (`windows-2025` & Windows 10/11) parity: the same composite actions (`setup-toolchain`, `setup-apple-sdk`, `package-macos`, `notarize-macos`) run natively on `windows-2025` using `darwinkit-pkgtools.exe` (`udif` + TN1150 HFS+ + `BOMStore v1` + `lipo`) and `rcodesign.exe` with NTFS owner-only ACLs (`icacls`) and `if: always()` key scrubbing. See `docs/WINDOWS_ARCHITECTURE.md`.
