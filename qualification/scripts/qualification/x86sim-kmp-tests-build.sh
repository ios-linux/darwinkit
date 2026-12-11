#!/usr/bin/env bash
set -euo pipefail

fixture="$RUNNER_TEMP/x86sim-kmp/compose"
evidence="$RUNNER_TEMP/runtime-evidence/kmp-source-tests"
cache="${XDG_CACHE_HOME:-$HOME/.cache}/omarchy-apple-dev/kmp"
distribution="$cache/kotlin-native-2.2.21"
data="$cache/data"
properties="$distribution/konan/konan.properties"
output="$RUNNER_TEMP/QualificationKotlinTests.kexe"
target=ios_simulator_arm64
mkdir -p "$evidence"
test -x "$distribution/bin/kotlinc-native"
test -d "$distribution/konan/targets/$target"
test -d "$data/dependencies/omarchy-kmp-sdk"

export X86SIM_KMP_GRADLE="$RUNNER_TEMP/x86sim-kmp/gradle-8.14.3/bin/gradle"
export JAVA_HOME="$JAVA_HOME_21_X64"
export PATH="$JAVA_HOME/bin:$PATH"
git ls-files -z fixtures/compose | xargs -0 sha256sum > "$evidence/fixture-source.sha256"
/usr/bin/time -p "$fixture/gradlew" -p "$fixture" --console=plain \
  -I "$PWD/scripts/qualification/kmp-test-inputs.init.gradle" \
  -Pkotlin.native.enableKlibsCrossCompilation=true -PqualificationComposeUiTest=true \
  :shared:qualificationIosTestInputs 2>&1 | tee "$evidence/gradle-test-inputs.log"
mapfile -t includes < <(awk -F '\t' '$1 == "KMP_TEST_INCLUDE" {print $2}' "$evidence/gradle-test-inputs.log")
test "${#includes[@]}" -eq 1
test -e "${includes[0]}"
libraries=(-library "${includes[0]}")
while IFS= read -r library; do
  case "$library" in
    */klib/platform/*|*.jar|"${includes[0]}") continue ;;
  esac
  test -e "$library"
  libraries+=(-library "$library")
done < <(awk -F '\t' '$1 == "KMP_TEST_LIBRARY" && !seen[$2]++ {print $2}' "$evidence/gradle-test-inputs.log")
test "${#libraries[@]}" -gt 2

llvm=$(sed -n 's/^llvm\.linux_x64\.user[[:blank:]]*=[[:blank:]]*//p' "$properties")
ffi=$(sed -n 's/^libffiDir\.linux_x64[[:blank:]]*=[[:blank:]]*//p' "$properties")
test -n "$llvm" && test -n "$ffi"
test -d "$data/dependencies/$llvm" && test -d "$data/dependencies/$ffi"
overrides="llvmHome.macos_x64=$llvm;libffiDir.macos_x64=$ffi;dependencies.macos_x64=$llvm $ffi;dependencies.macos_x64-$target=;targetToolchain.macos_x64-$target=omarchy-kmp-toolchain;additionalToolsDir.macos_x64=omarchy-kmp-toolchain;targetSysRoot.$target=omarchy-kmp-sdk"

# Reuse the pinned x86Sim development build's SDK, linker and Kotlin runtime overlay.
KONAN_USE_INTERNAL_SERVER=1 /usr/bin/time -p "$distribution/bin/kotlinc-native" \
  -Dos.name='Mac OS X' -Dos.arch=x86_64 \
  "-Xoverride-konan-properties=$overrides" "-Xkonan-data-dir=$data" \
  -opt -Xadd-light-debug=disable -produce program -target "$target" \
  -generate-test-runner -Xbinary=sourceInfoType=noop \
  "-Xinclude=${includes[0]}" "${libraries[@]}" -o "$output" 2>&1 | tee "$evidence/native-test-link.log"
test -s "$output"
llvm-readobj-18 --file-headers --macho-version-min "$output" | tee "$evidence/test-executable-macho.txt"
grep -Fx 'Arch: aarch64' "$evidence/test-executable-macho.txt"
grep -Ei 'Platform: (iossimulator|7)([[:space:]]|$)' "$evidence/test-executable-macho.txt"
llvm-objdump-18 --macho --dylibs-used "$output" > "$evidence/test-executable-dependencies.txt"
sha256sum "$output" > "$evidence/test-executable.sha256"
printf 'build_host=ubuntu-24.04-x86-64\nkotlin_native=2.2.21\ncompiler_overlay=x86sim-development\n' \
  > "$evidence/test-executable-provenance.txt"
