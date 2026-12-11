#!/usr/bin/env bash
set -euo pipefail
umask 077

export X86SIM_JETSAM_SCENE_SETTLE="${X86SIM_JETSAM_SCENE_SETTLE:-90}"
export X86SIM_JETSAM_LAST="${X86SIM_JETSAM_LAST:-600}"
export X86SIM_JETSAM_APP="${X86SIM_JETSAM_APP:-300}"
export X86SIM_JETSAM_INPUT="${X86SIM_JETSAM_INPUT:-180}"
export SIMFB_FILE_WRITE="${SIMFB_FILE_WRITE:-0}"

# The workflow owns guest provisioning. All app installation, launches and UI go
# through authenticated UI Test Actions sessions.
app=$1
bundle=$2
product=$3
build_source=$4
device_model=${DEVICE_MODEL:-iPhone 17 Pro}
case "$device_model" in
  'iPhone 17 Pro') showcase_device=iphone-simulator ;;
  'iPad mini (A17 Pro)')
    if [[ "$app" != nativecmpkit ]]; then
      echo "::error::The iPad acceptance lane is only configured for NativeCmpKit"
      exit 1
    fi
    showcase_device=ipad-simulator
    ;;
  *)
    echo "::error::Unsupported acceptance device model"
    exit 1
    ;;
esac
root=$GITHUB_WORKSPACE/integrations/ui-test-actions/production
suites=$root/suites
client=$GITHUB_WORKSPACE/.deps/ui-test-actions
handoff=$RUNNER_TEMP/uita-handoff
evidence=$RUNNER_TEMP/uita-reports
work=$(mktemp -d "$RUNNER_TEMP/uita-acceptance.XXXXXX")
devices=(qualification)
if [[ "$app" == parlor ]]; then
  devices=(host p2 p3 p4 p5 p6)
  # Match the six-guest Compose admission budget and renderer thread count.
  # The workflow provisions bounded zram and enables x86Sim device swap.
  export X86SIM_MAX_DEVICES=6 X86SIM_TOTAL_MEM_MAX=13G X86SIM_MIN_FREE_MEM=2G X86SIM_MAX_LOAD=6x
  export LP_NUM_THREADS=1
  unset SIMFB_RING SIMFB_RING_LINUX
fi
session_pids=()
children=()
owner=$$
cleanup() {
  for pid in "${children[@]}"; do
    kill "$pid" 2>/dev/null || true
  done
  for device in "${devices[@]}"; do
    touch "$work/$device/stop" 2>/dev/null || true
  done
  for pid in "${session_pids[@]}"; do
    timeout 20 tail --pid="$pid" -f /dev/null || kill "$pid" 2>/dev/null || true
  done
  for device in "${devices[@]}"; do
    timeout 60 x86sim stop "$device" >/dev/null 2>&1 || true
  done
  if [[ "$app" == parlor ]]; then
    timeout 60 x86sim saved delete parlor-base >/dev/null 2>&1 || true
  fi
  rm -rf "$work"
}
trap cleanup EXIT

cd "$GITHUB_WORKSPACE"
inputs="$work/fixtures"
python3 -B "$suites/verify-fixtures.py" "$handoff" "$inputs" "$evidence/provenance.json"
git -C "$client" apply "$GITHUB_WORKSPACE/integrations/ui-test-actions/x86sim-session.patch"
cp "$GITHUB_WORKSPACE/integrations/ui-test-actions/ios_x86sim.py" "$client/"
export PYTHONPATH="$client:$suites"
export UI_TEST_TARGET=ios UI_TEST_TRANSPORT=local UI_TEST_DURATION=150
export UI_TEST_STARTUP_TIMEOUT=120 UI_TEST_DEVICE_ISOLATION=1
export UI_TEST_IOS_X86SIM UI_TEST_APP_IDS="$bundle"
UI_TEST_IOS_X86SIM=$(command -v x86sim)
export UI_TEST_IOS_X86SIM_TEXT_MODE=software-targeted
export UI_TEST_IOS_X86SIM_SECURE_FOCUS=1 UI_TEST_IOS_SECURE_FIELD_IDS='' UI_TEST_IOS_X86SIM_LONG_INSTALL=1
if [[ "$app" == kirabot ]]; then
  # The pinned Compose form supplies this ID even when AX reports a plain proxy.
  export UI_TEST_IOS_SECURE_FIELD_IDS=model.key
fi
export UI_TEST_APP_INSTALLS
UI_TEST_APP_INSTALLS=$(jq -cn --arg id "$bundle" --arg path "$handoff/$product" '{($id):$path}')

fixture_ip() {
  ip -json -4 route get 1.1.1.1 | jq -er '.[0].prefsrc'
}

# Guest creation/boot is infrastructure setup. Keep guest and SDK logs private.
bash scripts/setup/x86sim-userns.sh >> "$work/provision.log" 2>&1
broker_env=()
if [[ "$app" == parlor ]]; then
  broker_port=$(python3 - <<'PY'
import socket
with socket.socket() as s:
    s.bind(("127.0.0.1", 0))
    print(s.getsockname()[1])
PY
  )
  broker_token=$(python3 -c 'from secrets import token_hex; print(token_hex(24))')
  X86SIM_MDNS_TOKEN="$broker_token" x86sim ctl mdnsbroker --listen "127.0.0.1:$broker_port" --token-env X86SIM_MDNS_TOKEN >> "$work/mdnsbroker.log" 2>&1 &
  children+=("$!")
  broker_ready=false
  for _ in $(seq 1 150); do
    if python3 - "$broker_port" <<'PY' >/dev/null 2>&1
import socket, sys
with socket.create_connection(("127.0.0.1", int(sys.argv[1])), timeout=0.5):
    pass
PY
    then
      broker_ready=true
      break
    fi
    sleep 0.2
  done
  if [[ "$broker_ready" != true ]]; then
    echo "::error::The Parlor mDNS broker did not become ready"
    exit 1
  fi
  broker_env=(env "X86SIM_MDNS_BROKER=127.0.0.1:$broker_port"
    "X86SIM_MDNS_TOKEN=$broker_token" "X86SIM_MDNS_ADVERTISE_IP=$(fixture_ip)")
fi
# Publish only fixed labels and numeric/boolean fields from the private boot outputs.
record_parlor_boot() {
  local device=$1 phase=$2 status=$3 elapsed=$4 budget=$5 log=$6
  local resources=null home=null outcome=not-checked
  resources=$(timeout 12 x86sim limits --json 2>> "$log.stderr" | jq -ce --arg device "$device" '
    {can_boot: (.can_boot | booleans),
     devices: (.usage.devices | numbers),
     seat_running: (.usage.running | index($device) != null),
     mem_available_mb: (.usage.mem_available_mb | numbers),
     load1: (.usage.load1 | numbers),
     logical_cpus: (.usage.nproc | numbers),
     slice_memory_current_bytes: (.usage.slice.memory_current | numbers // null),
     slice_memory_max_bytes: (.usage.slice.memory_max | numbers // null),
     device_swap: (.limits.device_swap | booleans)}
  ') || resources=null
  if [[ "$phase" == home || "$phase" == template-home ]]; then
    home=$(jq -Rnc '
      [inputs | split("; input ")[0] | fromjson? | objects |
       {seq: (.seq | numbers), dark: (.dark | numbers),
        bright: (.bright | numbers), sat: (.sat | numbers)}] | last // null
    ' "$log") || home=null
    if (( status == 0 )); then
      outcome=ready
    elif (( status == 124 )); then
      outcome=command-timeout
    elif grep -Fxq 'no frame' "$log"; then
      outcome=no-frame
    elif grep -Eq '^\{.*\}; input ' "$log"; then
      outcome=input-not-ready
    elif [[ "$home" != null ]]; then
      outcome=home-frame-check-failed
    else
      outcome=command-failed
    fi
  fi
  jq -n --arg device "$device" --arg phase "$phase" --arg outcome "$outcome" \
    --argjson status "$status" --argjson elapsed "$elapsed" --argjson budget "$budget" \
    --argjson resources "$resources" --argjson home "$home" \
    '{device:$device,phase:$phase,exit_code:$status,elapsed_seconds:$elapsed,command_budget_seconds:$budget,
      resources:$resources,home:{outcome:$outcome,frame:$home}}' > "$evidence/parlor-boot-$device.json"
}

boot_step() {
  local device=$1 phase=$2 budget=$3 started=$SECONDS status=0
  local log="$work/$device/boot-$phase"
  shift 3
  timeout "$budget" "$@" > "$log" 2> "$log.stderr" || status=$?
  if [[ "$app" == parlor && ( "$status" != 0 || "$phase" == home ) ]]; then
    record_parlor_boot "$device" "$phase" "$status" "$((SECONDS - started))" "$budget" "$log" ||
      echo "::warning::Could not record sanitized x86Sim boot diagnostics for $device"
  fi
  if (( status != 0 )); then
    echo "::error::x86Sim $device failed boot phase $phase (exit $status)"
    exit 1
  fi
}

if [[ "$app" == parlor ]]; then
  # Boot one primary seat to Home, save a home-reached template, and restore the other
  # seats from it (matching x86sim-compose-qualification.sh) so six concurrent seats do not
  # run six cold first-boot initialization storms on a 4-vCPU / 16 GiB runner.
  parlor_base=parlor-base
  mkdir -m 700 "$work/host"
  boot_step host create 180 \
    x86sim device create --model "$device_model" --ios "$QUALIFICATION_IOS_BUILD" host
  boot_step host fidelity 30 x86sim fidelity host fast
  boot_step host template-start 300 \
    "${broker_env[@]}" X86SIM_MDNS_NODE=host x86sim start host --wait 120
  boot_step host template-home 945 x86sim --phone host wait home 900
  boot_step host template-stop 120 x86sim stop host
  saved_ok=0
  for attempt in {1..9}; do
    if output=$(timeout 180 x86sim saved save host "$parlor_base" 2>&1); then
      printf '%s\n' "$output" >> "$work/host/saved-template.log"
      saved_ok=1
      break
    fi
    printf '%s\n' "$output" >> "$work/host/saved-template.log"
    case "$output" in
      *"is running: stop it first"*) ;;
      *"is running, starting or stopping"*)
        device_path=$(x86sim device path host)
        /usr/bin/python3 scripts/qualification/release-x86sim-orphan-sleeper.py "$device_path" \
          >> "$work/host/saved-template.log" 2>&1 || true
        ;;
      *) break ;;
    esac
    (( attempt < 9 )) || break
    sleep 5
  done
  if (( saved_ok != 1 )) || ! x86sim saved list --json | jq -e --arg base "$parlor_base" \
      'any(.saved[]; .id == $base and .home_reached == true)' >/dev/null; then
    echo "::error::x86Sim host could not produce a home-reached saved template for Parlor"
    exit 1
  fi
  for device in "${devices[@]:1}"; do
    mkdir -m 700 "$work/$device"
    boot_step "$device" restore 180 x86sim saved restore "$parlor_base" "$device"
    boot_step "$device" fidelity 30 x86sim fidelity "$device" fast
  done
  for device in "${devices[@]}"; do
    admission_wait=120
    if [[ "$device" != host ]]; then admission_wait=300; fi
    seat_env=("${broker_env[@]}" "X86SIM_MDNS_NODE=$device")
    boot_step "$device" start "$((admission_wait + 180))" \
      "${seat_env[@]}" x86sim start "$device" --wait "$admission_wait"
    boot_step "$device" home 945 x86sim --phone "$device" wait home 900
  done
else
  for device in "${devices[@]}"; do
    mkdir -m 700 "$work/$device"
    boot_step "$device" create 65 \
      x86sim device create --model "$device_model" --ios "$QUALIFICATION_IOS_BUILD" "$device"
    # Use the default renderer in fast fidelity, as in the Compose soak and Parlor runner.
    boot_step "$device" fidelity 30 x86sim fidelity "$device" fast
    boot_step "$device" start 300 "${broker_env[@]}" x86sim start "$device" --wait 120
    boot_step "$device" home 620 x86sim --phone "$device" wait home 600
  done
fi

# Start the controller leases after guest boot and load admission have finished.
for device in "${devices[@]}"; do
  control=$work/$device
  token_hash=$(python3 - "$control/token" <<'PY'
from hashlib import sha256
from pathlib import Path
from secrets import token_hex
import sys

token = token_hex(32)
Path(sys.argv[1]).write_text(token + "\n")
print(sha256(token.encode()).hexdigest())
PY
  )
  UI_TEST_DEVICE="$device" UI_TEST_TOKEN_SHA256="$token_hash" \
    python3 -u "$client/session.py" "$control" > "$control/server.log" 2>&1 &
  session_pids+=("$!")
  session_pid=$!
  (
    while kill -0 "$owner" "$session_pid" 2>/dev/null && [[ ! -e "$control/stop" ]]; do
      touch "$control/hold-heartbeat"
      sleep 5
    done
  ) &
  children+=("$!")
  for ((attempt = 0; attempt < 145; attempt++)); do
    [[ ! -s "$control/connection.json" ]] || break
    kill -0 "${session_pids[-1]}" 2>/dev/null || break
    sleep 1
  done
  if [[ ! -s "$control/connection.json" ]]; then
    # Only publish fixed labels and the wait status. The log may contain credentials.
    if kill -0 "$session_pid" 2>/dev/null; then
      reason=connection-publication-timeout
      status=running
    else
      status=0
      wait "$session_pid" || status=$?
      reason=controller-exited-before-publication
      if grep -Fq 'error: externally-managed-environment' "$control/server.log"; then
        reason=python-environment-externally-managed
      elif grep -Eq '^RuntimeError: Initial screenshot capture failed' "$control/server.log"; then
        reason=initial-capture-failed
      elif grep -Eq '^OSError: \[Errno 98\] Address already in use' "$control/server.log"; then
        reason=controller-address-in-use
      elif grep -Eq '^ModuleNotFoundError:' "$control/server.log"; then
        reason=python-module-missing
      fi
    fi
    echo "::error::The authenticated UI Test Actions session could not start (reason=$reason, status=$status)"
    exit 1
  fi
  # Veyra owns its fresh-install checkpoint, including the before/after assertion.
  if [[ "$app" == kirabot ]]; then
    python3 -B "$suites/kirabot-provision.py" "$control" "$bundle" "$evidence/kirabot-provisioning.json"
  elif [[ "$app" != veyra ]]; then
    python3 - "$control" "$bundle" "$app" <<'PY'
from pathlib import Path
import sys
from ui_sdk import LiveUI
from qualification_uita import reply_result

control, bundle, app = Path(sys.argv[1]), sys.argv[2], sys.argv[3]
operation = "session.open"
try:
    with LiveUI.open(control / "connection.json", control / "token", timeout=230, retries=0) as ui:
        operation = "app.status"
        if reply_result(ui.action("app.status", {"id": bundle}), "app.status")["installed"]:
            raise RuntimeError("Fresh guest already contains the target")
        operation = "app.install"
        if not reply_result(ui.action("app.install", {"id": bundle}), "app.install")["installed"]:
            raise RuntimeError("Installation state was not verified")
        if app == "parlor":
            operation = "app.launch"
            reply_result(ui.action("app.launch", {"id": bundle, "timeout_ms": 45000}), "app.launch")
except Exception as error:
    status = getattr(error, "status", None)
    detail = f" HTTP {status}" if type(status) is int else ""
    raise SystemExit(f"UITA app provisioning failed during {operation}: {type(error).__name__}{detail}") from None
PY
  fi
done

wait_fixture() {
  local origin=$1 pid=$2
  for ((attempt = 0; attempt < 60; attempt++)); do
    if curl --noproxy '*' --fail --silent --max-time 2 "$origin/health" >/dev/null; then
      return
    fi
    kill -0 "$pid" 2>/dev/null || break
    sleep 1
  done
  echo "::error::The synthetic origin did not become ready"
  return 1
}

single=(--connection "$work/qualification/connection.json" --token-file "$work/qualification/token")
strict_gates=()
if [[ "${STRICT_ALL_GATES:-false}" == true ]]; then
  strict_gates+=(--strict-all-gates)
fi
status=0
case "$app" in
  passvault)
    # Diagnostic exception: read final logs for the canary scan after UITA closes
    # the session. Keep all raw logs in the private work directory.
    (
      timeout 9000 tail --pid="${session_pids[0]}" -f /dev/null || exit 1
      touch "$work/app.log"
      timeout 20 x86sim --phone qualification logs "$bundle" > "$work/app.log" 2>&1 || exit 1
      mv "$work/app.log" "$work/final-app.log"
      touch "$work/logs-ready"
    ) &
    children+=("$!")
    options=()
    if timeout 40 x86sim --phone qualification biometric unenroll face >> "$work/provision.log" 2>&1; then
      options+=(--biometric unavailable)
    fi
    if [[ -f "$inputs/picker.json" ]]; then
      options+=(--picker-profile "$inputs/picker.json")
    fi
    python3 "$suites/passvault-uita-suite.py" "${single[@]}" \
      --output "$evidence/passvault.json" --base-app "$handoff/$product" --ocr "$(command -v tesseract)" \
      --log "$work/qualification/server.log" --log "$work/final-app.log" --logs-ready "$work/logs-ready" \
      --build-receipt "$handoff/build-receipt.json" "${strict_gates[@]}" \
      "${options[@]}" > "$work/suite.log" 2>&1 || status=$?
    ;;
  kirabot)
    bind=$(fixture_ip)
    origin="http://$bind:8765"
    export KIRA_FIXTURE_TOKEN
    KIRA_FIXTURE_TOKEN=$(python3 -c 'from secrets import token_hex; print(token_hex(32))')
    /usr/bin/python3 -B "$suites/mock-provider-server.py" --enable-realtime-echo --bind "$bind" --port 8765 > "$work/origin.log" 2>&1 &
    children+=("$!")
    wait_fixture "$origin" "${children[-1]}"
    python3 -B "$suites/kirabot-agent-fixture.py" 8766 > "$work/agent-origin.log" 2>&1 &
    children+=("$!")
    wait_fixture "http://127.0.0.1:8766" "${children[-1]}"
    kira_options=(--agent-port 8766)
    tap="$X86SIM_DATA/var/run-a64-qualification/simaudio-tap.sock"
    if [[ -S "$tap" ]]; then
      timeout 65 x86sim --phone qualification privacy grant microphone "$bundle" >> "$work/provision.log" 2>&1
      kira_options+=(--microphone synthetic-pcm --microphone-socket "$tap")
    fi
    app_sha=$(jq -er '.simulator_app_sha256' "$evidence/provenance.json")
    kira_options+=(--app-sha256 "$app_sha")
    if [[ "$build_source" == ubuntu-option-a && -f "$handoff/kira-cipher-probe" ]]; then
      native_origin=http://127.0.0.1:8767
      /usr/bin/python3 -B "$suites/mock-provider-server.py" --native-fixture --enable-realtime-echo \
        --bind 127.0.0.1 --port 8767 > "$work/native-origin.log" 2>&1 &
      children+=("$!")
      wait_fixture "$native_origin" "${children[-1]}"
      kira_options+=(--native-fixture-control "$native_origin")

      # Spawn a standalone diagnostic in the same booted guest. UITA owns app lifecycle and UI.
      cipher="$work/sqlite3mc-cipher.json"
      if timeout 135 x86sim --phone qualification spawn --timeout 60 "$handoff/kira-cipher-probe" \
          "/Volumes/SystemRoot$(realpath -e "$work")/kira-cipher.db" > "$work/cipher.stdout" 2> "$work/cipher.stderr" &&
          python3 -B "$suites/kirabot-cipher-receipt.py" "$work/cipher.stdout" "$cipher" "$app_sha" \
            "$handoff/kira-cipher-probe" "$handoff/sqlite3mc-link.json"; then
        cp "$cipher" "$evidence/kirabot-sqlite3mc-cipher.json"
      else
        echo "::error::The KiraBot SQLite3MC guest diagnostic did not produce a verified receipt"
      fi
      # A failed probe leaves this path absent and is reported as a verification error.
      kira_options+=(--cipher-receipt "$cipher")
    elif [[ -f "$handoff/sqlite3mc-cipher.json" && "$build_source" == macos-reference ]]; then
      kira_options+=(--cipher-receipt "$handoff/sqlite3mc-cipher.json")
    fi
    if [[ -f "$handoff/sqlite3mc-link.json" ]]; then
      kira_options+=(--link-receipt "$handoff/sqlite3mc-link.json")
    fi
    python3 "$suites/kirabot-uita-suite.py" "${kira_options[@]}" "${single[@]}" --output "$evidence/kirabot.json" \
      --bundle-id "$bundle" --base-url "$origin/v1" --fixture-control "$origin" "${strict_gates[@]}" \
      > "$work/suite.log" 2>&1 || status=$?
    ;;
  veyra)
    bind=$(fixture_ip)
    origin="http://$bind:8765"
    export VEYRA_FIXTURE_TOKEN
    VEYRA_FIXTURE_TOKEN=$(python3 -c 'from secrets import token_hex; print(token_hex(32))')
    echo "::add-mask::$VEYRA_FIXTURE_TOKEN"
    origin_options=(--feed-only)
    if [[ -f "$inputs/media-recipe.json" ]] && jq -e '
      has("download") or any(to_entries[]; .key != "private_feed_rejection" and .key != "video"
        and (.value | has("fixture")))
    ' "$inputs/media-recipe.json" >/dev/null; then
      origin_options=()
    fi
    python3 "$suites/media-fixture-server.py" --bind "$bind" --port 8765 \
      --root "$work/media" "${origin_options[@]}" > "$work/origin.log" 2>&1 &
    children+=("$!")
    wait_fixture "$origin" "${children[-1]}"
    options=()
    if [[ -f "$inputs/media-recipe.json" ]]; then
      sed "s|{fixture_origin}|$origin|g" "$inputs/media-recipe.json" > "$work/media-recipe.json"
      options+=(--media-recipe "$work/media-recipe.json")
    fi
    collector="$root/fixtures/veyra-native-state.sh"
    if [[ -x "$collector" ]]; then
      veyra_exe=$(python3 -c 'import plistlib, sys; print(plistlib.load(open(sys.argv[1], "rb")).get("CFBundleExecutable", ""))' "$handoff/$product/Info.plist" 2>/dev/null || true)
      if [[ -n "$veyra_exe" ]]; then
        x86sim translator qualification set --program "$veyra_exe" GBT=1 >/dev/null 2>&1 || true
      fi
      # The collector writes sanitized, read-only diagnostics even without an active media recipe.
      "$collector" qualification "$bundle" "$work/native-state.json" > "$work/collector.log" 2>&1 &
      children+=("$!")
      options+=(--native-state "$work/native-state.json")
    fi
    python3 "$suites/veyra-uita-suite.py" "${single[@]}" --app "$handoff/$product" \
      --receipt "$handoff/build-receipt.json" --output "$work/veyra" \
      --build-source "$build_source" --device qualification --origin "$origin" \
      "${strict_gates[@]}" "${options[@]}" > "$work/suite.log" 2>&1 || status=$?
    if [[ -s "$work/veyra/results.json" ]]; then
      jq '.cases |= map_values({status, type, http_status, error_code, backend_operation, backend_stage, backend_reason, suite_frames, observed, reason, evidence} | with_entries(select(.value != null)))' \
        "$work/veyra/results.json" > "$evidence/veyra.json"
    fi
    if [[ -s "$work/native-state.json" ]]; then
      jq '{
        schema, sample_seq, pid, lifecycle, linux_state, linux_wchan, linux_task_states, deadlock_probe, room, audio, journal, now_playing, playback_telemetry
      } | with_entries(select(.value != null))' "$work/native-state.json" > "$evidence/veyra-native-state.json"
    fi
    for checkpoint in capture background foreground feed-rejected; do
      sample="$work/veyra/journal-$checkpoint.json"
      if [[ -s "$sample" ]]; then
        cp "$sample" "$evidence/veyra-journal-$checkpoint.json"
      fi
    done
    ;;
  parlor)
    python3 - "$work" "${devices[@]}" <<'PY'
import json
from pathlib import Path
import sys

work = Path(sys.argv[1])
(work / "devices.json").write_text(json.dumps({
    name: {"connection": f"{name}/connection.json", "token_file": f"{name}/token"}
    for name in sys.argv[2:]
}))
PY
    timeout 90m python3 "$suites/parlor-uita-suite.py" --devices "$work/devices.json" --topology same-runner --verify-qr \
      --source "$RUNNER_TEMP/uita-source" --client-dir "$client" --output "$work/parlor" "${strict_gates[@]}" \
      > "$work/suite.log" 2>&1 || status=$?
    if [[ -s "$work/parlor/report.json" ]]; then
      cp "$work/parlor/report.json" "$evidence/parlor.json"
    fi
    ;;
  nativecmpkit)
    options=(--device "$showcase_device")
    if [[ "$showcase_device" == iphone-simulator ]]; then
      # Seed a fresh guest's Photos library using the installed simulator service.
      # Import photo2 first and photo (#efad42) second so photo remains the newest tile
      # for photos-single-fixture while photos-picker exercises 2-image multi-select.
      # All picker interaction and preview verification take place through UITA.
      photo="$work/nativecmpkit-fixture.png"
      photo2="$work/nativecmpkit-fixture-2.png"
      python3 - "$photo" "$photo2" <<'PYTHON'
from PIL import Image
import sys

image = Image.new("RGB", (96, 64), "#063c52")
image.paste("#efad42", (12, 12, 84, 52))
image.save(sys.argv[1])

image2 = Image.new("RGB", (96, 64), "#1d4ed8")
image2.paste("#22c55e", (12, 12, 84, 52))
image2.save(sys.argv[2])
PYTHON
      if timeout 145 x86sim --phone qualification addmedia "$photo2" > "$work/addmedia2.log" 2>&1 \
        && grep -Fxq 'x86sim addmedia: added 1' "$work/addmedia2.log"; then
        options+=(--photo-fixture-2-sha256 "$(sha256sum "$photo2" | cut -d ' ' -f 1)")
      fi
      sleep 1
      if timeout 145 x86sim --phone qualification addmedia "$photo" > "$work/addmedia.log" 2>&1 \
        && grep -Fxq 'x86sim addmedia: added 1' "$work/addmedia.log"; then
        options+=(--photo-fixture-sha256 "$(sha256sum "$photo" | cut -d ' ' -f 1)")
      fi
      if timeout 90 x86sim --phone qualification addcontact Jane \
        --family Qualification --phone "+1-555-0100" \
        --email "jane.qualification@example.test" > "$work/addcontact.log" 2>&1 \
        && grep -Eq '^x86sim addcontact: added .+' "$work/addcontact.log"; then
        :
      fi
    fi
    if [[ -f "$inputs/showcase-profile.json" ]]; then
      options+=(--profile "$inputs/showcase-profile.json")
    fi
    python3 "$suites/nativecmpkit-uita-suite.py" "${single[@]}" --mode all \
      --source "$RUNNER_TEMP/uita-source" --client-dir "$client" --output "$work/nativecmpkit" \
      "${strict_gates[@]}" "${options[@]}" > "$work/suite.log" 2>&1 || status=$?
    if [[ -s "$work/nativecmpkit/showcase-profile.json" ]]; then
      cp "$work/nativecmpkit/showcase-profile.json" "$evidence/showcase-profile.json"
    fi
    if [[ -s "$work/nativecmpkit/report.json" ]]; then
      cp "$work/nativecmpkit/report.json" "$evidence/nativecmpkit.json"
    fi
    ;;
esac

if [[ ! -s "$evidence/$app.json" ]]; then
  jq -n --arg app "$app" --argjson exit_code "$status" \
    '{app:$app,status:"failed",reason:"Suite produced no report",exit_code:$exit_code}' > "$evidence/$app.json"
  exit 1
fi
exit "$status"
