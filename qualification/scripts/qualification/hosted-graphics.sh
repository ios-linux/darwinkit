#!/usr/bin/env bash
set -euo pipefail
host=$1
evidence=$2
fixture=$3
work=$(mktemp -d "$RUNNER_TEMP/graphics-probe.XXXXXX")
mkdir -p "$evidence"
device=''
cleanup() {
  if [[ "$host" == macos && -n "$device" ]]; then
    xcrun simctl shutdown "$device" || true
    xcrun simctl delete "$device" || true
  fi
  rm -rf "$work"
}
trap cleanup EXIT

if [[ "$host" == ubuntu ]]; then
  device="${DEVICE:?Missing simulator device}"
  [[ "$fixture" =~ ^[0-9]+$ ]]
  for ((i=0; i<55; i++)); do
    if gh run download "$fixture" --name synthetic-compose-simulator-fixture --dir "$work" 2>/dev/null; then
      break
    fi
    status=$(gh run view "$fixture" --json conclusion --jq .conclusion)
    if [[ -n "$status" ]]; then
      echo "The reference producer ended without a downloadable app: $status" >&2
      exit 1
    fi
    sleep 12
  done
  fixture="$work"
  ring="${SIMFB_RING_LINUX:-${XDG_RUNTIME_DIR:-/run/user/$(id -u)}/x86sim-a64-$device-simfb.ring}"
  test -s "$ring"
  export SIMFB_RING_LINUX="$ring"
  if ! command -v ffmpeg >/dev/null || ! command -v ffprobe >/dev/null; then
    sudo apt-get -o Acquire::Retries=3 update -qq
    sudo apt-get -o Acquire::Retries=3 install -y --no-install-recommends ffmpeg
  fi
else
  runtime=$(xcrun simctl list runtimes --json | jq -er '.runtimes[] |
    select(.isAvailable and .version=="27.2" and .buildversion=="24B8117") | .identifier')
  device=$(xcrun simctl create QualificationGraphics com.apple.CoreSimulator.SimDeviceType.iPhone-17-Pro "$runtime")
  xcrun simctl boot "$device"
  python3 -c 'import subprocess, sys; subprocess.run(sys.argv[1:], timeout=360, check=True)' xcrun simctl bootstatus "$device" -b
  printf '%s Apple simulator bootstatus completed\n' "$(date -u +%FT%TZ)"
fi

(
  cd "$fixture"
  shasum -a 256 -c app.sha256
)
tar -xf "$fixture/ComposeQualification.tar" -C "$work"
cp "$fixture/app.sha256" "$evidence/"
test -s "$fixture/graphics-build-provenance.txt"
cp "$fixture/graphics-build-provenance.txt" "$evidence/"
printf 'host=%s\nrun=%s\nrenderer=%s\n' "$host" "$GITHUB_RUN_ID" "${BOOT_EXPERIMENT:-apple}" > "$evidence/environment.txt"
uname -sm >> "$evidence/environment.txt"
if command -v ffmpeg >/dev/null && command -v ffprobe >/dev/null; then
  ffmpeg -version > "$evidence/ffmpeg-version.txt"
else
  printf 'Video verification requires the hosted Ubuntu analysis job.\n' > "$evidence/ffmpeg-version.txt"
fi

if [[ "$host" == ubuntu ]]; then
  X86SIM_APP_AOT=0 timeout 180 x86sim --phone "$device" install "$work/Qualification.app"
  export QUALIFICATION_FFMPEG_BIN
  QUALIFICATION_FFMPEG_BIN=$(command -v ffmpeg)
  mkdir -p "$work/bin"
  install -m 755 scripts/qualification/ffmpeg-hosted-cpu.sh "$work/bin/ffmpeg"
  export QUALIFICATION_RECORDER_PATH="$work/bin:$PATH"
  printf 'linux_recording_encoder=libx264 (standard CPU runner)\n' >> "$evidence/environment.txt"
else
  python3 -c 'import subprocess, sys; subprocess.run(sys.argv[1:], timeout=160, check=True)' \
    xcrun simctl install "$device" "$work/Qualification.app"
fi

if [[ "${GRAPHICS_INPUT_TRIAL:-false}" == true ]]; then
  if [[ "$host" == macos ]]; then
    axe_file=AXe-macOS-v2.1.1-universal.tar.gz
    axe_sha=8788838b1b32059d143cf06541b72fcaead85c16274457cdbff086510a5b17fa
    curl -fsSL --retry 3 --max-time 90 "https://github.com/cameroncooke/AXe/releases/download/v2.1.1/$axe_file" -o "$work/$axe_file"
    printf '%s  %s\n' "$axe_sha" "$work/$axe_file" | shasum -a 256 -c
    tar -xf "$work/$axe_file" -C "$work"
    QUALIFICATION_AXE=$(find "$work" -type f -name axe -print -quit)
    export QUALIFICATION_AXE
    test -x "$QUALIFICATION_AXE"
    export QUALIFICATION_GRAPHICS_WITNESS="$work/graphics-witness"
    xcrun swiftc scripts/qualification/GraphicsWitness.swift -o "$QUALIFICATION_GRAPHICS_WITNESS"
  fi
  python3 scripts/qualification/graphics-input-latency.py "$host" "$device" "$evidence"
  exit
fi

if [[ "$host" == ubuntu ]]; then
  modes=(compose swiftui uikit)
  if [[ -n "${COMPOSE_FIXTURE_RUN:-}" && "${BOOT_EXPERIMENT:-}" != v0.11.0-no-watchdog ]]; then
    modes=(compose)
  fi
  if [[ ${GRAPHICS_MODE:-all} != all ]]; then modes=("$GRAPHICS_MODE"); fi
  python3 scripts/qualification/run-graphics-workload.py ubuntu "$device" "$evidence" --ring "$ring" --modes "${modes[@]}"
else
  modes=(compose swiftui uikit)
  if [[ ${GRAPHICS_MODE:-all} != all ]]; then modes=("$GRAPHICS_MODE"); fi
  python3 scripts/qualification/run-graphics-workload.py macos "$device" "$evidence" --modes "${modes[@]}"
fi
