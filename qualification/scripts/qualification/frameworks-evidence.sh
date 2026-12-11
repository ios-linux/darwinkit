#!/usr/bin/env bash
set -euo pipefail

backend=$1
device=$2
bundle=$3
evidence=$4
case "$backend" in
  macos)
    launch=(xcrun simctl launch "$device" "$bundle")
    capture=(xcrun simctl io "$device" screenshot)
    data_root=$(xcrun simctl get_app_container "$device" "$bundle" data)
    ;;
  x86sim)
    launch=(timeout 75 x86sim --phone "$device" launch --oslog "$bundle")
    capture=(timeout 20 x86sim --phone "$device" screenshot)
    data_root=$(timeout 30 x86sim --phone "$device" get_app_container "$bundle" data)
    ;;
  *) exit 2 ;;
esac

marker="$data_root/Documents/qualification-frameworks.json"
states='[.clipboard, .audio, .webKit]'
if [[ "${QUALIFICATION_METAL_SOURCE:-false}" == true ]]; then
  marker="$data_root/Documents/qualification-metal.json"
  states='[.status]'
  shasum -a 256 fixtures/xtool-probe/Sources/QualificationProbe/{QualificationApp,MetalQualification}.swift \
    > "$evidence/metal-source.sha256"
elif [[ "${QUALIFICATION_CGTEXT_SOURCE:-false}" == true ]]; then
  marker="$data_root/Documents/qualification-cgtext.json"
  states='[.status]'
  shasum -a 256 fixtures/xtool-probe/Sources/QualificationProbe/{QualificationApp,GraphicsTextQualification}.swift \
    > "$evidence/cgtext-source.sha256"
elif [[ "${QUALIFICATION_MAPKIT_SOURCE:-false}" == true ]]; then
  marker="$data_root/Documents/qualification-mapkit.json"
  states='[.status]'
  shasum -a 256 fixtures/xtool-probe/Sources/QualificationProbe/{QualificationApp,MapKitQualification}.swift \
    > "$evidence/mapkit-source.sha256"
elif [[ "${QUALIFICATION_VIDEO_ONLY:-false}" == true ]]; then
  test -s "${QUALIFICATION_VIDEO_PATH:?Missing original video input}"
  export SIMCTL_CHILD_QUALIFICATION_VIDEO_ONLY=true
  states='[(.video.status // "pending")]'
elif [[ -n "${QUALIFICATION_VIDEO_PATH:-}" ]]; then
  states='[.clipboard, .audio, .webKit, (.video.status // "pending")]'
fi
started=$SECONDS
"${launch[@]}"
for ((attempt = 0; attempt < 85; attempt++)); do
  if [[ -s "$marker" ]] && jq -e "$states | all(. != \"pending\")" "$marker" >/dev/null; then
    break
  fi
  sleep 1
done
printf 'launch_to_observation_wall_seconds=%s\n' "$((SECONDS - started))"
"${capture[@]}" "$evidence/frameworks.png" || true
if [[ "$backend" == x86sim ]]; then
  timeout 15 x86sim --phone "$device" app-state "$bundle" > "$evidence/framework-app-state.txt" 2>&1 || true
  timeout 15 x86sim --phone "$device" logs "$bundle" > "$evidence/framework-app.log" 2>&1 || true
fi
jq . "$marker" | tee "$evidence/framework-results.json"
jq -e "$states | all(. == \"passed\")" "$evidence/framework-results.json" >/dev/null
if [[ "${QUALIFICATION_METAL_SOURCE:-false}" == true ]]; then
  jq -e '.stage == "readback" and (.device | length > 0) and
         .values == ["01234567", "10325476", "23016745", "32107654"]' \
    "$evidence/framework-results.json" > /dev/null
  test -s "$evidence/frameworks.png"
elif [[ "${QUALIFICATION_CGTEXT_SOURCE:-false}" == true ]]; then
  jq -e '.glyphCount == 5 and .lineWidth >= 45 and .lineWidth <= 120 and
         .inkPixels >= 100 and .inkPixels <= 2200 and
         [.bitmapWidth, .bitmapHeight] == [192, 96] and
         .colorSample == [24, 96, 224, 255] and .backgroundSample == [255, 255, 255, 255]' \
    "$evidence/framework-results.json" >/dev/null
  test -s "$evidence/frameworks.png"
elif [[ "${QUALIFICATION_MAPKIT_SOURCE:-false}" == true ]]; then
  jq -e '.status == "passed" and .annotationCount == 2 and .overlayCount == 1 and
         .pinDistanceMeters >= 1200 and .pinDistanceMeters <= 1700 and
         .roundTripErrorDegrees < 0.02 and .mapRectRoundTripErrorDegrees < 0.05 and
         .boundsWidth >= 200 and .boundsHeight >= 150' \
    "$evidence/framework-results.json" > /dev/null
  test -s "$evidence/frameworks.png"
fi
if [[ -n "${QUALIFICATION_VIDEO_PATH:-}" ]]; then
  jq -e '(.video.frames | map(.color)) == ["red", "green"] and
         .video.frames[1].itemSeconds > .video.frames[0].itemSeconds' "$evidence/framework-results.json" >/dev/null
fi
