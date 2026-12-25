#!/usr/bin/env bash
# Construct a destination-specific Linux executable view of a staged Xcode toolchain.
set -euo pipefail
exec python3 "$(dirname "$0")/toolchain.py" "$@"
