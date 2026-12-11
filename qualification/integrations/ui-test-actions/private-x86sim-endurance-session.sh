#!/usr/bin/env bash
set -euo pipefail

mode=$1
control="$RUNNER_TEMP/private-x86sim-control"
evidence="$RUNNER_TEMP/runtime-evidence/private-session"
upstream="$PWD/.deps/ui-test-actions"
bundle=org.ioslinuxqualification.reference

case "$mode" in
  start)
    token_digest=$(<"$RUNNER_TEMP/transport-proof/remote/token-digest")
    [[ "$token_digest" =~ ^[a-f0-9]{64}$ ]]
    umask 077
    mkdir -p "$control" "$evidence"
    timeout 60 x86sim --phone "$DEVICE" launch --terminate-running-process "$bundle"
    timeout 75 x86sim --phone "$DEVICE" wait-for 'Qualification count: 0' --timeout 65
    git -C "$upstream" apply "$PWD/integrations/ui-test-actions/x86sim-session.patch"
    cp integrations/ui-test-actions/ios_x86sim.py "$upstream/"
    cp integrations/ui-test-actions/remote-endurance-sampler.py "$upstream/endurance_sampler.py"
    cat >> "$upstream/ios_x86sim.py" <<'PYTHON'

from endurance_sampler import instrument
instrument(X86Sim)
PYTHON
    python="$RUNNER_TEMP/private-relay-venv/bin/python"
    env UI_TEST_TARGET=ios UI_TEST_TRANSPORT=private UI_TEST_PRIVATE_ADDRESS=10.204.0.1 \
      UI_TEST_ENDURANCE_SAMPLES="$RUNNER_TEMP/runtime-evidence/host-samples.jsonl" \
      UI_TEST_ORIGIN_PORT=8787 UI_TEST_DURATION=26 UI_TEST_STARTUP_TIMEOUT=120 UI_TEST_DEVICE="$DEVICE" \
      UI_TEST_DEVICE_ISOLATION=1 UI_TEST_APP_IDS="$bundle" UI_TEST_IOS_BACKEND=x86sim UI_TEST_IOS_X86SIM="$(command -v x86sim)" \
      UI_TEST_IOS_X86SIM_OCR="${UI_TEST_IOS_X86SIM_OCR:-0}" \
      UI_TEST_IOS_X86SIM_DIRECT_TAP="${UI_TEST_IOS_X86SIM_DIRECT_TAP:-0}" \
      UI_TEST_TOKEN_SHA256="$token_digest" \
      "$python" -u "$upstream/session.py" "$control" > "$control/server.log" 2>&1 &
    server=$!
    "$python" integrations/ui-test-actions/hold-heartbeat.py "$control" "$server" "$server" \
      "$evidence/hold-heartbeat.jsonl" > /dev/null 2>&1 &
    for ((attempt = 0; attempt < 135; attempt++)); do
      if [[ -s "$control/connection.json" ]]; then
        jq -e '.transport == "private" and .url == "https://10.204.0.1:8787" and has("ca_pem")' \
          "$control/connection.json" >/dev/null
        exit 0
      fi
      kill -0 "$server" || break
      sleep 1
    done
    exit 1
    ;;
  finish)
    for ((attempt = 0; attempt < 1590; attempt++)); do
      [[ ! -s "$control/outcome" ]] || break
      sleep 1
    done
    grep -Fx success "$control/outcome"
    python3 integrations/ui-test-actions/remote-endurance-sampler.py "$RUNNER_TEMP/runtime-evidence"
    timeout 20 x86sim --phone "$DEVICE" snapshot --json > "$evidence/host-native-state.json"
    jq -e --arg bundle "$bundle" '.front[0] == $bundle and
      any(.elements[]; .app == $bundle and .label == "Qualification count: 1" and
        (.ocr | not) and (.offscreen | not) and (.covered | not))' "$evidence/host-native-state.json"
    ;;
  cleanup)
    if [[ -d "$control" ]]; then
      touch "$control/stop"
      grep -Ei 'hold step|session ready|timed out|session failed|session finished|^[a-z]+Error:' "$control/server.log" \
        > "$evidence/server-status.txt" || true
    fi
    ;;
  *) exit 2 ;;
esac
