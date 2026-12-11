#!/usr/bin/env bash
set -euo pipefail

mode=$1
device=$2
slot=$3
evidence="$RUNNER_TEMP/runtime-evidence/overlay"
bundle=org.ioslinuxqualification.reference
overlay_address=10.204.0.1
attempt="$GITHUB_RUN_ATTEMPT"
mkdir -p "$evidence"
documents=$(timeout 25 x86sim --phone "$device" get_app_container "$bundle" data)/Documents
source_hash=$(sha256sum fixtures/x86sim-uikit/PeerNetwork.m | cut -d ' ' -f 1)
room=$(printf 'qualification-overlay-%s-%s' "$GITHUB_RUN_ID" "$attempt" | sha256sum | cut -c 1-32)
room_mode=${OVERLAY_ROOM:-false}
host_rounds=4
if [[ "$room_mode" == true ]]; then
  host_rounds=15
  source_hash=$(git ls-files -z fixtures/x86sim-uikit | xargs -0 sha256sum | sha256sum | cut -d ' ' -f 1)
fi

launch_role() {
  local guest=$1 role=$2 rounds=$3
  shift 3
  timeout 60 x86sim --phone "$guest" launch --terminate-running-process \
    --env "QUALIFICATION_PEER_ROLE=$role" --env "QUALIFICATION_PEER_TOKEN=$room" \
    --env QUALIFICATION_PEER_PRIVATE_OVERLAY=1 --env "QUALIFICATION_PEER_ROUNDS=$rounds" "$@" "$bundle"
}

collect_result() {
  if [[ -s "$documents/peer-result.txt" ]]; then
    cp "$documents/peer-result.txt" "$evidence/app-result.txt"
  fi
  sudo wg show ui-wg latest-handshakes | awk '{print $2}' > "$evidence/latest-handshake.txt" || true
  sudo wg show ui-wg transfer | awk '{print "received_bytes=" $2 "\nsent_bytes=" $3}' > "$evidence/transfer.txt" || true
  if [[ "$room_mode" != true ]]; then
    timeout 20 x86sim --phone "$device" screenshot "$evidence/device.png" > "$evidence/screenshot.log" 2>&1 || true
  fi
}

wait_result() {
  local expected=$1 path=${2:-$documents/peer-result.txt}
  for ((attempts=0; attempts<175; attempts++)); do
    [[ ! -s "$path" ]] || break
    sleep 1
  done
  cat "$path"
  grep -Fxq "$expected" "$path"
}

verify_runner_pair() {
  gh api "repos/$GITHUB_REPOSITORY/actions/runs/$GITHUB_RUN_ID/attempts/$attempt/jobs" |
    jq -e '[.jobs[] | select(.name == "runtime (runner 1)" or .name == "runtime (runner 2)") | .runner_id] |
      length == 2 and all(.[]; . > 0) and (unique | length == 2)' > "$evidence/distinct-standard-runners.json"
}

room_client() (
  local guest=$1 first_round=$2 port=$3 start_at=$4 client_data client_evidence
  client_evidence="$evidence/$guest"
  mkdir -p "$client_evidence"
  client_data=$(timeout 25 x86sim --phone "$guest" get_app_container "$bundle" data)/Documents
  rm -f "$client_data/peer-result.txt" "$client_data/peer-timings.json"
  trap 'if [[ -s "$client_data/peer-result.txt" ]]; then
    cp "$client_data/peer-result.txt" "$client_evidence/app-result.txt"
  fi' EXIT
  launch_role "$guest" join 3 --env QUALIFICATION_PEER_CONCURRENT=1 \
    --env "QUALIFICATION_PEER_PORT=$port" --env "QUALIFICATION_PEER_START_AT=$start_at" \
    --env "QUALIFICATION_PEER_FIRST_ROUND=$first_round"
  wait_result 'join passed rounds=3' "$client_data/peer-result.txt"
  cp "$client_data/peer-timings.json" "$client_evidence/exchanges.json"
  jq -e --argjson first "$first_round" '
    [.samples[].round] == [range($first; $first + 3)] and
    all(.samples[]; .started_unix_seconds <= .finished_unix_seconds and .connect_and_exchange_ms >= 0)
  ' "$client_evidence/exchanges.json"
  timeout 25 x86sim --phone "$guest" screenshot "$client_evidence/device.png"
  test -s "$client_evidence/device.png"
)

room_clients() {
  local port=$1 start_at=$2 first_round=$3 guest child result=0
  shift 3
  local clients=()
  for guest in "$@"; do
    room_client "$guest" "$first_round" "$port" "$start_at" > "$evidence/$guest-client.log" 2>&1 &
    clients+=("$!")
    first_round=$((first_round + 3))
  done
  for child in "${clients[@]}"; do
    wait "$child" || result=1
  done
  return "$result"
}

case "$mode" in
  advertise)
    [[ "$slot" == 1 ]]
    rm -f "$documents/peer-ready.txt" "$documents/peer-result.txt"
    host_flags=()
    if [[ "$room_mode" == true ]]; then host_flags=(--env QUALIFICATION_PEER_CONCURRENT=1); fi
    launch_role "$device" host "$host_rounds" "${host_flags[@]}"
    for ((attempts=0; attempts<50; attempts++)); do
      [[ ! -s "$documents/peer-ready.txt" && ! -s "$documents/peer-result.txt" ]] || break
      sleep 1
    done
    if [[ ! -s "$documents/peer-ready.txt" ]]; then
      collect_result
      exit 1
    fi
    port=$(<"$documents/peer-ready.txt")
    [[ "$port" =~ ^[0-9]{1,5}$ ]]
    (( port > 0 && port <= 65535 ))
    ss -H -lnt "sport = :$port" | tee "$evidence/private-listener.txt" |
      awk -v expected="$overlay_address:$port" 'NF { seen++; if ($4 == expected) matched++ } END { exit !(seen == 1 && matched == 1) }'
    jq -n --arg address "$overlay_address" --argjson port "$port" --arg sha "$source_hash" \
      '{address:$address, port:$port, source_sha256:$sha}' > "$evidence/ready.json"
    if [[ "$room_mode" == true ]]; then
      start_at=$(( $(date +%s) + 65 ))
      jq --argjson start_at "$start_at" '. + {start_at:$start_at, guests:6, clients:5, exchanges:15}' \
        "$evidence/ready.json" > "$evidence/room-ready.json"
      mv "$evidence/room-ready.json" "$evidence/ready.json"
    fi
    ;;
  assert-host)
    [[ "$slot" == 1 ]]
    trap collect_result EXIT
    if [[ "$room_mode" == true ]]; then
      verify_runner_pair
      port=$(jq -er '.port' "$evidence/ready.json")
      start_at=$(jq -er '.start_at' "$evidence/ready.json")
      room_clients "$port" "$start_at" 1 qualification-peer qualification-third
      wait_result "host passed rounds=$host_rounds"
      cp "$documents/peer-host-order.json" "$evidence/host-order.json"
      jq -e --argjson count "$host_rounds" 'sort == [range(1; $count + 1)]' "$evidence/host-order.json"
      timeout 25 x86sim --phone "$device" screenshot "$evidence/host-device.png"
      test -s "$evidence/host-device.png"
    else
      wait_result 'host passed rounds=4'
    fi
    ;;
  join)
    [[ "$slot" == 2 ]]
    trap collect_result EXIT
    connection="$RUNNER_TEMP/overlay-address"
    for ((attempts=0; attempts<35; attempts++)); do
      if gh run download "$GITHUB_RUN_ID" -R "$GITHUB_REPOSITORY" \
          -n "x86sim-overlay-listener-$attempt" -D "$connection" 2>/dev/null; then
        break
      fi
      sleep 3
    done
    port=$(jq -er --arg address "$overlay_address" --arg sha "$source_hash" \
      'select(.address == $address and .source_sha256 == $sha) | .port |
       select(type == "number" and (. == floor) and . > 0 and . <= 65535)' "$connection/ready.json")
    verify_runner_pair
    if [[ "$room_mode" == true ]]; then
      start_at=$(jq -er '
        select(.guests == 6 and .clients == 5 and .exchanges == 15) | .start_at |
        select(type == "number" and . == floor)
      ' "$connection/ready.json")
      room_clients "$port" "$start_at" 7 "$device" qualification-peer qualification-third
      exit 0
    fi
    rm -f "$documents/peer-result.txt" "$documents/peer-timings.json"
    launch_role "$device" join 4 --env "QUALIFICATION_PEER_PORT=$port"
    wait_result 'join passed rounds=4'
    cp "$documents/peer-timings.json" "$evidence/client-timings.json"
    jq -e '[.samples[].round] == [1,2,3,4] and
      all(.samples[]; .connect_and_exchange_ms >= 0)' "$evidence/client-timings.json"
    ;;
  *) exit 2 ;;
esac
