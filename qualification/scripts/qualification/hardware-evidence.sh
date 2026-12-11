#!/usr/bin/env bash
set -euo pipefail

backend=$1
device=$2
bundle=$3
evidence=$4

if [[ "$backend" == macos ]]; then
  export SIMCTL_CHILD_QUALIFICATION_HARDWARE_MODE=observe
  xcrun simctl launch "$device" "$bundle" | tee "$evidence/hardware-launch.txt"
  data=$(xcrun simctl get_app_container "$device" "$bundle" data)
else
  export SIMCTL_CHILD_QUALIFICATION_HARDWARE_MODE=record
  tap="$X86SIM_DATA/var/run-a64-$device/simaudio-tap.sock"
  test -S "$tap"
  timeout 65 x86sim --phone "$device" privacy grant microphone "$bundle" 2>&1 | tee "$evidence/microphone-grant.txt"
  python3 scripts/qualification/inject-synthetic-microphone.py "$tap" > "$evidence/microphone-injection.txt" 2>&1 &
  injector=$!
  trap 'kill "$injector" 2>/dev/null || true; wait "$injector" 2>/dev/null || true' EXIT
  for ((attempt = 0; attempt < 10; attempt++)); do
    [[ ! -s "$evidence/microphone-injection.txt" ]] || break
    kill -0 "$injector"
    sleep 1
  done
  grep -Fx 'Synthetic microphone injection started with 733 Hz mono PCM' "$evidence/microphone-injection.txt"
  timeout 45 x86sim --phone "$device" launch --oslog "$bundle" | tee "$evidence/hardware-launch.txt"
  data=$(timeout 20 x86sim --phone "$device" get_app_container "$bundle" data)
fi

for ((attempt = 0; attempt < 45; attempt++)); do
  [[ ! -s "$data/Documents/qualification-hardware.json" ]] || break
  sleep 1
done
if [[ "$backend" == macos ]]; then
  xcrun simctl io "$device" screenshot "$evidence/hardware-screen.png" || true
else
  timeout 20 x86sim --phone "$device" screenshot "$evidence/hardware-screen.png" || true
fi
cp "$data/Documents/qualification-hardware.json" "$evidence/hardware-observations.json"
jq -e '(.cameraCount | type == "number") and ([.accelerometerAvailable, .gyroscopeAvailable,
  .deviceMotionAvailable] | all(type == "boolean"))' "$evidence/hardware-observations.json"
if [[ "$backend" == x86sim ]]; then
  jq -e '.audioVerified and .toneHz == 733 and .recordedSeconds >= 0.75 and
    .toneAmplitude > 0.03 and .toneAmplitude > 8 * .controlAmplitude' "$evidence/hardware-observations.json"
fi
