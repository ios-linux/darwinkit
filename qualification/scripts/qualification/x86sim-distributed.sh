#!/usr/bin/env bash
set -euo pipefail

evidence=$1
count=$2
fixture_state=$3
if [[ ! "$count" =~ ^[1-9][0-9]*$ ]] || (( count < 2 )); then
  printf 'The number of hosted runners must be at least two.\n' >&2
  exit 2
fi
work=$(mktemp -d "$RUNNER_TEMP/x86sim-distributed.XXXXXX")
trap 'rm -rf "$work"' EXIT

{
  # Allow for different cold-start times and Actions artifact publication delays.
  deadline=$((SECONDS + 840))
  ready_files=()
  for ((slot = 1; slot <= count; slot++)); do
    mkdir "$work/$slot"
    while (( SECONDS < deadline )); do
      if timeout 12 gh run download "$GITHUB_RUN_ID" --repo "$GITHUB_REPOSITORY" \
        --name "x86sim-fanout-ready-$slot" --dir "$work/$slot" >"$work/download.log" 2>&1; then
        break
      fi
      sleep 5
    done
    if [[ ! -s "$work/$slot/fanout-ready.json" ]]; then
      cat "$work/download.log"
      printf 'Runner %s did not publish fixture readiness.\n' "$slot"
      exit 1
    fi
    ready_files+=("$work/$slot/fanout-ready.json")
  done

  jq -s -e --argjson count "$count" --arg state "$fixture_state" '
    if map(.slot) == [range(1; $count + 1)] and (map(.runner_hash) | unique | length) == $count
       and (map(.source_hash) | unique | length) == 1
       and all(.[]; .fixture_state == $state)
    then .
    else error("Expected distinct assigned runners and matching fixtures in the required state")
    end
  ' "${ready_files[@]}" | tee "$evidence/distributed-readiness.json"

  date -u '+all_runners_ready_observed=%Y-%m-%dT%H:%M:%SZ'
  if [[ "$fixture_state" == native-ready ]]; then
    latest_ready=$(jq -er 'map(.guest_ready_at) | max' "$evidence/distributed-readiness.json")
    ready_unix=$(date -u -d "$latest_ready" +%s)
    release_delay=${FANOUT_RELEASE_DELAY_SECONDS:-100}
    [[ "$release_delay" == 100 || "$release_delay" == 180 ]]
    start_unix=$((ready_unix + release_delay))
    printf 'start_unix=%s\n' "$start_unix" >> "$GITHUB_OUTPUT"
    printf 'synchronized_tap_earliest_utc=%s\n' "$(date -u -d "@$start_unix" +%FT%TZ)"
  fi
} 2>&1 | tee "$evidence/distributed-execution.log"
