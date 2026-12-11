#!/usr/bin/env bash
set -euo pipefail

app=$1
evidence=$2
shift 2
catalog=fixtures/swiftui/Qualification.xcassets
mkdir -p "$evidence"
shasum -a 256 "$catalog/Contents.json" "$catalog/QualificationAccent.colorset/Contents.json" \
  > "$evidence/asset-sources.txt"
/usr/bin/time -p "$@" --compile "$app" --platform iphonesimulator \
  --minimum-deployment-target 17.0 --target-device iphone "$catalog" \
  2>&1 | tee "$evidence/actool.log"
test -s "$app/Assets.car"
shasum -a 256 "$app/Assets.car" > "$evidence/asset-output.txt"
