#!/usr/bin/env bash
# darwinkit: remove every staged Apple input and the SDKs/toolchains installed from it (run in `if: always()`).
# Fail closed (exit non-zero) if any staged Apple SDK / input path cannot be scrubbed.
set -uo pipefail
config="${XDG_CONFIG_HOME:-$HOME/.config}"
cache="${XDG_CACHE_HOME:-$HOME/.cache}"
targets=(
  /mnt/darwinkit
  "$HOME/.swiftpm/swift-sdks/darwin.artifactbundle"
  "$HOME/.swiftpm/swift-sdks/darwin.artifactbundle.tmp"
  "$config/swiftpm/swift-sdks/darwin.artifactbundle"
  "$config/swiftpm/swift-sdks/darwin.artifactbundle.tmp"
  "$HOME/.config/swiftpm/swift-sdks/darwin.artifactbundle"
  "$HOME/.config/swiftpm/swift-sdks/darwin.artifactbundle.tmp"
  "$config/xtool"
  "$HOME/.config/xtool"
  "$cache/xtool"
  "$HOME/.cache/xtool"
)
for extra in "$@"; do
  [[ -n "$extra" && "$extra" != -* ]] && targets+=("$extra")
done
[[ -n "${XCODE_APP:-}" ]] && targets+=("$XCODE_APP")
[[ -n "${DARWINKIT_INPUTS_DIR:-}" ]] && targets+=("$DARWINKIT_INPUTS_DIR")

failed=0
for t in "${targets[@]}"; do
  if [[ ! -e "$t" && ! -L "$t" ]]; then
    continue
  fi
  if ! rm -rf --one-file-system -- "$t" 2>/dev/null; then
    if sudo -n true 2>/dev/null; then
      sudo -n rm -rf --one-file-system -- "$t" || true
    fi
  fi
  if [[ -e "$t" || -L "$t" ]]; then
    printf 'cleanup.sh: failed to scrub Apple input/SDK path: %s\n' "$t" >&2
    [[ -n "${GITHUB_ACTIONS:-}" ]] && printf '::error::cleanup.sh: failed to scrub Apple input/SDK path: %s\n' "$t"
    failed=1
  fi
done
exit "$failed"
