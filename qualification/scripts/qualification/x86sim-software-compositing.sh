#!/usr/bin/env bash
set -euo pipefail

device=$1
evidence=$2
settings="$(x86sim device path "$device")/launcher.json"
if [[ ! -f "$settings" ]]; then
  printf '{}\n' > "$settings"
fi
jq '.metal = "0"' "$settings" > "$settings.tmp"
mv "$settings.tmp" "$settings"
jq -e '{metal} | select(.metal == "0")' "$settings" > "$evidence"
