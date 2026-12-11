#!/usr/bin/env bash
set -euo pipefail

primary=$1
peer=qualification-peer
evidence=$2
bundle=org.ioslinuxqualification.reference
app="$RUNNER_TEMP/Qualification.app"
test -s "$app/Qualification"
probe="$evidence/peer-boot"
observer=''
concurrent_dir=''
cleanup() {
  if [[ -n "$observer" ]]; then
    kill "$observer" 2>/dev/null || true
    wait "$observer" || true
  fi
  if [[ -d "$probe" ]]; then
    state="$X86SIM_DATA/var/run-a64-$peer"
    for name in bootwatch.log launchd.log lsim.out; do
      if [[ -r "$state/$name" ]]; then
        tail -n 200 "$state/$name" > "$probe/$name"
      fi
    done
  fi
  if [[ -n "$concurrent_dir" ]]; then
    rm -rf "$concurrent_dir"
  fi
  timeout 120 x86sim stop "$peer" || true
}
# Device selection must resolve the framebuffer for each phone independently.
unset SIMFB_RING SIMFB_RING_LINUX
export X86SIM_NO_AUTO_AOT=1
export X86SIM_JETSAM_SCENE_SETTLE="${X86SIM_JETSAM_SCENE_SETTLE:-90}"
export X86SIM_JETSAM_LAST="${X86SIM_JETSAM_LAST:-300}"
export SIMFB_FILE_WRITE="${SIMFB_FILE_WRITE:-0}"

launch_and_wait_counter() {
  local device=$1
  local target_bundle=$2
  local attempt timeout_s
  for attempt in 1 2; do
    if (( attempt == 1 )); then
      timeout_s=60
    else
      echo "Retrying foreground launch on $device ($target_bundle) after initial wait timeout..."
      x86sim --phone "$device" status || true
      x86sim --phone "$device" snapshot || true
      timeout_s=90
    fi
    x86sim --phone "$device" launch --terminate-running-process "$target_bundle"
    if X86SIM_OCR=0 x86sim --phone "$device" wait-for 'Qualification count: 0' --timeout "$timeout_s"; then
      return 0
    fi
  done
  return 1
}
case "$BOOT_EXPERIMENT" in
  no-watchdog|v0.11.0-no-watchdog*) export A64_BOOTWATCH=0 ;;
  extended-watchdog|v0.11.0-extended-watchdog) export A64_STALL_NOFRAME=420 ;;
  signal-bootstrap) export A64_BOOTSTRAP_DONE=1 ;;
esac

{
  trap cleanup EXIT
  if [[ "${PEER_STAGED_BOOT:-false}" == true ]]; then
    /usr/bin/time -p timeout 120 x86sim stop "$primary"
    date -u '+primary_stopped_before_peer_cold_boot=%Y-%m-%dT%H:%M:%SZ'
  fi
  date -u '+second_boot_start=%Y-%m-%dT%H:%M:%SZ'
  /usr/bin/time -p x86sim device create --model 'iPhone 17 Pro' "$peer"
  x86sim fidelity "$peer" fast
  if [[ "$BOOT_EXPERIMENT" == v0.11.0-no-watchdog-software-compositing ]]; then
    bash scripts/qualification/x86sim-software-compositing.sh "$peer" "$evidence/peer-graphics.json"
  fi
  x86sim limits --json > "$evidence/two-device-limits-before.json"
  # The previous four-CPU host reported load 9.8 against its default 8.0 threshold.
  printf 'second_boot_X86SIM_MAX_LOAD=4x\n'
  X86SIM_MAX_LOAD=4x /usr/bin/time -p x86sim start "$peer" --wait 120
  if [[ "${PEER_NETWORK:-false}" == true || "${PEER_BONJOUR:-false}" == true || "${PEER_MULTIPEER:-false}" == true ]]; then
    mkdir -p "$probe"
    FRAME_OBSERVE_SECONDS=600 bash scripts/qualification/x86sim-frame-ring.sh "$peer" "$probe" \
      > "$probe/observer.log" 2>&1 &
    observer=$!
  fi
  home_result=0
  /usr/bin/time -p timeout 620 x86sim --phone "$peer" wait home 600 || home_result=$?
  if ((home_result != 0)); then
    if [[ -n "$observer" ]]; then
      wait "$observer" || true
      observer=''
    fi
    [[ -s "$probe/explicit-home-ready.txt" ]] || exit "$home_result"
    echo 'Peer home was observed by the framebuffer capture.'
  fi
  date -u '+second_home_ready=%Y-%m-%dT%H:%M:%SZ'
  if [[ "${PEER_STAGED_BOOT:-false}" == true ]]; then
    {
      date -u '+primary_warm_boot_while_peer_runs=%Y-%m-%dT%H:%M:%SZ'
      X86SIM_MAX_LOAD=4x /usr/bin/time -p timeout 180 x86sim start "$primary" --wait 120
      /usr/bin/time -p timeout 620 x86sim --phone "$primary" wait home 600
    } 2>&1 | tee "$evidence/primary-resume-after-peer.log"
  fi
  if [[ "${LEASE_CONTRACT:-false}" == true ]]; then
    peer_app="$RUNNER_TEMP/Peer.app"
    cp -a "$app" "$peer_app"
    python3 - "$peer_app/Info.plist" <<'PYTHON'
import plistlib
import sys
from pathlib import Path

manifest = Path(sys.argv[1])
info = plistlib.loads(manifest.read_bytes())
info["CFBundleIdentifier"] = "org.ioslinuxqualification.peer"
manifest.write_bytes(plistlib.dumps(info))
PYTHON
    x86sim --phone "$peer" install "$peer_app"
    launch_and_wait_counter "$primary" "$bundle"
    launch_and_wait_counter "$peer" org.ioslinuxqualification.peer
    bash integrations/ui-test-actions/lease-contract.sh guest "$evidence/leases" \
      "$(command -v x86sim)" "$primary" "$peer"
    exit 0
  fi
  x86sim device list
  x86sim limits --json > "$evidence/two-device-limits.json"
  if [[ "${PEER_NETWORK:-false}" == true || "${PEER_BONJOUR:-false}" == true || "${PEER_MULTIPEER:-false}" == true ]]; then
    /usr/bin/time -p env X86SIM_APP_AOT=0 x86sim --phone "$peer" install "$app"
    if [[ "${PEER_MULTIPEER:-false}" == true ]]; then
      python3 scripts/qualification/multipeer-evidence.py x86sim "$primary" "$peer" "$bundle" "$evidence"
    elif [[ "${PEER_BONJOUR:-false}" == true ]]; then
      bash scripts/qualification/x86sim-peer-bonjour.sh "$primary" "$peer" "$evidence" "$bundle"
    else
      bash scripts/qualification/x86sim-peer-network.sh "$primary" "$peer" "$evidence" "$bundle"
    fi
    if [[ "${PARALLEL_UI:-false}" != true ]]; then
      exit 0
    fi
  else
    /usr/bin/time -p x86sim --phone "$peer" install "$app"
  fi
  x86sim --phone "$primary" terminate "$bundle" || true
  for device in "$primary" "$peer"; do
    launch_and_wait_counter "$device" "$bundle"
  done
  if [[ "${UI_TEST_MATCHED_CONCURRENCY:-false}" == true ]]; then
    for device in "$primary" "$peer"; do
      container=$(timeout 30 x86sim --phone "$device" get_app_container "$bundle" data)
      test -d "$container"
      printf '%s' "$container" | sha256sum | cut -d ' ' -f 1 >> "$evidence/two-device-containers.sha256"
    done
    test "$(sort -u "$evidence/two-device-containers.sha256" | wc -l)" -eq 2
  fi

  /usr/bin/time -p x86sim --phone "$primary" tap 'button:Increment'
  x86sim --phone "$primary" wait-for 'Qualification count: 1' --timeout 30
  x86sim --phone "$peer" wait-for 'Qualification count: 0' --timeout 30
  x86sim --phone "$peer" screenshot "$evidence/two-device-peer-unchanged.png"
  /usr/bin/time -p x86sim --phone "$peer" tap 'button:Increment'
  x86sim --phone "$peer" wait-for 'Qualification count: 1' --timeout 30

  x86sim --phone "$primary" snapshot --json > "$evidence/two-device-primary.json" &
  primary_capture=$!
  x86sim --phone "$peer" snapshot --json > "$evidence/two-device-peer.json"
  wait "$primary_capture"
  for device in "$primary" "$peer"; do
    x86sim --phone "$device" screenshot "$evidence/two-device-$device.png"
  done
  free -m
  df -h /mnt
  if [[ "${PARALLEL_UI:-false}" == true ]]; then
    primary_result=0
    peer_result=0
    driver=$(command -v x86sim)
    if [[ "${UI_TEST_MATCHED_CONCURRENCY:-false}" == true ]]; then
      concurrent_dir=$(mktemp -d "$RUNNER_TEMP/uita-concurrent.XXXXXX")
      export UI_TEST_CONCURRENT_DIR="$concurrent_dir"
    fi
    UI_TEST_CONCURRENT_INDEX=1 bash integrations/ui-test-actions/x86sim-session.sh "$primary" \
      "$evidence/parallel-primary" "$driver" real-ios-guest &
    primary_session=$!
    UI_TEST_CONCURRENT_INDEX=2 bash integrations/ui-test-actions/x86sim-session.sh "$peer" \
      "$evidence/parallel-peer" "$driver" real-ios-guest &
    peer_session=$!
    wait "$primary_session" || primary_result=$?
    wait "$peer_session" || peer_result=$?
    printf 'primary_session_exit=%s\npeer_session_exit=%s\n' "$primary_result" "$peer_result"
    [[ "$primary_result" == 0 && "$peer_result" == 0 ]]
    if [[ -n "$concurrent_dir" ]]; then
      python3 scripts/qualification/measure-concurrent-native.py ios_x86sim "$evidence/concurrent-observations.json" \
        "$evidence/parallel-primary/ui-test-actions-timing.json" "$evidence/parallel-peer/ui-test-actions-timing.json"
    fi
  fi
} 2>&1 | tee "$evidence/two-devices.log"
