#!/usr/bin/env bash
set -euo pipefail

device=$1
evidence=$2
runtime_dir="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
ring="$runtime_dir/x86sim-a64-$device-simfb.ring"
app="$X86SIM_CI_DIR/appimage/AppRun"
ctl() {
  if [[ "${X86SIM_RELEASE:-}" == v0.11.0 ]]; then
    x86sim ctl "$@"
  else
    env SHELL=/bin/bash "$app" shell -c \
      'exec "$X86SIM_APP/tools/launcher/target/release/x86sim-ctl" "$@"' x86sim-ring "$@"
  fi
}
stop_at=$((SECONDS + ${FRAME_OBSERVE_SECONDS:-240}))
captured=0
last_seq=
set +e
while (( SECONDS < stop_at )); do
  if [[ -s "$ring" ]]; then
    observed_at=$(date -u +%FT%TZ)
    printf '\n%s ring=%s\n' "$observed_at" "$ring"
    seq=
    if stats=$(ctl framecheck "$ring" stats); then
      jq -c '{seq, dark, bright, sat}' <<< "$stats"
      seq=$(jq -r '.seq // empty' <<< "$stats")
    fi
    if [[ -n "$seq" && "$seq" != "$last_seq" ]]; then
      name=guest-frame-last.png
      if (( captured < 8 )); then
        name=$(printf 'guest-frame-%02d.png' "$((captured + 1))")
      fi
      if ctl fb2png "$ring" "$evidence/frame-pending.png"; then
        mv -f "$evidence/frame-pending.png" "$evidence/$name"
        printf 'capture=%s observed_at=%s ring_sequence_before_capture=%s\n' "$name" "$observed_at" "$seq"
        last_seq=$seq
        captured=$((captured + 1))
      fi
    fi
    if ctl framecheck "$ring" home; then
      ctl fb2png "$ring" "$evidence/home-ring.png"
      export SIMFB_RING_LINUX="$ring"
      if ctl framecheck "$ring" wait home 15 > "$evidence/explicit-home.txt" 2>&1; then
        printf '%s\n' "$ring" > "$evidence/explicit-home-ready.txt"
        break
      fi
      timeout 12 x86sim --phone "$device" snapshot --json > "$evidence/early-accessibility.json" 2>&1
    fi
  else
    printf '%s ring absent\n' "$(date -u +%FT%TZ)"
  fi
  date -u +%FT%TZ
  ps -eo pid,ppid,stat,time,comm | awk '$5 ~ /launchd_sim|simhost|darlingserver|backboardd|SpringBoard/'
  for file in /sys/fs/cgroup/user.slice/user-"$(id -u)".slice/user@"$(id -u)".service/x86sim.slice/*/memory.events; do
    if [[ -r "$file" ]]; then
      printf '%s\n' "$file"
      cat "$file"
    fi
  done
  sleep 12
done | tee "$evidence/ring-observations.txt"
rm -f "$evidence/frame-pending.png"
test -s "$evidence/explicit-home-ready.txt"
