#!/usr/bin/env bash
set -euo pipefail

evidence=$1
build=${2:-24B8117}
printf 'runtime_build_requested=%s\n' "$build" | tee -a "$evidence/runtime-fetch.txt"
for attempt in 1 2 3; do
  attempt_log="$evidence/runtime-fetch-attempt-$attempt.txt"
  printf 'runtime_fetch_attempt=%s\n' "$attempt" | tee -a "$evidence/runtime-fetch.txt"
  if /usr/bin/time -p x86sim runtime fetch "$build" 2>&1 | tee -a "$attempt_log" "$evidence/runtime-fetch.txt"; then
    exit 0
  fi
  if ! grep -Eq 'curl: \((7|18|28|52|55|56|92)\)' "$attempt_log"; then
    exit 1
  fi
  if (( attempt < 3 )); then
    sleep "$((attempt * 5))"
  fi
done
exit 1
