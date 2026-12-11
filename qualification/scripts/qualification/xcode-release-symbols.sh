#!/usr/bin/env bash
set -euo pipefail

evidence=$1
work=$(mktemp -d "$RUNNER_TEMP/release-symbols.XXXXXX")
mkdir -p "$evidence"
trap 'rm -rf "$work"' EXIT
fixture="$work/swiftui"
cp -R fixtures/swiftui "$fixture"
python3 - "$fixture/QualificationApp.swift" "$fixture/ReleaseSymbolProbe.swift" "${3:-}" <<'PY'
from pathlib import Path
import sys

app, function = map(Path, sys.argv[1:3])
source = app.read_text()
old = 'Button("Increment") { count += 1 }'
assert source.count(old) == 1
source = source.replace(old, 'Button("Increment") { count = qualificationIncrement(count) }')
if sys.argv[3] == "crash-report":
    task = "            .task {"
    assert source.count(task) == 1
    source = source.replace(task, task + '''
                if CommandLine.arguments.contains("--qualification-intentional-crash") {
                    qualificationIntentionalCrash()
                }''')
    source += "\n" + function.with_name("ReleaseCrashProbe.swift").read_text()
app.write_text(source + "\n" + function.read_text())
PY
(
  cd "$fixture"
  shasum -a 256 QualificationApp.swift Qualification.xcodeproj/project.pbxproj
) > "$evidence/source.sha256"

case "$(uname -s)" in
  Darwin)
    xcodebuild -version | tee "$evidence/toolchain.txt"
    grep -Fx 'Build version 27B52' "$evidence/toolchain.txt"
    build=(xcodebuild)
    uuid=(xcrun dwarfdump --uuid)
    nm=(xcrun nm -n)
    generate=(xcrun dsymutil)
    ;;
  Linux)
    app="$X86SIM_CI_DIR/appimage/AppRun"
    "$app" version | tee "$evidence/toolchain.txt"
    unset XCODEBUILD_ENGINE
    /usr/bin/time -p "$app" dev setup swiftbuild 2>&1 | tee "$evidence/swift-build-setup.log"
    printf 'engine=swift-build\n' > "$evidence/build-engine.txt"
    build=("$app" x86sim tool xcodebuild)
    uuid=(llvm-dwarfdump-18 --uuid)
    nm=(llvm-nm-18 -n)
    generate=(dsymutil-18)
    ;;
esac
uname -sm >> "$evidence/toolchain.txt"

build_release() {
  /usr/bin/time -p "${build[@]}" -project "$fixture/Qualification.xcodeproj" -scheme Qualification \
    -configuration Release -sdk iphonesimulator -destination 'generic/platform=iOS Simulator' \
    -derivedDataPath "$work/derived" ARCHS=arm64 CODE_SIGNING_ALLOWED=NO \
    SWIFT_OPTIMIZATION_LEVEL=-O GCC_GENERATE_DEBUGGING_SYMBOLS=YES DEBUG_INFORMATION_FORMAT="$1" \
    COPY_PHASE_STRIP=NO STRIP_INSTALLED_PRODUCT=NO ENABLE_DEBUG_DYLIB=NO build
}

app_bundle="$work/derived/Build/Products/Release-iphonesimulator/Qualification.app"
binary="$app_bundle/Qualification"
dsym="$app_bundle.dSYM"
debug_file="$dsym/Contents/Resources/DWARF/Qualification"

native_exit=0
build_release dwarf-with-dsym 2>&1 | tee "$evidence/build.log" || native_exit=$?
printf 'native_build_exit=%s\n' "$native_exit" | tee "$evidence/generation.txt"
if [[ "$native_exit" == 0 && -s "$debug_file" ]]; then
  echo 'generation=build-system' | tee -a "$evidence/generation.txt"
else
  [[ "$(uname -s)" == Linux ]]
  if [[ "$native_exit" != 0 ]]; then
    build_release dwarf 2>&1 | tee "$evidence/dwarf-only-build.log"
  fi
  echo 'generation=standalone-dsymutil' | tee -a "$evidence/generation.txt"
  "${generate[@]}" --version > "$evidence/dsymutil-version.txt"
  "${generate[@]}" --dump-debug-map "$binary" > "$evidence/debug-map.txt" 2>&1
  /usr/bin/time -p "${generate[@]}" "$binary" -o "$dsym" 2>&1 | tee "$evidence/dsymutil.log"
fi
test -s "$debug_file"
"${uuid[@]}" "$binary" "$debug_file" | tee "$evidence/uuid.txt"
awk '
  $1=="UUID:" && $3=="(arm64)" { uuids[++total]=toupper($2) }
  END { exit (total != 2 || uuids[1] != uuids[2]) }
' "$evidence/uuid.txt"
shasum -a 256 "$binary" "$debug_file" > "$evidence/products.sha256"

"${nm[@]}" "$binary" | awk '$NF ~ /qualificationIncrementyS2iF$/ && $2 ~ /^[tT]$/ { print $1, $NF }' \
  > "$evidence/expected-symbol.txt"
[[ $(wc -l < "$evidence/expected-symbol.txt") -eq 1 ]]
read -r address _ < "$evidence/expected-symbol.txt"
if [[ "$(uname -s)" == Darwin ]]; then
  symbolize=(xcrun atos -arch arm64 -o "$debug_file")
else
  symbolize=(llvm-symbolizer-18 --obj "$debug_file" --demangle)
fi
"${symbolize[@]}" "0x$address" | tee "$evidence/address-lookup.txt"
grep -F 'qualificationIncrement' "$evidence/address-lookup.txt"
declaration=$(awk '/^func qualificationIncrement\(/ { print NR }' "$fixture/QualificationApp.swift")
grep -E "QualificationApp.swift:($declaration|$((declaration + 1))|$((declaration + 2)))([^0-9]|$)" \
  "$evidence/address-lookup.txt"
unmapped_exit=0
"${symbolize[@]}" 0x0 > "$evidence/unmapped-address.txt" 2>&1 || unmapped_exit=$?
printf 'exit=%s\n' "$unmapped_exit" >> "$evidence/unmapped-address.txt"
[[ "$unmapped_exit" -le 1 ]]
if grep -E 'qualificationIncrement|QualificationApp.swift:[1-9][0-9]*' "$evidence/unmapped-address.txt"; then
  echo 'The unmapped control address unexpectedly resolved to the original source.' >&2
  exit 1
fi
if [[ "${2:-}" == keep-product ]]; then
  printf '%s\n' "$app_bundle" > "$evidence/app-path.txt"
  trap - EXIT
fi
