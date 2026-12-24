# Migrating to `ios-linux/darwinkit`

darwinkit is the unified successor of `ios-linux/ios-on-linux` (actions, reusable workflows, skills), `ios-linux/x86sim`
(the simulator engine, now `engine/`), `ios-linux/xtool` (now `engine/xtool`, shipped inside the same AppImage) and the
Kotlin integration of `ios-linux/ios-linux-qualification` (now `integrations/kotlin-linux-apple/`). The directory layout
of `actions/`, `.github/workflows/`, `scripts/`, `skills/` and `integrations/kotlin-linux-apple/` is unchanged.

## The one-line switch

Replace the repository name in every `uses:` line:

```diff
-      - uses: ios-linux/ios-on-linux/actions/setup-toolchain@main
+      - uses: ios-linux/darwinkit/actions/setup-toolchain@v1.1.12
```

The same swap works for `actions/setup-apple-sdk`, `actions/package-macos`, `actions/notarize-macos` and the reusable
workflows (`.github/workflows/build-ios-linux.yml`, `build-macos-linux.yml`, `run-ios-x86sim.yml`). For a one-shot
rewrite of a consumer repository:

```bash
grep -rl 'ios-linux/ios-on-linux/' .github | xargs sed -i 's#ios-linux/ios-on-linux/#ios-linux/darwinkit/#g'
```

## What changes underneath

| | ios-on-linux | darwinkit |
|---|---|---|
| Release | `xtool-280c93a8c` + `v0.11.0-wave-l.3` (two AppImages) | `v1.1.12`: dual-OS (`darwinkit-1.1.12-x86_64.AppImage`, `darwinkit-1.1.12-windows-x86_64.zip`, `darwinkit-simrootfs-1.1.12-x86_64.tar.zst`) |
| SHA-256 | two pins | Linux AppImage `ccd5708ede1447d24ddec057c3856d44cceae430eac00763ccaeb1aca3b5e259` · Windows zip `40355f3d746698c183e3d86ffde54a22d7523b56b542602b3f3ac40f9a30c6d5` · simrootfs `e482f8a119feaf56a954c8d2f35c9579f73871fe5806dca640defbed7e40307f` |
| `install_xtool: 'true'` | downloads `xtool-x86_64.AppImage`, puts its `usr/lib` on `LD_LIBRARY_PATH`, wraps `git`/`curl` | an `xtool` shim that runs `AppRun xtool` from the darwinkit AppImage; `LD_LIBRARY_PATH` untouched |
| `install_x86sim: 'true'` | downloads the x86sim AppImage | the same darwinkit AppImage (extracted once for both) |
| Bug reports | `ios-linux/ios-on-linux/issues` | `ios-linux/darwinkit/issues` |

Inputs that keep working unchanged: `install_xtool`, `install_x86sim`, `install_rcodesign`, `install_packaging_tools`,
`pkg_tools_release_url`, `pkg_tools_sha256`. Outputs `bin_dir` and `x86sim_appimage_dir` and the environment variables
`XTOOL_BIN`, `X86SIM_BIN`, `X86SIM_APPIMAGE_DIR` keep their meaning (`X86SIM_APPIMAGE_DIR` is the darwinkit AppImage
root, laid out as before). New: `DARWINKIT_APPIMAGE_DIR`, and `DARWINKIT_REF`
(`<release url>/<AppImage>#sha256=<digest>`), the single pin that replaces ios-on-linux's `XTOOL_REF` and `SIM_REF`
in receipts and cache keys (option-a's `check_bundle.py` and `qualify.sh` take it,
[darwinkit#4](https://github.com/ios-linux/darwinkit/issues/4)).

Deprecated inputs `xtool_release_url`, `xtool_sha256`, `x86sim_release_url`, `x86sim_appimage_name`, `x86sim_sha256`
are accepted and ignored with a warning; pin with `darwinkit_release_url`, `darwinkit_appimage_name` and
`darwinkit_sha256` instead.

The legacy repositories are left exactly as they are: existing consumers keep working until they switch.

## Workarounds you can drop

- **`x86sim device delete` exiting 3 on runners** ([ios-on-linux#16](https://github.com/ios-linux/ios-on-linux/issues/16)):
  delete now removes the overlay work folder itself: as the user in no-root mode, or with `sudo -n` where sudo needs
  no password. A step that runs `sudo -n rm -rf --one-file-system -- "$X86SIM_CACHE/a64prefix-<name>.workdir"` after
  the delete is no longer needed, and `device delete --stop` exits 0.
- **iOS lanes limited to single-device Bonjour rows** ([ios-on-linux#17](https://github.com/ios-linux/ios-on-linux/issues/17)):
  set `X86SIM_MDNS_WIRE=1` (or the service types, e.g. `X86SIM_MDNS_WIRE=_parlor._tcp`) in the environment of
  `x86sim start`. The phone's Bonjour then reaches the runner's network (multicast DNS, IPv4), and LAN peers such as an
  Android device's NSD on the same network can discover it and be discovered by it.
- **Exporting `XTOOL_REF` and `SIM_REF` for option-a's bundle check** ([darwinkit#4](https://github.com/ios-linux/darwinkit/issues/4)):
  `actions/setup-toolchain` exports `DARWINKIT_REF`, which `check_bundle.py` records (as `darwinkit`, and for `xtool`
  and `x86sim`, both of which come from that AppImage).
- **Symlinking `xtool/swift-sdks/darwin.xtoolsdk` before `setup-apple-sdk`** ([darwinkit#5](https://github.com/ios-linux/darwinkit/issues/5)):
  `setup-apple-sdk` reads `swift-sdk.json` from `swiftpm/swift-sdks/darwin.artifactbundle`, where xtool installs it.
  It puts the runner image's Swift on `PATH` when `swiftc` is missing (`xtool sdk install` needs it). A matching
  swift.org toolchain on `PATH` before it is used as it is.
- **Repacking `MacOSX<ver>.sdk` at the top of a macOS-only archive** ([darwinkit#3](https://github.com/ios-linux/darwinkit/issues/3)):
  `setup-apple-sdk` finds SDKs 7 levels down an Xcode.app-rooted archive, as `scripts/create-slim-xcode-sdk.sh
  --macos-only` writes them.
- **Manual `.xcframework` extraction, `llvm-lipo` stripping, ObjC `-ObjC`/`-force_load`, nested `.bundle`/`PrivacyInfo.xcprivacy` copying, and SwiftPM `.binaryTarget` scripts** ([darwinkit#42](https://github.com/ios-linux/darwinkit/issues/42), [darwinkit#43](https://github.com/ios-linux/darwinkit/issues/43)):
  In `xtool.yml` (`version: 2`), point `xcframeworkDir` (or `xcframeworkDirs` / `xcframeworks`) at your vendor directory and set `resolveBinaryTargets: true` to consume `Package.swift` `.binaryTarget(name:url:checksum:)` slices natively on Linux, plus `host.lto: thin` and `host.emitDSYM: true` for complete DWARF `.dSYM` coverage across KMP, Swift, Objective-C, and C/C++:

  ```yaml
  version: 2
  bundleID: com.example.MyApp
  product: MyApp
  xcframeworkDir: Vendor/XCFrameworks
  resolveBinaryTargets: true
  host:
    sources: [Sources/App.swift]
    deploymentTarget: "17.0"
    emitDSYM: true
    lto: thin
  ```

- **Custom `llvm-dwarfdump` / Crashlytics symbol upload scripts** ([darwinkit#44](https://github.com/ios-linux/darwinkit/issues/44)):
  `actions/setup-toolchain` now installs canonical `dsymutil`, `llvm-dwarfdump`, `llvm-nm`, `llvm-objdump`, `llvm-strip`, and `darwinkit` shims, and `darwinkit symbols verify` / `darwinkit symbols upload-crashlytics` (plus `actions/symbols`) audit Mach-O ↔ `.dSYM` UUIDs, compile units, banned frameworks/symbols, and deterministic Crashlytics `.cSYM` uploads natively on Linux and Windows.
