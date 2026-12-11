#!/usr/bin/env bash
set -euo pipefail
umask 077

work="$RUNNER_TEMP/macos-overlay-peer"
config="$work/qualpeer.conf"
upstream="$GITHUB_WORKSPACE/.deps/ui-test-actions"

cleanup() {
  if [[ -s "$config" ]]; then
    sudo -n env "PATH=$PATH" "$(command -v wg-quick)" down "$config" >/dev/null 2>&1 || true
    rm -f "$config"
  fi
  if [[ -s "$work/relay.pid" ]]; then
    kill "$(cat "$work/relay.pid")" 2>/dev/null || true
  fi
  rm -rf "$work"
}

receive() {
  local deadline=$((SECONDS + 1200))
  while ! gh run download "$GITHUB_RUN_ID" -R "$GITHUB_REPOSITORY" \
    --name "$1-$GITHUB_RUN_ATTEMPT" --dir "$2" 2>/dev/null; do
    if (( SECONDS >= deadline )); then
      printf 'Timed out waiting for the %s rendezvous artifact.\n' "$1" >&2
      return 1
    fi
    sleep 6
  done
}

case "$1" in
  prepare)
    mkdir -p "$work/identity" "$work/relay"
    HOMEBREW_NO_AUTO_UPDATE=1 brew install wireguard-tools
    brew list --versions wireguard-tools wireguard-go
    python3 -m venv "$work/venv"
    "$work/venv/bin/python" -m pip --disable-pip-version-check install websockets==15.0.1
    wg genkey > "$work/identity.key"
    wg pubkey < "$work/identity.key" > "$work/identity/public-key"
    openssl rand -hex 32 | tr -d '\n' | shasum -a 256 | cut -d ' ' -f 1 > "$work/identity/token-digest"
    ;;
  cleanup)
    cleanup
    ;;
  join)
    device=$2
    bundle=$3
    evidence=$4
    trap cleanup EXIT
    source_hash=$(shasum -a 256 fixtures/x86sim-uikit/PeerNetwork.m | cut -d ' ' -f 1)
    receive wg-identity-host "$work/remote"
    receive wg-relay "$work/relay"
    peer_key=$(cat "$work/remote/public-key")
    [[ "$peer_key" =~ ^[A-Za-z0-9+/]{43}=$ ]]
    {
      printf '[Interface]\nPrivateKey = %s\n' "$(< "$work/identity.key")"
      printf 'Address = 10.204.0.2/30\nListenPort = 51872\n'
      printf '[Peer]\nPublicKey = %s\n' "$peer_key"
      printf 'AllowedIPs = 10.204.0.1/32\nEndpoint = 127.0.0.1:51873\nPersistentKeepalive = 3\n'
    } > "$config"
    rm -f "$work/identity.key"
    sudo -n env "PATH=$PATH" "$(command -v wg-quick)" up "$config" > "$work/link.log" 2>&1 ||
      { echo 'The macOS WireGuard interface failed to start.' >&2; exit 1; }
    "$work/venv/bin/python" "$upstream/verification/transports/wireguard-relay.py" \
      peer "$work/relay" > "$work/relay.log" 2>&1 &
    printf '%s\n' "$!" > "$work/relay.pid"
    receive x86sim-overlay-listener "$work/endpoint"
    port=$(jq -er --arg source "$source_hash" '
      select(.address == "10.204.0.1" and .source_sha256 == $source) | .port |
      select(type == "number" and (. == floor) and . > 0 and . <= 65535)
    ' "$work/endpoint/ready.json")
    cp "$work/endpoint/ready.json" "$evidence/linux-listener.json"
    gh api "repos/$GITHUB_REPOSITORY/actions/runs/$GITHUB_RUN_ID/attempts/$GITHUB_RUN_ATTEMPT/jobs" |
      jq -e '[.jobs[] | select(.name == "runtime" or .name == "macos-overlay-peer") | .runner_id] |
        length == 2 and all(.[]; . > 0) and (unique | length == 2)' > "$evidence/distinct-runners.json"
    ping -n -c 2 -W 8000 10.204.0.1 > "$evidence/tunnel-ping.txt"
    room=$(printf 'qualification-overlay-%s-%s' "$GITHUB_RUN_ID" "$GITHUB_RUN_ATTEMPT" | shasum -a 256 | cut -c 1-32)
    documents=$(xcrun simctl get_app_container "$device" "$bundle" data)/Documents
    SIMCTL_CHILD_QUALIFICATION_PEER_ROLE=join SIMCTL_CHILD_QUALIFICATION_PEER_ROUNDS=4 \
      SIMCTL_CHILD_QUALIFICATION_PEER_PRIVATE_OVERLAY=1 SIMCTL_CHILD_QUALIFICATION_PEER_PORT="$port" \
      SIMCTL_CHILD_QUALIFICATION_PEER_TOKEN="$room" xcrun simctl launch "$device" "$bundle" |
      tee "$evidence/peer-launch.txt"
    for ((attempt=0; attempt<35; attempt++)); do
      [[ ! -s "$documents/peer-result.txt" ]] || break
      sleep 1
    done
    xcrun simctl io "$device" screenshot "$evidence/peer.png" >/dev/null 2>&1 || true
    cp "$documents/peer-result.txt" "$evidence/app-result.txt"
    grep -Fx 'join passed rounds=4' "$evidence/app-result.txt"
    cp "$documents/peer-timings.json" "$evidence/client-timings.json"
    jq -e '[.samples[].round] == [1,2,3,4] and
      all(.samples[]; .connect_and_exchange_ms >= 0)' "$evidence/client-timings.json"
    ;;
  *) exit 2 ;;
esac
