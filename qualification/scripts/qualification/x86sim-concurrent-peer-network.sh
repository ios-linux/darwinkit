#!/usr/bin/env bash
set -euo pipefail

host=$1
first=$2
second=$3
evidence=$4
bundle=org.ioslinuxqualification.reference
token=$(openssl rand -hex 16)
mkdir -p "$evidence"

wait_for_file() {
  local file=$1 deadline=$((SECONDS + 75))
  while [[ ! -s "$file" ]] && (( SECONDS < deadline )); do
    sleep 1
  done
  test -s "$file"
}

host_documents=$(timeout 20 x86sim --phone "$host" get_app_container "$bundle" data)/Documents
rm -f "$host_documents"/peer-{ready,result}.txt "$host_documents/peer-host-order.json"
timeout 45 x86sim --phone "$host" launch --terminate-running-process \
  --env QUALIFICATION_PEER_ROLE=host --env QUALIFICATION_PEER_CONCURRENT=1 \
  --env "QUALIFICATION_PEER_TOKEN=$token" --env QUALIFICATION_PEER_ROUNDS=8 "$bundle"
wait_for_file "$host_documents/peer-ready.txt"
port=$(<"$host_documents/peer-ready.txt")
[[ "$port" =~ ^[0-9]{1,5}$ ]]
(( port > 0 && port <= 65535 ))
start_at=$(( $(date +%s) + 20 ))

run_client() {
  local guest=$1 start_round=$2 docs
  docs=$(timeout 20 x86sim --phone "$guest" get_app_container "$bundle" data)/Documents
  rm -f "$docs/peer-result.txt" "$docs/peer-timings.json"
  timeout 45 x86sim --phone "$guest" launch --terminate-running-process \
    --env QUALIFICATION_PEER_ROLE=join --env QUALIFICATION_PEER_CONCURRENT=1 \
    --env "QUALIFICATION_PEER_TOKEN=$token" --env "QUALIFICATION_PEER_PORT=$port" \
    --env "QUALIFICATION_PEER_START_AT=$start_at" --env "QUALIFICATION_PEER_FIRST_ROUND=$start_round" \
    --env QUALIFICATION_PEER_ROUNDS=4 "$bundle"
  wait_for_file "$docs/peer-result.txt"
  cp "$docs/peer-result.txt" "$evidence/$guest-result.txt"
  grep -Fx 'join passed rounds=4' "$evidence/$guest-result.txt"
  cp "$docs/peer-timings.json" "$evidence/$guest-exchanges.json"
  jq -e --argjson first_round "$start_round" '
    [.samples[].round] == [range($first_round; $first_round + 4)] and
    all(.samples[]; .started_unix_seconds <= .finished_unix_seconds and .connect_and_exchange_ms >= 0)
  ' "$evidence/$guest-exchanges.json"
}

run_client "$first" 1 > "$evidence/$first-client.log" 2>&1 &
client_one=$!
run_client "$second" 5 > "$evidence/$second-client.log" 2>&1 &
client_two=$!
result=0
wait "$client_one" || result=1
wait "$client_two" || result=1
if [[ -s "$host_documents/peer-result.txt" ]]; then
  cp "$host_documents/peer-result.txt" "$evidence/host-result.txt"
fi
for guest in "$host" "$first" "$second"; do
  timeout 25 x86sim --phone "$guest" screenshot "$evidence/$guest.png" || result=1
done
test "$result" -eq 0
wait_for_file "$host_documents/peer-result.txt"
cp "$host_documents/peer-result.txt" "$evidence/host-result.txt"
grep -Fx 'host passed rounds=8' "$evidence/host-result.txt"
cp "$host_documents/peer-host-order.json" "$evidence/host-order.json"
jq -en --slurpfile host "$evidence/host-order.json" \
  --slurpfile first "$evidence/$first-exchanges.json" --slurpfile second "$evidence/$second-exchanges.json" '
    $host[0] as $order |
    ($order | map(. <= 4)) as $origins |
    ([$first[0].samples[-1].finished_unix_seconds, $second[0].samples[-1].finished_unix_seconds] | min) as $end |
    ([$first[0].samples[0].started_unix_seconds, $second[0].samples[0].started_unix_seconds] | max) as $start |
    ($end - $start) as $overlap |
    select(($order | sort) == [range(1; 9)]) |
    ([range(1; 8) | select($origins[.] != $origins[. - 1])] | length) as $switches |
    select($overlap > 0 and $switches >= 2) |
    {transport:"TCP over runner loopback", accepted_round_order:$order,
      client_active_overlap_ms:($overlap * 1000), host_client_switches:$switches}
  ' | tee "$evidence/concurrent-room-verification.json"
