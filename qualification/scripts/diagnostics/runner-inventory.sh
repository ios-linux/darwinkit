#!/usr/bin/env bash
set -euo pipefail

printf 'runner_label=%s\nimage_os=%s\nimage_version=%s\ncommit=%s\nrun_id=%s\nattempt=%s\n' \
  "$RUNNER_LABEL" "${ImageOS:-unknown}" "${ImageVersion:-unknown}" \
  "$GITHUB_SHA" "$GITHUB_RUN_ID" "$GITHUB_RUN_ATTEMPT"
date -u '+recorded_at=%Y-%m-%dT%H:%M:%SZ'
printf 'kernel=%s\narchitecture=%s\n' "$(uname -sr)" "$(uname -m)"
df -k .

if [[ "$(uname -s)" == Linux ]]; then
  cat /etc/os-release
  lscpu
  free -b
  stat -f -c 'filesystem=%T' .
  swapon --show --bytes --output NAME,TYPE,SIZE,USED,PRIO
  for path in /sys/kernel/mm/ksm/run /sys/kernel/mm/ksm/pages_shared /sys/kernel/mm/ksm/pages_sharing \
    /sys/fs/cgroup/user.slice/memory.swap.max; do
    if [[ -r "$path" ]]; then
      printf '%s=%s\n' "$path" "$(cat "$path")"
    else
      printf '%s=unavailable\n' "$path"
    fi
  done
  if [[ -d /sys/module/zram ]]; then
    printf 'zram_module=loaded\n'
  elif command -v modinfo >/dev/null && modinfo -n zram; then
    printf 'zram_module=available\n'
  else
    printf 'zram_module=unavailable\n'
  fi
  for path in /proc/sys/user/max_user_namespaces /proc/sys/kernel/apparmor_restrict_unprivileged_userns; do
    if [[ -r "$path" ]]; then
      printf '%s=%s\n' "$path" "$(cat "$path")"
    fi
  done
  if command -v unshare >/dev/null; then
    if unshare -Ur true; then
      printf 'user_namespace=available\n'
    else
      printf 'user_namespace=failed\n'
    fi
  fi
  for path in /dev/fuse /dev/kvm /dev/dri; do
    if [[ -e "$path" ]]; then
      printf '%s=present\n' "$path"
    else
      printf '%s=absent\n' "$path"
    fi
  done
  if command -v vulkaninfo >/dev/null; then
    if ! vulkaninfo --summary; then
      printf 'vulkan_probe=failed\n'
    fi
  else
    printf 'vulkan_probe=tool_unavailable\n'
  fi
else
  sw_vers
  sysctl hw.model hw.ncpu hw.memsize hw.optional.arm64 vm.swapusage
  stat -f 'filesystem_type=%T' . || true
  xcodebuild -version
  xcrun simctl list runtimes
fi
