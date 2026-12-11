#!/usr/bin/env bash
set -euo pipefail

work=$(mktemp -d "$RUNNER_TEMP/uikit-build-benchmark.XXXXXX")
trap 'rm -rf "$work"' EXIT
evidence="$RUNNER_TEMP/uikit-build-timings"
mkdir -p "$evidence"
target=arm64-apple-ios17.0-simulator
source=fixtures/x86sim-uikit/Main.m
case "$(uname -s)" in
  Darwin)
    xcodebuild -version | tee "$evidence/toolchain.txt"
    grep -Fx 'Build version 27B52' "$evidence/toolchain.txt"
    sdk=$(xcrun --sdk iphonesimulator --show-sdk-path)
    compiler=(xcrun --sdk iphonesimulator clang)
    linker=("${compiler[@]}" -target "$target" -isysroot "$sdk")
    inspect=(xcrun vtool -show-build)
    ;;
  Linux)
    sdk=/mnt/qualification/Xcode.app/Contents/Developer/Platforms/iPhoneSimulator.platform/Developer/SDKs/iPhoneSimulator27.2.sdk
    compiler=("$(dirname "$(readlink -f "$(command -v swift)")")/clang")
    bash scripts/setup/xtool-linker.sh "$work/toolset"
    linker=("$work/toolset/bin/ld64.lld" -arch arm64 -platform_version ios-simulator 17.0 27.2 -syslibroot "$sdk" -lobjc -lSystem -adhoc_codesign)
    inspect=(llvm-readobj-18 --file-headers --macho-version-min)
    ;;
esac
test -d "$sdk"
{
  uname -sm
  "${compiler[@]}" --version
  printf 'target=%s\nsdk=%s\n' "$target" "${sdk##*/}"
  shasum -a 256 "$source"
} | tee -a "$evidence/toolchain.txt"
printf 'sample,compile_seconds,link_seconds\n' > "$evidence/timings.csv"
for sample in 1 2 3 4 5; do
  object="$work/fixture-$sample.o"
  binary="$work/fixture-$sample"
  if ! /usr/bin/time -p "${compiler[@]}" -target "$target" -isysroot "$sdk" -fobjc-arc \
    -c "$source" -o "$object" 2> "$work/compile.time"; then
    cat "$work/compile.time" >&2
    exit 1
  fi
  if ! /usr/bin/time -p "${linker[@]}" -framework Foundation -framework UIKit \
    "$object" -o "$binary" 2> "$work/link.time"; then
    cat "$work/link.time" >&2
    exit 1
  fi
  "${inspect[@]}" "$binary" > "$evidence/binary.txt"
  grep -Ei 'platform[[:space:]:]+(iossimulator|7)([[:space:]]|$)' "$evidence/binary.txt"
  printf '%s,%s,%s\n' "$sample" "$(awk '$1=="real"{print $2}' "$work/compile.time")" \
    "$(awk '$1=="real"{print $2}' "$work/link.time")" | tee -a "$evidence/timings.csv"
done
