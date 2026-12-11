#!/usr/bin/env bash
set -euo pipefail

device=$1
evidence=$2
work=$(mktemp -d "$RUNNER_TEMP/x86sim-uikit.XXXXXX")
trap 'rm -rf "$work"' EXIT
source="$PWD/.deps/x86sim/build/sdk"
runtime="$X86SIM_DATA/runtimes/${QUALIFICATION_IOS_RUNTIME_DIR:-ios-27.2-24B8117-arm64}"
sdk="$work/iPhoneSimulator.sdk"
test -d "$runtime"
if [[ "${CLONE_ERASE_ONLY:-false}" == true ]]; then
  export X86SIM_APP_AOT=0
fi
{
  /usr/bin/time -v python3 "$source/macos-sdk.py" --out "$work/MacOSX.sdk"
  /usr/bin/time -v python3 "$source/sim-sdk.py" --runtime "$runtime" --mac-sdk "$work/MacOSX.sdk" --out "$sdk"
  bash scripts/setup/xtool-linker.sh "$work/toolset"
  app="$RUNNER_TEMP/Qualification.app"
  mkdir -p "$app"
  cp fixtures/x86sim-uikit/Info.plist "$app/"
  if [[ "${QUALIFICATION_IPAD:-false}" == true ]]; then
    python3 - "$app/Info.plist" <<'PY'
import plistlib
from pathlib import Path
import sys

path = Path(sys.argv[1])
info = plistlib.loads(path.read_bytes())
info["UIDeviceFamily"] = [1, 2]
path.write_bytes(plistlib.dumps(info))
PY
  fi
  sources=(fixtures/x86sim-uikit/Main.m)
  objects=()
  compile_flags=(-target arm64-apple-ios17.0-simulator -isysroot "$sdk" -fobjc-arc)
  frameworks=(-framework Foundation -framework UIKit)
  if [[ "${PEER_NETWORK:-false}" == true ]]; then
    compile_flags+=(-DQUALIFICATION_PEER_NETWORK=1)
    sources+=(fixtures/x86sim-uikit/PeerNetwork.m)
  fi
  if [[ "${PEER_BONJOUR:-false}" == true ]]; then
    compile_flags+=(-DQUALIFICATION_PEER_BONJOUR=1)
    sources+=(fixtures/x86sim-uikit/PeerDiscovery.m)
  fi
  if [[ "${PEER_MULTIPEER:-false}" == true ]]; then
    compile_flags+=(-DQUALIFICATION_PEER_MULTIPEER=1 -DQUALIFICATION_RUNTIME_SDK=1)
    sources+=(fixtures/x86sim-uikit/PeerMultipeer.m)
    frameworks+=(-framework MultipeerConnectivity)
  fi
  if [[ "${UI_TEST_VERIFY_GESTURES:-false}" == true ]]; then
    compile_flags+=(-DQUALIFICATION_UI_GESTURES=1)
  fi
  if [[ "${UI_TEST_VERIFY_DRAG:-false}" == true ]]; then
    compile_flags+=(-DQUALIFICATION_UI_DRAG=1)
  fi
  if [[ "${UI_TEST_VERIFY_MULTITOUCH:-false}" == true ]]; then
    compile_flags+=(-DQUALIFICATION_UI_MULTITOUCH=1)
  fi
  if [[ "${UI_TEST_VERIFY_KEYBOARD:-false}" == true ]]; then
    compile_flags+=(-DQUALIFICATION_UI_KEYBOARD=1)
  fi
  if [[ "${UI_TEST_VERIFY_ACCESSIBILITY:-false}" == true ]]; then
    compile_flags+=(-DQUALIFICATION_UI_ACCESSIBILITY=1)
  fi
  if [[ "${UI_TEST_MEASURE_TAPS:-false}" == true ]]; then
    compile_flags+=(-DQUALIFICATION_UI_REPEATED_TAPS=1)
  fi
  if [[ "${QUALIFICATION_APP_CRASH:-false}" == true ]]; then
    compile_flags+=(-DQUALIFICATION_UI_APP_CRASH=1)
  fi
  if [[ "${QUALIFICATION_LOCATION:-false}" == true ]]; then
    compile_flags+=(-DQUALIFICATION_UI_LOCATION=1)
    sources+=(fixtures/x86sim-uikit/LocationProbe.m)
    frameworks+=(-framework CoreLocation)
  fi
  if [[ "${QUALIFICATION_NOTIFICATIONS:-false}" == true ]]; then
    compile_flags+=(-DQUALIFICATION_UI_NOTIFICATIONS=1)
    sources+=(fixtures/x86sim-uikit/NotificationProbe.m)
    frameworks+=(-framework UserNotifications)
  fi
  if [[ "${QUALIFICATION_BIOMETRIC:-false}" == true ]]; then
    compile_flags+=(-DQUALIFICATION_UI_BIOMETRIC=1)
    sources+=(fixtures/x86sim-uikit/BiometricProbe.m)
    frameworks+=(-framework LocalAuthentication)
    python3 - "$app/Info.plist" <<'PY'
import plistlib
from pathlib import Path
import sys

path = Path(sys.argv[1])
info = plistlib.loads(path.read_bytes())
info["NSFaceIDUsageDescription"] = "Verify Face ID simulation in the qualification fixture."
path.write_bytes(plistlib.dumps(info))
PY
  fi
  if [[ "${QUALIFICATION_BACKGROUND:-false}" == true ]]; then
    compile_flags+=(-DQUALIFICATION_UI_BACKGROUND=1)
    sources+=(fixtures/x86sim-uikit/BackgroundProbe.m)
  fi
  for fixture_source in "${sources[@]}"; do
    object="$work/$(basename "$fixture_source" .m).o"
    /usr/bin/time -v clang-18 "${compile_flags[@]}" -c "$fixture_source" -o "$object"
    objects+=("$object")
  done
  /usr/bin/time -v "$work/toolset/bin/ld64.lld" -arch arm64 -platform_version ios-simulator 17.0 17.0 \
    -syslibroot "$sdk" "${frameworks[@]}" -lobjc -lSystem -adhoc_codesign \
    -o "$app/Qualification" "${objects[@]}"
  llvm-readobj-18 --file-headers --macho-version-min "$app/Qualification"
  sha256sum "${sources[@]}" "$app/Qualification"
  bundle=org.ioslinuxqualification.reference
  if [[ "${QUALIFICATION_INSTALL_RECOVERY:-false}" == true ]]; then
    python3 scripts/qualification/x86sim-install-recovery.py "$device" "$app" "$bundle" "$evidence"
  else
    /usr/bin/time -p x86sim --phone "$device" install "$app"
  fi
  if [[ "${QUALIFICATION_LOCATION:-false}" == true ]]; then
    python3 scripts/qualification/location-evidence.py x86sim "$device" "$bundle" "$evidence"
    exit 0
  fi
  if [[ "${QUALIFICATION_NOTIFICATIONS:-false}" == true ]]; then
    python3 scripts/qualification/notification-evidence.py x86sim "$device" "$bundle" "$evidence"
    exit 0
  fi
  if [[ "${QUALIFICATION_BIOMETRIC:-false}" == true ]]; then
    python3 scripts/qualification/biometric-evidence.py x86sim "$device" "$bundle" "$evidence"
    exit 0
  fi
  if [[ "${QUALIFICATION_BACKGROUND:-false}" == true ]]; then
    python3 scripts/qualification/background-state-evidence.py x86sim "$device" "$bundle" "$evidence"
    exit 0
  fi
  if [[ "${FRESH_DISTRIBUTED:-false}" == true ]]; then
    timeout 30 x86sim --phone "$device" listapps --json | jq -e --arg bundle "$bundle" 'has($bundle)'
    exit 0
  fi
  if [[ "${WARM_DISTRIBUTED:-false}" == true ]]; then
    foreground_ready=false
    for attempt in 1 2; do
      printf 'foreground_attempt=%s time=%s\n' "$attempt" "$(date -u +%FT%TZ)"
      if timeout 65 x86sim --phone "$device" launch --oslog --terminate-running-process "$bundle" &&
          timeout 100 x86sim --phone "$device" wait-for 'Qualification count: 0' --timeout 90; then
        foreground_ready=true
        break
      fi
      timeout 15 x86sim --phone "$device" app-state "$bundle" > "$evidence/fanout-launch-state-$attempt.txt" || true
      timeout 20 x86sim --phone "$device" screenshot "$evidence/fanout-launch-failure-$attempt.png" || true
    done
    [[ "$foreground_ready" == true ]]
    data_root=$(timeout 25 x86sim --phone "$device" get_app_container "$bundle" data)
    grep -Fx 'uikit-app-started' "$data_root/Documents/qualification.txt"
    timeout 20 x86sim --phone "$device" snapshot --json > "$evidence/fanout-foreground-ready.json"
    jq -e --arg bundle "$bundle" '
      .front[0] == $bundle and
      any(.elements[]; .app == $bundle and .label == "Qualification count: 0"
          and (.ocr | not) and (.offscreen | not) and (.covered | not))
    ' "$evidence/fanout-foreground-ready.json" >/dev/null
    exit 0
  fi
  launch_start=$SECONDS
  /usr/bin/time -p x86sim --phone "$device" launch "$bundle"
  data_root=$(x86sim --phone "$device" get_app_container "$bundle" data)
  for ((attempt = 0; attempt < 30; attempt++)); do
    [[ ! -s "$data_root/Documents/qualification.txt" ]] || break
    sleep 1
  done
  marker=$(cat "$data_root/Documents/qualification.txt")
  [[ "$marker" == uikit-app-started ]]
  printf 'marker=%s\nlaunch_to_marker_wall_seconds=%s\n' "$marker" "$((SECONDS - launch_start))"
  x86sim --phone "$device" app-state "$bundle"
  if [[ "${CLONE_ERASE_ONLY:-false}" == true ]]; then
    if ! x86sim --phone "$device" wait-for 'Qualification count: 0' --timeout 45; then
      printf 'clone_fixture=relaunching after the first foreground wait\n'
      x86sim --phone "$device" launch --terminate-running-process "$bundle"
      x86sim --phone "$device" wait-for 'Qualification count: 0' --timeout 60
    fi
  else
    x86sim --phone "$device" wait-for 'Qualification count: 0' --timeout 120
  fi
  x86sim --phone "$device" snapshot --json > "$evidence/fixture-before.json"
  x86sim --phone "$device" screenshot "$evidence/fixture-before.png"
  /usr/bin/time -p x86sim --phone "$device" tap 'button:Increment'
  x86sim --phone "$device" wait-for 'Qualification count: 1' --timeout 30
  x86sim --phone "$device" snapshot --json > "$evidence/fixture-after.json"
  x86sim --phone "$device" screenshot "$evidence/fixture-after.png"
} 2>&1 | tee "$evidence/fixture.log"
