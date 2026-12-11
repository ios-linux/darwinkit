#!/usr/bin/env bash
set -euo pipefail

primary=$1
evidence=$2
peers=(qualification-peer qualification-third)
case "$3" in
  3) resources=three-devices ;;
  4) peers+=(qualification-fourth); resources=four-devices ;;
  5) peers+=(qualification-fourth qualification-fifth); resources=five-devices ;;
  6) peers+=(qualification-fourth qualification-fifth qualification-sixth); resources=six-devices ;;
  *) exit 2 ;;
esac
devices=("$primary" "${peers[@]}")
bundle=org.ioslinuxqualification.reference
app="$RUNNER_TEMP/Qualification.app"
driver=$(command -v x86sim)
preinstalled=${COLOCATED_PREINSTALLED:-false}
base=qualification-installed
mkdir -p "$evidence"

export X86SIM_MAX_DEVICES=${#devices[@]} X86SIM_MIN_FREE_MEM=5G X86SIM_MAX_LOAD=4x
export X86SIM_TOTAL_MEM_MAX=13G X86SIM_NO_AUTO_AOT=1 A64_BOOTWATCH=0
unset SIMFB_RING SIMFB_RING_LINUX

record_resources() {
  local stage=$1
  {
    date -u +%FT%T.%NZ
    cat /proc/loadavg /proc/pressure/{cpu,memory,io}
    free -m
    df -h /mnt
    systemctl --user show x86sim.slice -p CPUUsageNSec -p MemoryCurrent -p MemoryPeak \
      -p MemoryMax -p MemorySwapCurrent -p IOReadBytes -p IOWriteBytes
    if [[ "${X86SIM_DEVICE_SWAP:-}" == on ]]; then
      cat /proc/swaps
      zramctl --output NAME,ALGORITHM,DISKSIZE,DATA,COMPR,TOTAL
    fi
    systemctl --user list-units 'x86sim-*' --all --plain --no-legend
  } > "$evidence/$stage-host.txt" 2>&1
  x86sim limits --json > "$evidence/$stage-limits.json"
}

cleanup() {
  record_resources final || true
  for device in "${peers[@]}"; do
    launcher="$X86SIM_CACHE/launcher-boot-device-a64-$device.log"
    if [[ -s "$launcher" ]]; then
      tail -n 200 "$launcher" > "$evidence/$device-launcher.log"
    fi
    timeout 30 x86sim stop "$device" > "$evidence/$device-stop.log" 2>&1 || true
  done
  if [[ "$preinstalled" == true ]]; then
    timeout 120 x86sim saved delete "$base" > "$evidence/saved-delete.log" 2>&1 || true
  fi
}
trap cleanup EXIT

boot_device() {
  local device=$1 log=$2
  {
    date -u +%FT%T.%NZ
    /usr/bin/time -p timeout 220 x86sim start "$device" --wait 120
    /usr/bin/time -p timeout 620 x86sim --phone "$device" wait home 600
    date -u +%FT%T.%NZ
  } 2>&1 | tee "$log"
}

original_guest_scope() {
  local pid device_path group unit
  pid=$(sed -nE 's/^booting \(pid ([1-9][0-9]*)\)$/\1/p' "$evidence/../boot.txt")
  [[ "$pid" =~ ^[1-9][0-9]*$ && -O "/proc/$pid" ]] || return 1
  device_path=$(x86sim device path "$primary")
  grep -zFxq "A64_DEVICE=$device_path" "/proc/$pid/environ" || return 1
  unit="x86sim-$pid.scope"
  group=$(systemctl --user show "$unit" --property ControlGroup --value)
  [[ "$group" == */x86sim.slice/"$unit" ]] || return 1
  printf '%s\n' "$unit"
}

save_preinstalled_device() {
  local scope=$1 output status device_path group deadline=$((SECONDS + 45))
  while true; do
    if output=$(/usr/bin/time -p timeout 180 x86sim saved save "$primary" "$base" 2>&1); then
      printf '%s\n' "$output"
      return 0
    else
      status=$?
    fi
    printf '%s\n' "$output"
    case "$output" in
      *"$primary is running: stop it first"*)
        if (( SECONDS >= deadline )); then
          [[ -n "$scope" ]] || return "$status"
          group=$(systemctl --user show "$scope" --property ControlGroup --value)
          [[ "$group" == */x86sim.slice/"$scope" ]] || return "$status"
          printf 'stopping_original_guest_scope=%s timestamp=%s\n' "$scope" "$(date -u +%FT%TZ)"
          timeout 60 systemctl --user stop "$scope" || return "$status"
          /usr/bin/time -p timeout 180 x86sim saved save "$primary" "$base"
          return
        fi
        printf 'waiting_for_guest_launchd_to_exit=%s\n' "$(date -u +%FT%TZ)"
        sleep 5
        ;;
      *"stop the device first: it is running, starting or stopping"*)
        device_path=$(x86sim device path "$primary")
        python3 scripts/qualification/release-x86sim-orphan-sleeper.py "$device_path" || true
        /usr/bin/time -p timeout 180 x86sim saved save "$primary" "$base"
        return
        ;;
      *) return "$status" ;;
    esac
  done
}

test -s "$app/Qualification"
record_resources one-device
awk '/^MemoryMax=/{if ($0 == "MemoryMax=13958643712") ok=1} END{exit !ok}' \
  "$evidence/one-device-host.txt"
if [[ "$preinstalled" == true ]]; then
  {
    sha256sum "$app/Qualification"
    timeout 120 x86sim --phone "$primary" uninstall "$bundle"
    /usr/bin/time -p timeout 180 env X86SIM_APP_AOT=0 x86sim --phone "$primary" install "$app"
    container=$(timeout 30 x86sim --phone "$primary" get_app_container "$bundle" data)
    test -d "$container"
    test ! -e "$container/Documents/qualification-state.txt"
    scope=$(original_guest_scope || true)
    printf 'verified_original_guest_scope=%s\n' "${scope:-unavailable}"
    timeout 120 x86sim stop "$primary"
    save_preinstalled_device "$scope"
    x86sim saved list --json | jq -e --arg base "$base" \
      'any(.saved[]; .id == $base and .home_reached == true)'
  } 2>&1 | tee "$evidence/saved-template.log"
  for device in "${peers[@]}"; do
    df -Pk /mnt | awk 'NR == 2 {exit !($4 >= 18 * 1024 * 1024)}'
    /usr/bin/time -p timeout 180 x86sim saved restore "$base" "$device" \
      > "$evidence/$device-restore.log" 2>&1
  done
  boot_device "$primary" "$evidence/$primary-restart.log"
fi
for device in "${peers[@]}"; do
  if [[ "$preinstalled" != true ]]; then
    df -Pk /mnt | awk 'NR == 2 {exit !($4 >= 18 * 1024 * 1024)}'
    x86sim device create --model 'iPhone 17 Pro' "$device"
  fi
  x86sim fidelity "$device" fast
  bash scripts/qualification/x86sim-software-compositing.sh "$device" "$evidence/$device-graphics.json"
  record_resources "$device-admission"
  admission=0
  x86sim limits check "$device" --json > "$evidence/$device-admission.json" || admission=$?
  if (( admission != 0 && admission != 3 )); then
    exit "$admission"
  fi
  boot_device "$device" "$evidence/$device-boot.log"
done
record_resources "$resources"
jq -e --args '.usage.running | sort == ($ARGS.positional | sort)' \
  "${devices[@]}" < "$evidence/$resources-limits.json"
for device in "${devices[@]}"; do
  launcher="$X86SIM_CACHE/launcher-boot-device-a64-$device.log"
  test -s "$launcher"
  if grep -E 'mtlvk up|Metal for: (all|backboardd)' "$launcher"; then
    exit 1
  fi
done
if pgrep -a -x mtlvk > "$evidence/metal-helper-processes.txt"; then
  exit 1
fi

if [[ "$preinstalled" != true ]]; then
  for device in "${peers[@]}"; do
    /usr/bin/time -p timeout 120 env X86SIM_APP_AOT=0 x86sim --phone "$device" install "$app" \
      > "$evidence/$device-install.log" 2>&1
  done
fi
for device in "${devices[@]}"; do
  timeout 60 x86sim --phone "$device" launch --terminate-running-process "$bundle"
  timeout 85 x86sim --phone "$device" wait-for 'Qualification count: 0' --timeout 75
  container=$(timeout 20 x86sim --phone "$device" get_app_container "$bundle" data)
  grep -Fx 'uikit-app-started' "$container/Documents/qualification.txt"
  printf '%s' "$container" | sha256sum | cut -d ' ' -f 1 >> "$evidence/data-container-paths.sha256"
done
test "$(sort -u "$evidence/data-container-paths.sha256" | wc -l)" -eq "${#devices[@]}"
timeout 30 x86sim --phone "$primary" tap 'button:Increment'
for device in "${devices[@]}"; do
  expected=0
  [[ "$device" != "$primary" ]] || expected=1
  timeout 30 x86sim --phone "$device" wait-for "Qualification count: $expected" --timeout 25
  timeout 20 x86sim --phone "$device" snapshot --json > "$evidence/$device-isolated-tree.json"
  jq -e --arg bundle "$bundle" --arg label "Qualification count: $expected" '
    any(.elements[]; .app == $bundle and .label == $label
      and (.ocr | not) and (.offscreen | not) and (.covered | not))
  ' "$evidence/$device-isolated-tree.json" > /dev/null
done
if [[ "${PEER_CONCURRENT:-false}" == true ]]; then
  bash scripts/qualification/x86sim-concurrent-peer-network.sh "$primary" "${peers[@]}" "$evidence/room"
  exit 0
fi
if [[ "${COLOCATED_OVERLAY_ROOM:-false}" == true ]]; then
  record_resources overlay-ready
  trap - EXIT
  exit 0
fi
timeout 60 x86sim --phone "$primary" launch --terminate-running-process "$bundle"
timeout 70 x86sim --phone "$primary" wait-for 'Qualification count: 0' --timeout 60

release=$(( $(date +%s) + 100 ))
sessions=()
session_timeout=270
soak_environment=()
if [[ "${COLOCATED_SOAK:-false}" == true ]]; then
  test "${#devices[@]}" -eq 3
  cgroup=$(systemctl --user show x86sim.slice --property ControlGroup --value)
  [[ "$cgroup" == /user.slice/*/x86sim.slice ]]
  cgroup="/sys/fs/cgroup$cgroup"
  test -r "$cgroup/memory.events"
  cp "$cgroup/memory.events" "$evidence/soak-start-slice-memory-events.txt"
  soak_start=$((release + 75))
  session_timeout=2250
  soak_environment=(UI_TEST_VERIFY_SOAK=true UI_TEST_SOAK_SECONDS=1800
                    "UI_TEST_SOAK_START_UNIX=$soak_start" "UI_TEST_SOAK_SLICE=$cgroup")
fi
for device in "${devices[@]}"; do
  mkdir -p "$evidence/$device"
  env "${soak_environment[@]}" UI_TEST_FOREGROUND_READY=true UI_TEST_FANOUT_START_UNIX="$release" UI_TEST_FANOUT_RECOVER=true \
    timeout "$session_timeout" bash integrations/ui-test-actions/x86sim-session.sh "$device" \
      "$evidence/$device" "$driver" real-ios-guest > "$evidence/$device/session.log" 2>&1 &
  sessions+=("$!")
done
result=0
for index in "${!sessions[@]}"; do
  status=0
  wait "${sessions[$index]}" || status=$?
  printf '%s\t%s\n' "${devices[$index]}" "$status" >> "$evidence/native-session-exit.tsv"
  if (( status != 0 )); then
    result=1
  fi
done
if [[ "${COLOCATED_SOAK:-false}" == true ]]; then
  cp "$cgroup/memory.events" "$evidence/soak-finish-slice-memory-events.txt"
  python3 scripts/qualification/verify-x86sim-colocated-soak.py "$evidence" "$soak_start" "${devices[@]}" |
    tee "$evidence/soak-verification.json"
fi
exit "$result"
