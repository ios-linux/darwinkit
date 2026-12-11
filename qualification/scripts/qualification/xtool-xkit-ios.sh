#!/usr/bin/env bash
set -euo pipefail
umask 077

work="${RUNNER_TEMP:?}/xtool-xkit-ios-private"
source="${GITHUB_WORKSPACE:?}/.deps/xtool"
consumer="$work/consumer"
scratch="$work/build"
core="$scratch/checkouts/xtool-core"
triple=arm64-apple-ios
frameworks=(plist libimobiledeviceGlue usbmuxd libimobiledevice)
targets=(XKit CXKit DeveloperAPI XUtils)

export XDG_CONFIG_HOME="$work/xdg-config"
export TMPDIR="$work/tmp"
export CLANG_MODULE_CACHE_PATH="$work/clang-module-cache"
export SWIFT_MODULE_CACHE_PATH="$work/swift-module-cache"

package_options=(
  --package-path "$consumer" --scratch-path "$scratch"
  --cache-path "$work/swiftpm-cache" --config-path "$work/swiftpm-config"
  --security-path "$work/swiftpm-security" --manifest-cache local
  --only-use-versions-from-resolved-file
)

fail() {
  printf '::error::%s\n' "$1" >&2
  exit 1
}

write_build_diagnostics() {
  # Keep the compiler's error headers and omit commands, source excerpts and SDK contents.
  python3 - "$work/ios-build.log" "$1" > "$RUNNER_TEMP/xtool-xkit-ios-diagnostics.txt" <<'PY'
import re
import sys

log, status = sys.argv[1:]
print(f"SwiftPM exit status: {status}")
ansi = re.compile(r"\x1b\[[0-?]*[ -/]*[@-~]")
header = re.compile(
    r"^(?:(?:/.+?:\d+(?::\d+)?|[\w.+-]+): )?(?:fatal )?error: "
    r"|^Undefined symbols for architecture "
)
absolute_path = re.compile(r"(?<![\w/])/(?:[^\s:/\"'<>]+/)+")
diagnostics = set()
with open(log, encoding="utf-8", errors="replace") as stream:
    for raw in stream:
        line = ansi.sub("", raw).strip()
        if not header.match(line):
            continue
        line = absolute_path.sub("<path>/", line)[:600]
        if line in diagnostics:
            continue
        print(line)
        diagnostics.add(line)
        if len(diagnostics) == 30:
            break
if not diagnostics:
    print("No compiler or linker error header was found.")
PY
}

verify_device() {
  local report=$1 file_type=$2
  if ! grep -Fxq 'Format: Mach-O arm64' "$report" ||
    ! grep -Eq "^[[:space:]]*FileType: $file_type([[:space:]]|$)" "$report" ||
    [[ $(grep -Ec '^[[:space:]]*Platform:' "$report") != 1 ]] ||
    ! grep -Eiq '^[[:space:]]*Platform: (iOS|2)$' "$report" ||
    ! grep -Eq '^[[:space:]]*Version: 17\.0(\.0)?$' "$report"; then
    fail "LLVM did not find the expected ARM64 iPhoneOS 17.0 $file_type record."
  fi
}

# A failed or interrupted SDK step cleans up immediately. The workflow finalizer
# also owns this entire directory if the process cannot finish its trap.
cleanup_on_failure() {
  local status=$?
  if (( status != 0 )); then
    rm -rf -- "$work"
  fi
}

trap cleanup_on_failure EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

case "${1:-}" in
  prepare)
    test "${RUNNER_ENVIRONMENT:-}" = github-hosted
    test "${RUNNER_OS:-}" = Linux
    test "$(uname -m)" = x86_64
    mkdir -p "$TMPDIR" "$XDG_CONFIG_HOME" "$consumer/Sources/XKitLinkWitness" "$consumer/Tests/IOSOnlyXCTestWitness"
    xtool_sha=$(git -C "$source" rev-parse HEAD)
    export XTOOL_VERSION="ios-linux-$xtool_sha"

    host_options=(
      --package-path "$source" --scratch-path "$work/host-build"
      --cache-path "$work/swiftpm-cache" --config-path "$work/swiftpm-config"
      --security-path "$work/swiftpm-security" --manifest-cache local
      --only-use-versions-from-resolved-file --build-system native
    )
    swift build "${host_options[@]}" --jobs 2 --product xtool
    host_bin=$(swift build "${host_options[@]}" --show-bin-path)
    install -m 700 "$host_bin/xtool" "$work/xtool"
    rm -rf -- "$work/host-build"

    # XKit is an automatic library. A real consumer makes SwiftPM build its
    # full target graph and link the resulting objects into a device executable.
    ln -s "$source" "$consumer/xtool"
    cat > "$consumer/Package.swift" <<'SWIFT'
// swift-tools-version: 6.4
import PackageDescription

let package = Package(
    name: "XKitLinkQualification",
    platforms: [.iOS(.v17)],
    dependencies: [.package(path: "xtool")],
    targets: [
        .executableTarget(
            name: "XKitLinkWitness",
            dependencies: [.product(name: "XKit", package: "xtool")],
            swiftSettings: [.treatAllWarnings(as: .error)]
        ),
        .testTarget(
            name: "IOSOnlyXCTestWitness",
            swiftSettings: [.treatAllWarnings(as: .error)]
        )
    ]
)
SWIFT
    cat > "$consumer/Tests/IOSOnlyXCTestWitness/XCTestWitness.swift" <<'SWIFT'
import Foundation
import Testing
import XCTest

#if !os(iOS) || !targetEnvironment(simulator) || !arch(arm64)
#error("This XCTest witness requires ARM64 iOS Simulator.")
#endif

final class IOSOnlyXCTestWitness: XCTestCase {
    func testFoundationRoundTrip() {
        XCTAssertEqual(UUID().uuidString.count, 36)
    }
}

@Test func swiftTestingWitnessCompilesAgainstSlimSDK() {
    #expect(1 + 1 == 2)
}
SWIFT
    cat > "$consumer/Sources/XKitLinkWitness/Witness.swift" <<'SWIFT'
import Foundation
import SwiftUI
import XKit

#if !os(iOS) || targetEnvironment(simulator) || !arch(arm64)
#error("This product requires ARM64 iPhoneOS.")
#endif

extension EnvironmentValues {
    @Entry var qualificationXKit = true
}

@main
struct XKitLinkWitness {
    @MainActor
    static func main() async {
        let path = CommandLine.arguments[0]
        let profile = try? Mobileprovision(data: Data(path.utf8))
        let entitlements = try? await RCodesignSigner().analyze(executable: URL(fileURLWithPath: path))
        print(EnvironmentValues().qualificationXKit, profile != nil, entitlements != nil)
    }
}
SWIFT
    cp "$source/Package.resolved" "$consumer/Package.resolved"
    swift package "${package_options[@]}" resolve

    # Preserve the release's products, target names and binary checksums.
    # This manifest is evaluated on the host, where its default selects ELF libraries.
    core_sha=$(jq -er '.pins[] | select(.identity == "xtool-core") | .state.revision' "$consumer/Package.resolved")
    test "$core_sha" = 154d7213c12e3f21d50793f50ec7bfb89cfd3918 ||
      fail "Review the qualification manifest adjustment for the new xtool-core revision."
    test "$(git -C "$core" rev-parse HEAD)" = "$core_sha"
    test "$(git -C "$core" status --porcelain)" = ""
    chmod u+w "$core/Package.swift"
    sed -i 's/^let useSystemLibraries = true$/let useSystemLibraries = false/' "$core/Package.swift"
    grep -Fx 'let useSystemLibraries = false' "$core/Package.swift"
    test "$(git -C "$core" diff --name-only)" = Package.swift
    swift package "${package_options[@]}" resolve
    cmp "$source/Package.resolved" "$consumer/Package.resolved"
    git -C "$core" diff -- Package.swift > "$work/xtool-core-manifest.diff"
    test -s "$work/xtool-core-manifest.diff"
    ;;

  receive)
    case "$STORE_KIND" in
      persistent) export PACKAGE_REGISTRY_REF="${PERSISTENT_REF:?Persistent store pin is missing}" ;;
      ios-only-candidate) export PACKAGE_REGISTRY_REF="${CANDIDATE_REF:?iOS-only candidate pin is missing}" ;;
      *) fail "Unknown SDK store selection." ;;
    esac
    stage="$work/handoff"
    mkdir -p "$stage" "$work/Xcode.app"
    bash "$GITHUB_WORKSPACE/scripts/setup/receive-xcode-registry.sh" "$stage" \
      > "$work/receive.log" 2>&1 || fail "Private SDK store receive failed. Check the immutable pin and read access."
    unset GH_TOKEN PACKAGE_AGE_IDENTITY

    (
      cd "$stage"
      unzip -q artifact.zip xcode-sdk-input.tar.zst sdk.sha256 manifest.json
      grep -Ex '[0-9a-f]{64}  xcode-sdk-input\.tar\.zst' sdk.sha256 > expected.sha256
      test "$(wc -l < sdk.sha256)" -eq 1
      sha256sum --strict --check --status expected.sha256
      read -r sdk_hash _ < expected.sha256
      jq -e --arg hash "$sdk_hash" --arg kind "$STORE_KIND" '
        .xcode_version == "27.2" and .xcode_build == "27B52" and .host_arch == "arm64"
        and .sdk_sha256 == $hash and ($kind != "ios-only-candidate" or .sdk_scope == "ios-only")
      ' manifest.json >/dev/null
      jq -n --arg kind "$STORE_KIND" --arg digest "${PACKAGE_REGISTRY_REF##*@}" --arg hash "$sdk_hash" '
        {source: $kind, oci_digest: $digest, archive_sha256: $hash, xcode: "27.2", build: "27B52"}
      ' > "$work/sdk-provenance.json"
      rm -f -- artifact.zip
      tar --warning=no-unknown-keyword --no-same-owner --zstd -xf xcode-sdk-input.tar.zst -C "$work/Xcode.app"
    ) > "$work/extract.log" 2>&1 || fail "SDK archive hash, Xcode version or extraction check failed."
    rm -rf -- "$stage"
    ;;

  qualify)
    # Install using the host library search path. The cross-build uses the
    # Darwin dependency graph and the SDK's own Swift/Clang configuration.
    "$work/xtool" sdk install --slim "$work/Xcode.app" > "$work/install.log" 2>&1 ||
      fail "xtool sdk install --slim failed."
    rm -rf -- "$work/Xcode.app"
    unset LD_LIBRARY_PATH PKG_CONFIG_PATH SDKROOT

    sdks="$XDG_CONFIG_HOME/swiftpm/swift-sdks"
    bundle="$sdks/darwin.artifactbundle"
    device="Developer/Platforms/iPhoneOS.platform/Developer"
    sdk_path="$device/SDKs/iPhoneOS27.2.sdk"
    jq -e --arg triple "$triple" --arg root "$sdk_path" \
      '.targetTriples[$triple].sdkRootPath == $root' "$bundle/swift-sdk.json" >/dev/null
    jq -e '(.Version | tostring) == "27.2" and
      (.CanonicalName | ascii_downcase | IN("iphoneos", "iphoneos27.2"))' \
      "$bundle/$sdk_path/SDKSettings.json" >/dev/null
    test "$(realpath "$bundle/$device/usr/bin/swift-plugin-server")" = "$bundle/OpenAppleMacrosServer"
    test -x "$bundle/OpenAppleMacrosServer"
    llvm-readobj-18 --file-headers "$bundle/OpenAppleMacrosServer" > "$work/plugin-headers.log"
    grep -Ex 'Format: elf64-x86-64' "$work/plugin-headers.log"

    # Verify PR #13 generated per-platform link toolsets referencing -isysroot and -resource-dir.
    jq -e --arg triple "$triple" '.targetTriples[$triple].toolsetPaths == ["toolset-iPhoneOS.json"]' \
      "$bundle/swift-sdk.json" >/dev/null
    jq -e '.targetTriples["arm64-apple-ios-simulator"].toolsetPaths == ["toolset-iPhoneSimulator.json"]' \
      "$bundle/swift-sdk.json" >/dev/null
    test -s "$bundle/toolset-iPhoneOS.json"
    test -s "$bundle/toolset-iPhoneSimulator.json"
    jq -e '.swiftCompiler.extraCLIOptions | index("-isysroot") != null and index("-resource-dir") != null' \
      "$bundle/toolset-iPhoneOS.json" >/dev/null
    jq -e '.swiftCompiler.extraCLIOptions | index("-isysroot") != null and index("-resource-dir") != null' \
      "$bundle/toolset-iPhoneSimulator.json" >/dev/null

    device_options=(
      "${package_options[@]}" --build-system native --configuration debug
      --swift-sdk "$triple" --swift-sdks-path "$sdks"
    )
    bin=$(swift build "${device_options[@]}" --show-bin-path)
    # CXKit uses <openssl/...> includes. On Linux that spelling needs an
    # alias to the device framework SwiftPM copies into its -F directory.
    mkdir -p "$bin"
    ln -sfnT OpenSSL.framework "$bin/openssl.framework"

    start=$SECONDS
    # Relies solely on PR #13's installed toolset-iPhoneOS.json (zero manual -Xclang-linker flags).
    swift build "${device_options[@]}" --jobs 2 --verbose --product XKitLinkWitness \
      -Xswiftc -Xfrontend -Xswiftc -dump-macro-expansions > "$work/ios-build.log" 2>&1 || {
      write_build_diagnostics "$?" || printf '%s\n' 'Could not write SwiftPM diagnostics.' >&2
      fail "SwiftPM XKit iPhoneOS compilation or link failed."
    }
    build_seconds=$((SECONDS - start))

    # Qualify sealed --slim iOS-only XCTest + Swift Testing compilation for ARM64 iOS Simulator
    # using PR #13's generated toolset-iPhoneSimulator.json (zero manual -Xclang-linker flags).
    sim_options=(
      "${package_options[@]}" --build-system native --configuration debug
      --swift-sdk arm64-apple-ios-simulator --swift-sdks-path "$sdks"
    )
    sim_bin=$(swift build "${sim_options[@]}" --show-bin-path)
    sim_start=$SECONDS
    swift build "${sim_options[@]}" --jobs 2 --target IOSOnlyXCTestWitness > "$work/ios-xctest-build.log" 2>&1 || {
      cp "$work/ios-xctest-build.log" "$work/ios-build.log"
      write_build_diagnostics "$?" || printf '%s\n' 'Could not write SwiftPM diagnostics.' >&2
      fail "SwiftPM slim iOS Simulator XCTest/Testing compilation failed."
    }
    xctest_build_seconds=$((SECONDS - sim_start))
    xctest_obj=$(find "$sim_bin/IOSOnlyXCTestWitness.build" -type f -name '*.o' -print -quit)
    test -n "$xctest_obj" || fail "No ARM64 iOS Simulator object was produced for IOSOnlyXCTestWitness."
    llvm-readobj-18 --file-headers --macho-version-min "$xctest_obj" > "$work/xctest.llvm"
    grep -Fxq 'Format: Mach-O arm64' "$work/xctest.llvm"
    grep -Eiq '^[[:space:]]*Platform: (iOSSimulator|7)$' "$work/xctest.llvm"
    grep -Fq '__Key_qualificationXKit' "$work/ios-build.log" ||
      fail "SwiftUI @Entry did not emit the expected macro expansion."
    git -C "$core" diff -- Package.swift | cmp - "$work/xtool-core-manifest.diff"
    cmp "$source/Package.resolved" "$consumer/Package.resolved"
    test -z "$(git -C "$source" status --porcelain)"

    # Inspect LLVM's platform record, not just the architecture in the filename.
    for target in "${targets[@]}"; do
      object=$(find "$bin/$target.build" -type f -name '*.o' -print -quit)
      test -n "$object" || fail "No object was produced for $target."
      llvm-readobj-18 --file-headers --macho-version-min "$object" > "$work/$target.llvm"
      verify_device "$work/$target.llvm" Relocatable
    done
    exe="$bin/XKitLinkWitness"
    llvm-readobj-18 --file-headers --macho-version-min --needed-libs "$exe" > "$work/link.llvm"
    verify_device "$work/link.llvm" Executable
    grep -Eq '^[[:space:]]*SDK: 27\.2(\.0)?$' "$work/link.llvm"
    grep -Eq '^[[:space:]]*/usr/lib/libSystem\.B\.dylib$' "$work/link.llvm"
    for framework in "${frameworks[@]}"; do
      grep -Fq "@rpath/$framework.framework/$framework" "$work/link.llvm"
    done
    # OpenSSL is a binary framework and may be linked statically. The final
    # link invocation must select it even if the image has no load command.
    grep -E ' -o [^[:space:]]*/XKitLinkWitness([[:space:]]|$)' "$work/ios-build.log" > "$work/link-invocation.log"
    grep -Eq -- '-framework OpenSSL([[:space:]]|$)' "$work/link-invocation.log"
    llvm-nm-18 --defined-only --format=posix "$exe" > "$work/link-symbols.txt"
    grep -Eq '^_rcodesign_read_entitlements [Tt] ' "$work/link-symbols.txt"

    jq -n --slurpfile sdk "$work/sdk-provenance.json" \
      --arg commit "$(git -C "$source" rev-parse HEAD)" --arg qualification_commit "$GITHUB_SHA" \
      --arg lock_sha256 "$(sha256sum "$source/Package.resolved" | cut -d' ' -f1)" \
      --arg core_sha "$(git -C "$core" rev-parse HEAD)" \
      --arg overlay_sha256 "$(sha256sum "$work/xtool-core-manifest.diff" | cut -d' ' -f1)" \
      --arg plugin_sha256 "$(sha256sum "$bundle/OpenAppleMacrosServer" | cut -d' ' -f1)" \
      --arg executable_sha256 "$(sha256sum "$exe" | cut -d' ' -f1)" \
      --arg swift "$(swift --version | sed -n '1p')" --arg image_version "${ImageVersion:-unknown}" \
      --arg run "$GITHUB_RUN_ID" --arg attempt "$GITHUB_RUN_ATTEMPT" \
      --argjson build_seconds "$build_seconds" --argjson xctest_build_seconds "$xctest_build_seconds" '
        {status: "passed", repository: "ios-linux/xtool", commit: $commit,
         qualification_commit: $qualification_commit, run: $run, attempt: $attempt,
         runner: "ubuntu-24.04", runner_environment: "github-hosted", host_arch: "x86_64",
         image_version: $image_version, swift: $swift, swiftpm_backend: "native",
         sdk: $sdk[0], package_resolved_sha256: $lock_sha256,
         xtool_core_commit: $core_sha, xtool_core_manifest_diff_sha256: $overlay_sha256,
         product: "XKit", arm64_iphoneos_objects: ["XKit", "CXKit", "DeveloperAPI", "XUtils"],
         swiftui_entry_macro_expanded: true, linux_macro_plugin_sha256: $plugin_sha256,
         platform_link_toolsets_verified: true,
         ios_only_xctest_simulator_verified: true, xctest_build_seconds: $xctest_build_seconds,
         link: {triple: "arm64-apple-ios", platform: "iPhoneOS", minimum_os: "17.0",
                sdk_version: "27.2", executable_sha256: $executable_sha256, libsystem: true,
                dynamic_frameworks: ["plist", "libimobiledeviceGlue", "usbmuxd", "libimobiledevice"],
                openssl_framework_link_flag: true, rcodesign_defined_symbol: "_rcodesign_read_entitlements"},
         build_seconds: $build_seconds}
      ' > "$RUNNER_TEMP/xtool-xkit-ios-receipt.json"
    printf 'XKit compiled and linked for ARM64 iPhoneOS 17.0 with SDK 27.2 in %s seconds.\n' \
      "$build_seconds" >> "$GITHUB_STEP_SUMMARY"
    rm -rf -- "$work"
    ;;

  *) fail "Expected prepare, receive or qualify." ;;
esac
