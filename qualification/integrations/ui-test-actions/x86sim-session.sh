#!/usr/bin/env bash
set -euo pipefail

device=$1
evidence=$2
driver=$3
mode=$4
work=$(mktemp -d "$RUNNER_TEMP/uita-x86sim.XXXXXX")
upstream="$work/ui-test-actions"
session=''
heartbeat=''
owner=$$
cleanup() {
  if [[ -n "$heartbeat" ]]; then
    kill "$heartbeat" 2>/dev/null || true
    wait "$heartbeat" 2>/dev/null || true
  fi
  if [[ -n "$session" ]]; then
    touch "$work/stop"
    wait "$session" || true
  fi
  if [[ -f "$work/server.log" ]]; then
    cp "$work/server.log" "$evidence/uita-server.log"
  fi
  rm -rf "$work"
}
mkdir -p "$evidence"
trap cleanup EXIT
cp -a "$PWD/.deps/ui-test-actions" "$upstream"
git -C "$upstream" apply "$PWD/integrations/ui-test-actions/x86sim-session.patch"
cp integrations/ui-test-actions/ios_x86sim.py "$upstream/"
python3 -m venv "$work/venv"
python="$work/venv/bin/python"
if [[ "$mode" == compose-counter || "$mode" == compose-uikit-interop || "$mode" == compose-sheet ]]; then
  "$python" -m pip --disable-pip-version-check install Pillow==12.1.1
fi
export PATH="$work/venv/bin:$PATH"
export UI_TEST_TOKEN_SHA256
UI_TEST_TOKEN_SHA256=$("$python" - "$work/token" <<'PY'
import hashlib
from pathlib import Path
import secrets
import sys

token = secrets.token_hex(32)
with Path(sys.argv[1]).open("x") as file:
    file.write(token + "\n")
print(hashlib.sha256(token.encode()).hexdigest())
PY
)
export UI_TEST_TARGET=ios UI_TEST_TRANSPORT=local UI_TEST_DURATION=3 UI_TEST_STARTUP_TIMEOUT=120
if [[ -n "${UI_TEST_CONCURRENT_DIR:-}" ]]; then
  export UI_TEST_DURATION=12 UI_TEST_STARTUP_TIMEOUT=180
fi
if [[ "${UI_TEST_FANOUT_RECOVERY_ATTEMPTS:-1}" == 2 ]]; then
  export UI_TEST_DURATION=5
fi
if [[ "$mode" == compose-counter || "$mode" == compose-uikit-interop || "$mode" == compose-sheet ||
      "${UI_TEST_VERIFY_NATIVE_SECURE_FOCUS:-false}" == true ]]; then
  export UI_TEST_DURATION=5
fi
if [[ "${UI_TEST_MEASURE_TAPS:-false}" == true || "${UI_TEST_MEASURE_LAUNCHES:-false}" == true ||
      "${UI_TEST_MEASURE_SCREENSHOTS:-false}" == true ]]; then
  export UI_TEST_DURATION=8
fi
if [[ "${UI_TEST_VERIFY_SOAK:-false}" == true ]]; then
  export UI_TEST_SOAK_SECONDS="${UI_TEST_SOAK_SECONDS:-360}"
  case "$UI_TEST_SOAK_SECONDS" in
    360|1800) export UI_TEST_DURATION=$(( UI_TEST_SOAK_SECONDS / 60 + 6 )) ;;
    *) printf 'Unsupported native soak duration: %s seconds\n' "$UI_TEST_SOAK_SECONDS" >&2; exit 2 ;;
  esac
fi
export UI_TEST_IOS_BACKEND=x86sim UI_TEST_IOS_X86SIM="$driver" UI_TEST_DEVICE="$device"
export UI_TEST_DEVICE_ISOLATION=1
export UI_TEST_APP_IDS=org.ioslinuxqualification.reference
export QUALIFICATION_X86SIM_FIXTURE_STATE="$work/fake-count"
if [[ "$mode" == cli-fixture && "${UI_TEST_VERIFY_X86SIM_UPGRADE:-false}" == true ]]; then
  export UI_TEST_APP_IDS="$UI_TEST_APP_IDS,org.example.unconfigured,org.example.mismatch"
  export X86SIM_DATA="$work/data" XDG_RUNTIME_DIR="$work/xdg"
  mkdir -p "$X86SIM_DATA/var/device-a64-$device" "$XDG_RUNTIME_DIR" "$work/Reference.app"
  printf 'SIMULATOR_UDID=00000000-0000-0000-0000-000000000001\n' > "$X86SIM_DATA/var/device-a64-$device/sim.env"
  export UI_TEST_APP_INSTALLS
  UI_TEST_APP_INSTALLS=$("$python" - "$work/Reference.app" <<'PYTHON'
import json
from pathlib import Path
import plistlib
import sys

artifact = Path(sys.argv[1])
bundle = "org.ioslinuxqualification.reference"
with (artifact / "Info.plist").open("wb") as manifest:
    plistlib.dump({"CFBundleIdentifier": bundle}, manifest)
print(json.dumps({bundle: str(artifact), "org.example.mismatch": str(artifact)}))
PYTHON
)
fi
if [[ "$mode" == secure-field ]]; then
  export UI_TEST_APP_IDS=org.ioslinuxqualification.xtool
  if [[ "${UI_TEST_USE_NATIVE_SECURE_ROLE:-false}" == true ]]; then
    unset UI_TEST_IOS_SECURE_FIELD_IDS
  else
    export UI_TEST_IOS_SECURE_FIELD_IDS=reference-password
  fi
  export SIMCTL_CHILD_QUALIFICATION_SECURE_SAMPLE=fixture-secret-value
  if [[ "${UI_TEST_IOS_X86SIM_SECURE_FOCUS:-0}" == 1 ]]; then
    export SIMCTL_CHILD_QUALIFICATION_SECURE_FOCUS_COMPARISON=1
    if [[ "${UI_TEST_SECURE_FOCUS_CONTROL:-false}" == true ]]; then
      export SIMCTL_CHILD_QUALIFICATION_SECURE_PLAIN_CONTROL=1
    fi
  fi
elif [[ "$mode" == compose-* ]]; then
  export UI_TEST_APP_IDS=org.ioslinuxqualification.compose
fi
if [[ "$mode" == session-recovery ]]; then
  mkdir -p "$evidence/session-recovery"
  PYTHONPATH="$upstream" "$python" integrations/ui-test-actions/x86sim-session-recovery.py \
    "$upstream" "$work" "$evidence/session-recovery"
  exit
fi
"$python" -u "$upstream/session.py" "$work" > "$work/server.log" 2>&1 &
session=$!
(
  while kill -0 "$owner" "$session" 2>/dev/null && [[ ! -e "$work/stop" ]]; do
    touch "$work/hold-heartbeat"
    sleep 5
  done
) &
heartbeat=$!
for ((attempt = 0; attempt < 145; attempt++)); do
  [[ ! -s "$work/connection.json" ]] || break
  kill -0 "$session" || { cat "$work/server.log"; exit 1; }
  sleep 1
done
test -s "$work/connection.json"
if [[ "$mode" == secure-field ]]; then
  status=0
  PYTHONPATH="$upstream" "$python" integrations/ui-test-actions/x86sim-secure-check.py "$work" "$evidence" || status=$?
  container=$(timeout 25 "$driver" --phone "$device" get_app_container "$UI_TEST_APP_IDS" data)
  grep -Fx "${#SIMCTL_CHILD_QUALIFICATION_SECURE_SAMPLE}" \
    "$container/Documents/qualification-secure-seeded.txt" > "$evidence/secure-sample-byte-count.txt"
  if ((status != 0)); then
    exit "$status"
  fi
else
  status=0
  PYTHONPATH="$upstream" "$python" integrations/ui-test-actions/x86sim-session-check.py "$work" "$evidence" "$mode" || status=$?
  if ((status != 0)); then
    if [[ "$mode" == real-ios-guest && -s "$evidence/uita-lifecycle-error.json" ]]; then
      timeout 15 "$driver" --phone "$device" app-state "$UI_TEST_APP_IDS" --json \
        > "$evidence/uita-lifecycle-app-state.txt" 2>&1 || true
    fi
    if [[ "$mode" == compose-keyboard ]]; then
      timeout 20 "$driver" --phone "$device" snapshot --json > "$evidence/keyboard-failure-guest.json" || true
      timeout 20 "$driver" --phone "$device" screenshot "$evidence/keyboard-failure-guest.png" || true
    fi
    if [[ "${UI_TEST_FOREGROUND_READY:-false}" == true ]]; then
      timeout 20 "$driver" --phone "$device" app-state "$UI_TEST_APP_IDS" > "$evidence/fanout-failure-state.txt" || true
      timeout 12 "$driver" --phone "$device" logs "$UI_TEST_APP_IDS" > "$evidence/fanout-failure-app.log" 2>&1 || true
      timeout 20 "$driver" --phone "$device" snapshot --json > "$evidence/fanout-failure-guest.json" || true
      timeout 20 "$driver" --phone "$device" screenshot "$evidence/fanout-failure-guest.png" || true
    fi
    if [[ "${UI_TEST_VERIFY_SOAK:-false}" == true ]]; then
      timeout 15 "$driver" --phone "$device" app-state "$UI_TEST_APP_IDS" \
        > "$evidence/uita-idle-guest-app-state.txt" 2>&1 || true
    fi
    exit "$status"
  fi
fi
touch "$work/stop"
wait "$session"
session=''
test "$(cat "$work/outcome")" = success
