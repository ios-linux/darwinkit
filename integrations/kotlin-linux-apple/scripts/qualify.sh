#!/usr/bin/env bash
set -euo pipefail
[[ ${GITHUB_ACTIONS:-} == true ]]
base=$(cd "$(dirname "$0")/.." && pwd)
tool="$base/scripts/native-tool"
ios_min=$(python3 -c 'import os, sys; sys.path.insert(0, sys.argv[1]); import macho; raw = os.environ.get("IOS_MIN") or ""; v = raw.strip() or "17.0"; print(macho.parse_ios_min(v)[1])' "$base/scripts")
export IOS_MIN="$ios_min"
cd "$XTOOL_WORK"
cp -r "$base/fixture" .
src=$PWD/fixture/native-lib/src/nativeInterop/cinterop
out=$PWD/$XTOOL_KONAN_TARGET
mkdir -p "$out" modules standalone
case "$XTOOL_KONAN_TARGET" in
  # opposite: SDK-mismatch target. other*: a wrong-slice archive the preflight must reject.
  ios_arm64) suffix=IosArm64; platform=2; arch=arm64; opposite=ios_simulator_arm64
    otherTriple="arm64-apple-ios${IOS_MIN:-17.0}-simulator"; other_arch=arm64; other_platform=7
    rejection="Mach-O platform mismatch (expected 2, found 7)" ;;
  ios_simulator_arm64) suffix=IosSimulatorArm64; platform=7; arch=arm64; opposite=ios_arm64
    otherTriple="arm64-apple-ios${IOS_MIN:-17.0}"; other_arch=arm64; other_platform=2
    rejection="Mach-O platform mismatch (expected 7, found 2)" ;;
  # Intel simulator slice: same platform as ios_simulator_arm64, so the wrong slice differs by CPU.
  # x86sim executes arm64 simulator binaries only; this destination is qualified at link and Mach-O level.
  ios_x64) suffix=IosX64; platform=7; arch=x86_64; opposite=ios_arm64
    otherTriple="arm64-apple-ios${IOS_MIN:-17.0}-simulator"; other_arch=arm64; other_platform=7
    rejection="is not thin x86_64 Mach-O" ;;
  *) exit 2 ;;
esac
if python3 "$base/scripts/sdk.py" "$SDKROOT" "$opposite" 2> mismatch.log; then exit 1; fi
grep -q 'SDK/target mismatch' mismatch.log

# Each fixture archive is generated from exactly one object.
check_fixture_archive() {
  local archive=$1 member=$2 expected_platform=$3 expected_arch=${4:-$arch} members
  members=$("$LLVM_HOME/bin/llvm-ar" t "$archive") || return 1
  if [[ $members != "$member" ]]; then
    printf 'Expected %s to contain exactly %s\n' "$archive" "$member" >&2
    return 1
  fi
  "$LLVM_HOME/bin/llvm-ar" p "$archive" "$member" > "$out/archive-member.o" || return 1
  python3 "$base/scripts/macho.py" "$out/archive-member.o" "$expected_platform" 1 --arch "$expected_arch"
}

for binding in pair apple; do
  flags=()
  extension=c
  if [[ $binding == apple ]]; then
    extension=m
    flags=(-fobjc-arc -fblocks -fmodules "-fmodules-cache-path=$PWD/modules")
  fi
  "$tool" clang "${flags[@]}" -c "$src/$binding.$extension" -o "$out/$binding.o"
  "$LLVM_HOME/bin/llvm-ar" rcs "$out/lib$binding.a" "$out/$binding.o"
  check_fixture_archive "$out/lib$binding.a" "$binding.o" "$platform"
  options=()
  if [[ $binding == apple ]]; then
    # libclang and the bitcode driver derive different implicit context hashes.
    # Preserve hashed PCMs and permit this binding's PCH to refer to its producer cache.
    cache=$(mktemp -d "$out/apple-modules.XXXXXXXX")
    flags=(-fobjc-arc -fblocks -fmodules "-fmodules-cache-path=$cache" -Xclang -fallow-pch-with-different-modules-cache-path)
  fi
  for flag in "${flags[@]}"; do options+=(-compiler-option "$flag"); done
  "$tool" cinterop "-J-Dkotlin.internal.native.test.nativeHome=$XTOOL_WORK/kn" -def "$src/$binding.def" -compiler-option "-I$src" "${options[@]}" \
    -libraryPath "$out" -o "standalone/$binding" || {
    status=$?
    if [[ $binding == apple ]]; then
      # Kotlin's exact replay is best effort. Also trace the fixture module import
      # with its installed LLVM driver while the original module cache still exists.
      drivers=("$KONAN_DATA_DIR"/dependencies/llvm-*-linux-essentials-*/bin/clang)
      if [[ ${#drivers[@]} == 1 && -x ${drivers[0]} ]]; then
        triple=$arch-apple-ios${IOS_MIN:-17.0}
        if [[ $platform == 7 ]]; then triple+=-simulator; fi
        frameworks=(-iframework "$SDKROOT/System/Library/Frameworks")
        if [[ -d $SDKROOT/System/Library/SubFrameworks ]]; then
          frameworks+=(-iframework "$SDKROOT/System/Library/SubFrameworks")
        fi
        resource=$APPLE_TOOLCHAIN/lib/swift/clang
        echo "Tracing @import ProbeApple with ${drivers[0]} ($triple)" >&2
        "${drivers[0]}" -v -fsyntax-only -x objective-c -target "$triple" -isysroot "$SDKROOT" \
          -resource-dir "$resource" -isystem "$resource/include" "${frameworks[@]}" -I"$src" \
          "${flags[@]}" -Rmodule-build -Rmodule-import - <<< '@import ProbeApple;' || :
      else
        echo "Cannot trace module import: expected one Kotlin/Native LLVM essentials driver in $KONAN_DATA_DIR/dependencies" >&2
      fi
    fi
    exit "$status"
  }
  unzip -p "standalone/$binding.klib" default/manifest > "standalone/$binding.manifest"
  grep -Fxq "native_targets=$XTOOL_KONAN_TARGET" "standalone/$binding.manifest"
  unzip -Z1 "standalone/$binding.klib" > "standalone/$binding.entries"
  grep -Fq "/lib$binding.a" "standalone/$binding.entries"
done
# Compile and execute the same Kotlin assertions against standalone bindings too.
cat > standalone/Main.kt <<'KOTLIN'
import fixture.binding.exercise
fun main() {
    check(exercise() == 27)
    println("XTOOL_STANDALONE=27")
}
KOTLIN
"$PWD/kn/bin/konanc" -target "$XTOOL_KONAN_TARGET" -produce program -o standalone/check \
  -Xbinary=enableDebugTransparentStepping=false \
  -library standalone/pair.klib -library standalone/apple.klib \
  fixture/native-lib/src/iosMain/kotlin/Binding.kt standalone/Main.kt
python3 "$base/scripts/macho.py" standalone/check.kexe "$platform" --arch "$arch"
# The fixture alone resolves Maven Central through Google's mirror (see repos.init.gradle).
gradle=(env XTOOL_FIXTURE_CENTRAL_MIRROR=1 "$tool" gradle "${GRADLE_BIN:-gradle}" -p "$PWD/fixture" --console=plain --no-build-cache \
  -Dorg.gradle.jvmargs=-Xmx2g -Pkotlin.native.disableCompilerDaemon=true \
  -Pkotlin.native.jvmArgs=-Xmx4g -Pkotlin.native.binary.enableDebugTransparentStepping=false)
gradle_ok=0
for attempt in 1 2 3; do
  if "${gradle[@]}" ":app-shared:linkDebugFramework$suffix" ":app-shared:linkDynamicDebugFramework$suffix" >gradle.log 2>&1; then
    gradle_ok=1
    break
  fi
  if [[ "$attempt" -lt 3 ]] && grep -Eq 'Could not resolve|Could not parse POM|status code (429|50[0-4])|Connection reset|Read timed out' gradle.log; then
    echo "Transient Gradle dependency resolution error (attempt $attempt/3); retrying after backoff..." >&2
    sleep $((attempt * 15))
    continue
  fi
  break
done
if [[ "$gradle_ok" != 1 ]]; then
  tail -100 gradle.log
  exit 1
fi
for task in ":native-lib:cinteropPair" ":native-lib:cinteropApple" ":native-lib:compileKotlin" ":app-shared:compileKotlin"; do
  grep -Fx "> Task $task$suffix" gradle.log
done
framework="$PWD/fixture/app-shared/build/bin/${suffix,}/debugFramework"
test -s "$framework/Probe.framework/Probe"
dynamic="$(dirname "$framework")/dynamicDebugFramework/ProbeDynamic.framework/ProbeDynamic"
python3 "$base/scripts/macho.py" "$dynamic" "$platform" 6 --arch "$arch"
"$tool" clang -fuse-ld=lld --ld-path="$APPLE_TOOLCHAIN/bin/ld" -fobjc-arc -F"$framework" fixture/host.m \
  -framework Probe -framework Foundation -framework UIKit -lc++ -lobjc -lz -liconv \
  -Wl,-map,"$out/link.map" -o "$out/host"
python3 "$base/scripts/macho.py" "$out/host" "$platform" --arch "$arch"
if [[ $XTOOL_KONAN_TARGET == ios_simulator_arm64 ]]; then
  for exe in standalone/check.kexe "$out/host"; do
    marker=XTOOL_PROBE=27
    if [[ $exe == standalone/* ]]; then marker=XTOOL_STANDALONE=27; fi
    timeout 150 x86sim --phone "${X86SIM_DEVICE:?booted phone identifier required}" spawn --timeout 120 "$PWD/${exe#"$PWD/"}" | tee "$out/$marker.log"
    grep -Fx "$marker" "$out/$marker.log"
  done
fi
# Remove the declaration while retaining the compiled implementation and unmodified Kotlin consumer.
sed -i '/^int64_t probe_sum(ProbePair pair);$/d' "$src/pair.h"
if "${gradle[@]}" --rerun-tasks ":native-lib:compileKotlin$suffix" >missing.log 2>&1; then exit 1; fi
grep -Ei 'unresolved reference.*probe_sum' missing.log
# Swift LLVM's ld64.lld treats iOS device and simulator object platforms as
# compatible. Exercise the same archive check used before cinterop.
echo "Checking wrong-slice archive ($otherTriple: $other_arch platform $other_platform; target $arch platform $platform)"
echo 'int wrong_slice(void) { return 1; }' | "$LLVM_HOME/bin/clang" -target "$otherTriple" -x c -c - -o "$out/opposite.o"
"$LLVM_HOME/bin/llvm-ar" rcs "$out/opposite.a" "$out/opposite.o"
check_fixture_archive "$out/opposite.a" opposite.o "$other_platform" "$other_arch"
if check_fixture_archive "$out/opposite.a" opposite.o "$platform" >slice.log 2>&1; then
  echo "Archive check accepted $other_arch platform $other_platform for target $XTOOL_KONAN_TARGET" >&2
  exit 1
fi
grep -F "$rejection" slice.log || {
  cat slice.log >&2
  exit 1
}
# A receipt is emitted only after all applicable controls have passed.
sdk_version=$(python3 "$base/scripts/sdk.py" "$SDKROOT" "$XTOOL_KONAN_TARGET")
QUALIFY_SDK_VERSION=$sdk_version python3 - "$platform" "$framework" "$out" "$dynamic" "$arch" "$otherTriple" <<'PY'
import hashlib, json, os, sys
from pathlib import Path
platform, framework, out, dynamic, arch, other = sys.argv[1:]
target = os.environ["XTOOL_KONAN_TARGET"]
def digest(path):
    return hashlib.file_digest(open(path, "rb"), "sha256").hexdigest()
paths = [Path(dynamic), Path(framework)/"Probe.framework/Probe", Path(out)/"host", Path("standalone/check.kexe"),
         Path("standalone/pair.klib"), Path("standalone/apple.klib"), Path("patched-utils.jar")]
runtime = {"ios_simulator_arm64": "standalone and Gradle framework returned 27",
           "ios_arm64": "physical device pending",
           "ios_x64": "not executed: x86sim runs arm64 simulator binaries; qualified at link and Mach-O level"}[target]
receipt = {"version": os.environ["KOTLIN_VERSION"], "target": target, "arch": arch,
           "platform": int(platform), "sdk": os.environ["QUALIFY_SDK_VERSION"], "minimumOS": (os.environ.get("IOS_MIN") or "17.0").strip() or "17.0",
           "sha256": {p.name:digest(p) for p in paths},
           "negativeControls": ["SDK/target mismatch", "missing binding", f"wrong-slice archive preflight ({other})"],
           "runtime": runtime}
Path("receipt.json").write_text(json.dumps(receipt,indent=2)+"\n")
PY
