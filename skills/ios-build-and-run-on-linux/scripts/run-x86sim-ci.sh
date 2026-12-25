#!/usr/bin/env bash
# Headless CI runner helper for x86sim on ubuntu-24.04.
# Usage: run-x86sim-ci.sh <path/to/App.app> <bundle_id> [fidelity=1x] [ios_build=24B8117] [out_dir=./sim-evidence]
# X86SIM_FAIL_ON_APP_CRASH=1 makes the run fail when the app wrote a crash report.
set -euo pipefail

APP_BUNDLE="${1:?Usage: $0 <App.app> <bundle_id> [fidelity] [ios_build] [out_dir]}"
BUNDLE_ID="${2:?Usage: $0 <App.app> <bundle_id> [fidelity] [ios_build] [out_dir]}"
FIDELITY="${3:-1x}"
IOS_BUILD="${4:-24B8117}"
OUT_DIR="${5:-./sim-evidence}"

export X86SIM_DATA="${X86SIM_DATA:-/mnt/x86sim/data}"
export X86SIM_CACHE="${X86SIM_CACHE:-/mnt/x86sim/cache}"
export X86SIM_NO_AUTO_AOT="${X86SIM_NO_AUTO_AOT:-1}"
export X86SIM_APP_AOT="${X86SIM_APP_AOT:-0}"
export A64_BOOTWATCH="${A64_BOOTWATCH:-1}"
export A64_STALL_NOFRAME="${A64_STALL_NOFRAME:-240}"
export A64_STALL_HOME="${A64_STALL_HOME:-300}"
export A64_STALL_IDLE="${A64_STALL_IDLE:-45}"
export A64_DROP="${A64_DROP:-com.apple.PosterBoard}"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
mkdir -p "$OUT_DIR"
DEV_NAME="ci-dev-$$"

MARKER="$(mktemp "${TMPDIR:-/tmp}/x86sim-launch.XXXXXX")"
cleanup() {
  timeout 30 x86sim stop "$DEV_NAME" >/dev/null 2>&1 || true
  timeout 15 x86sim device delete "$DEV_NAME" >/dev/null 2>&1 || true
  rm -f -- "$MARKER"
}
trap cleanup EXIT

dump_boot_diag() {
  timeout 20 x86sim --phone "$DEV_NAME" screenshot "$OUT_DIR/wait-home-timeout.png" >/dev/null 2>&1 || true
  timeout 15 x86sim --phone "$DEV_NAME" ps > "$OUT_DIR/ps-timeout.txt" 2>&1 || true
  local run_dir="$X86SIM_DATA/var/run-a64-$DEV_NAME"
  local dev_dir="$X86SIM_DATA/var/device-a64-$DEV_NAME"
  mkdir -p "$OUT_DIR/timeout-diag"
  cp -a "$X86SIM_CACHE/launcher-boot-device-a64-$DEV_NAME.log" "$OUT_DIR/timeout-diag/" 2>/dev/null || true
  cp -a "$run_dir"/*.log "$run_dir"/lsim.out "$run_dir"/stall-* "$OUT_DIR/timeout-diag/" 2>/dev/null || true
  for lg in com.apple.SpringBoard.log com.apple.backboardd.log com.apple.lsd.log com.apple.metalhostd.log; do
    cp -a "$dev_dir/data/var/log/$lg" "$OUT_DIR/timeout-diag/" 2>/dev/null || true
  done
}

START_ARGS=("$DEV_NAME")
if [[ "${X86SIM_ENABLE_PASSKIT:-0}" == "1" ]]; then
  # x86sim takes the device name only as the first argument after `start`.
  START_ARGS=("$DEV_NAME" --passkit)
fi

x86sim device create --model "iPhone 17 Pro" --ios "$IOS_BUILD" "$DEV_NAME"
x86sim --phone "$DEV_NAME" fidelity "$FIDELITY"   # per-device setting, applied at the next boot
if ! timeout 300 x86sim start "${START_ARGS[@]}" --wait 120 > "$OUT_DIR/sim-boot.log" 2>&1; then
  echo "error: x86sim start failed (see $OUT_DIR/sim-boot.log):" >&2
  tail -n 100 "$OUT_DIR/sim-boot.log" >&2 || true
  dump_boot_diag
  exit 1
fi
if ! timeout 620 x86sim --phone "$DEV_NAME" wait home 600 > "$OUT_DIR/wait-home.log" 2>&1; then
  echo "error: x86sim wait home timed out: $(cat "$OUT_DIR/wait-home.log" 2>/dev/null || true)" >&2
  tail -n 60 "$OUT_DIR/sim-boot.log" >&2 || true
  dump_boot_diag
  exit 1
fi
cat "$OUT_DIR/wait-home.log"
x86sim --phone "$DEV_NAME" install "$APP_BUNDLE"
# Crash reports older than this marker are not from this run (x86sim ships fixture .ips files).
touch "$MARKER"

launch_rc=0
set +e
timeout 120 x86sim --phone "$DEV_NAME" launch "$BUNDLE_ID" > "$OUT_DIR/app-launch.log" 2>&1
launch_rc=$?
set -e
if ((launch_rc != 0)); then
  echo "error: x86sim launch failed (exit $launch_rc):" >&2
  cat "$OUT_DIR/app-launch.log" >&2 || true
else
  sleep 5
fi

shot_rc=0
timeout 30 x86sim --phone "$DEV_NAME" screenshot "$OUT_DIR/app-launch.png" || shot_rc=$?
if ((shot_rc != 0)); then
  echo "warning: x86sim screenshot failed (exit $shot_rc)" >&2
fi
timeout 30 x86sim --phone "$DEV_NAME" logs "$BUNDLE_ID" --lines 2000 > "$OUT_DIR/os_log.txt" 2>&1 || true
timeout 15 x86sim --phone "$DEV_NAME" ps > "$OUT_DIR/ps-after-launch.txt" 2>&1 || true
if grep -qF -- "$BUNDLE_ID" "$OUT_DIR/ps-after-launch.txt"; then
  echo "$BUNDLE_ID is running"
else
  echo "warning: $BUNDLE_ID is not in \`x86sim ps\` (see $OUT_DIR/ps-after-launch.txt)" >&2
fi

collect_args=(--since "$MARKER" --bundle-id "$BUNDLE_ID" --out "$OUT_DIR")
[[ "${X86SIM_FAIL_ON_APP_CRASH:-0}" == "1" ]] && collect_args+=(--fail-on-app-crash)
crash_rc=0
set +e
"$SCRIPT_DIR/collect-x86sim-crashes.sh" "${collect_args[@]}"
crash_rc=$?
set -e

if ((launch_rc != 0)); then exit "$launch_rc"; fi
if ((shot_rc != 0)); then exit "$shot_rc"; fi
if ((crash_rc != 0)); then exit "$crash_rc"; fi

echo "x86sim CI run complete. Evidence saved to $OUT_DIR"
