#!/usr/bin/env bash
set -euo pipefail

log=$1
cpus=$(nproc)
deadline=$((SECONDS + 420))
# Leave headroom for the template copy before x86Sim applies its 2x admission limit.
while read -r load _ < /proc/loadavg; do
  printf '%s load_1m=%s cpus=%s\n' "$(date -u +%FT%TZ)" "$load" "$cpus" | tee -a "$log"
  can_start=$(awk -v sample="$load" -v cpus="$cpus" 'BEGIN {print (sample <= 1.75 * cpus ? "yes" : "no")}')
  if [[ "$can_start" == yes ]]; then
    exit 0
  fi
  if (( SECONDS >= deadline )); then
    break
  fi
  sleep 10
done
echo 'Runner load did not settle before the pool admission deadline.' >&2
exit 1
