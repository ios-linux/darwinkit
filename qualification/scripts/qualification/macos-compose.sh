#!/usr/bin/env bash
set -euo pipefail

evidence="$RUNNER_TEMP/compose-evidence"
mkdir -p "$evidence"
tool_dir=$(mktemp -d "$RUNNER_TEMP/gradle-tool.XXXXXX")
trap 'rm -rf "$tool_dir"' EXIT
frame_check="$tool_dir/compose-frame-check"
if [[ "${COMPOSE_RESOURCE_TEST:-false}" == true ]]; then
  bash scripts/qualification/prepare-compose-resources.sh | tee "$evidence/fixture-font-sha256.txt"
  export ORG_GRADLE_PROJECT_qualificationResources=true
  python3 -m venv "$tool_dir/images"
  export REFERENCE_RESOURCE_PYTHON="$tool_dir/images/bin/python"
  "$REFERENCE_RESOURCE_PYTHON" -m pip --disable-pip-version-check install Pillow==12.1.1
elif [[ "${COMPOSE_PIPELINE_BENCHMARK:-false}" != true &&
        "${COMPOSE_UIKIT_INTEROP_TEST:-false}" != true &&
        "${COMPOSE_SHEET_TEST:-false}" != true &&
        "${REFERENCE_IOS_X64:-false}" != true &&
        -z "${REFERENCE_EXPORT_DIR:-}" && -z "${REFERENCE_CINTEROP_DIR:-}" && -z "${REFERENCE_KMP_TEST_DIR:-}" &&
        -z "${REFERENCE_FRAMEWORK_EXPORT_DIR:-}" ]]; then
  xcrun swiftc scripts/qualification/ComposeFrameCheck.swift -o "$frame_check" 2>&1 | tee "$evidence/frame-check-build.log"
fi
export GRADLE_USER_HOME="$tool_dir/home"
export JAVA_HOME=$(/usr/libexec/java_home -v 17)
export PATH="$JAVA_HOME/bin:$PATH"

version=8.14.3
archive="$tool_dir/gradle.zip"
url="https://services.gradle.org/distributions/gradle-$version-bin.zip"
digest=bd71102213493060956ec229d946beee57158dbd89d0e62b91bca0fa2c5f3531
{
  printf 'gradle_archive=%s\ngradle_sha256=%s\n' "$url" "$digest"
  printf 'commit=%s\nrun=%s\nattempt=%s\nimage=%s\n' \
    "$GITHUB_SHA" "$GITHUB_RUN_ID" "$GITHUB_RUN_ATTEMPT" "${ImageVersion:-unknown}"
  java -version
  xcodebuild -version
  sysctl hw.ncpu hw.memsize
  shasum -a 256 fixtures/compose/shared/build.gradle.kts fixtures/compose/settings.gradle.kts fixtures/compose/gradle.properties \
    fixtures/compose/shared/src/iosMain/kotlin/qualification/ComposeReference.kt
} 2>&1 | tee "$evidence/toolchain.txt"
if [[ "${COMPOSE_PIPELINE_BENCHMARK:-false}" == true ]]; then
  git ls-files -z fixtures/compose | xargs -0 shasum -a 256 > "$evidence/compose-pipeline-source.sha256"
fi
if [[ "${COMPOSE_UIKIT_INTEROP_TEST:-false}" == true ]]; then
  git ls-files -z fixtures/compose | xargs -0 shasum -a 256 > "$evidence/compose-uikit-interop-source.sha256"
fi
if [[ "${COMPOSE_SHEET_TEST:-false}" == true || "${COMPOSE_GRAPHICS_TEST:-false}" == true ]]; then
  export ORG_GRADLE_PROJECT_qualificationComposeSheet=true
  git ls-files -z fixtures/compose | xargs -0 shasum -a 256 > "$evidence/compose-sheet-source.sha256"
fi
if [[ -n "${REFERENCE_FRAMEWORK_EXPORT_DIR:-}" && "${ORG_GRADLE_PROJECT_qualificationDynamicFramework:-false}" == true ]]; then
  # xcross reads a literal in the tracked Gradle file. Only this Mac producer changes it.
  python3 - <<'PYTHON'
from pathlib import Path

build = Path("fixtures/compose/shared/build.gradle.kts")
source = build.read_text()
static = "            isStatic = true\n"
if source.count(static) != 1:
    raise SystemExit("Expected one literal static framework setting in the fixture")
build.write_text(source.replace(static, "            isStatic = false\n"))
PYTHON
  shasum -a 256 fixtures/compose/shared/build.gradle.kts > "$evidence/dynamic-framework-build-input.sha256"
fi
curl --fail --silent --show-error --location --retry 2 --max-time 180 --output "$archive" "$url"
printf '%s  %s\n' "$digest" "$archive" | shasum -a 256 --check
unzip -q "$archive" -d "$tool_dir"

gradle="$tool_dir/gradle-$version/bin/gradle"
if [[ "${REFERENCE_IOS_X64:-false}" == true ]]; then
  xcodebuild -version | grep -Fx 'Build version 27B52'
  git ls-files -z fixtures/compose | xargs -0 shasum -a 256 > "$evidence/ios-x64-original-source.sha256"
  project="$tool_dir/ios-x64"
  cp -R fixtures/compose "$project"
  python3 - "$project/shared/build.gradle.kts" <<'ENABLE_INTEL_SIMULATOR_TARGET'
from pathlib import Path
import sys

build = Path(sys.argv[1])
source = build.read_text()
target = "    iosSimulatorArm64()\n"
if source.count(target) != 1:
    raise SystemExit("Expected the fixture to declare one arm64 simulator target")
build.write_text(source.replace(target, target + "    iosX64()\n"))
ENABLE_INTEL_SIMULATOR_TARGET
  shasum -a 256 "$project/shared/build.gradle.kts" > "$evidence/ios-x64-target-build.sha256"
  xcrun --sdk iphonesimulator --show-sdk-version > "$evidence/ios-x64-host-sdk.txt"
  args=(--project-dir "$project" --no-daemon --max-workers=2 --console=plain)
  /usr/bin/time -lp "$gradle" "${args[@]}" :shared:compileKotlinIosX64 2>&1 | tee "$evidence/ios-x64-compile.log"
  find "$project/shared/build" -name '*.klib' | sort > "$evidence/ios-x64-klib-products.txt"
  /usr/bin/time -lp "$gradle" "${args[@]}" :shared:linkReleaseFrameworkIosX64 2>&1 | tee "$evidence/ios-x64-link.log"
  binary="$project/shared/build/bin/iosX64/releaseFramework/ComposeProbe.framework/ComposeProbe"
  test -s "$binary"
  [[ "$(xcrun lipo -archs "$binary" | tee "$evidence/ios-x64-architecture.txt")" == x86_64 ]]
  shasum -a 256 "$binary" > "$evidence/ios-x64-framework.sha256"
  stat -f '%z' "$binary" > "$evidence/ios-x64-framework-bytes.txt"
  exit 0
fi
if [[ -n "${REFERENCE_KMP_TEST_DIR:-}" ]]; then
  mkdir -p "$REFERENCE_KMP_TEST_DIR"
  xcodebuild -version | grep -Fx 'Build version 27B52'
  kmp_options=()
  if [[ "${KMP_SOURCE_INFO:-default}" == noop ]]; then
    kmp_options+=(-Pkotlin.native.binary.sourceInfoType=noop)
  fi
  suite=${KMP_TEST_SUITE:-logic}
  if [[ "$suite" == compose-ui ]]; then
    kmp_options+=(-PqualificationComposeUiTest=true)
    export KMP_COMPOSE_INTERACTION_EXPECTED=true
  fi
  printf '%s\n' "$suite" > "$REFERENCE_KMP_TEST_DIR/test-suite.txt"
  printf 'source_info_type=%s\ntest_suite=%s\n' "${KMP_SOURCE_INFO:-default}" "$suite" \
    > "$evidence/native-test-compiler-options.txt"
  /usr/bin/time -lp "$gradle" --project-dir fixtures/compose --no-daemon --max-workers=2 --console=plain \
    "${kmp_options[@]}" :shared:linkDebugTestIosSimulatorArm64 2>&1 | tee "$evidence/native-test-build.log"
  executable=$(find fixtures/compose/shared/build/bin/iosSimulatorArm64/debugTest \
    -maxdepth 1 -name '*.kexe' -type f -print -quit)
  test -s "$executable"
  runner="$REFERENCE_KMP_TEST_DIR/QualificationKotlinTests.kexe"
  install -m 755 "$executable" "$runner"
  [[ "$(xcrun lipo -archs "$runner")" == arm64 ]]
  xcrun vtool -show-build "$runner" | tee "$evidence/native-test-macho.log"
  grep -E 'platform[[:space:]]+IOSSIMULATOR' "$evidence/native-test-macho.log"
  xcrun otool -L "$runner" > "$evidence/native-test-dependencies.log"
  (
    cd "$REFERENCE_KMP_TEST_DIR"
    if [[ "$suite" == compose-ui ]]; then
      printf 'compose-interaction\n' > test-capabilities.txt
      shasum -a 256 QualificationKotlinTests.kexe test-suite.txt test-capabilities.txt > kmp-test.sha256
    else
      shasum -a 256 QualificationKotlinTests.kexe test-suite.txt > kmp-test.sha256
    fi
  )

  runtime=$(xcrun simctl list runtimes available --json \
    | jq -er '.runtimes[] | select(.buildversion == "24B8117" and (.identifier | contains("iOS"))) | .identifier')
  device=$(xcrun simctl create QualificationKmpTest com.apple.CoreSimulator.SimDeviceType.iPhone-17-Pro "$runtime")
  finish_kmp() {
    xcrun simctl shutdown "$device" || true
    xcrun simctl delete "$device" || true
    rm -rf "$tool_dir"
  }
  trap finish_kmp EXIT
  printf 'runtime=%s\ndevice_type=iPhone 17 Pro\n' "$runtime" > "$evidence/native-test-runtime.txt"
  xcrun simctl boot "$device"
  xcrun simctl bootstatus "$device" -b
  KMP_TEST_SUITE="$suite" bash scripts/qualification/kmp-native-test.sh "$evidence/native-tests" \
    xcrun simctl spawn "$device" "$runner"
  exit 0
fi

if [[ -n "${REFERENCE_CINTEROP_DIR:-}" ]]; then
  ORG_GRADLE_PROJECT_qualificationCInterop=true /usr/bin/time -lp "$gradle" \
    --project-dir fixtures/compose --no-daemon --max-workers=2 --console=plain \
    :shared:cinteropQualificationNativeIosArm64
  build_dir=fixtures/compose/shared/build
  interop=$(find "$build_dir" -name '*qualificationNative*.klib' -type f -print -quit)
  if [[ -z "$interop" ]]; then
    manifest=$(find "$build_dir" -path '*/cinterop/*qualificationNative*/default/manifest' -print -quit)
    if [[ -n "$manifest" ]]; then
      interop=$(dirname "$(dirname "$manifest")")
    fi
  fi
  if [[ ! -e "$interop" ]]; then
    find "$build_dir" \( -iname '*cinterop*' -o -name manifest \) -print
    exit 1
  fi
  file "$interop"
  mkdir -p "$REFERENCE_CINTEROP_DIR"
  cp -R "$interop" "$tool_dir/qualificationNative.klib"
  tar -czf "$REFERENCE_CINTEROP_DIR/qualificationNative.tar.gz" -C "$tool_dir" qualificationNative.klib
  (cd "$REFERENCE_CINTEROP_DIR" && shasum -a 256 qualificationNative.tar.gz > cinterop.sha256)
  exit 0
fi

if [[ "${COMPOSE_CINTEROP:-false}" == true ]]; then
  export ORG_GRADLE_PROJECT_qualificationCInterop=true
  export REFERENCE_SWIFT_CINTEROP=true
fi

tasks=(:shared:linkDebugFrameworkIosSimulatorArm64)
host=ComposeHost.swift
marker=compose-effect-executed
if [[ "${COMPOSE_RESOURCE_TEST:-false}" == true ]]; then
  tasks+=(:shared:iosSimulatorArm64AggregateResources)
  host=ComposeResourceHost.swift
  marker=compose-resource-bytes-verified
  export REFERENCE_RESOURCE_DIR="$PWD/fixtures/compose/shared/build/kotlin-multiplatform-resources/aggregated-resources/iosSimulatorArm64"
fi
{
  set -x
  /usr/bin/time -lp "$gradle" --project-dir fixtures/compose --no-daemon --max-workers=2 \
    --console=plain --info "${tasks[@]}"
} 2>&1 | tee "$evidence/framework-build.log"

framework_dir="$PWD/fixtures/compose/shared/build/bin/iosSimulatorArm64/debugFramework"
framework="$framework_dir/ComposeProbe.framework"
test -s "$framework/ComposeProbe"
test -s "$framework/Headers/ComposeProbe.h"
if [[ "${COMPOSE_CINTEROP:-false}" == true ]]; then
  grep -F 'qualificationCSeed' "$framework/Headers/ComposeProbe.h" | tee "$evidence/cinterop-swift-export.txt"
fi
{
  file "$framework/ComposeProbe"
  xcrun lipo -info "$framework/ComposeProbe"
  shasum -a 256 "$framework/ComposeProbe" "$framework/Headers/ComposeProbe.h"
} | tee "$evidence/framework.txt"

if [[ -n "${REFERENCE_FRAMEWORK_EXPORT_DIR:-}" ]]; then
  export_dir="$REFERENCE_FRAMEWORK_EXPORT_DIR"
  product="$tool_dir/ComposeProbe.xcframework"
  mkdir -p "$export_dir"
  [[ "$(xcrun lipo -archs "$framework/ComposeProbe")" == arm64 ]]
  linkage=static
  if [[ "${ORG_GRADLE_PROJECT_qualificationDynamicFramework:-false}" == true ]]; then
    linkage=dynamic
    xcrun vtool -show-build "$framework/ComposeProbe" | tee "$evidence/framework-build-version.txt"
    grep -Eq 'platform[[:space:]]+IOSSIMULATOR' "$evidence/framework-build-version.txt"
    xcrun otool -D "$framework/ComposeProbe" | tee "$evidence/framework-install-name.txt"
    grep -Fx '@rpath/ComposeProbe.framework/ComposeProbe' "$evidence/framework-install-name.txt"
    xcrun otool -L "$framework/ComposeProbe" > "$evidence/framework-linked-libraries.txt"
  fi
  xcrun xcodebuild -create-xcframework -framework "$framework" -output "$product"
  variant="$product/ios-arm64-simulator/ComposeProbe.framework"
  # Archive only the generated Kotlin binary, header and module metadata.
  deliverable="$tool_dir/export/ComposeProbe.xcframework"
  clean_framework="$deliverable/ios-arm64-simulator/ComposeProbe.framework"
  mkdir -p "$clean_framework/Headers" "$clean_framework/Modules"
  install -m 644 "$product/Info.plist" "$deliverable/Info.plist"
  install -m 644 "$variant/ComposeProbe" "$variant/Info.plist" "$clean_framework/"
  install -m 644 "$variant/Headers/ComposeProbe.h" "$clean_framework/Headers/"
  install -m 644 "$variant/Modules/module.modulemap" "$clean_framework/Modules/"
  /usr/bin/time -lp tar -czf "$export_dir/ComposeProbe.tar.gz" -C "$tool_dir/export" ComposeProbe.xcframework
  cp "$evidence/toolchain.txt" "$export_dir/framework-producer.txt"
  printf 'framework_linkage=%s\n' "$linkage" >> "$export_dir/framework-producer.txt"
  (
    cd "$export_dir"
    shasum -a 256 ComposeProbe.tar.gz framework-producer.txt > framework.sha256
    wc -c ComposeProbe.tar.gz
  ) | tee "$evidence/framework-archive-size.txt"
  exit 0
fi

env REFERENCE_SWIFT_SOURCE="fixtures/compose/$host" \
  REFERENCE_MARKER="$marker" REFERENCE_FRAMEWORK_DIR="$framework_dir" \
  REFERENCE_FRAME_CHECK="$frame_check" \
  bash scripts/qualification/macos-reference.sh
