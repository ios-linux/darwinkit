#!/usr/bin/env bash
# Build the prebuilt Vendor.framework (dynamic, arm64 iOS simulator) the fixture's frameworks: entry points at.
#   build-vendor.sh SDKROOT LD64_LLD
set -euo pipefail
sdk=$1 ld=$2
here=$(cd "$(dirname "$0")" && pwd)
fw=$here/build/Vendor.framework
rm -rf "$here/build" && mkdir -p "$fw/Headers" "$fw/Modules"
cp "$here/Vendor/Vendor.h" "$fw/Headers/"
cp "$here/Vendor/module.modulemap" "$fw/Modules/"
python3 - "$fw/Info.plist" <<'PY'
import plistlib, sys
open(sys.argv[1], "wb").write(plistlib.dumps({
    "CFBundleIdentifier": "dev.darwinkit.fixture.originalhost.Vendor", "CFBundleName": "Vendor",
    "CFBundleExecutable": "Vendor", "CFBundlePackageType": "FMWK", "CFBundleVersion": "1",
    "CFBundleShortVersionString": "1.0", "CFBundleSupportedPlatforms": ["iPhoneSimulator"], "MinimumOSVersion": "17.0",
}))
PY
ver=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["Version"])' "$sdk/SDKSettings.json")
clang-18 -target arm64-apple-ios17.0-simulator -isysroot "$sdk" -std=gnu17 -O2 -c "$here/Vendor/vendor.c" -o "$here/build/vendor.o"
"$ld" -arch arm64 -dylib -platform_version ios-simulator 17.0 "$ver" -syslibroot "$sdk" -lSystem \
  -install_name @rpath/Vendor.framework/Vendor -o "$fw/Vendor" "$here/build/vendor.o"
rm -f "$here/build/vendor.o"
