#!/usr/bin/env bash
# Create a compact, slim Xcode SDK archive (`xcode-sdk-slim.tar.zst`) containing
# iPhoneOS.sdk, iPhoneSimulator.sdk, MacOSX.sdk, and Swift toolchain resources for use
# with `XCODE_SDK_TAR_ZST_URL` on Linux GitHub Actions runners (`ubuntu-24.04`).
#
# Usage:
#   ./scripts/create-slim-xcode-sdk.sh /Applications/Xcode.app ./xcode-sdk-slim.tar.zst
#   ./scripts/create-slim-xcode-sdk.sh --macos-only /Applications/Xcode.app ./macosx-sdk-slim.tar.zst
#
# Never commit the output archive to any public Git repository. Upload it to private
# encrypted object storage / private pre-signed URL and wire `XCODE_SDK_TAR_ZST_URL`.
set -euo pipefail

MACOS_ONLY=0
while [[ $# -gt 0 ]]; do
  case "$1" in
    --macos-only)
      MACOS_ONLY=1
      shift
      ;;
    -h|--help)
      sed -n '2,12p' "$0"
      exit 0
      ;;
    *)
      break
      ;;
  esac
done

if [[ $# -lt 2 ]]; then
  echo "Usage: $0 [--macos-only] <path-to-Xcode.app-or-CommandLineTools> <output.tar.zst>" >&2
  exit 2
fi

SRC_PATH="$1"
OUT_ARCHIVE="$2"

if ! command -v zstd >/dev/null 2>&1; then
  echo "Error: zstd is required (install via 'brew install zstd' or 'apt-get install zstd')." >&2
  exit 1
fi

STAGE_DIR=$(mktemp -d "${TMPDIR:-/tmp}/slim-xcode-sdk.XXXXXX")
trap 'rm -rf -- "$STAGE_DIR"' EXIT

if [[ "$MACOS_ONLY" == "1" ]]; then
  # Accept either Xcode.app, CommandLineTools, or a direct MacOSX*.sdk directory
  MAC_SDK=""
  if [[ -f "$SRC_PATH/SDKSettings.json" && -d "$SRC_PATH/System/Library/Frameworks" ]]; then
    MAC_SDK="$SRC_PATH"
  elif [[ -d "$SRC_PATH/Contents/Developer/Platforms/MacOSX.platform/Developer/SDKs" ]]; then
    MAC_SDK=$(find "$SRC_PATH/Contents/Developer/Platforms/MacOSX.platform/Developer/SDKs" -maxdepth 1 -type d -name 'MacOSX*.sdk' ! -name 'MacOSX.sdk' | sort -V | tail -n 1)
  elif [[ -d "$SRC_PATH/SDKs" ]]; then
    MAC_SDK=$(find "$SRC_PATH/SDKs" -maxdepth 1 -type d -name 'MacOSX*.sdk' ! -name 'MacOSX.sdk' | sort -V | tail -n 1)
  fi
  if [[ -z "$MAC_SDK" || ! -d "$MAC_SDK" ]]; then
    echo "Error: Could not locate MacOSX*.sdk inside '$SRC_PATH'." >&2
    exit 1
  fi
  SDK_NAME=$(basename "$MAC_SDK")
  echo "Staging macOS-only slim SDK ($SDK_NAME)..."
  mkdir -p "$STAGE_DIR/Contents/Developer/Platforms/MacOSX.platform/Developer/SDKs"
  cp -a "$MAC_SDK" "$STAGE_DIR/Contents/Developer/Platforms/MacOSX.platform/Developer/SDKs/$SDK_NAME"
  ln -s "$SDK_NAME" "$STAGE_DIR/Contents/Developer/Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk"
  # Sanity-check core macOS frameworks and link stubs
  for req in \
    "usr/lib/libSystem.tbd" \
    "usr/lib/libbsm.tbd" \
    "System/Library/Frameworks/Security.framework/Headers/Security.h" \
    "System/Library/Frameworks/AppKit.framework/Headers/AppKit.h" \
    "System/Library/Frameworks/ApplicationServices.framework/Headers/ApplicationServices.h" \
    "System/Library/Frameworks/ServiceManagement.framework/Headers/ServiceManagement.h"; do
    if [[ ! -e "$STAGE_DIR/Contents/Developer/Platforms/MacOSX.platform/Developer/SDKs/$SDK_NAME/$req" ]]; then
      echo "Warning: expected macOS SDK entry missing: $req" >&2
    fi
  done
else
  DEV="$SRC_PATH/Contents/Developer"
  if [[ ! -d "$DEV/Platforms" || ! -d "$DEV/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift" ]]; then
    echo "Error: '$SRC_PATH' does not look like a full Xcode.app (missing Contents/Developer/Platforms or Swift toolchain resources)." >&2
    exit 1
  fi
  echo "Staging unified slim SDK (iPhoneOS + iPhoneSimulator + MacOSX + Swift resources)..."
  mkdir -p "$STAGE_DIR/Contents/Developer/Platforms" \
           "$STAGE_DIR/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib"
  cp -a "$DEV/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift" \
        "$STAGE_DIR/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift"
  if [[ -d "$DEV/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift_static" ]]; then
    cp -a "$DEV/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift_static" \
          "$STAGE_DIR/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift_static"
  fi
  for plat in iPhoneOS iPhoneSimulator MacOSX; do
    pdir="$DEV/Platforms/${plat}.platform"
    if [[ ! -d "$pdir/Developer/SDKs" ]]; then
      echo "Error: missing platform SDKs at $pdir/Developer/SDKs" >&2
      exit 1
    fi
    mkdir -p "$STAGE_DIR/Contents/Developer/Platforms/${plat}.platform/Developer"
    if [[ -f "$pdir/Info.plist" ]]; then
      cp -a "$pdir/Info.plist" "$STAGE_DIR/Contents/Developer/Platforms/${plat}.platform/Info.plist"
    fi
    cp -a "$pdir/Developer/SDKs" "$STAGE_DIR/Contents/Developer/Platforms/${plat}.platform/Developer/SDKs"
    if [[ -d "$pdir/Developer/usr/lib" ]]; then
      mkdir -p "$STAGE_DIR/Contents/Developer/Platforms/${plat}.platform/Developer/usr"
      cp -a "$pdir/Developer/usr/lib" "$STAGE_DIR/Contents/Developer/Platforms/${plat}.platform/Developer/usr/lib"
    fi
    if [[ -d "$pdir/Developer/Library/Frameworks" ]]; then
      mkdir -p "$STAGE_DIR/Contents/Developer/Platforms/${plat}.platform/Developer/Library"
      cp -a "$pdir/Developer/Library/Frameworks" "$STAGE_DIR/Contents/Developer/Platforms/${plat}.platform/Developer/Library/Frameworks"
    fi
  done
fi

mkdir -p "$(dirname "$OUT_ARCHIVE")"
echo "Compressing slim archive to $OUT_ARCHIVE..."
tar -C "$STAGE_DIR" -cf - Contents | zstd -T0 -12 -o "$OUT_ARCHIVE"
ls -lh "$OUT_ARCHIVE"
if command -v sha256sum >/dev/null 2>&1; then
  sha256sum "$OUT_ARCHIVE"
else
  shasum -a 256 "$OUT_ARCHIVE"
fi
echo ""
echo "Next step: Upload $OUT_ARCHIVE to private storage and configure your repository secret:"
echo "  gh secret set XCODE_SDK_TAR_ZST_URL --repo <owner>/<repo> --body '<private-presigned-url>'"
