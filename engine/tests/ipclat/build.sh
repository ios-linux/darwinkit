#!/bin/bash
# tests/ipclat/build.sh [OUT]: the iOS-simulator probe (Linux: build/linux-bin's xcrun; on a Mac: Xcode's)
set -euo pipefail
S=$(cd "$(dirname "$0")" && pwd); O=${1:-$S/out}; mkdir -p "$O"
[ "$(uname)" = Darwin ] || PATH="$S/../../build/linux-bin:$PATH"
xcrun -sdk iphonesimulator clang -arch arm64 -mios-simulator-version-min=17.0 -O2 -fobjc-arc \
	-framework Foundation -framework Security -framework SystemConfiguration \
	-o "$O/ipclat.sim" "$S/ipclat.m" "$S/sysprobe.m"
echo "$O/ipclat.sim"
