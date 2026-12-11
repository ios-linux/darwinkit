#!/usr/bin/env bash
set -euo pipefail

backend=$1
device=$2
bundle=$3
data_root=$4
evidence=$5
case "$backend" in
  macos)
    launch=(xcrun simctl launch "$device" "$bundle")
    screenshot=(xcrun simctl io "$device" screenshot)
    terminate=(xcrun simctl terminate "$device" "$bundle")
    ;;
  x86sim)
    launch=(timeout 75 x86sim --phone "$device" launch --oslog "$bundle")
    screenshot=(timeout 20 x86sim --phone "$device" screenshot)
    terminate=(timeout 55 x86sim --phone "$device" terminate "$bundle")
    ;;
  *) exit 2 ;;
esac

marker="$data_root/Documents/qualification-storage.json"
for phase in first second; do
  if [[ "$phase" == second ]]; then
    "${terminate[@]}"
  fi
  printf 'storage_launch_phase=%s\n' "$phase"
  launch_status=0
  SIMCTL_CHILD_QUALIFICATION_STORAGE_PHASE="$phase" "${launch[@]}" || launch_status=$?
  if (( launch_status != 0 )); then
    if [[ "$backend" == x86sim ]]; then
      timeout 15 x86sim --phone "$device" app-state "$bundle" > "$evidence/storage-launch-state.txt" 2>&1 || true
      timeout 15 x86sim --phone "$device" logs "$bundle" > "$evidence/storage-launch-app.log" 2>&1 || true
    fi
    "${screenshot[@]}" "$evidence/storage-launch-failure.png" || true
    exit "$launch_status"
  fi
  for ((attempt = 0; attempt < 80; attempt++)); do
    if [[ -s "$marker" ]] && jq -e --arg phase "$phase" '.phase == $phase' "$marker" >/dev/null; then
      break
    fi
    sleep 1
  done
  jq -e --arg phase "$phase" 'select(.phase == $phase)' "$marker" | tee "$evidence/storage-$phase.json"
  "${screenshot[@]}" "$evidence/storage-$phase.png" || true
done

core_data=${QUALIFICATION_CORE_DATA_SOURCE:-false}
jq -s --argjson core_data "$core_data" '
  .[0] as $first | .[1] as $second |
  {
    file_persistence: ($first.file_before_matches == false and $second.file_before_matches == true
      and all(.[]; .file_round_trip == true)),
    user_defaults_persistence: ([$first.defaults_before, $first.defaults_after,
      $second.defaults_before, $second.defaults_after] == [0, 1, 1, 2]),
    sqlite_persistence: (all(.[]; .sqlite.open == 0 and .sqlite.schema == 0 and .sqlite.insert == 0) and
      [$first.sqlite.rows_before, $first.sqlite.rows_after, $second.sqlite.rows_before, $second.sqlite.rows_after] == [0, 1, 1, 2]),
    keychain_persistence: ($first.keychain.read_before == -25300 and $first.keychain.insert == 0 and
      $second.keychain.read_before == 0 and $second.keychain.matched_before == true and
      all(.[]; .keychain.read_after == 0 and .keychain.matched_after == true)),
    cryptokit_sha256: all(.[]; .sha256 == "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
  } + (if $core_data then {
    core_data_persistence: ($first.process_id > 0 and $second.process_id > 0 and $first.process_id != $second.process_id and
      [$first.core_data.before, $first.core_data.after, $second.core_data.before, $second.core_data.after] ==
      [[], ["launch-1"], ["launch-1"], ["launch-1", "launch-2"]])
  } else {} end)
' "$evidence/storage-first.json" "$evidence/storage-second.json" | tee "$evidence/storage-verification.json"
jq -e --argjson core_data "$core_data" '
  if $core_data then del(.keychain_persistence) else . end | all(.[]; . == true)
' "$evidence/storage-verification.json" >/dev/null
if [[ -n "${SIMCTL_CHILD_QUALIFICATION_KEYCHAIN_GROUP:-}" ]]; then
  jq -es --arg group "$SIMCTL_CHILD_QUALIFICATION_KEYCHAIN_GROUP" \
    'all(.[]; .keychain.access_group == $group)' \
    "$evidence/storage-first.json" "$evidence/storage-second.json" >/dev/null
fi
