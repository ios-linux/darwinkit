# Apple SDK Mode Decision Tree (`nosdk` vs `apple-clt` vs `xcode-archive`)

Evaluate in order from top to bottom:

1. **Does the project build iOS code (`xtool.yml`, an iOS `Package.swift` / `.xcodeproj` / `.xcworkspace`, UIKit/SwiftUI for iOS, KMP/CMP iOS) or any iOS `.app`/`.ipa`?**
   - **YES → Use `sdk_mode: xcode-archive`** with `secrets.XCODE_SDK_TAR_ZST_URL`.
   - Swift for **macOS only** (SwiftPM, AppKit/Foundation) needs no secret: `sdk_mode: apple-clt` + `accept_apple_clt_license: 'true'` with `install_swift: 'true'` in `setup-apple-sdk` (step 2), or `xcode-archive`.
   - Generate the archive once from an authorized `Xcode.app`:
     ```bash
     ./scripts/create-slim-xcode-sdk.sh /Applications/Xcode.app ./xcode-sdk-slim.tar.zst
     gh secret set XCODE_SDK_TAR_ZST_URL --repo <owner>/<repo> --body '<private-presigned-url>'
     ```
2. **Does the project build macOS Desktop binaries (`aarch64-apple-darwin` / `x86_64-apple-darwin` in Rust/Tauri, Objective-C, C, C++, or CMake) using Apple frameworks (`AppKit`, `Security`, `ServiceManagement`, `ApplicationServices`, `CommonCrypto`, `libbsm`, `sys/acl.h`, `sys/xattr.h`)?**
   - **YES, and `XCODE_SDK_TAR_ZST_URL` is NOT configured → Use `sdk_mode: apple-clt` with `accept_apple_clt_license: 'true'`.**
     - Zero secrets, zero Mac, zero Xcode archive required. Fetches official ~70 MB `CLTools_macOSNMOS_SDK.pkg` directly from Apple's public `swscan.apple.com` / `swcdn.apple.com` catalog at CI time and scrubs it at job end.
   - **YES, and `XCODE_SDK_TAR_ZST_URL` IS configured → Use `sdk_mode: auto` or `xcode-archive`.**
3. **Does the project only compile pure C99/C11/POSIX Mach-O code (`stdint.h`, `pthread.h`, `mach-o/dyld.h`, `uuid/uuid.h`, `libSystem.tbd`) with zero Apple frameworks?**
   - **YES → Use `sdk_mode: nosdk`** (zero secrets, zero Apple downloads).
   - Always verify exact header/framework coverage against `docs/nosdk-coverage.json` before choosing `nosdk`.
4. **Does the project also boot/run/test an iOS `.app` headlessly in `x86sim` on `ubuntu-24.04`?**
   - Add `install_x86sim: 'true'` in `actions/setup-toolchain@v1.1.13` and provide `secrets.XCODE_SYSTEM_RESOURCES_PKG_URL` (see `skills/ios-build-and-run-on-linux/SKILL.md`).
