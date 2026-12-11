#!/usr/bin/env bash
set -euo pipefail

host=$1
device=$2
bundle=$3
data=$4
evidence=$5
state="$data/Documents/compose-appearance.json"
status=0

case "$host" in
  macos)
    display=(xcrun simctl ui "$device")
    screenshot=(xcrun simctl io "$device" screenshot)
    ;;
  x86sim)
    display=(x86sim --phone "$device" ui)
    screenshot=(timeout 35 x86sim --phone "$device" screenshot)
    ;;
  *) exit 2 ;;
esac

observe() {
  local stage=$1
  local expectation=$2
  local observed="$evidence/compose-appearance-$stage.json"
  local matched=false
  local deadline=$((SECONDS + 50))
  while (( SECONDS < deadline )); do
    if [[ -s "$state" ]]; then
      cp "$state" "$observed"
      if jq -e --argjson original_height "${baseline_height:-0}" "$expectation" "$observed" >/dev/null; then
        matched=true
        break
      fi
    fi
    sleep 1
  done
  "${screenshot[@]}" "$evidence/compose-appearance-$stage.png"
  printf '%s=%s\n' "$stage" "$matched" | tee -a "$evidence/compose-appearance-checks.txt"
  [[ "$matched" == true ]]
}

"${display[@]}" appearance light
"${display[@]}" content_size large
if ! observe light '.dark == false and .layout == "portrait" and .title_height_px > 0'; then
  if [[ "$host" == x86sim ]]; then
    timeout 15 x86sim --phone "$device" app-state "$bundle" > "$evidence/compose-appearance-app-state.txt" 2>&1 || true
    timeout 20 x86sim --phone "$device" snapshot --json > "$evidence/compose-appearance-native-tree.json" 2>&1 || true
    timeout 15 x86sim --phone "$device" logs "$bundle" > "$evidence/compose-appearance-app.log" 2>&1 || true
  fi
  printf 'No matching light-mode layout was observed in %s.\n' "$state" >&2
  exit 1
fi
baseline_height=$(jq -er '.title_height_px' "$evidence/compose-appearance-light.json")
jq -e '(.top_dp + .bottom_dp + .left_dp + .right_dp) > 0' "$evidence/compose-appearance-light.json" |
  tee "$evidence/compose-safe-area-check.txt" || status=1
"${display[@]}" appearance dark
observe dark '.dark == true and .layout == "portrait"' || status=1
"${display[@]}" content_size accessibility-extra-large
observe larger-text '.dark == true and .font_scale > 1 and .title_height_px > $original_height' || status=1

if [[ "$host" == x86sim ]]; then
  timeout 25 x86sim --phone "$device" orientation landscapeLeft
  observe landscape '.layout == "landscape" and .width_dp > .height_dp' || status=1
  timeout 25 x86sim --phone "$device" snapshot --json > "$evidence/compose-appearance-native-tree.json"
  jq -e --arg bundle "$bundle" 'any(.elements[]; .app == $bundle and .label == "Layout: landscape"
    and (.ocr | not) and (.offscreen | not) and (.covered | not))' "$evidence/compose-appearance-native-tree.json" ||
    status=1
fi

exit "$status"
