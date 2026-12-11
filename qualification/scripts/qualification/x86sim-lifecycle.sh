#!/usr/bin/env bash
set -euo pipefail

operation=$1
device=$2
evidence=$3
clone=qualification-clone
bundle=org.ioslinuxqualification.reference
app="$RUNNER_TEMP/Qualification.app"
state_file=Documents/qualification-state.txt
work=$(mktemp -d "$RUNNER_TEMP/x86sim-lifecycle.XXXXXX")
trap 'rm -rf "$work"' EXIT
unset SIMFB_RING SIMFB_RING_LINUX
export X86SIM_NO_AUTO_AOT=1 X86SIM_APP_AOT=0
case "$BOOT_EXPERIMENT" in
  no-watchdog|v0.11.0-no-watchdog*) export A64_BOOTWATCH=0 ;;
  extended-watchdog|v0.11.0-extended-watchdog) export A64_STALL_NOFRAME=420 ;;
  signal-bootstrap) export A64_BOOTSTRAP_DONE=1 ;;
esac

sim() {
  local phone=$1
  shift
  timeout 120 x86sim --phone "$phone" "$@"
}

app_absent() {
  sim "$1" listapps --json | jq -e --arg bundle "$bundle" 'has($bundle) | not' >/dev/null
}

boot() {
  local phone=$1
  /usr/bin/time -f 'start_seconds=%e' timeout 180 x86sim start "$phone" --wait 120
  /usr/bin/time -f 'home_wait_seconds=%e' timeout 620 x86sim --phone "$phone" wait home 600
}

after_shutdown() {
  local operation=$1 output status attempt
  for ((attempt = 1; attempt <= 20; attempt++)); do
    if output=$(/usr/bin/time -f "${operation}_seconds=%e" timeout 240 x86sim "$@" 2>&1); then
      printf '%s\n' "$output"
      return 0
    else
      status=$?
    fi
    printf 'attempt=%s %s\n' "$attempt" "$output"
    if [[ "$output" != *"stop the device first: it is running, starting or stopping"* ]]; then
      return "$status"
    fi
    sleep 3
  done
  x86sim device list
  x86sim limits --json
  local source_device_path
  source_device_path=$(x86sim device path "$2")
  if python3 scripts/qualification/release-x86sim-orphan-sleeper.py "$source_device_path"; then
    sleep 1
    /usr/bin/time -f "${operation}_seconds=%e" timeout 240 x86sim "$@"
    return
  fi
  return "$status"
}

case "$operation" in
  upgrade)
    {
      original_data=$(sim "$device" get_app_container "$bundle" data)
      grep -Fxq incremented "$original_data/$state_file"
      cp "$original_data/$state_file" "$work/original-state.txt"
      upgrade="$work/Qualification.app"
      cp -a "$app" "$upgrade"
      python3 - "$upgrade/Info.plist" <<'PY'
import pathlib
import plistlib
import sys

path = pathlib.Path(sys.argv[1])
info = plistlib.loads(path.read_bytes())
assert info["CFBundleVersion"] == "1"
info["CFBundleVersion"] = "2"
path.write_bytes(plistlib.dumps(info, sort_keys=False))
PY
      sim "$device" launch --terminate-running-process "$bundle"
      sim "$device" wait-for 'Qualification count: 0' --timeout 45
      sim "$device" terminate "$bundle"
      /usr/bin/time -f 'upgrade_seconds=%e' timeout 150 x86sim --phone "$device" install "$upgrade"
      installed=$(sim "$device" get_app_container "$bundle" app)
      python3 - "$installed/Info.plist" <<'PY'
import pathlib
import plistlib
import sys

info = plistlib.loads(pathlib.Path(sys.argv[1]).read_bytes())
assert info["CFBundleVersion"] == "2"
PY
      upgraded_data=$(sim "$device" get_app_container "$bundle" data)
      cmp "$work/original-state.txt" "$upgraded_data/$state_file"
      sim "$device" launch "$bundle"
      sim "$device" wait-for 'Qualification count: 0' --timeout 45
      cmp "$work/original-state.txt" "$upgraded_data/$state_file"
      echo 'upgrade=version 2 installed and retained tap-created state'
      sim "$device" terminate "$bundle"
      /usr/bin/time -f 'uninstall_seconds=%e' timeout 120 x86sim --phone "$device" uninstall "$bundle"
      app_absent "$device"
      /usr/bin/time -f 'reinstall_seconds=%e' timeout 150 x86sim --phone "$device" install "$app"
      fresh_data=$(sim "$device" get_app_container "$bundle" data)
      [[ -n "$fresh_data" && -d "$fresh_data" && ! -e "$fresh_data/$state_file" ]]
      sim "$device" launch "$bundle"
      sim "$device" wait-for 'Qualification count: 0' --timeout 45
      [[ ! -e "$fresh_data/$state_file" ]]
      echo 'uninstall_and_reinstall=original state absent after successful relaunch'
      sim "$device" tap 'button:Increment'
      sim "$device" wait-for 'Qualification count: 1' --timeout 30
      grep -Fxq incremented "$fresh_data/$state_file"
      sim "$device" screenshot "$evidence/lifecycle-reinstalled.png"
    } 2>&1 | tee "$evidence/lifecycle-upgrade-uninstall.log"
    ;;
  clone)
    trap 'timeout 120 x86sim stop "$clone" || true; rm -rf "$work"' EXIT
    {
      original_data=$(sim "$device" get_app_container "$bundle" data)
      grep -Fxq incremented "$original_data/$state_file"
      cp "$original_data/$state_file" "$work/original-state.txt"
      df -h /mnt
      timeout 120 x86sim stop "$device"
      after_shutdown clone "$device" "$clone"
      x86sim device list
      df -h /mnt
      boot "$clone"
      cloned_data=$(sim "$clone" get_app_container "$bundle" data)
      [[ "$cloned_data" != "$original_data" ]]
      cmp "$work/original-state.txt" "$cloned_data/$state_file"
      sim "$clone" launch "$bundle"
      sim "$clone" wait-for 'Qualification count: 0' --timeout 60
      sim "$clone" screenshot "$evidence/lifecycle-clone.png"
      echo 'clone=separate app container restored the original stored state'
      timeout 120 x86sim stop "$clone"
      after_shutdown erase "$clone"
      boot "$clone"
      app_absent "$clone"
      timeout 120 x86sim stop "$clone"
      cmp "$work/original-state.txt" "$original_data/$state_file"
      boot "$device"
      original_after=$(sim "$device" get_app_container "$bundle" data)
      [[ "$original_after" == "$original_data" ]]
      cmp "$work/original-state.txt" "$original_after/$state_file"
      echo 'erase=clone lost the installed app and the original retained its state'
    } 2>&1 | tee "$evidence/lifecycle-clone-erase.log"
    ;;
  *)
    printf 'Unknown lifecycle operation %s\n' "$operation" >&2
    exit 2
    ;;
esac
