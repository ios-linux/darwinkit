#!/usr/bin/env bash
set -euo pipefail

backend=$1
device=$2
bundle=$3
evidence=$4

work=$(mktemp -d "$RUNNER_TEMP/qualification-udp.XXXXXX")
python3 -u - "$work/port" > "$evidence/udp-server.log" 2>&1 <<'PY' &
from pathlib import Path
import socket
import sys

with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as endpoint:
    endpoint.bind(("127.0.0.1", 0))
    endpoint.settimeout(95)
    Path(sys.argv[1]).write_text(str(endpoint.getsockname()[1]))
    for index, size in enumerate((16, 240, 1200)):
        payload, peer = endpoint.recvfrom(1201)
        if payload != bytes([40 + index]) * size:
            sys.exit(f"datagram mismatch index={index} bytes={len(payload)}")
        sent = endpoint.sendto(bytes([70 + index]) * size, peer)
        print(f"fixture_udp index={index} request_bytes={size} reply_bytes={sent}")
        if sent != size:
            sys.exit(f"short reply index={index}")
PY
server=$!
cleanup() {
  kill "$server" 2>/dev/null || true
  wait "$server" 2>/dev/null || true
  rm -rf "$work"
}
trap cleanup EXIT
for ((attempt = 0; attempt < 30; attempt++)); do
  [[ ! -s "$work/port" ]] || break
  kill -0 "$server"
  sleep 1
done
export SIMCTL_CHILD_QUALIFICATION_UDP_PORT
SIMCTL_CHILD_QUALIFICATION_UDP_PORT=$(< "$work/port")
[[ "$SIMCTL_CHILD_QUALIFICATION_UDP_PORT" =~ ^[0-9]+$ ]]

if [[ "$backend" == macos ]]; then
  xcrun simctl launch "$device" "$bundle" | tee "$evidence/udp-launch.txt"
  data=$(xcrun simctl get_app_container "$device" "$bundle" data)
else
  timeout 45 x86sim --phone "$device" launch --oslog "$bundle" | tee "$evidence/udp-launch.txt"
  data=$(timeout 20 x86sim --phone "$device" get_app_container "$bundle" data)
fi
for ((attempt = 0; attempt < 45; attempt++)); do
  [[ ! -s "$data/Documents/qualification-udp.json" ]] || break
  sleep 1
done
if [[ "$backend" == macos ]]; then
  xcrun simctl io "$device" screenshot "$evidence/udp-screen.png" || true
else
  timeout 20 x86sim --phone "$device" screenshot "$evidence/udp-screen.png" || true
fi
cp "$data/Documents/qualification-udp.json" "$evidence/udp-client.json"
jq -e '.verified and ([.exchanges[].bytes] == [16,240,1200]) and all(.exchanges[]; .seconds > 0)' \
  "$evidence/udp-client.json"
wait "$server"
grep -Fx 'fixture_udp index=0 request_bytes=16 reply_bytes=16' "$evidence/udp-server.log"
grep -Fx 'fixture_udp index=1 request_bytes=240 reply_bytes=240' "$evidence/udp-server.log"
grep -Fx 'fixture_udp index=2 request_bytes=1200 reply_bytes=1200' "$evidence/udp-server.log"
