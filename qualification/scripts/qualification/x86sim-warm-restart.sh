#!/usr/bin/env bash
set -euo pipefail

device=$1
evidence=$2
bundle=org.ioslinuxqualification.reference
export X86SIM_NO_AUTO_AOT=1
unset SIMFB_RING SIMFB_RING_LINUX
case "$BOOT_EXPERIMENT" in
  no-watchdog|v0.11.0-no-watchdog*) export A64_BOOTWATCH=0 ;;
  extended-watchdog|v0.11.0-extended-watchdog) export A64_STALL_NOFRAME=420 ;;
  signal-bootstrap) export A64_BOOTSTRAP_DONE=1 ;;
esac

{
  data_root=$(x86sim --phone "$device" get_app_container "$bundle" data)
  marker="$data_root/Documents/qualification.txt"
  [[ "$(cat "$marker")" == uikit-app-started ]]
  state=$(stat -c '%i:%s:%y' "$marker")
  for sample in 1 2 3; do
    printf 'sample=%s started_at=%s\n' "$sample" "$(date -u +%FT%TZ)"
    /usr/bin/time -f 'stop_seconds=%e' x86sim stop "$device"
    /usr/bin/time -f 'start_command_seconds=%e' x86sim start "$device" --wait 120
    /usr/bin/time -f 'wait_home_seconds=%e' timeout 620 x86sim --phone "$device" wait home 600
    observed_root=$(x86sim --phone "$device" get_app_container "$bundle" data)
    [[ "$observed_root" == "$data_root" ]]
    [[ "$(stat -c '%i:%s:%y' "$marker")" == "$state" ]]
    [[ "$(cat "$marker")" == uikit-app-started ]]
    printf 'container_marker=persisted\n'
  done
  /usr/bin/time -f 'launch_command_seconds=%e' x86sim --phone "$device" launch "$bundle"
  x86sim --phone "$device" wait-for 'Qualification count: 0' --timeout 120
  x86sim --phone "$device" screenshot "$evidence/warm-restart-uikit.png"
} 2>&1 | tee "$evidence/warm-restart.log"
