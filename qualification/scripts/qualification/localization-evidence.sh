#!/usr/bin/env bash
set -euo pipefail

platform=$1
device=$2
expected_product=$3
evidence=$4
bundle=org.ioslinuxqualification.reference

if [[ "$platform" == macos ]]; then
  sim=(xcrun simctl)
  capture=(xcrun simctl io "$device" screenshot)
  installed=$(xcrun simctl get_app_container "$device" "$bundle" app)
  data=$(xcrun simctl get_app_container "$device" "$bundle" data)
  launch=(xcrun simctl launch "$device" "$bundle")
elif [[ "$platform" == ubuntu ]]; then
  sim=(x86sim --phone "$device")
  capture=("${sim[@]}" screenshot)
  installed=$("${sim[@]}" get_app_container "$bundle" app)
  data=$("${sim[@]}" get_app_container "$bundle" data)
  launch=("${sim[@]}" launch "$bundle")
else
  exit 2
fi

(cd "$expected_product" && shasum -a 256 en.lproj/Localizable.strings fr.lproj/Localizable.strings) > "$evidence/built-strings.sha256"
(cd "$installed" && shasum -a 256 en.lproj/Localizable.strings fr.lproj/Localizable.strings) > "$evidence/installed-strings.sha256"
cmp "$evidence/built-strings.sha256" "$evidence/installed-strings.sha256"
"${launch[@]}" | tee "$evidence/localization-launch.txt"
result="$data/Documents/qualification-localization.json"
for ((attempt = 0; attempt < 65; attempt++)); do
  [[ ! -s "$result" ]] || break
  sleep 1
done
"${capture[@]}" "$evidence/localization.png"
jq -e '. == {"en":"English catalog ready","fr":"Catalogue français prêt","passed":true}' "$result"
cp "$result" "$evidence/localization.json"
if [[ "$platform" == ubuntu ]]; then
  "${sim[@]}" wait-for 'Catalogue français prêt' --timeout 45
  "${sim[@]}" snapshot --json > "$evidence/localization-tree.json"
  jq -e --arg bundle "$bundle" '
    any(.elements[]; .app == $bundle and .id == "qualification-english" and .label == "English catalog ready" and (.ocr | not)) and
    any(.elements[]; .app == $bundle and .id == "qualification-french" and .label == "Catalogue français prêt" and (.ocr | not))
  ' "$evidence/localization-tree.json" >/dev/null
  "${capture[@]}" "$evidence/localization.png"
fi
