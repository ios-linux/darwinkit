#!/bin/bash
# Cross-compile `libDKHotReload.dylib` for iOS Simulator (arm64-apple-ios17.0-simulator) on Linux CI.
set -euo pipefail

DIR=$(cd "$(dirname "$0")" && pwd)
SDKROOT=${SDKROOT:-${IPHONESIMULATOR_SDKROOT:-}}
if [ -z "$SDKROOT" ] || [ ! -d "$SDKROOT" ]; then
    echo "build.sh: set SDKROOT or IPHONESIMULATOR_SDKROOT to iPhoneSimulator.sdk" >&2
    exit 1
fi

CLANG=${CLANG:-clang}
LD64_LLD=${LD64_LLD:-ld64.lld}
OUT_DIR=${OUT_DIR:-"$DIR/arm64"}
mkdir -p "$OUT_DIR"

"$CLANG" \
    -target arm64-apple-ios17.0-simulator \
    -isysroot "$SDKROOT" \
    -fuse-ld=lld \
    --ld-path="$LD64_LLD" \
    -dynamiclib \
    -fobjc-arc \
    -O2 \
    -Wall -Wextra \
    -install_name @rpath/libDKHotReload.dylib \
    -framework Foundation \
    -framework UIKit \
    -o "$OUT_DIR/libDKHotReload.dylib" \
    "$DIR/DKHotReload.m"

echo "Built $OUT_DIR/libDKHotReload.dylib"
