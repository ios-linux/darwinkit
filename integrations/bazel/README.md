# DarwinKit Bazel `rules_apple` Bzlmod Overlay & Remote Cache Integration

This directory provides a Bzlmod overlay template for building Apple (`iOS Simulator`, `iOS`, `macOS`) targets with Bazel (`rules_apple` + `rules_swift` + `apple_support`) on Linux and Windows hosts backed by DarwinKit's cross-build toolchain (`x86sim tool`, `clang`, `swiftc`, `ld64.lld`, `darwinkit-metalc`, `actool`, `ibtool`) and the optional `darwinkit-cache` HTTP CAS sidecar.

## Quickstart

1. Start the optional `darwinkit-cache` sidecar (REAPI v2 HTTP CAS + `sccache` + Gradle):
   ```bash
   darwinkit-cache --listen 127.0.0.1:9090 --dir "${XDG_CACHE_HOME:-$HOME/.cache}/darwinkit-cache" --max-mb 4096
   ```
2. Copy `MODULE.bazel.template` into your Bazel workspace as `MODULE.bazel` (replacing `@PROJECT_NAME@`) and import `.bazelrc.darwinkit` from your workspace `.bazelrc`:
   ```text
   try-import %workspace%/integrations/bazel/.bazelrc.darwinkit
   ```
3. Point `DARWIN_SDK_BUNDLE` at your locally installed Darwin SDK (`xtool sdk install` / `x86sim dev setup sdk`, never redistributed or committed) and build:
   ```bash
   export DARWIN_SDK_BUNDLE="${XDG_CONFIG_HOME:-$HOME/.config}/swiftpm/swift-sdks/darwin.artifactbundle"
   bazel build //App:MyApp --config=darwinkit-ios-sim --config=darwinkit-cache
   ```

## Files

- `MODULE.bazel.template` — Bzlmod root wiring `apple_support`, `rules_swift`, `rules_apple`, `@darwinkit_xcode_config`, and `@darwinkit_apple_toolchains`.
- `xcode_config.bzl` — Synthetic `xcode_version` / `xcode_config` repository rule reading SDK versions directly from `$DARWIN_SDK_BUNDLE` (`SDKSettings.json`) without macOS `xcode-locator`.
- `darwinkit_toolchains.bzl` — Bzlmod extension generating Linux & Windows exec-platform Apple toolchain metadata pointing to DarwinKit's `xcrun`, `clang`, `swiftc`, `ld64.lld`, `darwinkit-metalc`, `actool`, and `ibtool`.
- `.bazelrc.darwinkit` — Ready-to-use Bazel configs (`darwinkit-ios-sim`, `darwinkit-ios`, `darwinkit-macos`, `darwinkit-cache`, `darwinkit-explicit-modules`).
