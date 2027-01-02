#!/usr/bin/env bash
# Cross-builds `libsimml.dylib` for the iOS Simulator arm64 target (executed on CI runners with iOS Simulator SDK).
set -euo pipefail

DIR="$(cd "$(dirname "$0")" && pwd)"
SDK="${SDKROOT:-}"
if [[ -z "$SDK" ]]; then
    echo "error: set SDKROOT to iPhoneSimulator.sdk before building libsimml.dylib" >&2
    exit 1
fi

CC="${CC:-clang}"
OUT="${1:-$DIR/arm64/libsimml.dylib}"
mkdir -p "$(dirname "$OUT")"

"$CC" -target arm64-apple-ios17.0-simulator \
    -isysroot "$SDK" \
    -dynamiclib -fno-objc-arc \
    -O2 -Wall -Wextra -Werror \
    -install_name /usr/lib/libsimml.dylib \
    -framework Foundation \
    -o "$OUT" \
    "$DIR/libsimml.m"

echo "Built $OUT"
