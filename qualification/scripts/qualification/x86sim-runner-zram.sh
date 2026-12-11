#!/usr/bin/env bash
set -euo pipefail

mode=$1
evidence=$2
state="$RUNNER_TEMP/qualification-zram-id"
mkdir -p "$evidence"

record_swap() {
  date -u +%FT%TZ
  cat /proc/swaps
  zramctl --output NAME,ALGORITHM,DISKSIZE,DATA,COMPR,TOTAL,STREAMS
  if [[ -n "${zram_sysfs:-}" && -r "$zram_sysfs/mm_stat" ]]; then
    printf 'zram_mm_stat: '
    cat "$zram_sysfs/mm_stat"
  fi
}

if [[ "$mode" == prepare ]]; then
  record_swap > "$evidence/zram-before.txt"
  test ! -e "$state"
  sudo -n modprobe zram
  sudo -n cat /sys/class/zram-control/hot_add > "$state"
elif [[ "$mode" != cleanup ]]; then
  exit 2
elif [[ ! -s "$state" ]]; then
  exit 0
fi

id=$(cat "$state")
[[ "$id" =~ ^[0-9]+$ ]]
device="/dev/zram$id"
zram_sysfs="/sys/block/zram$id"
if [[ "$mode" == prepare ]]; then
  sudo -n udevadm settle --timeout=12
  [[ -b "$device" ]]
  sudo -n zramctl --algorithm zstd --size 8G "$device"
  printf '%s\n' 3221225472 | sudo -n tee "$zram_sysfs/mem_limit"
  sudo -n mkswap "$device"
  sudo -n swapon --priority 100 "$device"
  record_swap > "$evidence/zram-prepared.txt"
  awk -v device="$device" '$1 == device && $5 == 100 { found = 1 } END { exit !found }' /proc/swaps
  echo 'X86SIM_DEVICE_SWAP=on' >> "$GITHUB_ENV"
else
  record_swap > "$evidence/zram-before-release.txt"
  if awk -v device="$device" '$1 == device { found = 1 } END { exit !found }' /proc/swaps; then
    timeout 90 sudo -n swapoff "$device"
  fi
  if [[ -e "$zram_sysfs" ]]; then
    sudo -n zramctl --reset "$device" > "$evidence/zram-reset.log" 2>&1 || test ! -e "$zram_sysfs"
  fi
  if [[ -e "$zram_sysfs" ]]; then
    printf '%s\n' "$id" | sudo -n tee /sys/class/zram-control/hot_remove \
      > "$evidence/zram-remove.log" 2>&1 || test ! -e "$zram_sysfs"
  fi
  test ! -e "$zram_sysfs"
  awk -v device="$device" '$1 == device { found = 1 } END { exit found }' /proc/swaps
  rm -f "$state"
  record_swap > "$evidence/zram-released.txt"
fi
