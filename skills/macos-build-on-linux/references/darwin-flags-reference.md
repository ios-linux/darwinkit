# Darwin Cross-Compilation Flags & Environment Reference (`ubuntu-24.04`)

All variables below are exported automatically by `ios-linux/ios-on-linux/actions/setup-apple-sdk@main`.

## 1. Core SDK Variables
| Variable | Value |
|---|---|
| `SDKROOT` / `MACOSX_SDKROOT` | Resolved path to `MacOSX<ver>.sdk` (or `nosdk-darwin` in `nosdk` mode) |
| `MACOSX_DEPLOYMENT_TARGET` | Deployment target (default `15.0`) |
| `PKG_CONFIG_ALLOW_CROSS` | `1` |
| `PKG_CONFIG_SYSROOT_DIR` | `$SDKROOT` (blocks Ubuntu host `/usr/lib/x86_64-linux-gnu/pkgconfig` leakage) |
| `PKG_CONFIG_LIBDIR` | `$SDKROOT/usr/lib/pkgconfig` |

## 2. `aarch64-apple-darwin` (Apple Silicon)
| Variable | Value |
|---|---|
| `CC_aarch64_apple_darwin` | `clang-18` |
| `CXX_aarch64_apple_darwin` | `clang++-18` |
| `AR_aarch64_apple_darwin` | `llvm-ar-18` |
| `CFLAGS_aarch64_apple_darwin` | `--target=arm64-apple-macos15.0 -isysroot $MACOSX_SDKROOT --sysroot=$MACOSX_SDKROOT -mmacosx-version-min=15.0` |
| `CXXFLAGS_aarch64_apple_darwin` | Same as `CFLAGS_aarch64_apple_darwin` |
| `OBJCFLAGS_aarch64_apple_darwin` | Same as `CFLAGS_aarch64_apple_darwin` |
| `BINDGEN_EXTRA_CLANG_ARGS_aarch64_apple_darwin` | Same as `CFLAGS_aarch64_apple_darwin` |
| `CARGO_TARGET_AARCH64_APPLE_DARWIN_LINKER` | `apple-clang-aarch64-darwin` wrapper (`clang-18 --target=arm64-apple-macos15.0 -isysroot $MACOSX_SDKROOT -fuse-ld=lld`) |
| `CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS` | `-C link-arg=--target=arm64-apple-macos15.0 -C link-arg=-isysroot -C link-arg=$MACOSX_SDKROOT -C link-arg=-fuse-ld=lld` |
| `CMAKE_TOOLCHAIN_MACOS_ARM64` | Generated CMake toolchain file (`CMAKE_SYSTEM_NAME=Darwin`, `arm64`, `clang-18`, `lld`) |

## 3. `x86_64-apple-darwin` (Intel Mac)
Identical variables with `x86_64_apple_darwin` / `X86_64_APPLE_DARWIN` / `x86_64-apple-macos15.0` and `CMAKE_TOOLCHAIN_MACOS_X86_64`.

## 4. Swift (`swiftc` / SwiftPM) for macOS
With `sdk_mode: apple-clt` + `install_swift: 'true'` the action also installs a Linux `swiftc` of the SDK's compiler version and exports:

| Variable | Value |
|---|---|
| `SWIFTC` | swift.org Linux `swiftc` (signature-checked against `scripts/swift-org-keys.asc`, or `swift_toolchain_sha256`) |
| `SWIFT_TOOLCHAIN_DIR` | That toolchain's root (`usr/bin/swift`, `swift-build`, plugins) |
| `SWIFT_VERSION_MACOS` | Toolchain version, e.g. `6.4.2` (defaults to the CLT's Apple Swift version) |
| `SWIFT_RESOURCE_DIR_MACOS` | CLT `usr/lib/swift` (macosx compatibility archives, shims, clang resources) |
| `SWIFT_MACOS_ARM64_FLAGS` | `-target arm64-apple-macos<min> -sdk $MACOSX_SDKROOT -resource-dir $SWIFT_RESOURCE_DIR_MACOS -use-ld=lld -Xclang-linker --ld-path=<ld64.lld wrapper> -Xclang-linker -isysroot -Xclang-linker $MACOSX_SDKROOT` (space-separated; paths contain no spaces) |
| `SWIFT_MACOS_X86_64_FLAGS` | Same with `x86_64-apple-macos<min>` |
| `SWIFT_SDK_BUNDLE_MACOS` | `darwin-clt.artifactbundle` (Swift SDK for `arm64-apple-macosx` / `x86_64-apple-macosx`) |
| `SWIFT_SDKS_PATH_MACOS` | Directory to pass as `--swift-sdks-path` |
| `SWIFT_BUILD_MACOS` | Wrapper: `"$SWIFT_BUILD_MACOS" arm64-apple-macosx -c release` runs `swift build --build-system native --swift-sdk <triple>` with `SDKROOT` unset |

```bash
"$SWIFTC" $SWIFT_MACOS_ARM64_FLAGS -O main.swift -o app-arm64
"$SWIFTC" $SWIFT_MACOS_X86_64_FLAGS -O main.swift -o app-x86_64
llvm-lipo-18 -create app-arm64 app-x86_64 -output app
rcodesign sign --binary-identifier com.example.app --code-signature-flags runtime app
python3 scripts/check-swift-macos-binary.py app --arch arm64 --arch x86_64 --minos 13.0 \
  --signed --hardened-runtime --identifier com.example.app
```

## 5. Packaging & Code Signing Commands
```bash
# Universal Mach-O binary:
llvm-lipo -create target/aarch64-apple-darwin/release/app target/x86_64-apple-darwin/release/app -output MyApp

# Sign .app bundle (ad-hoc):
rcodesign sign MyApp.app

# Sign .app bundle (Developer ID .p12 with hardened runtime):
rcodesign sign --p12-file cert.p12 --p12-password "$APPLE_P12_PASSWORD" --code-signature-flags runtime MyApp.app
```
