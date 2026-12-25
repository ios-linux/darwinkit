#!/usr/bin/env bash
set -euo pipefail
if [[ $(uname -sm) != "Linux x86_64" ]]; then
  echo "prepare.sh: requires Linux x86_64 host (got $(uname -sm)); use prepare.py on other hosts" >&2
  exit 1
fi
base=$(cd "$(dirname "$0")/.." && pwd)
if [[ -z "${XTOOL_WORK:-}" ]]; then
  echo "prepare.sh: XTOOL_WORK environment variable must be set and non-empty" >&2
  exit 1
fi
if [[ -z "${KOTLIN_VERSION:-}" ]]; then
  echo "prepare.sh: KOTLIN_VERSION environment variable must be set and non-empty" >&2
  exit 1
fi
if [[ ! "$KOTLIN_VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[A-Za-z0-9._-]+)?$ ]]; then
  echo "prepare.sh: invalid KOTLIN_VERSION '$KOTLIN_VERSION' (expected semver such as 2.2.21 or 2.4.21)" >&2
  exit 1
fi
if [[ -z "${APPLE_TOOLCHAIN:-}" || ! -d "$APPLE_TOOLCHAIN" ]]; then
  echo "prepare.sh: APPLE_TOOLCHAIN directory does not exist: ${APPLE_TOOLCHAIN:-<unset>}" >&2
  exit 1
fi
mkdir -p "$XTOOL_WORK"
cd "$XTOOL_WORK"
if [[ ! -f patched-utils.jar ]]; then
  echo "prepare.sh: missing $XTOOL_WORK/patched-utils.jar (run build-fast.sh / build_fast.py first)" >&2
  exit 1
fi
releases="$base/public-tool-inputs/kotlin-$KOTLIN_VERSION.sha256"
if [[ ! -s "$releases" ]]; then
  echo "prepare.sh: missing release manifest: $releases" >&2
  exit 1
fi
ios_min=$(python3 -c 'import os, sys; sys.path.insert(0, sys.argv[1]); import macho; print(macho.normalize_ios_min(os.environ.get("IOS_MIN")))' "$base/scripts")
raw_targets=$(python3 "$base/scripts/sdk.py" --parse-targets)
mapfile -t targets <<< "$raw_targets"
if (( ${#targets[@]} == 0 )); then
  echo "prepare.sh: no targets resolved" >&2
  exit 1
fi
for tool in ld libtool strip dsymutil; do
  if [[ ! -x "$APPLE_TOOLCHAIN/bin/$tool" ]]; then
    echo "prepare.sh: missing executable Apple toolchain binary: $APPLE_TOOLCHAIN/bin/$tool" >&2
    exit 1
  fi
done
if [[ ! -f "$APPLE_TOOLCHAIN/lib/swift/clang/include/stddef.h" ]]; then
  echo "prepare.sh: missing Apple builtin clang headers under $APPLE_TOOLCHAIN/lib/swift/clang" >&2
  exit 1
fi
declare -A sdk_roots=()
declare -A sdk_versions=()
for target in "${targets[@]}"; do
  t_sdk=$(python3 "$base/scripts/sdk.py" --resolve-sdk "$target")
  if [[ ! -d "$t_sdk" ]]; then
    echo "prepare.sh: resolved SDK directory for $target does not exist: $t_sdk" >&2
    exit 1
  fi
  sdk_roots[$target]=$t_sdk
  sdk_versions[$target]=$(python3 "$base/scripts/sdk.py" "$t_sdk" "$target")
done

host_archive=""
darwin_archive=""
while read -r digest url; do
  [[ -n "${digest:-}" ]] || continue
  name=${url##*/}
  if [[ -n ${KOTLIN_RELEASE_ARCHIVES:-} ]]; then
    archive="$KOTLIN_RELEASE_ARCHIVES/$name"
  else
    archive="$name"
    if [[ ! -f "$archive" ]] || ! printf '%s  %s\n' "$digest" "$archive" | sha256sum -c - >/dev/null 2>&1; then
      part="${archive}.$$.part"
      trap 'rm -f -- "$part"' EXIT
      curl -fsSL --connect-timeout 30 --max-time 600 --retry 5 --retry-all-errors --retry-delay 5 "$url" -o "$part"
      mv -f -- "$part" "$archive"
      trap - EXIT
    fi
  fi
  printf '%s  %s\n' "$digest" "$archive" | sha256sum -c -
  if [[ "$name" == *macos-aarch64* ]]; then
    darwin_archive="$archive"
  else
    host_archive="$archive"
  fi
done < "$releases"

if [[ -z "$host_archive" || -z "$darwin_archive" ]]; then
  echo "prepare.sh: manifest $releases must specify both host and macos-aarch64 archives" >&2
  exit 1
fi

extract_tmp="_host_extract.$$"
cleanup_extract() { rm -rf -- "$extract_tmp"; }
trap cleanup_extract EXIT
rm -rf -- "$extract_tmp"
mkdir -p "$extract_tmp"
tar -xzf "$host_archive" -C "$extract_tmp"
rm -rf -- kn
mv -- "$extract_tmp/kotlin-native-prebuilt-linux-x86_64-$KOTLIN_VERSION" kn
cleanup_extract
trap - EXIT

# Selectively extract only the requested Apple target subtrees directly into kn/ (avoids ~1GB full Darwin unpack).
python3 - "$base/scripts" "$darwin_archive" "$PWD/kn" "${targets[@]}" <<'PY'
from pathlib import Path
import sys
sys.path.insert(0, sys.argv[1])
import prepare
prepare.overlay_darwin_targets_from_tar(Path(sys.argv[2]), Path(sys.argv[3]), sys.argv[4:])
PY

jars=()
for component in kotlin-native-utils kotlin-compiler-embeddable; do
  module="org/jetbrains/kotlin/$component/$KOTLIN_VERSION"
  artifact=$component-$KOTLIN_VERSION
  mkdir -p "maven/$module"
  for ext in pom jar; do
    fname="$artifact.$ext"
    expected_sha=$(awk -v f="$fname" '$2 == f {print $1; exit}' "$base/release-maven.sha256")
    if [[ -z "$expected_sha" ]]; then
      echo "prepare.sh: missing SHA-256 pin for $fname in $base/release-maven.sha256" >&2
      exit 1
    fi
    bash "$base/scripts/fetch-maven.sh" "$module/$fname" "maven/$module/$fname" "$expected_sha"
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
    printf 'osVersionMin.%s=%s\n' "$target" "$ios_min"
    printf 'sdkVersion.%s=%s\n' "$target" "${sdk_versions[$target]}"
  done
} >> kn/konan/konan.properties
