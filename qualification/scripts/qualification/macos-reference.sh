#!/usr/bin/env bash
set -euo pipefail

evidence="${REFERENCE_EVIDENCE:-$RUNNER_TEMP/reference-evidence}"
mkdir -p "$evidence"
workspace=$(mktemp -d "$RUNNER_TEMP/reference-build.XXXXXX")
app="$workspace/Qualification.app"
source_file="${REFERENCE_OBJC_SOURCE:-${REFERENCE_SWIFT_SOURCE:-fixtures/swiftui/QualificationApp.swift}}"
expected_marker="${REFERENCE_MARKER:-swiftui-view-task-executed}"
bundle_id="${REFERENCE_BUNDLE_ID:-org.ioslinuxqualification.reference}"
info_plist="${REFERENCE_INFO_PLIST:-fixtures/swiftui/Info.plist}"
mkdir "$app"
device=''
peer=''
cleanup() {
  for simulator in "$device" "$peer"; do
    [[ -n "$simulator" ]] || continue
    xcrun simctl shutdown "$simulator" || true
    xcrun simctl delete "$simulator" || true
  done
  rm -rf "$workspace"
}
trap cleanup EXIT

{
  printf 'commit=%s\nrun_id=%s\nattempt=%s\nimage=%s\n' \
    "$GITHUB_SHA" "$GITHUB_RUN_ID" "$GITHUB_RUN_ATTEMPT" "${ImageVersion:-unknown}"
  uname -sm
  xcodebuild -version
  xcrun swiftc --version
  xcrun --sdk iphonesimulator --show-sdk-version
  xcrun --sdk iphonesimulator --show-sdk-build-version
  shasum -a 256 "$source_file" "$info_plist"
} | tee "$evidence/provenance.txt"

cp "$info_plist" "$app/Info.plist"
if [[ -n "${REFERENCE_BUNDLE_ID:-}" ]]; then
  /usr/libexec/PlistBuddy -c "Set :CFBundleIdentifier $bundle_id" "$app/Info.plist"
fi
if [[ -n "${REFERENCE_FRAMEWORK_DIR:-}" ]]; then
  /usr/libexec/PlistBuddy -c 'Add :CADisableMinimumFrameDurationOnPhone bool true' "$app/Info.plist"
fi
if [[ "${COMPOSE_GRAPHICS_TEST:-false}" == true ]]; then
  python3 - "$app/Info.plist" <<'PLIST'
import plistlib
import sys

with open(sys.argv[1], "rb") as source:
    plist = plistlib.load(source)
plist["UISupportedInterfaceOrientations"] = [
    "UIInterfaceOrientationPortrait", "UIInterfaceOrientationLandscapeRight", "UIInterfaceOrientationLandscapeLeft",
]
with open(sys.argv[1], "wb") as destination:
    plistlib.dump(plist, destination)
PLIST
fi
if [[ "${REFERENCE_BIOMETRIC:-false}" == true ]]; then
  /usr/libexec/PlistBuddy -c 'Add :NSFaceIDUsageDescription string Verify Face ID simulation in the qualification fixture.' "$app/Info.plist"
fi
sdk=$(xcrun --sdk iphonesimulator --show-sdk-path)
swift_compiler=$(xcrun --sdk iphonesimulator --find swiftc)
{
  set -x
  if [[ -n "${REFERENCE_OBJC_SOURCE:-}" ]]; then
    repeated_taps=0
    objc_inputs=(-framework Foundation -framework UIKit "$source_file")
    if [[ "${UI_TEST_MEASURE_TAPS:-false}" == true ]]; then
      repeated_taps=1
    fi
    if [[ "${REFERENCE_LOCATION:-false}" == true ]]; then
      objc_inputs+=(-framework CoreLocation -DQUALIFICATION_UI_LOCATION=1 fixtures/x86sim-uikit/LocationProbe.m)
    fi
    if [[ "${REFERENCE_NOTIFICATIONS:-false}" == true ]]; then
      objc_inputs+=(-framework UserNotifications -DQUALIFICATION_UI_NOTIFICATIONS=1 fixtures/x86sim-uikit/NotificationProbe.m)
      if [[ "${REFERENCE_NOTIFICATION_REQUEST_FIRST:-false}" == true ]]; then
        objc_inputs+=(-DQUALIFICATION_NOTIFICATION_REQUEST_FIRST=1)
      fi
    fi
    if [[ "${REFERENCE_BIOMETRIC:-false}" == true ]]; then
      objc_inputs+=(-framework LocalAuthentication -DQUALIFICATION_UI_BIOMETRIC=1 fixtures/x86sim-uikit/BiometricProbe.m)
    fi
    if [[ "${REFERENCE_BACKGROUND:-false}" == true ]]; then
      objc_inputs+=(-DQUALIFICATION_UI_BACKGROUND=1 fixtures/x86sim-uikit/BackgroundProbe.m)
      shasum -a 256 fixtures/x86sim-uikit/BackgroundProbe.{h,m} > "$evidence/background-source.txt"
    fi
    if [[ "${PEER_MULTIPEER:-false}" == true ]]; then
      objc_inputs+=(-framework MultipeerConnectivity -DQUALIFICATION_PEER_MULTIPEER=1 fixtures/x86sim-uikit/PeerMultipeer.m)
      shasum -a 256 fixtures/x86sim-uikit/PeerMultipeer.m > "$evidence/multipeer-source.txt"
    fi
    if [[ "${PEER_OVERLAY_JOIN:-false}" == true ]]; then
      objc_inputs+=(-DQUALIFICATION_PEER_NETWORK=1 fixtures/x86sim-uikit/PeerNetwork.m)
      shasum -a 256 fixtures/x86sim-uikit/PeerNetwork.m > "$evidence/peer-source.txt"
    fi
    /usr/bin/time -lp xcrun --sdk iphonesimulator clang -isysroot "$sdk" \
      -target arm64-apple-ios17.0-simulator -fobjc-arc \
      "-DQUALIFICATION_UI_REPEATED_TAPS=$repeated_taps" "${objc_inputs[@]}" -o "$app/Qualification"
  else
    swift_args=(-sdk "$sdk" -target arm64-apple-ios17.0-simulator
                -parse-as-library "$source_file" -o "$app/Qualification")
    if [[ "${REFERENCE_SWIFT_CINTEROP:-false}" == true ]]; then
      swift_args+=(-D QUALIFICATION_CINTEROP_RUNTIME)
    fi
    if [[ "${COMPOSE_GRAPHICS_TEST:-false}" == true ]]; then
      swift_args+=(-D QUALIFICATION_GRAPHICS_RUNTIME fixtures/compose/GraphicsDashboard.swift)
    fi
    if [[ "${COMPOSE_SHEET_TEST:-false}" == true ]]; then
      swift_args+=(-D QUALIFICATION_COMPOSE_SHEET_RUNTIME)
    fi
    if [[ "${REFERENCE_SWIFT_STORAGE:-false}" == true ]]; then
      swift_args+=(-D QUALIFICATION_STORAGE "$(dirname "$source_file")/StorageQualification.swift"
                   -framework Security -lsqlite3)
      if [[ "${QUALIFICATION_CORE_DATA_SOURCE:-false}" == true ]]; then
        swift_args+=(-D QUALIFICATION_CORE_DATA -framework CoreData)
      fi
      if [[ -n "${REFERENCE_KEYCHAIN_ENTITLEMENTS:-}" ]]; then
        swift_args+=(-Xlinker -sectcreate -Xlinker __TEXT -Xlinker __entitlements
                     -Xlinker "$REFERENCE_KEYCHAIN_ENTITLEMENTS")
      fi
    fi
    if [[ "${QUALIFICATION_METAL_SOURCE:-false}" == true ]]; then
      swift_args+=(-D QUALIFICATION_METAL "$(dirname "$source_file")/MetalQualification.swift" -framework Metal)
    fi
    if [[ "${QUALIFICATION_CGTEXT_SOURCE:-false}" == true ]]; then
      swift_args+=(-D QUALIFICATION_CGTEXT "$(dirname "$source_file")/GraphicsTextQualification.swift" \
                   -framework CoreGraphics -framework CoreText)
    fi
    if [[ "${QUALIFICATION_MAPKIT_SOURCE:-false}" == true ]]; then
      swift_args+=(-D QUALIFICATION_MAPKIT "$(dirname "$source_file")/MapKitQualification.swift" \
                   -framework MapKit -framework CoreLocation)
    fi
    if [[ "${REFERENCE_SYSTEM_FRAMEWORKS:-false}" == true ]]; then
      swift_args+=(-D QUALIFICATION_FRAMEWORKS "$(dirname "$source_file")/FrameworksQualification.swift"
                   -framework AVFoundation -framework WebKit)
      if [[ "${QUALIFICATION_HARDWARE_SOURCE:-false}" == true ]]; then
        swift_args+=(-D QUALIFICATION_HARDWARE -framework CoreMotion)
      fi
    fi
    if [[ "${REFERENCE_NETWORK:-false}" == true ]]; then
      network_source="$(dirname "$source_file")/NetworkQualification.swift"
      shasum -a 256 "$network_source" | tee "$evidence/https-source.txt"
      swift_args+=(-D QUALIFICATION_NETWORK "$network_source" -framework Security)
    fi
    if [[ "${REFERENCE_MIXED_SOURCE:-false}" == true ]]; then
      native="$PWD/fixtures/xtool-probe/Sources/QualificationNative"
      mkdir "$workspace/include"
      cp "$native/include/QualificationNative.h" "$workspace/include/"
      cat > "$workspace/include/module.modulemap" <<'MODULE'
module QualificationNative {
    header "QualificationNative.h"
    export *
}
MODULE
      shasum -a 256 "$native/NativeBridge.m" "$native/NativeProduct.cpp" \
        "$native/include/QualificationNative.h" | tee "$evidence/mixed-native-source.txt"
      /usr/bin/time -lp xcrun --sdk iphonesimulator clang -target arm64-apple-ios17.0-simulator \
        -isysroot "$sdk" -I"$workspace/include" -fobjc-arc -c "$native/NativeBridge.m" -o "$workspace/native.o"
      /usr/bin/time -lp xcrun --sdk iphonesimulator clang++ -target arm64-apple-ios17.0-simulator \
        -isysroot "$sdk" -c "$native/NativeProduct.cpp" -o "$workspace/product.o"
      swift_args+=(-I "$workspace/include" "$workspace/native.o" "$workspace/product.o" -lc++)
    fi
    if [[ -n "${REFERENCE_FRAMEWORK_DIR:-}" ]]; then
      swift_args+=(-F "$REFERENCE_FRAMEWORK_DIR" -framework ComposeProbe -Xlinker -ObjC)
    fi
    /usr/bin/time -lp "$swift_compiler" "${swift_args[@]}"
  fi
  set +x
} 2>&1 | tee "$evidence/build.log"

{
  file "$app/Qualification"
  xcrun vtool -show-build "$app/Qualification"
  xcrun otool -L "$app/Qualification"
  shasum -a 256 "$app/Qualification" "$app/Info.plist"
} | tee "$evidence/binary.txt"

if [[ "${REFERENCE_ASSET_CATALOG:-false}" == true ]]; then
  bash scripts/qualification/compile-swiftui-color-catalog.sh "$app" "$evidence" xcrun --sdk iphonesimulator actool
fi

if [[ -n "${QUALIFICATION_VIDEO_PATH:-}" ]]; then
  install -m 644 "$QUALIFICATION_VIDEO_PATH" "$app/qualification-video.mp4"
  shasum -a 256 "$app/qualification-video.mp4" > "$evidence/video-input-sha256.txt"
fi

if [[ "${REFERENCE_NOTIFICATIONS:-false}" == true ]]; then
  {
    codesign --force --sign - "$app"
    codesign --verify --strict --verbose=2 "$app"
  } 2>&1 | tee "$evidence/notification-fixture-signing.txt"
fi

if [[ "${REFERENCE_SWIFT_STORAGE:-false}" == true ]]; then
  codesign --display --verbose=4 "$app/Qualification" > "$evidence/storage-signing.txt" 2>&1 || true
  codesign --display --entitlements - "$app/Qualification" > "$evidence/storage-entitlements.plist" 2>/dev/null || true
  if [[ -n "${REFERENCE_KEYCHAIN_ENTITLEMENTS:-}" ]]; then
    xcrun otool -s __TEXT __entitlements "$app/Qualification" | tee "$evidence/storage-entitlements-section.txt"
    grep -Fq __entitlements "$evidence/storage-entitlements-section.txt"
    export SIMCTL_CHILD_QUALIFICATION_KEYCHAIN_GROUP="$bundle_id"
  fi
fi

if [[ -n "${REFERENCE_RESOURCE_DIR:-}" ]]; then
  resources="$REFERENCE_RESOURCE_DIR/composeResources/qualification.resources"
  test -s "$resources/drawable/qualification_badge.xml"
  test -s "$resources/font/qualification_marker.ttf"
  test -s "$resources/files/qualification.txt"
  find "$resources" -type f -exec shasum -a 256 {} + | tee "$evidence/compose-resource-hashes.txt"
  cp -R "$REFERENCE_RESOURCE_DIR" "$app/compose-resources"
fi

if [[ -n "${REFERENCE_EXPORT_DIR:-}" ]]; then
  # Only the original app binary and its Info.plist leave the build job.
  mkdir -p "$REFERENCE_EXPORT_DIR"
  tar -cf "$REFERENCE_EXPORT_DIR/ComposeQualification.tar" -C "$workspace" \
    Qualification.app/Info.plist Qualification.app/Qualification
  (
    cd "$REFERENCE_EXPORT_DIR"
    shasum -a 256 ComposeQualification.tar > app.sha256
    if [[ "${COMPOSE_GRAPHICS_TEST:-false}" == true ]]; then
      cp "$evidence/provenance.txt" graphics-build-provenance.txt
    fi
  )
  exit 0
fi

xcrun simctl list --json > "$workspace/simctl.json"
selection=$(python3 - "$workspace/simctl.json" <<'PY'
import json
import os
import sys

with open(sys.argv[1], encoding="utf-8") as source:
    inventory = json.load(source)
runtimes = sorted(
    (runtime for runtime in inventory["runtimes"]
     if runtime["isAvailable"] and ".iOS-" in runtime["identifier"]),
    key=lambda runtime: tuple(map(int, runtime["version"].split("."))),
    reverse=True,
)
for runtime in runtimes:
    required_build = os.environ.get("REFERENCE_RUNTIME_BUILD")
    if required_build and runtime["buildversion"] != required_build:
        continue
    required_type = os.environ.get("REFERENCE_DEVICE_TYPE")
    if required_type:
        if any(item["identifier"] == required_type for item in inventory["devicetypes"]):
            print(required_type, runtime["identifier"], runtime["buildversion"])
            sys.exit()
        continue
    for device in inventory["devices"].get(runtime["identifier"], []):
        device_type = device.get("deviceTypeIdentifier", "")
        if device["isAvailable"] and ".iPhone-" in device_type:
            print(device_type, runtime["identifier"], runtime["buildversion"])
            sys.exit()
sys.exit("No preinstalled, available iPhone runtime and device pairing")
PY
)
read -r device_type runtime runtime_build <<< "$selection"
printf 'device_type=%s\nruntime=%s\nruntime_build=%s\n' \
  "$device_type" "$runtime" "$runtime_build" | tee "$evidence/runtime.txt"

device=$(xcrun simctl create QualificationReference "$device_type" "$runtime")
{
  start=$SECONDS
  xcrun simctl boot "$device"
  xcrun simctl bootstatus "$device" -b
  printf 'boot_wall_seconds=%s\n' "$((SECONDS - start))"
  start=$SECONDS
  xcrun simctl install "$device" "$app"
  printf 'install_wall_seconds=%s\n' "$((SECONDS - start))"
  if [[ "${PEER_OVERLAY_JOIN:-false}" == true ]]; then
    bash scripts/qualification/macos-overlay-peer.sh join "$device" "$bundle_id" "$evidence"
    exit 0
  fi
  if [[ "${PEER_MULTIPEER:-false}" == true ]]; then
    host_container=$(xcrun simctl get_app_container "$device" "$bundle_id" data)
    test -d "$host_container"
    xcrun simctl shutdown "$device"
    peer=$(xcrun simctl create QualificationMultipeer "$device_type" "$runtime")
    start=$SECONDS
    xcrun simctl boot "$peer"
    xcrun simctl bootstatus "$peer" -b
    printf 'peer_boot_wall_seconds=%s\n' "$((SECONDS - start))"
    xcrun simctl install "$peer" "$app"
    peer_container=$(xcrun simctl get_app_container "$peer" "$bundle_id" data)
    test -d "$peer_container"
    xcrun simctl shutdown "$peer"
    start=$SECONDS
    xcrun simctl boot "$device"
    xcrun simctl bootstatus "$device" -b
    printf 'primary_restart_wall_seconds=%s\n' "$((SECONDS - start))"
    python3 scripts/qualification/multipeer-evidence.py macos "$device" "$peer" "$bundle_id" "$evidence" \
      "$host_container" "$peer_container"
    exit 0
  fi
  if [[ "${REFERENCE_LOCATION:-false}" == true ]]; then
    python3 scripts/qualification/location-evidence.py macos "$device" "$bundle_id" "$evidence"
    exit 0
  fi
  if [[ "${REFERENCE_NOTIFICATIONS:-false}" == true ]]; then
    python3 scripts/qualification/notification-evidence.py macos "$device" "$bundle_id" "$evidence"
    exit 0
  fi
  if [[ "${REFERENCE_BIOMETRIC:-false}" == true ]]; then
    python3 scripts/qualification/biometric-evidence.py macos "$device" "$bundle_id" "$evidence"
    exit 0
  fi
  if [[ "${REFERENCE_BACKGROUND:-false}" == true ]]; then
    python3 scripts/qualification/background-state-evidence.py macos "$device" "$bundle_id" "$evidence"
    bash integrations/ui-test-actions/loopback.sh "$device" "$bundle_id" "$evidence"
    exit 0
  fi
  if [[ "${REFERENCE_NETWORK:-false}" == true ]]; then
    if [[ "${QUALIFICATION_UDP:-false}" == true ]]; then
      bash scripts/qualification/udp-evidence.sh macos "$device" "$bundle_id" "$evidence"
    else
      bash scripts/qualification/https-evidence.sh macos "$device" "$bundle_id" "$evidence"
    fi
    exit 0
  fi
  if [[ "${QUALIFICATION_HARDWARE_SOURCE:-false}" == true ]]; then
    bash scripts/qualification/hardware-evidence.sh macos "$device" "$bundle_id" "$evidence"
    exit 0
  fi
  if [[ "${REFERENCE_SYSTEM_FRAMEWORKS:-false}" == true || "${QUALIFICATION_METAL_SOURCE:-false}" == true ||
        "${QUALIFICATION_CGTEXT_SOURCE:-false}" == true ]]; then
    bash scripts/qualification/frameworks-evidence.sh macos "$device" "$bundle_id" "$evidence"
    exit 0
  fi
  if [[ "${REFERENCE_SWIFT_STORAGE:-false}" == true ]]; then
    data_root=$(xcrun simctl get_app_container "$device" "$bundle_id" data)
    bash scripts/qualification/storage-evidence.sh macos "$device" "$bundle_id" "$data_root" "$evidence"
    exit 0
  fi
  start=$SECONDS
  if [[ "${COMPOSE_KEYBOARD_TEST:-false}" == true ]]; then
    SIMCTL_CHILD_QUALIFICATION_COMPOSE_KEYBOARD=1 xcrun simctl launch "$device" "$bundle_id"
  elif [[ "${COMPOSE_UIKIT_INTEROP_TEST:-false}" == true ]]; then
    SIMCTL_CHILD_QUALIFICATION_COMPOSE_UIKIT_INTEROP=1 xcrun simctl launch "$device" "$bundle_id"
  elif [[ "${COMPOSE_SHEET_TEST:-false}" == true ]]; then
    SIMCTL_CHILD_QUALIFICATION_COMPOSE_SHEET=1 xcrun simctl launch "$device" "$bundle_id"
  elif [[ "${COMPOSE_APPEARANCE_TEST:-false}" == true ]]; then
    SIMCTL_CHILD_QUALIFICATION_COMPOSE_APPEARANCE=1 xcrun simctl launch "$device" "$bundle_id"
  elif [[ "${REFERENCE_ASSET_CATALOG:-false}" == true ]]; then
    SIMCTL_CHILD_QUALIFICATION_ASSET_CATALOG=1 xcrun simctl launch "$device" "$bundle_id"
  elif [[ -n "${REFERENCE_NONCE:-}" ]]; then
    SIMCTL_CHILD_QUALIFICATION_NONCE="$REFERENCE_NONCE" xcrun simctl launch "$device" "$bundle_id"
  else
    xcrun simctl launch "$device" "$bundle_id"
  fi
  data_root=$(xcrun simctl get_app_container "$device" "$bundle_id" data)
  if [[ "${COMPOSE_APPEARANCE_TEST:-false}" == true ]]; then
    bash scripts/qualification/compose-appearance-evidence.sh macos "$device" "$bundle_id" "$data_root" "$evidence"
    exit 0
  fi
  container_digest=$(printf '%s' "$data_root" | shasum -a 256)
  printf 'data_container_id_sha256=%s\n' "${container_digest%% *}"
  for (( attempt=1; attempt<=30; attempt++ )); do
    if [[ -s "$data_root/Documents/qualification.txt" ]]; then
      break
    fi
    sleep 1
  done
  if [[ ! -s "$data_root/Documents/qualification.txt" ]]; then
    xcrun simctl spawn "$device" log show --last 2m --style compact --predicate \
      'process == "Qualification"' > "$evidence/app-diagnostics.txt" || true
    xcrun simctl io "$device" screenshot "$evidence/marker-missing.png" || true
    printf '%s\n' 'The app did not create its expected runtime marker.' >&2
    exit 1
  fi
  marker=$(cat "$data_root/Documents/qualification.txt")
  [[ "$marker" == "$expected_marker" ]]
  if [[ "${REFERENCE_MIXED_SOURCE:-false}" == true ]]; then
    for ((attempt = 0; attempt < 15; attempt++)); do
      [[ ! -s "$data_root/Documents/qualification-native-value.txt" ]] || break
      sleep 1
    done
    grep -Fx 42 "$data_root/Documents/qualification-native-value.txt" | tee "$evidence/mixed-native-value.txt"
    xcrun nm "$app/Qualification" |
      grep -E ' [Tt] _qualification(NativeValue|CppProduct)$' > "$evidence/mixed-symbols.txt"
    test "$(wc -l < "$evidence/mixed-symbols.txt")" -eq 2
  fi
  if [[ "${REFERENCE_ASSET_CATALOG:-false}" == true ]]; then
    jq -e 'select(. == [32, 128, 224, 255])' "$data_root/Documents/qualification-asset-rgba.json" |
      tee "$evidence/asset-runtime-rgba.json"
  fi
  printf 'marker=%s\nlaunch_to_marker_wall_seconds=%s\n' "$marker" "$((SECONDS - start))"
} | tee "$evidence/execution.txt"

if [[ "${REFERENCE_LOCATION:-false}" == true ]]; then
  exit 0
fi

if [[ "${REFERENCE_WARM_RESTART:-false}" == true ]]; then
  {
    data_root=$(xcrun simctl get_app_container "$device" "$bundle_id" data)
    marker_path="$data_root/Documents/qualification.txt"
    state=$(stat -f '%i:%z:%m' "$marker_path")
    for sample in 1 2 3; do
      printf 'sample=%s started_at=%s\n' "$sample" "$(date -u +%FT%TZ)"
      start=$SECONDS
      xcrun simctl shutdown "$device"
      printf 'stop_seconds=%s\n' "$((SECONDS - start))"
      start=$SECONDS
      xcrun simctl boot "$device"
      xcrun simctl bootstatus "$device" -b
      printf 'bootstatus_seconds=%s\n' "$((SECONDS - start))"
      [[ "$(xcrun simctl get_app_container "$device" "$bundle_id" data)" == "$data_root" ]]
      [[ "$(stat -f '%i:%z:%m' "$marker_path")" == "$state" ]]
      [[ "$(cat "$marker_path")" == "$expected_marker" ]]
      printf 'container_marker=persisted\n'
    done
    xcrun simctl launch "$device" "$bundle_id"
    for ((attempt = 0; attempt < 30; attempt++)); do
      [[ "$(stat -f '%i:%z:%m' "$marker_path")" == "$state" ]] || break
      sleep 1
    done
    [[ "$(stat -f '%i:%z:%m' "$marker_path")" != "$state" ]]
    [[ "$(cat "$marker_path")" == "$expected_marker" ]]
  } | tee "$evidence/warm-restart.log"
fi

if [[ "${COMPOSE_PIPELINE_BENCHMARK:-false}" == true || "${COMPOSE_UIKIT_INTEROP_TEST:-false}" == true ||
      "${COMPOSE_SHEET_TEST:-false}" == true ]]; then
  bash integrations/ui-test-actions/loopback.sh "$device" "$bundle_id" "$evidence"
  exit 0
fi

if [[ -n "${REFERENCE_FRAMEWORK_DIR:-}" && "${COMPOSE_KEYBOARD_TEST:-false}" != true ]]; then
  frame_check=("${REFERENCE_FRAME_CHECK:?Compose frame checker is required}")
  frame_args=()
  if [[ -n "${REFERENCE_RESOURCE_DIR:-}" ]]; then
    frame_check=("${REFERENCE_RESOURCE_PYTHON:?}" scripts/qualification/compose-frame-check.py)
    frame_args=(resources)
  fi
  matched=0
  for (( attempt=1; attempt<=8; attempt++ )); do
    xcrun simctl io "$device" screenshot "$evidence/fixture.png"
    if "${frame_check[@]}" "$evidence/fixture.png" "${frame_args[@]}" | tee -a "$evidence/render.txt"; then
      matched=1
      break
    fi
    sleep 2
  done
  if [[ "$matched" -ne 1 ]]; then
    xcrun simctl spawn "$device" launchctl list | awk -v bundle="$bundle_id" 'index($0, bundle)' \
      > "$evidence/app-process.txt" || true
    xcrun simctl spawn "$device" log show --last 2m --style compact --predicate \
      'process == "Qualification" OR (process == "SpringBoard" AND eventMessage CONTAINS "org.ioslinuxqualification.reference")' \
      > "$evidence/app-diagnostics.txt" || true
    exit 1
  fi
else
  xcrun simctl io "$device" screenshot "$evidence/fixture.png"
fi

if [[ "${REFERENCE_RUN_UI_TEST_ACTIONS:-0}" == 1 ]]; then
  bash integrations/ui-test-actions/loopback.sh "$device" "$bundle_id" "$evidence"
fi
