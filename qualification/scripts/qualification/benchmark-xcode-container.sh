#!/usr/bin/env bash
set -euo pipefail

work=$(mktemp -d "$RUNNER_TEMP/xcode-container-benchmark.XXXXXX")
trap 'rm -rf "$work"' EXIT
evidence="$RUNNER_TEMP/xcode-container-timings"
mkdir -p "$evidence"
cp -R fixtures/swiftui "$work/fixture"
fixture="$work/fixture"
derived="$work/derived"

case "$(uname -s)" in
  Darwin)
    build=(xcodebuild)
    inspect=(xcrun vtool -show-build)
    xcodebuild -version | tee "$evidence/toolchain.txt"
    grep -Fx 'Build version 27B52' "$evidence/toolchain.txt"
    ;;
  Linux)
    app="$X86SIM_CI_DIR/appimage/AppRun"
    build=("$app" x86sim tool xcodebuild)
    inspect=(llvm-readobj-18 --file-headers --macho-version-min)
    export XCODEBUILD_ENGINE=xcbuild
    {
      grep -F 'x86sim-0.11.0-x86_64.AppImage' "$RUNNER_TEMP/x86sim-integrity.txt"
      "$app" version
      "$app" dev status
      swift --version
    } | tee "$evidence/toolchain.txt"
    ;;
esac
uname -sm >> "$evidence/toolchain.txt"
printf 'stage,configuration,seconds,swift_or_link_log_lines,source_sha256,executable_sha256,resource_sha256,implementation_file,implementation_sha256\n' > "$evidence/timings.csv"

build_stage() {
  local stage=$1 configuration=$2 optimization=$3
  local app_path="$derived/Build/Products/${configuration}-iphonesimulator/Qualification.app"
  local log="$evidence/$stage.log"
  /usr/bin/time -p "${build[@]}" -project "$fixture/Qualification.xcodeproj" -scheme Qualification \
    -configuration "$configuration" -sdk iphonesimulator -destination 'generic/platform=iOS Simulator' \
    -derivedDataPath "$derived" ARCHS=arm64 CODE_SIGNING_ALLOWED=NO SWIFT_OPTIMIZATION_LEVEL="$optimization" build \
    2>&1 | tee "$log"
  test -s "$app_path/Qualification"
  "${inspect[@]}" "$app_path/Qualification" > "$evidence/$stage-macho.txt"
  grep -Ei 'platform[[:space:]:]+(iossimulator|7)([[:space:]]|$)' "$evidence/$stage-macho.txt"
  cmp "$fixture/BuildFixture.txt" "$app_path/BuildFixture.txt"
  local implementation="$app_path/Qualification"
  if [[ -s "$app_path/Qualification.debug.dylib" ]]; then
    implementation="$app_path/Qualification.debug.dylib"
    "${inspect[@]}" "$implementation" > "$evidence/$stage-debug-dylib-macho.txt"
    grep -Ei 'platform[[:space:]:]+(iossimulator|7)([[:space:]]|$)' "$evidence/$stage-debug-dylib-macho.txt"
  fi
  local source_hash binary_hash resource_hash implementation_hash seconds steps
  source_hash=$(shasum -a 256 "$fixture/QualificationApp.swift" | awk '{print $1}')
  binary_hash=$(shasum -a 256 "$app_path/Qualification" | awk '{print $1}')
  resource_hash=$(shasum -a 256 "$app_path/BuildFixture.txt" | awk '{print $1}')
  implementation_hash=$(shasum -a 256 "$implementation" | awk '{print $1}')
  seconds=$(awk '$1 == "real" { value=$2 } END { print value }' "$log")
  steps=$(awk '/^(SwiftCompile|Ld |\[[0-9]+\/[0-9]+\] (Swift|Link))/{n++} END{print n+0}' "$log")
  [[ -n "$seconds" ]]
  printf '%s,%s,%s,%s,%s,%s,%s,%s,%s\n' "$stage" "$configuration" "$seconds" "$steps" \
    "$source_hash" "$binary_hash" "$resource_hash" "${implementation##*/}" "$implementation_hash" |
    tee -a "$evidence/timings.csv"

  local debug_symbols="$app_path.dSYM/Contents/Resources/DWARF"
  if [[ -d "$debug_symbols" ]]; then
    if [[ "$(uname -s)" == Darwin ]]; then
      xcrun dwarfdump --uuid "$app_path/Qualification" "$debug_symbols"/* > "$evidence/$stage-debug-symbols.txt"
    elif command -v llvm-dwarfdump-18 >/dev/null; then
      llvm-dwarfdump-18 --uuid "$app_path/Qualification" "$debug_symbols"/* > "$evidence/$stage-debug-symbols.txt"
    fi
  fi
}

original='SwiftUI reference'
updated='SwiftUI reference updated for incremental benchmark'
test ! -e "$derived"
build_stage clean-debug Debug -Onone
build_stage no-change Debug -Onone
python3 - "$fixture/QualificationApp.swift" "$original" "$updated" <<'PY'
from pathlib import Path
import sys

source = Path(sys.argv[1])
text = source.read_text()
assert text.count(sys.argv[2]) == 1
source.write_text(text.replace(sys.argv[2], sys.argv[3]))
PY
build_stage swift-change Debug -Onone
printf 'Updated synthetic build resource.\n' > "$fixture/BuildFixture.txt"
build_stage resource-change Debug -Onone
cp fixtures/swiftui/{BuildFixture.txt,QualificationApp.swift} "$fixture/"
build_stage clean-release Release -O

awk -F, '
  $1 == "no-change" { warm_source = $5; warm_implementation = $9 }
  $1 == "swift-change" { edit_source = $5; edit_implementation = $9 }
  END {
    if (!warm_source || !edit_source || warm_source == edit_source || warm_implementation == edit_implementation) {
      print "The Swift source edit did not produce a different simulator implementation binary."
      exit 1
    }
  }
' "$evidence/timings.csv"
