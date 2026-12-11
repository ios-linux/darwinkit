#!/usr/bin/env bash
set -euo pipefail

evidence=$1
stop_file=$2
cli=${X86SIM_OBSERVER_CLI:-$RUNNER_TEMP/x86sim-ci/bin/x86sim}
runtime_dir="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
deadline=$((SECONDS + 52 * 60))
declare -A last_sequence frames
shopt -s nullglob

while [[ ! -e "$stop_file" ]] && (( SECONDS < deadline )); do
  observed_at=$(date -u +%FT%TZ)
  read -r load_1m _ < /proc/loadavg
  printf '%s\t%s\n' "$observed_at" "$load_1m" >> "$evidence/host-load.tsv"
  for launcher in "$X86SIM_CACHE"/launcher-boot-device-a64-{ci-prep-*,qualification-ci-base,ci-1}.log; do
    device=${launcher##*/launcher-boot-device-a64-}
    device=${device%.log}
    dir="$evidence/$device"
    mkdir -p "$dir"
    printf '%s device=%s\n' "$observed_at" "$device" >> "$dir/observations.txt"
    run_dir="$X86SIM_DATA/var/run-a64-$device"
    prefix="$X86SIM_CACHE/a64prefix-$device"
    for log in "$launcher" "$run_dir"/{bootwatch.log,lsim.out,launchd.log,mtlvk-watch.log}; do
      if [[ -r "$log" ]] && tail -n 500 "$log" > "$dir/log-pending.txt"; then
        mv -f "$dir/log-pending.txt" "$dir/$(basename "$log")"
      fi
    done
    for log in "$prefix/private/var/tmp/"com.apple.CoreSimulator.SimDevice.*/launchd.log; do
      if tail -n 500 "$log" > "$dir/log-pending.txt"; then
        mv -f "$dir/log-pending.txt" "$dir/launchd-live.txt"
        break
      fi
    done
    rm -f "$dir/log-pending.txt"

    ring="$runtime_dir/x86sim-a64-$device-simfb.ring"
    if [[ ! -s "$ring" ]]; then
      ring="/dev/shm/x86sim-a64-$device-simfb.ring"
    fi
    if [[ ! -s "$ring" || ! -x "$cli" ]]; then
      printf 'frame ring or pinned CLI unavailable\n' >> "$dir/observations.txt"
      continue
    fi
    if ! stats=$(timeout 5 "$cli" ctl framecheck "$ring" stats 2>&1); then
      printf 'framecheck: %s\n' "$stats" >> "$dir/observations.txt"
      continue
    fi
    if ! summary=$(jq -ce '{seq, dark, bright, sat} | select(.seq != null)' <<< "$stats"); then
      printf 'framecheck returned no sequence\n' >> "$dir/observations.txt"
      continue
    fi
    printf '%s\n' "$summary" >> "$dir/observations.txt"
    sequence=$(jq -r '.seq' <<< "$summary")
    if [[ "$sequence" == "${last_sequence[$device]:-}" ]]; then
      continue
    fi
    count=${frames[$device]:-0}
    name=frame-last.png
    if (( count < 8 )); then
      printf -v name 'frame-%02d.png' "$((count + 1))"
    fi
    if timeout 5 "$cli" ctl fb2png "$ring" "$dir/frame-pending.png" >> "$dir/observations.txt" 2>&1; then
      mv -f "$dir/frame-pending.png" "$dir/$name"
      printf 'capture=%s observed_at=%s ring_sequence_before_capture=%s\n' \
        "$name" "$observed_at" "$sequence" >> "$dir/observations.txt"
      frames[$device]=$((count + 1))
      last_sequence[$device]=$sequence
    fi
    rm -f "$dir/frame-pending.png"
  done
  sleep 15
done
