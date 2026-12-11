#!/usr/bin/env bash
set -euo pipefail
umask 077

age=$1
identity=$2
ciphertext=$3
output=$4
expected_sha=${5:-}
# The caller owns and cleans the private receive directory across steps.
# Place the partial there and publish to a destination on the same filesystem.
partial="${ciphertext%/*}/artifact.zip.partial"
[[ ! -e "$partial" && ! -L "$partial" && ! -d "$output" ]]
[[ -z "$expected_sha" || "$expected_sha" =~ ^[0-9a-f]{64}$ ]]
trap 'rm -f -- "$partial"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

if ! "$age" --decrypt --identity "$identity" --output "$partial" "$ciphertext"; then
  echo 'Component authentication/decryption failed.' >&2
  exit 74
fi
if [[ -n "$expected_sha" ]]; then
  actual_sha=$(shasum -a 256 "$partial")
  if [[ "${actual_sha%% *}" != "$expected_sha" ]]; then
    echo 'Decrypted component ZIP SHA-256 mismatch.' >&2
    exit 75
  fi
fi
mv -f -- "$partial" "$output"
