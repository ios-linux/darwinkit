#!/usr/bin/env bash
set -euo pipefail
umask 077
here="$GITHUB_WORKSPACE/integrations/option-a"
source "$here/$APP/pin.env"
root=$(mktemp -d "$RUNNER_TEMP/option-a-build.XXXXXXXX")
trap 'rm -rf "$root"' EXIT
export TMPDIR="$root/tmp" XDG_CONFIG_HOME="$root/config" XDG_CACHE_HOME="$root/cache"
export GRADLE_USER_HOME="$root/gradle" KONAN_DATA_DIR="$root/konan" XTOOL_WORK="$root/work"
export LLVM_HOME=/usr/lib/llvm-20 APPLE_TOOLCHAIN="$root/toolchain"
export KOTLIN_LINUX_APPLE="$GITHUB_WORKSPACE/integrations/kotlin-linux-apple"
# Refuse an installation which copied the workflow but omitted its compiler patch.
test -f "$KOTLIN_LINUX_APPLE/patch-compiler/compile.py"
test ! -e "$KOTLIN_LINUX_APPLE/patch-compiler/build.gradle"
mkdir -p "$TMPDIR" "$root/handoff" "$root/Xcode.app" "$XDG_CONFIG_HOME"
if [[ -n ${KONAN_HOST_INPUTS:-} ]]; then
  mkdir -p "$KONAN_DATA_DIR/dependencies/cache"
  cp -- "$KONAN_HOST_INPUTS/"*.tar.gz "$KONAN_DATA_DIR/dependencies/cache/"
fi
if [[ -n ${GRADLE_INPUTS:-} ]]; then
  # Gradle Wrapper keys the zip directory by the unsigned URL MD5 in base 36.
  dist=gradle-$GRADLE_VERSION-bin
  url_hash=$(python3 -B - "https://services.gradle.org/distributions/$dist.zip" <<'PYTHON'
import hashlib
import sys

value = int.from_bytes(hashlib.md5(sys.argv[1].encode(), usedforsecurity=False).digest(), "big")
digits = "0123456789abcdefghijklmnopqrstuvwxyz"
result = ""
while value:
    value, digit = divmod(value, len(digits))
    result = digits[digit] + result
print(result or "0")
PYTHON
  )
  install -D -m 600 "$GRADLE_INPUTS/$dist.zip" "$GRADLE_USER_HOME/wrapper/dists/$dist/$url_hash/$dist.zip"
fi
bash "$GITHUB_WORKSPACE/scripts/setup/receive-xcode-registry.sh" "$root/handoff"
unset PACKAGE_AGE_IDENTITY GH_TOKEN
(
  cd "$root/handoff"
  unzip -q artifact.zip sdk.sha256 xcode-sdk-input.tar.zst
  if [[ $PHASE == app || $PHASE == device-ipa ]]; then
    unzip -q artifact.zip manifest.json
  fi
  rm artifact.zip
  grep -Ex '[0-9a-f]{64}  (\./)?xcode-sdk-input.tar.zst' sdk.sha256 | sha256sum -c -
  tar --warning=no-unknown-keyword --zstd -xf xcode-sdk-input.tar.zst -C "$root/Xcode.app"
)
if [[ $PHASE == app || $PHASE == device-ipa ]]; then
  sdk_sha256=$(sha256sum "$root/handoff/xcode-sdk-input.tar.zst" | cut -d' ' -f1)
  SDK_XCODE_BUILD=$(jq -er --arg sha256 "$sdk_sha256" '
    select(.sdk_sha256 == $sha256) | .xcode_build | strings | select(test("^[0-9]+[A-Z][0-9]+[a-z]?$"))
  ' "$root/handoff/manifest.json")
  export SOURCE_REPOSITORY SDK_XCODE_BUILD
fi
rm -rf "$root/handoff"
usr="$root/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr"
xtool sdk install --slim "$root/Xcode.app"
bundle="$XDG_CONFIG_HOME/swiftpm/swift-sdks/darwin.artifactbundle"
export LD64_LLD="$bundle/toolset/bin/orig/ld64.lld"
test -x "$LD64_LLD"
bash "$KOTLIN_LINUX_APPLE/scripts/toolchain.sh" "$APPLE_TOOLCHAIN" "$LLVM_HOME" "$usr"
if [[ $PHASE == device-ipa ]]; then
  sdk_triple="arm64-apple-ios"
else
  sdk_triple="arm64-apple-ios-simulator"
fi
sdk=$(jq -er --arg triple "$sdk_triple" '.targetTriples[$triple].sdkRootPath' "$bundle/swift-sdk.json")
export SDKROOT
SDKROOT=$(realpath -e "$bundle/$sdk")
[[ $SDKROOT == "$root/"* ]]
export XTOOL_INPUT_DIGEST
XTOOL_INPUT_DIGEST=$( { printf '%s\n' "$PACKAGE_REGISTRY_REF" "${XTOOL_REF:-${DARWINKIT_REF:?set DARWINKIT_REF (setup-toolchain) or XTOOL_REF}}" "${SIM_REF:-${DARWINKIT_REF:?set DARWINKIT_REF (setup-toolchain) or SIM_REF}}"; sha256sum "$LLVM_HOME/bin/clang"; } | sha256sum | cut -d' ' -f1)
git init -q "$root/app"
cd "$root/app"
git fetch --quiet --depth=1 "https://github.com/$SOURCE_REPOSITORY.git" "$SOURCE_COMMIT"
git checkout -q --detach FETCH_HEAD
unset XTOOL_ACTOOL XTOOL_IBTOOL
"$here/run" "$APP" "$PHASE"
if [[ $APP == kirabot && $PHASE == app ]]; then
  export IOS_MIN XTOOL_KONAN_TARGET=ios_simulator_arm64
  archive=core/database/build/sqlite3mc/iosSimulatorArm64/libsqlite3mc.a
  "$KOTLIN_LINUX_APPLE/scripts/native-tool" clang -fuse-ld=lld --ld-path="$APPLE_TOOLCHAIN/bin/ld" \
    -Wl,-adhoc_codesign,-map,.option-a/cipher-probe.map \
    "$GITHUB_WORKSPACE/scripts/qualification/kirabot-cipher-probe.c" \
    "$archive" -framework Security -framework Foundation -lz -o .option-a/kira-cipher-probe
fi
export PACKAGE_SDK_TREE="$root/Xcode.app"
export EXPORT_DIR="$RUNNER_TEMP/option-a-export"
/usr/bin/python3 "$here/check_bundle.py"
