#!/usr/bin/env bash
set -euo pipefail

host=$1
peer=$2
evidence=$3
bundle=$4

wait_for_file() {
  local file=$1 deadline=$((SECONDS + 45))
  while (( SECONDS < deadline )); do
    if [[ -s "$file" ]]; then
      return 0
    fi
    sleep 1
  done
  printf 'Timed out waiting for %s.\n' "$(basename "$file")"
  return 1
}

{
  name="qualification-$(openssl rand -hex 8)"
  host_documents=$(x86sim --phone "$host" get_app_container "$bundle" data)/Documents
  peer_documents=$(x86sim --phone "$peer" get_app_container "$bundle" data)/Documents
  [[ "$host_documents" != "$peer_documents" ]]
  rm -f "$host_documents/bonjour-ready.txt" "$host_documents/bonjour-result.txt" "$peer_documents/bonjour-result.txt"
  timeout 50 x86sim --phone "$host" launch --terminate-running-process \
    --env QUALIFICATION_BONJOUR_ROLE=host --env "QUALIFICATION_BONJOUR_NAME=$name" "$bundle"
  if ! wait_for_file "$host_documents/bonjour-ready.txt"; then
    if [[ -s "$host_documents/bonjour-result.txt" ]]; then cat "$host_documents/bonjour-result.txt"; fi
    exit 1
  fi
  port=$(sed -n 's/^published port=\([0-9]\+\)$/\1/p' "$host_documents/bonjour-ready.txt")
  [[ "$port" =~ ^[1-9][0-9]{0,4}$ ]]
  printf 'host_published_port=%s\n' "$port"

  timeout 50 x86sim --phone "$peer" launch --terminate-running-process \
    --env QUALIFICATION_BONJOUR_ROLE=join --env "QUALIFICATION_BONJOUR_NAME=$name" "$bundle"
  wait_for_file "$host_documents/bonjour-result.txt" || true
  wait_for_file "$peer_documents/bonjour-result.txt" || true
  for side in host peer; do
    if [[ "$side" == host ]]; then directory=$host_documents; else directory=$peer_documents; fi
    if [[ -s "$directory/bonjour-result.txt" ]]; then
      printf '%s %s\n' "$side" "$(<"$directory/bonjour-result.txt")"
    fi
  done
  grep -Fxq "resolved port=$port" "$host_documents/bonjour-result.txt"
  grep -Fxq "resolved port=$port" "$peer_documents/bonjour-result.txt"
} 2>&1 | tee "$evidence/peer-bonjour.log"
