#!/usr/bin/env bash
# darwinkit: remove every staged Apple input and the SDKs/toolchains installed from it (run in `if: always()`).
set -uo pipefail
config="${XDG_CONFIG_HOME:-$HOME/.config}"
sudo -n rm -rf --one-file-system -- \
  /mnt/darwinkit \
  "$HOME"/.swiftpm/swift-sdks/darwin.artifactbundle{,.tmp} \
  "$config"/swiftpm/swift-sdks/darwin.artifactbundle{,.tmp} \
  "$HOME"/.config/swiftpm/swift-sdks/darwin.artifactbundle{,.tmp} \
  "$config"/xtool "$HOME/.config/xtool" \
  "${XDG_CACHE_HOME:-$HOME/.cache}/xtool" "$HOME/.cache/xtool" 2>/dev/null
exit 0
