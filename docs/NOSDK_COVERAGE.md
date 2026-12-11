# Apple SDK Modes & `nosdk` Coverage Matrix

Machine-readable manifest: [`docs/nosdk-coverage.json`](nosdk-coverage.json)

`ios-on-linux` never commits or redistributes proprietary Apple SDK headers. Instead, `actions/setup-apple-sdk` supports **three explicit SDK modes** on `ubuntu-24.04` so every repository and autonomous coding agent knows upfront which mode fits its target frameworks:

## 1. Decision Table (Pick Before Writing Any Workflow)

| SDK Mode | Secrets Needed? | Apple Download at CI Time? | Supported Targets | Use When |
|---|---|---|---|---|
| **`nosdk`** | **No** | **No** | `aarch64-apple-darwin`, `x86_64-apple-darwin`, `arm64-apple-ios`, `arm64-apple-ios-simulator` | Pure C99/C11/POSIX Mach-O compiles/links, minimal ObjC ABI checks, or minimal `x86sim` smoke headers (`CoreFoundation` / partial `Foundation` / `UIKit` stubs). |
| **`apple-clt`** *(opt-in: `accept_apple_clt_license: true`)* | **No** | **Yes** (~70 MB `CLTools_macOSNMOS_SDK.pkg` directly from Apple's public `swscan.apple.com` / `swcdn.apple.com` catalog) | `aarch64-apple-darwin`, `x86_64-apple-darwin` | **Full macOS Desktop C / C++ / Objective-C / Rust / Tauri / CMake apps** needing `AppKit`, `Security`, `Security/AuthSession.h`, `ServiceManagement`, `ApplicationServices`, `CommonCrypto`, `libbsm`, `sys/acl.h`, `sys/xattr.h`, `sys/event.h`, `libSystem.tbd`, etc. — **with zero owner Xcode archive and zero secrets!** With `install_swift: 'true'`, it also builds **Swift (`swiftc` / SwiftPM) macOS apps** (AppKit/Foundation, `@Observable`). This uses the CLT Swift runtime plus a matching swift.org Linux `swiftc`; `#Predicate`/`#Expression`/`#Preview` are not available. |
| **`xcode-archive`** *(secret: `XCODE_SDK_TAR_ZST_URL`)* | **Yes** (`XCODE_SDK_TAR_ZST_URL`) | **No** (pulls owner's private slim archive) | **All** (`iPhoneOS`, `iPhoneSimulator`, `MacOSX`) + **Swift** | Full **Swift / SwiftPM / SwiftUI / UIKit / Xcodeproj / KMP / Compose Multiplatform** iOS apps and Swift macOS apps via `xtool sdk install --slim`. |

## 2. Exact `nosdk` Coverage Surface

### Included in `nosdk` (`sysroot/nosdk-darwin/` + `x86sim` `nosdk/headers`)
- **Clean-room C99/POSIX headers (`sysroot/nosdk-darwin/usr/include/`):** `stdint.h`, `stddef.h`, `stdbool.h`, `stdarg.h`, `limits.h`, `stdio.h`, `stdlib.h`, `string.h`, `pthread.h`, `fcntl.h`, `dlfcn.h`, `mach-o/dyld.h`, `uuid/uuid.h`, `Block.h`.
- **Clean-room Darwin TBD v4 link stubs (`sysroot/nosdk-darwin/usr/lib/`):** `libSystem.tbd`, `libobjc.tbd`.
- **Bundled `x86sim` `nosdk/headers`:** `Availability.h`, `TargetConditionals.h`, `stdio.h`, `stdlib.h`, `string.h`, `inttypes.h`, `math.h`, `errno.h`, `ctype.h`, `time.h`, `unistd.h`, `assert.h`, `sys/{cdefs,param,types}.h`, `dispatch/dispatch.h`, `os/log.h`, minimal `CoreFoundation.h`, partial `Foundation/*.h`, `CoreGraphics.h`, `CoreMedia.h`, `UIKit.h`, `SafariServices.h` (+ `.tbd`), `UserNotifications.h`.

### NOT Included in `nosdk` (Upgrade to `apple-clt` or `xcode-archive`)
- **macOS Desktop Frameworks:** `AppKit.framework`, `Security.framework` (including `Security/AuthSession.h`), `ApplicationServices.framework`, `ServiceManagement.framework`, `SystemConfiguration.framework`, `IOKit.framework`, `Metal.framework`, `Cocoa.framework`.
- **System Headers & Libraries:** `bsm/libbsm.h`, `libbsm.tbd`, `CommonCrypto/CommonDigest.h`, `sys/acl.h`, `sys/xattr.h`, `sys/event.h`, `sys/vnode.h`, `sys/attr.h`, `sys/mount.h`, `membership.h`, `CoreFoundation.tbd`, `Foundation.tbd`, `Security.tbd`, `AppKit.tbd`.
- **Swift Standard Library & Overlays:** `SwiftUI`, full `UIKit`, `Combine`, `Foundation` Swift overlays. For macOS, `apple-clt` + `install_swift: 'true'` provides the stdlib and the `Foundation`/`AppKit`/`Combine` overlays (SwiftUI `#Preview` has no Linux plugin). iOS needs `xcode-archive` + `xtool sdk install --slim`.

## 3. Generating Your Own Slim Xcode Archive (`xcode-archive` Mode)
Run [`scripts/create-slim-xcode-sdk.sh`](../scripts/create-slim-xcode-sdk.sh) once on any machine with your authorized `Xcode.app`:

```bash
# Unified iPhoneOS + iPhoneSimulator + MacOSX + Swift toolchain archive:
./scripts/create-slim-xcode-sdk.sh /Applications/Xcode.app ./xcode-sdk-slim.tar.zst

# Or macOS-only compact archive:
./scripts/create-slim-xcode-sdk.sh --macos-only /Applications/Xcode.app ./macosx-sdk-slim.tar.zst
```
