#!/usr/bin/env bash
set -euo pipefail

device=$1
evidence=$2
bundle=org.ioslinuxqualification.reference
product=$(<"$evidence/app-path.txt")
nonce="x86sim-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT"
sim=(x86sim --phone "$device")

{
  /usr/bin/time -p env X86SIM_APP_AOT=0 "${sim[@]}" install "$product"
  if [[ "${XCODE_INTERFACE_BUILDER:-false}" == true ]]; then
    installed=$("${sim[@]}" get_app_container "$bundle" app)
    bash scripts/qualification/check-interface-builder-package.sh "$installed" "$evidence/installed-resources.txt"
    cmp "$evidence/built-resources.txt" "$evidence/installed-resources.txt"
    "${sim[@]}" launch --oslog "$bundle"
    "${sim[@]}" wait-for 'Storyboard decoded' --timeout 90
    "${sim[@]}" wait-for 'XIB decoded' --timeout 30
    "${sim[@]}" snapshot --json > "$evidence/interface-builder-tree.json"
    jq -e --arg app "$bundle" '[.elements[] | select(.app == $app and (.ocr | not)) | .label]
      | index("Storyboard decoded") != null and index("XIB decoded") != null' "$evidence/interface-builder-tree.json"
    container=$("${sim[@]}" get_app_container "$bundle" data)
    result="$container/Documents/interface-builder-decoded.json"
    jq -e '. == ["Storyboard decoded", "XIB decoded"]' "$result"
    cp "$result" "$evidence/interface-builder-decoded.json"
    tesseract --version > "$evidence/ocr-version.txt"
    visual_status=1
    for attempt in {1..12}; do
      date -u +"frame-$attempt=%Y-%m-%dT%H:%M:%SZ" >> "$evidence/frame-times.txt"
      frame="$evidence/interface-builder-frame-$attempt.png"
      ocr="$evidence/interface-builder-ocr-$attempt.txt"
      if timeout 8 "${sim[@]}" screenshot "$frame" &&
         timeout 8 tesseract "$frame" stdout -l eng --psm 11 > "$ocr" &&
         grep -Fx 'Storyboard decoded' "$ocr" &&
         grep -Fx 'XIB decoded' "$ocr"; then
        cp "$frame" "$evidence/interface-builder.png"
        visual_status=0
        break
      fi
      sleep 2
    done
    printf 'visual_exit=%s\n' "$visual_status" | tee "$evidence/visual-verification.txt"
    exit "$visual_status"
  fi
  if [[ "${XCODE_LOCALIZATION:-false}" == true ]]; then
    bash scripts/qualification/localization-evidence.sh ubuntu "$device" "$product" "$evidence"
    exit 0
  fi
  if [[ "${XCODE_NETWORK:-false}" == true ]]; then
    bash scripts/qualification/https-evidence.sh x86sim "$device" "$bundle" "$evidence"
    exit 0
  fi
  if [[ "${XCODE_SHARE_EXTENSION:-false}" == true ]]; then
    trap 'timeout 15 "${sim[@]}" snapshot --json > "$evidence/share-final-tree.json" || true
          timeout 15 "${sim[@]}" screenshot "$evidence/share-final.png" || true' EXIT
    installed=$("${sim[@]}" get_app_container "$bundle" app)
    bash scripts/qualification/check-share-extension-package.sh "$installed" "$evidence/installed"
    cmp "$evidence/share-package.json" "$evidence/installed/share-package.json"
    timeout 45 "${sim[@]}" launch --oslog "$bundle" | tee "$evidence/share-host-launch.txt"
    "${sim[@]}" wait-for 'Share fixture ready' --timeout 75 | tee "$evidence/share-host-ready.txt"
    "${sim[@]}" tap 'button:Share synthetic sample'
    PYTHONPATH="$PWD/integrations/ui-test-actions" python3 scripts/qualification/x86sim-share-sheet.py "$device" "$evidence"
    exit 0
  fi
  launch_env=(--env "QUALIFICATION_NONCE=$nonce")
  if [[ "${XCODE_ASSET_CATALOG:-false}" == true ]]; then
    launch_env+=(--env QUALIFICATION_ASSET_CATALOG=1)
    installed=$("${sim[@]}" get_app_container "$bundle" app)
    test -s "$installed/Assets.car"
    cmp "$product/Assets.car" "$installed/Assets.car"
    shasum -a 256 "$installed/Assets.car" > "$evidence/installed-asset-output.txt"
  fi
  /usr/bin/time -p "${sim[@]}" launch --oslog "${launch_env[@]}" "$bundle"
  if ! "${sim[@]}" wait-for 'SwiftUI reference' --timeout 120; then
    timeout 15 "${sim[@]}" app-state "$bundle" > "$evidence/initial-app-state.txt" 2>&1 || true
    timeout 15 "${sim[@]}" logs "$bundle" > "$evidence/initial-app.log" 2>&1 || true
    timeout 15 "${sim[@]}" screenshot "$evidence/initial-launch-failure.png" || true
    [[ "${XCODE_ASSET_CATALOG:-false}" == true ]]
    timeout 45 "${sim[@]}" launch --terminate-running-process --oslog "${launch_env[@]}" "$bundle"
    "${sim[@]}" wait-for 'SwiftUI reference' --timeout 75
  fi
  "${sim[@]}" wait-for 'Count: 0' --timeout 30
  container=$("${sim[@]}" get_app_container "$bundle" data)
  grep -Fx "swiftui-view-task-executed:$nonce" "$container/Documents/qualification.txt" |
    tee "$evidence/launch-marker.txt"
  if [[ "${XCODE_ASSET_CATALOG:-false}" == true ]]; then
    jq -e 'select(. == [32, 128, 224, 255])' "$container/Documents/qualification-asset-rgba.json" |
      tee "$evidence/asset-runtime-rgba.json"
  fi
  "${sim[@]}" snapshot --json > "$evidence/before.json"
  jq -e --arg bundle "$bundle" 'any(.elements[]; .app == $bundle and .label == "Count: 0" and .id == "reference-count")' "$evidence/before.json"
  "${sim[@]}" screenshot "$evidence/before.png"
  /usr/bin/time -p "${sim[@]}" tap 'button:Increment'
  "${sim[@]}" wait-for 'Count: 1' --timeout 45
  "${sim[@]}" snapshot --json > "$evidence/after.json"
  jq -e --arg bundle "$bundle" 'any(.elements[]; .app == $bundle and .label == "Count: 1" and .id == "reference-count")' "$evidence/after.json"
  "${sim[@]}" screenshot "$evidence/after.png"
} 2>&1 | tee "$evidence/runtime.log"
