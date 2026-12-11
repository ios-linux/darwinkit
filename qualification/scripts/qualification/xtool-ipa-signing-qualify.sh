#!/usr/bin/env bash
set -euo pipefail
umask 077

work="$RUNNER_TEMP/xtool-device-contracts"
evidence="$RUNNER_TEMP/xtool-qualification-evidence"
source="$GITHUB_WORKSPACE/.deps/xtool"
scripts="$GITHUB_WORKSPACE/scripts/qualification"

case "$1" in
  build)
    stage=$(mktemp -d "$work/sdk-stage.XXXXXX")
    export XDG_CONFIG_HOME="$work/device-build-config"
    trap 'rm -rf "$stage" "$XDG_CONFIG_HOME" "$work/project"' EXIT
    mkdir -m 700 "$XDG_CONFIG_HOME" "$stage/Xcode.app"
    (
      bash "$GITHUB_WORKSPACE/scripts/setup/receive-xcode-registry.sh" "$stage" >/dev/null 2>&1
    ) || { echo "::error::Encrypted SDK store retrieval failed"; exit 1; }
    unset PACKAGE_AGE_IDENTITY PACKAGE_REGISTRY_REF GH_TOKEN
    (
      cd "$stage"
      unzip -q artifact.zip xcode-sdk-input.tar.zst sdk.sha256
      sha256sum --check --status sdk.sha256
      tar --warning=no-unknown-keyword --zstd -xf xcode-sdk-input.tar.zst -C Xcode.app
      rm -f artifact.zip xcode-sdk-input.tar.zst
    )

    host_library_path=${LD_LIBRARY_PATH:-}
    export LD_LIBRARY_PATH="$work/tool/usr/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
    xtool="$work/tool/usr/bin/xtool"
    jq -er '.annotations["org.opencontainers.image.revision"]' "$work/appimage-manifest.json" |
      cmp - <(git -C "$source" rev-parse HEAD)
    "$xtool" --version > "$work/xtool-version.txt"
    "$xtool" sdk install --slim "$stage/Xcode.app" > "$stage/sdk-install.log" 2>&1 ||
      { echo "::error::xtool device SDK install failed"; exit 1; }

    project="$work/project"
    mkdir -p "$project/Sources/DeviceReleaseProbe"
    cat > "$project/Package.swift" <<'SWIFT'
// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "DeviceReleaseProbe",
    platforms: [.iOS(.v17)],
    products: [.library(name: "DeviceReleaseProbe", targets: ["DeviceReleaseProbe"])],
    targets: [.target(name: "DeviceReleaseProbe", swiftSettings: [.unsafeFlags(["-g"])],
                      linkerSettings: [.linkedFramework("UIKit")])]
)
SWIFT
    cat > "$project/Sources/DeviceReleaseProbe/ProbeApp.swift" <<'SWIFT'
import UIKit

#if DEBUG && SWIFT_PACKAGE
#error("This fixture must be compiled in Release.")
#endif
#if !os(iOS) || targetEnvironment(simulator) || !arch(arm64)
#error("This fixture must be compiled for ARM64 iPhoneOS.")
#endif

// Use a stable linkage name for the address lookup in the optimized image.
@MainActor
@inline(never)
@_silgen_name("qualificationWindowReady")
public func qualificationWindowReady(_ window: UIWindow) -> Bool {
    return !window.isHidden
}

@main
final class ProbeDelegate: UIResponder, UIApplicationDelegate {
    var window: UIWindow?

    func application(
        _ application: UIApplication,
        didFinishLaunchingWithOptions options: [UIApplication.LaunchOptionsKey: Any]?
    ) -> Bool {
        let window = UIWindow(frame: UIScreen.main.bounds)
        window.rootViewController = UIViewController()
        window.makeKeyAndVisible()
        self.window = window
        return qualificationWindowReady(window)
    }
}
SWIFT
    cat > "$project/xtool.yml" <<'YAML'
version: 1
bundleID: org.example.qualification.device-release
product: DeviceReleaseProbe
skipLSP: true
YAML
    (
      cd "$project"
      "$xtool" dev build --configuration release --triple arm64-apple-ios
    ) > "$stage/device-app.log" 2>&1 || {
      echo "::error::xtool Release device app build failed"
      tail -n 80 "$stage/device-app.log" | sed -E 's|/mnt/[^ ]+|<redacted-sdk-path>|g' || true
      exit 1
    }

    app="$work/DeviceReleaseProbe.app"
    cp -a "$project/xtool/DeviceReleaseProbe.app" "$app"
    # Link DWARF while the original object files and Swift modules still exist.
    mkdir -m 700 "$work/symbols"
    (
      cd "$project"
      /usr/lib/llvm-18/bin/dsymutil "$app/DeviceReleaseProbe" -o "$work/symbols/DeviceReleaseProbe.dSYM"
    )
    (
      cd "$project"
      "$xtool" dev build --configuration release --triple arm64-apple-ios --ipa
    ) > "$stage/cli-ipa.log" 2>&1 || { echo "::error::xtool CLI IPA build failed"; exit 1; }
    mv "$project/xtool/DeviceReleaseProbe.ipa" "$work/cli-device.ipa"
    python3 "$scripts/verify-xtool-ipa.py" cli "$work" "$evidence"

    # Exercise the v2 original-host path against the same Swift source and SDK.
    cat > "$project/xtool.yml" <<'YAML'
version: 2
bundleID: org.example.qualification.native-symbols
product: NativeSymbolsProbe
host:
  sources: [Sources/DeviceReleaseProbe/ProbeApp.swift]
  deploymentTarget: "17.0"
  linkedFrameworks: [UIKit]
  emitDSYM: true
YAML
    (
      cd "$project"
      export PATH="$PATH:/usr/lib/llvm-18/bin"
      for configuration in release debug; do
        "$xtool" dev build --configuration "$configuration" --triple arm64-apple-ios \
          --receipt "$configuration.json" > "$stage/native-$configuration.log" 2>&1 || {
          echo "::error::xtool native $configuration build failed"
          tail -n 60 "$stage/native-$configuration.log" | sed -E 's|/mnt/[^ ]+|<redacted-sdk-path>|g; s|/home/runner/work/_temp/[^ ]+|<redacted-temp>|g' || true
          exit 1
        }
        LD_LIBRARY_PATH="$host_library_path" python3 "$scripts/verify-xtool-ipa.py" "native-$configuration" "$project" "$evidence"
      done
    )

    # An independent native framework fixture isolates nested bundle signing from SwiftPM packaging.
    sdk="$stage/Xcode.app/Contents/Developer/Platforms/iPhoneOS.platform/Developer/SDKs/iPhoneOS27.2.sdk"
    test -d "$sdk"
    framework="$app/Frameworks/SealProbe.framework"
    mkdir -p "$framework"
    printf '%s\n' 'int qualification_seal_probe(void) { return 42; }' > "$stage/SealProbe.c"
    # Use the Darwin linker installed by xtool sdk install above.
    linker="$XDG_CONFIG_HOME/swiftpm/swift-sdks/darwin.artifactbundle/toolset/bin/ld64.lld"
    [[ -x "$linker" ]] || { echo "::error::Installed xtool SDK linker is missing"; exit 1; }
    (
      clang-18 -target arm64-apple-ios17.0 -O2 -g -c "$stage/SealProbe.c" -o "$stage/SealProbe.o"
      "$linker" -arch arm64 -dylib -platform_version ios 17.0 27.2 \
        -syslibroot "$sdk" -lSystem -install_name @rpath/SealProbe.framework/SealProbe \
        -o "$framework/SealProbe" "$stage/SealProbe.o"
    ) > "$stage/framework.log" 2>&1 || { echo "::error::ARM64 device framework build failed"; exit 1; }
    /usr/lib/llvm-18/bin/dsymutil "$framework/SealProbe" -o "$work/symbols/SealProbe.dSYM"
    python3 "$scripts/verify-xtool-ipa.py" prepare "$work" "$evidence"
    ;;
  symbolicate)
    python3 "$scripts/verify-xtool-ipa.py" symbolicate "$work" "$evidence"
    ;;
  verify)
    cp "$scripts/SyntheticIPAContracts.swift" "$source/Tests/XToolTests/"
    # Expose SwiftPM and compiler diagnostics before generating signing inputs.
    (cd "$source" && swift build --build-tests --only-use-versions-from-resolved-file --jobs 4)
    export XTOOL_SYNTHETIC_WORK="$work"
    issue_cert() {
      local stem=$1 common_name=$2 usage=$3
      openssl req -x509 -newkey rsa:2048 -nodes -sha256 -days 2 \
        -subj "/CN=$common_name/OU=SYNTH00001" -addext 'basicConstraints=critical,CA:FALSE' \
        -addext 'keyUsage=critical,digitalSignature' -addext "extendedKeyUsage=$usage" \
        -keyout "$work/$stem.key" -out "$work/$stem.pem" 2>/dev/null
    }
    issue_cert code-cert "Synthetic Qualification Code Signing" codeSigning
    issue_cert profile-cert "Synthetic Qualification Profile Signing" emailProtection
    openssl x509 -in "$work/code-cert.pem" -outform DER -out "$work/code-cert.der"
    openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out "$work/asc-synthetic.key"
    python3 "$scripts/verify-xtool-ipa.py" profile "$work" "$evidence"
    openssl cms -sign -binary -nodetach -in "$work/profile.plist" -outform DER \
      -signer "$work/profile-cert.pem" -inkey "$work/profile-cert.key" \
      -out "$work/synthetic.mobileprovision"

    (
      cd "$source"
      swift test --skip-build --only-use-versions-from-resolved-file --filter SyntheticIPAContracts
    ) > "$work/xkit.log" 2>&1 || {
      echo "::error::XKit synthetic profile, signer, archive or JWT contract failed"
      # Print only the source locations. Testing can include key material in expression values.
      grep -oE 'SyntheticIPAContracts[.]swift:[0-9]+(:[0-9]+)?' "$work/xkit.log" | sort -u || true
      exit 1
    }
    test -s "$work/xkit-contracts-passed"
    test -s "$work/synthetic-jwt-passed"
    python3 "$scripts/verify-xtool-ipa.py" signed "$work" "$evidence"
    jq -r '"Synthetic device IPA passed. Parent seal: \(.parent_seal)."' "$evidence/signed-ipa-contracts.json" \
      >> "$GITHUB_STEP_SUMMARY"
    ;;
  *) exit 2 ;;
esac
