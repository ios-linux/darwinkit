#!/usr/bin/env bash
set -euo pipefail

device=$1
bundle=$2
evidence=$3
tool="$PWD/.deps/ui-test-actions"
work=$(mktemp -d "$RUNNER_TEMP/uita-loopback.XXXXXX")
session=''
heartbeat=''
owner=$$
cleanup() {
  touch "$work/stop"
  if [[ -n "$heartbeat" ]]; then
    kill "$heartbeat" 2>/dev/null || true
    wait "$heartbeat" 2>/dev/null || true
  fi
  if [[ -n "$session" ]]; then
    kill -TERM "$session" 2>/dev/null || true
    wait "$session" 2>/dev/null || true
  fi
  if [[ "${UI_TEST_VERIFY_SOAK:-false}" == true && -f "$work/server.log" ]]; then
    grep -Ei 'hold step|session ready|timed out|session failed|session finished' "$work/server.log" \
      > "$evidence/uita-soak-server-status.txt" || true
  fi
  rm -rf "$work"
}
trap cleanup EXIT

if [[ -n "${UI_TEST_CONCURRENT_DIR:-}" ]]; then
  cp -R "$tool" "$work/ui-test-actions"
  tool="$work/ui-test-actions"
fi
if [[ -n "${DEVELOPER_DIR:-}" ]]; then
  simulator_app="$DEVELOPER_DIR/Applications/Simulator.app"
  if [[ -d "$simulator_app" ]]; then
    export UI_TEST_IOS_SIMULATOR_APP="$simulator_app"
    printf 'Simulator startup will use %s\n' "$simulator_app"
  else
    export UI_TEST_IOS_HEADLESS=1
    printf 'Simulator.app is absent at %s. AXe will use the verified booted device.\n' "$simulator_app"
  fi
  git -C "$tool" apply "$PWD/integrations/ui-test-actions/macos-simulator-path.patch"
fi

axe_file=AXe-macOS-v2.1.1-universal.tar.gz
axe_url="https://github.com/cameroncooke/AXe/releases/download/v2.1.1/$axe_file"
axe_sha=8788838b1b32059d143cf06541b72fcaead85c16274457cdbff086510a5b17fa
{
  printf 'ui_test_actions_commit=%s\naxe_origin=%s\naxe_sha256=%s\n' \
    "$(git -C "$tool" rev-parse HEAD)" "$axe_url" "$axe_sha"
  python3 --version
} > "$evidence/ui-test-actions-provenance.txt"
curl --fail --silent --show-error --location --retry 2 --max-time 90 \
  -o "$work/$axe_file" "$axe_url"
printf '%s  %s\n' "$axe_sha" "$work/$axe_file" | shasum -a 256 --check
mkdir "$work/axe"
tar -xzf "$work/$axe_file" -C "$work/axe"
axe=$(find "$work/axe" -type f -name axe -print -quit)
test -x "$axe"
"$axe" --version | tee -a "$evidence/ui-test-actions-provenance.txt"

python3 -m venv "$work/venv"
venv_python="$work/venv/bin/python"
if [[ "${UI_TEST_FIXTURE:-}" == compose-counter || "${UI_TEST_FIXTURE:-}" == compose-uikit-interop ||
      "${UI_TEST_FIXTURE:-}" == compose-sheet ]]; then
  "$venv_python" -m pip --disable-pip-version-check install Pillow==12.1.1
fi
export UI_TEST_TOKEN_SHA256
UI_TEST_TOKEN_SHA256=$("$venv_python" - "$work/token" <<'PY'
import hashlib
import os
import secrets
import sys

token = secrets.token_hex(32)
with os.fdopen(os.open(sys.argv[1], os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600), "w") as handle:
    handle.write(token + "\n")
print(hashlib.sha256(token.encode()).hexdigest())
PY
)

env UI_TEST_TARGET=ios UI_TEST_DURATION="${UI_TEST_SESSION_MINUTES:-3}" \
  UI_TEST_STARTUP_TIMEOUT="${UI_TEST_MACOS_STARTUP_TIMEOUT:-90}" \
  UI_TEST_TRANSPORT=local UI_TEST_ORIGIN_PORT=0 UI_TEST_DEVICE="$device" \
  UI_TEST_APP_IDS="$bundle" UI_TEST_IOS_AXE="$axe" UI_TEST_DISMISS_HOST_NETWORK_PROMPT=0 \
  "$venv_python" -u "$tool/session.py" "$work" > "$work/server.log" 2>&1 &
session=$!
if [[ "${UI_TEST_VERIFY_SOAK:-false}" == true ]]; then
  "$venv_python" integrations/ui-test-actions/hold-heartbeat.py "$work" "$owner" "$session" \
    "$evidence/uita-soak-hold-heartbeat.jsonl" &
  heartbeat=$!
fi
for (( attempt=1; attempt<=120; attempt++ )); do
  if [[ -s "$work/connection.json" ]] || ! kill -0 "$session" 2>/dev/null; then
    break
  fi
  sleep 2
done
if [[ ! -s "$work/connection.json" ]]; then
  cat "$work/server.log"
  exit 1
fi

PYTHONPATH="$tool" "$venv_python" integrations/ui-test-actions/smoke.py "$work" "$evidence"
touch "$work/stop"
wait "$session"
session=''
test "$(cat "$work/outcome")" = success
