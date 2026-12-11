#!/usr/bin/env bash
set -euo pipefail

host=$1
join=$2
evidence=$3
bundle=$4
client_rounds=2
host_rounds=2
if [[ "${PEER_RECONNECT:-false}" == true ]]; then
  client_rounds=8
  host_rounds=16
fi

{
  echo 'transport=IPv4 TCP loopback; endpoint supplied by the host app'
  start=$SECONDS
  token=$(openssl rand -hex 16)
  host_documents=$(x86sim --phone "$host" get_app_container "$bundle" data)/Documents
  join_documents=$(x86sim --phone "$join" get_app_container "$bundle" data)/Documents
  host_ready="$host_documents/peer-ready.txt"
  host_result="$host_documents/peer-result.txt"
  join_result="$join_documents/peer-result.txt"
  join_timings="$join_documents/peer-timings.json"
  [[ "$host_documents" != "$join_documents" ]]
  rm -f "$host_ready" "$host_result" "$join_result" "$join_timings"
  timeout 45 x86sim --phone "$host" launch --terminate-running-process \
    --env QUALIFICATION_PEER_ROLE=host --env "QUALIFICATION_PEER_TOKEN=$token" \
    --env "QUALIFICATION_PEER_ROUNDS=$host_rounds" "$bundle"
  for ((attempt = 0; attempt < 45; attempt++)); do
    [[ ! -s "$host_ready" && ! -s "$host_result" ]] || break
    sleep 1
  done
  if [[ ! -s "$host_ready" ]]; then
    if [[ -s "$host_result" ]]; then cat "$host_result"; fi
    echo 'Host app did not publish a listening port.'
    exit 1
  fi
  port=$(<"$host_ready")
  [[ "$port" =~ ^[0-9]{1,5}$ ]]
  date -u '+host_ready=%Y-%m-%dT%H:%M:%SZ'
  run_client() {
    local first_round=$1
    local timing_file=$2
    rm -f "$join_result" "$join_timings"
    timeout 45 x86sim --phone "$join" launch --terminate-running-process \
      --env QUALIFICATION_PEER_ROLE=join --env "QUALIFICATION_PEER_TOKEN=$token" \
      --env "QUALIFICATION_PEER_PORT=$port" --env "QUALIFICATION_PEER_FIRST_ROUND=$first_round" \
      --env "QUALIFICATION_PEER_ROUNDS=$client_rounds" "$bundle"
    for ((attempt = 0; attempt < 55; attempt++)); do
      [[ ! -s "$join_result" ]] || break
      sleep 1
    done
    cat "$join_result"
    grep -Fxq "join passed rounds=$client_rounds" "$join_result"
    cp "$join_timings" "$timing_file"
    jq -e --argjson start "$first_round" --argjson count "$client_rounds" '
      (.pid > 0) and
      ([.samples[].round] == [range($start; $start + $count)]) and
      all(.samples[].connect_and_exchange_ms; type == "number" and . >= 0)
    ' "$timing_file" >/dev/null
  }
  run_client 1 "$evidence/peer-network-client-first.json"
  if [[ "${PEER_RECONNECT:-false}" == true ]]; then
    date -u '+client_restart=%Y-%m-%dT%H:%M:%SZ'
    run_client "$((client_rounds + 1))" "$evidence/peer-network-client-restarted.json"
    jq -es '.[0].pid != .[1].pid' "$evidence"/peer-network-client-*.json >/dev/null
  fi
  for ((attempt = 0; attempt < 5; attempt++)); do
    [[ ! -s "$host_result" ]] || break
    sleep 1
  done
  if [[ -s "$host_result" ]]; then cat "$host_result"; fi
  printf 'launch_and_exchange_wall_seconds=%s\n' "$((SECONDS - start))"
  date -u '+finished=%Y-%m-%dT%H:%M:%SZ'
  grep -Fxq "host passed rounds=$host_rounds" "$host_result"
} 2>&1 | tee "$evidence/peer-network.log"
