#!/usr/bin/env bash
# The standard Ubuntu runner has no usable NVIDIA encoder. The x86Sim v0.11
# recorder otherwise chooses NVENC merely when FFmpeg advertises its name.
set -euo pipefail
binary="${QUALIFICATION_FFMPEG_BIN:?}"
if [[ "$*" == '-hide_banner -encoders' ]]; then
  "$binary" "$@" | awk '$2 != "h264_nvenc" && $2 != "hevc_nvenc"'
  exit
fi
if [[ " $* " == *' -f rawvideo '* && " $* " == *' -c:v libx264 '* ]]; then
  # Keep compression work bounded while the guest is using CPU Vulkan.
  args=("$@")
  output=${args[-1]}
  unset 'args[-1]'
  exec "$binary" "${args[@]}" -preset ultrafast -threads 2 "$output"
fi
exec "$binary" "$@"
