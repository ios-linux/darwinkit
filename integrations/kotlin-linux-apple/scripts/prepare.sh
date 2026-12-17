#!/usr/bin/env bash
set -euo pipefail
[[ ${GITHUB_ACTIONS:-} == true && $(uname -sm) == "Linux x86_64" ]]
base=$(cd "$(dirname "$0")/.." && pwd)
cd "$XTOOL_WORK"
[[ "$KOTLIN_VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[A-Za-z0-9._-]+)?$ ]]
releases="$base/public-tool-inputs/kotlin-$KOTLIN_VERSION.sha256"
test -s "$releases"
raw_targets=$(python3 "$base/scripts/sdk.py" --parse-targets)
mapfile -t targets <<< "$raw_targets"
(( ${#targets[@]} > 0 ))
for dir in "$LLVM_HOME" "$APPLE_TOOLCHAIN"; do
  [[ -d "$dir" && "$dir" =~ ^/[a-zA-Z0-9_./+-]+$ ]]
done
for tool in ld libtool strip dsymutil; do test -x "$APPLE_TOOLCHAIN/bin/$tool"; done
test -f "$APPLE_TOOLCHAIN/lib/swift/clang/include/stddef.h"
declare -A sdk_roots=()
declare -A sdk_versions=()
for target in "${targets[@]}"; do
  t_sdk=$(python3 "$base/scripts/sdk.py" --resolve-sdk "$target")
  [[ -d "$t_sdk" && "$t_sdk" =~ ^/[a-zA-Z0-9_./+-]+$ ]]
  sdk_roots[$target]=$t_sdk
  sdk_versions[$target]=$(python3 "$base/scripts/sdk.py" "$t_sdk" "$target")
done
while read -r digest url; do
  name=${url##*/}
  if [[ -n ${KOTLIN_RELEASE_ARCHIVES:-} ]]; then
    archive="$KOTLIN_RELEASE_ARCHIVES/$name"
  else
    archive="$name"
    curl -fsSL --retry 5 --retry-all-errors --retry-delay 5 "$url" -o "$archive"
  fi
  printf '%s  %s\n' "$digest" "$archive" | sha256sum -c -
  tar xf "$archive"
done < "$releases"
mv "kotlin-native-prebuilt-linux-x86_64-$KOTLIN_VERSION" kn
darwin=kotlin-native-prebuilt-macos-aarch64-$KOTLIN_VERSION
for target in "${targets[@]}"; do
  for rel in "konan/targets/$target" "klib/platform/$target" "klib/common/stdlib/default/targets/$target"; do
    if [[ $rel == klib/common/* && ! -d $darwin/$rel ]]; then continue; fi
    mkdir -p "kn/$rel"
    cp -a "$darwin/$rel/." "kn/$rel/"
  done
done
jars=()
for component in kotlin-native-utils kotlin-compiler-embeddable; do
  module="org/jetbrains/kotlin/$component/$KOTLIN_VERSION"
  artifact=$component-$KOTLIN_VERSION
  mkdir -p "maven/$module"
  for ext in pom jar; do
    bash "$base/scripts/fetch-maven.sh" "$module/$artifact.$ext" "maven/$module/$artifact.$ext"
  done
  (cd "maven/$module" && grep -F "  $artifact." "$base/release-maven.sha256" | sha256sum -c -)
  jars+=("maven/$module/$artifact.jar")
done
python3 "$base/scripts/overlay.py" patched-utils.jar kn "${jars[@]}"
{
  printf '\n# Keep JetBrains'\'' bundled llvmHome.linux_x64 / llvmVersion.linux_x64 (LLVM 21.1 / libclang.so.21.1)\n'
  printf '# intact so prebuilt libclangstubs.so loads cleanly during cinterop.\n'
  printf 'additionalToolsDir.linux_x64=%s\n' "$APPLE_TOOLCHAIN"
  for target in "${targets[@]}"; do
    printf 'targetSysRoot.%s=%s\n' "$target" "${sdk_roots[$target]}"
    printf 'targetToolchain.linux_x64-%s=%s\n' "$target" "$APPLE_TOOLCHAIN"
    printf 'osVersionMin.%s=%s\n' "$target" "${IOS_MIN:-17.0}"
    printf 'sdkVersion.%s=%s\n' "$target" "${sdk_versions[$target]}"
  done
} >> kn/konan/konan.properties
