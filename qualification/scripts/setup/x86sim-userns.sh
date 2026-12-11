#!/usr/bin/env bash
set -euo pipefail

restriction=/proc/sys/kernel/apparmor_restrict_unprivileged_userns
if [[ -r "$restriction" && "$(cat "$restriction")" == 1 ]]; then
  sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0
  echo 'X86SIM_RESTORE_USERNS=1' >> "$GITHUB_ENV"
fi
