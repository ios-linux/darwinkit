#!/usr/bin/env bash
set -euo pipefail

evidence="$RUNNER_TEMP/multi-device-evidence"
mkdir -p "$evidence"
pids=()
concurrent_dir=''
if [[ "${NATIVE_CONCURRENCY:-false}" == true ]]; then
  export DEVELOPER_DIR=/Applications/Xcode_27.2.app/Contents/Developer
  xcodebuild -version | grep -Fx 'Build version 27B52'
  export REFERENCE_INFO_PLIST=fixtures/x86sim-uikit/Info.plist REFERENCE_OBJC_SOURCE=fixtures/x86sim-uikit/Main.m
  export REFERENCE_RUNTIME_BUILD=24B8117 REFERENCE_DEVICE_TYPE=com.apple.CoreSimulator.SimDeviceType.iPhone-17-Pro
  export REFERENCE_RUN_UI_TEST_ACTIONS=1 UI_TEST_FIXTURE=uikit UI_TEST_AXE_SERVE=0 UI_TEST_IOS_HEADLESS=1
  export UI_TEST_SESSION_MINUTES=12 UI_TEST_MACOS_STARTUP_TIMEOUT=180
  concurrent_dir=$(mktemp -d "$RUNNER_TEMP/uita-concurrent.XXXXXX")
  export UI_TEST_CONCURRENT_DIR="$concurrent_dir"
fi

sample_resources() {
  date -u '+sample_time=%Y-%m-%dT%H:%M:%SZ'
  sysctl hw.ncpu hw.memsize vm.swapusage
  vm_stat
  top -l 2 -s 1 -n 0 | awk '/^CPU usage:/ { usage = $0 } END { if (usage == "") exit 1; print usage }'
  df -k "$RUNNER_TEMP"
  iostat -d -w 1 -c 2
}

sample_resources > "$evidence/host-start.txt"
(
  while sleep 15; do
    sample_resources
  done
) > "$evidence/host-samples.txt" 2>&1 &
sampler=$!
stop_sampler() {
  kill "$sampler" 2>/dev/null || true
  wait "$sampler" 2>/dev/null || true
  if [[ -n "$concurrent_dir" ]]; then
    rm -rf "$concurrent_dir"
  fi
}
trap stop_sampler EXIT

start=$SECONDS
for index in 1 2; do
  marker="swiftui-view-task-executed:host-local-$index"
  [[ -z "$concurrent_dir" ]] || marker=uikit-app-started
  env REFERENCE_EVIDENCE="$evidence/device-$index" REFERENCE_NONCE="host-local-$index" \
    REFERENCE_MARKER="$marker" UI_TEST_CONCURRENT_INDEX="$index" \
    bash scripts/qualification/macos-reference.sh > "$evidence/job-$index.log" 2>&1 &
  pids+=("$!")
done
result=0
for pid in "${pids[@]}"; do
  if ! wait "$pid"; then
    result=1
  fi
done
sample_resources > "$evidence/host-end.txt"
grep -q '^sample_time=' "$evidence/host-samples.txt"
if [[ "$result" != 0 ]]; then
  printf '%s\n' 'At least one simulator did not reach its expected app state.'
  exit "$result"
fi

first=$(awk -F= '$1 == "data_container_id_sha256" {print $2}' "$evidence/device-1/execution.txt")
second=$(awk -F= '$1 == "data_container_id_sha256" {print $2}' "$evidence/device-2/execution.txt")
[[ -n "$first" && -n "$second" && "$first" != "$second" ]]
printf 'devices=2\ndistinct_data_containers=true\nwall_seconds=%s\n' "$((SECONDS - start))" \
  | tee "$evidence/isolation.txt"
if [[ -n "$concurrent_dir" ]]; then
  python3 scripts/qualification/measure-concurrent-native.py ios_axe "$evidence/concurrent-observations.json" \
    "$evidence/device-1/ui-test-actions.json" "$evidence/device-2/ui-test-actions.json"
fi
