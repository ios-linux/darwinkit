#!/usr/bin/env bash
set -euo pipefail

device=$1
evidence=$2
bundle=org.ioslinuxqualification.xtool
app="$PWD/fixtures/xtool-probe/xtool/QualificationProbe.app"
entitlements="$PWD/fixtures/xtool-probe/KeychainSimulator.entitlements"

install_network_fixture() {
  local install_status=0
  /usr/bin/time -p x86sim --phone "$device" install "$app" || install_status=$?
  printf 'first_install_exit=%s\n' "$install_status" | tee "$evidence/xtool-network-install-status.txt"
  ((install_status != 0)) || return 0

  local openurl="$X86SIM_DATA/var/device-a64-$device/data/var/log/x86sim-openurl.log"
  if [[ -r "$openurl" ]]; then
    grep -F -e "$bundle" -e 'install:' "$openurl" | tail -40 > "$evidence/xtool-network-openurl.txt" || true
  fi
  timeout 25 x86sim --phone "$device" app-state "$bundle" --json > "$evidence/xtool-network-install-state.json" || true
  timeout 20 x86sim --phone "$device" screenshot "$evidence/xtool-network-install.png" || true
  timeout 35 x86sim --phone "$device" snapshot --json > "$evidence/xtool-network-install-tree.json" || return "$install_status"
  jq -e '.schema == 1 and .screen[0] > 0' "$evidence/xtool-network-install-tree.json" > /dev/null || return "$install_status"

  local retry_status=0
  /usr/bin/time -p x86sim --phone "$device" install "$app" || retry_status=$?
  printf 'retry_install_exit=%s\n' "$retry_status" | tee -a "$evidence/xtool-network-install-status.txt"
  return "$retry_status"
}

if [[ "${UI_SECURE_FIELD:-false}" == true || "${QUALIFICATION_MIXED_SOURCE:-false}" == true ||
      "${QUALIFICATION_STORAGE_SOURCE:-false}" == true || "${QUALIFICATION_FRAMEWORKS_SOURCE:-false}" == true ||
      "${QUALIFICATION_NETWORK_SOURCE:-false}" == true ]]; then
  export X86SIM_APP_AOT=0
fi
if [[ "${QUALIFICATION_KEYCHAIN_ENTITLEMENTS:-false}" == true ]]; then
  export SIMCTL_CHILD_QUALIFICATION_KEYCHAIN_GROUP="$bundle"
  if [[ "${QUALIFICATION_KEYCHAIN_SECTION:-false}" == true ]]; then
    export QUALIFICATION_KEYCHAIN_SECTION_PATH="$entitlements"
  else
    printf '\nentitlementsPath: KeychainSimulator.entitlements\n' >> fixtures/xtool-probe/xtool.yml
  fi
fi
if [[ "${XTOOL_BETA_RUNTIME:-false}" == true ]]; then
  bash scripts/qualification/xtool-beta-build.sh 2>&1 | tee "$evidence/xtool-build.log"
elif [[ "${QUALIFICATION_PREBUILT_NETWORK_APP:-false}" != true ]]; then
  TOOL=xtool bash scripts/qualification/hosted-xcode-sdk-build.sh 2>&1 | tee "$evidence/xtool-build.log"
fi
cp "$RUNNER_TEMP/build-products.txt" "$evidence/xtool-macho.txt"
if [[ "${QUALIFICATION_HARDWARE_SOURCE:-false}" == true ]]; then
  python3 - "$app/Info.plist" <<'PY'
import plistlib
import sys
from pathlib import Path

path = Path(sys.argv[1])
info = plistlib.loads(path.read_bytes())
info["NSMicrophoneUsageDescription"] = "Verify a synthetic microphone tone in the qualification simulator."
path.write_bytes(plistlib.dumps(info, fmt=plistlib.FMT_BINARY))
PY
fi
if [[ -n "${QUALIFICATION_VIDEO_PATH:-}" ]]; then
  install -m 644 "$QUALIFICATION_VIDEO_PATH" "$app/qualification-video.mp4"
  sha256sum "$app/qualification-video.mp4" > "$evidence/video-input-sha256.txt"
fi
if [[ "${QUALIFICATION_STORAGE_SOURCE:-false}" == true ]]; then
  llvm-objdump-18 --macho --private-headers "$app/QualificationProbe" > "$evidence/storage-load-commands.txt"
  if [[ "${QUALIFICATION_KEYCHAIN_ENTITLEMENTS:-false}" == true ]]; then
    mode=signature
    [[ "${QUALIFICATION_KEYCHAIN_SECTION:-false}" != true ]] || mode=section
    python3 scripts/qualification/check-storage-entitlements.py "$app/QualificationProbe" "$entitlements" "$mode" |
      tee "$evidence/storage-signing-entitlements.json"
  fi
fi
if [[ "${QUALIFICATION_MIXED_SOURCE:-false}" == true ]]; then
  sha256sum fixtures/xtool-probe/Package.swift fixtures/xtool-probe/Sources/QualificationProbe/*.swift \
    fixtures/xtool-probe/Sources/QualificationNative/{*.m,*.cpp,include/*.h} > "$evidence/mixed-source-hashes.txt"
  llvm-nm-18 "$app/QualificationProbe" |
    grep -E ' [Tt] _qualification(NativeValue|CppProduct)$' > "$evidence/mixed-symbols.txt"
  llvm-objdump-18 --macho --dylibs-used "$app/QualificationProbe" > "$evidence/mixed-dylibs.txt"
fi
{
  if [[ "${QUALIFICATION_NETWORK_SOURCE:-false}" == true ]]; then
    install_network_fixture
    if [[ "${QUALIFICATION_UDP:-false}" == true ]]; then
      bash scripts/qualification/udp-evidence.sh x86sim "$device" "$bundle" "$evidence"
    else
      bash scripts/qualification/https-evidence.sh x86sim "$device" "$bundle" "$evidence"
    fi
    exit 0
  fi
  /usr/bin/time -p x86sim --phone "$device" install "$app"
  if [[ "${QUALIFICATION_HARDWARE_SOURCE:-false}" == true ]]; then
    bash scripts/qualification/hardware-evidence.sh x86sim "$device" "$bundle" "$evidence"
    exit 0
  fi
  if [[ "${QUALIFICATION_FRAMEWORKS_SOURCE:-false}" == true ]]; then
    bash scripts/qualification/frameworks-evidence.sh x86sim "$device" "$bundle" "$evidence"
    exit 0
  fi
  if [[ "${QUALIFICATION_STORAGE_SOURCE:-false}" == true ]]; then
    data_root=$(timeout 30 x86sim --phone "$device" get_app_container "$bundle" data)
    bash scripts/qualification/storage-evidence.sh x86sim "$device" "$bundle" "$data_root" "$evidence"
    exit 0
  fi
  if [[ "${QUALIFICATION_MIXED_SOURCE:-false}" == true ]]; then
    /usr/bin/time -p x86sim --phone "$device" launch --oslog "$bundle"
    timeout 15 x86sim --phone "$device" app-state "$bundle" > "$evidence/mixed-launch-state.txt" 2>&1 || true
    foreground_status=0
    timeout 140 x86sim --phone "$device" wait-for 'SwiftUI reference' --timeout 120 || foreground_status=$?
    timeout 15 x86sim --phone "$device" app-state "$bundle" > "$evidence/mixed-final-state.txt" 2>&1 || true
    if ((foreground_status != 0)); then
      timeout 15 x86sim --phone "$device" logs "$bundle" > "$evidence/mixed-app.log" 2>&1 || true
      timeout 20 x86sim --phone "$device" snapshot --json > "$evidence/mixed-final-tree.json" 2>&1 || true
      timeout 20 x86sim --phone "$device" screenshot "$evidence/mixed-foreground-failure.png" || true
      timeout 50 x86sim --phone "$device" launch --terminate-running-process --oslog --console \
        "$bundle" > "$evidence/mixed-relaunch-console.log" 2>&1 || true
      return_path=$(timeout 15 x86sim --phone "$device" get_app_container "$bundle" data) || return_path=''
      if [[ -n "$return_path" ]]; then
        for marker_file in qualification.txt qualification-native-value.txt; do
          if [[ -s "$return_path/Documents/$marker_file" ]]; then
            cp "$return_path/Documents/$marker_file" "$evidence/mixed-relaunch-$marker_file"
          fi
        done
      fi
      exit "$foreground_status"
    fi
  else
    /usr/bin/time -p x86sim --phone "$device" launch "$bundle"
    x86sim --phone "$device" wait-for 'SwiftUI reference' --timeout 120
  fi
  data_root=$(x86sim --phone "$device" get_app_container "$bundle" data)
  if [[ "${QUALIFICATION_MIXED_SOURCE:-false}" == true ]]; then
    for ((attempt = 0; attempt < 25; attempt++)); do
      [[ ! -s "$data_root/Documents/qualification-native-value.txt" ]] || break
      sleep 1
    done
    grep -Fx 42 "$data_root/Documents/qualification-native-value.txt" | tee "$evidence/mixed-native-value.txt"
  fi
  if [[ "${UI_SECURE_FIELD:-false}" == true ]]; then
    test ! -e "$data_root/Documents/qualification-secure-seeded.txt"
  else
    x86sim --phone "$device" wait-for 'Count: 0' --timeout 30
    x86sim --phone "$device" snapshot --json > "$evidence/xtool-swiftui-before.json"
    x86sim --phone "$device" screenshot "$evidence/xtool-swiftui-before.png"
    /usr/bin/time -p x86sim --phone "$device" tap 'button:Increment'
    x86sim --phone "$device" wait-for 'Count: 1' --timeout 30
    x86sim --phone "$device" snapshot --json > "$evidence/xtool-swiftui-after.json"
    x86sim --phone "$device" screenshot "$evidence/xtool-swiftui-after.png"
    marker=$(cat "$data_root/Documents/qualification.txt")
    [[ "$marker" == swiftui-view-task-executed ]]
    printf 'marker=%s\n' "$marker"
  fi
} 2>&1 | tee "$evidence/xtool-swiftui.log"
