#!/usr/bin/env bash
set -euo pipefail

disable_mesa_cache=0
disable_mtlvk_cache=0
for arg in "$@"; do
  case "$arg" in
    --disable-mesa-cache) disable_mesa_cache=1 ;;
    --disable-mtlvk-cache) disable_mtlvk_cache=1 ;;
    *) printf 'Unknown argument: %s\n' "$arg" >&2; exit 2 ;;
  esac
done

case ${MESA_PAIR_ORDER:-cold-warm} in
  cold-warm) legs=(cold warm) ;;
  warm-cold) legs=(seed warm-cold-warm warm-cold-cold) ;;
  both)
    sequences=(cold-warm warm-cold)
    (( REP % 2 )) || sequences=(warm-cold cold-warm)
    legs=(seed)
    for seq in "${sequences[@]}"; do
      legs+=("$seq-${seq%-*}" "$seq-${seq#*-}")
    done ;;
  *) echo 'Invalid MESA_PAIR_ORDER' >&2; exit 2 ;;
esac

base=$RUNNER_TEMP/mesa-results
mkdir -p "$base"
ulimit -c unlimited
sudo install -m 755 scripts/qualification/mesa-capture.sh /usr/local/bin/mesa-capture
sudo install -d -m 700 /mnt/mesa-faults
old=$(cat /proc/sys/kernel/core_pattern)
limit=$(cat /proc/sys/kernel/core_pipe_limit)
trap 'sudo sysctl -qw "kernel.core_pattern=$old" "kernel.core_pipe_limit=$limit"' EXIT
sudo sysctl -qw 'kernel.core_pattern=|/usr/local/bin/mesa-capture %P %I %s' kernel.core_pipe_limit=8
shopt -s nullglob
sys=(/usr/share/vulkan/icd.d/lvp_icd*.json)
mapfile -t bundled < <(find "$X86SIM_CI_DIR/appimage" -path '*/lavapipe/lvp_icd.json')
[[ ${#sys[@]} == 1 && ${#bundled[@]} == 1 ]]
order=(system bundled)
(( REP % 2 )) || order=(bundled system)
if [[ -n "$MESA_VER" ]]; then
  [[ "$MESA_VER" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ && "$MESA_SHA" =~ ^[0-9a-f]{64}$ ]]
  sudo apt-get install -y meson ninja-build bison flex glslang-tools llvm-20-dev libpolly-20-dev python3-mako python3-yaml python3-packaging patchelf libdrm-dev libzstd-dev zlib1g-dev
  PATH=/usr/bin:$PATH LLVM_CONFIG=llvm-config-20 bash .deps/x86sim/build/lavapipe.sh "$RUNNER_TEMP/custom-lvp"
  order+=(custom)
fi
unset VK_ICD_FILENAMES VK_ADD_DRIVER_FILES MESA_SHADER_CACHE_DISABLE MESA_GLSL_CACHE_DISABLE LP_NUM_THREADS
if (( disable_mesa_cache )); then
  export MESA_SHADER_CACHE_DISABLE=true
fi
[[ "$THREADS" == unset ]] || export LP_NUM_THREADS="$THREADS"
export MTLVK_DIAGNOSTICS=1
cache_totals() {
  find "$2" -type f -printf '%s\n' |
    awk -v cache="$1" '{bytes += $1} END {printf "%s files=%d bytes=%.0f\n", cache, NR, bytes}'
}
cache_files() {
  printf 'MESA_SHADER_CACHE_DIR=%s\nMESA_SHADER_CACHE_DISABLE=%s\n' \
    "$MESA_SHADER_CACHE_DIR" "${MESA_SHADER_CACHE_DISABLE:-unset}"
  cache_totals mesa "$MESA_SHADER_CACHE_DIR"
  printf 'MTLVK_PIPELINE_CACHE=%s\n' "$MTLVK_PIPELINE_CACHE"
  cache_totals mtlvk "$pipeline_dir"
}

failed=0
for driver in "${order[@]}"; do
  case "$driver" in
    system) export VK_DRIVER_FILES=${sys[0]}; ver=25.2.8; dso=$(dpkg -L mesa-vulkan-drivers:amd64 | awk '/\/libvulkan_lvp.so$/{print}');;
    bundled) export VK_DRIVER_FILES=${bundled[0]}; ver=26.2.5; dso=$(dirname "$VK_DRIVER_FILES")/libvulkan_lvp.so;;
    custom) export VK_DRIVER_FILES=$RUNNER_TEMP/custom-lvp/lvp_icd.json; ver=$MESA_VER; dso=$RUNNER_TEMP/custom-lvp/libvulkan_lvp.so;;
  esac
  id=$(readelf -n "$dso" | awk '/Build ID:/{print $NF}')
  [[ $id =~ ^[[:xdigit:]]+$ ]]
  llvm_needed=$(readelf -d "$dso" | sed -nE 's/.*\(NEEDED\).*\[(libLLVM[-.a-zA-Z0-9]*)\].*/\1/p')
  for label in "${legs[@]}"; do
    phase=${label##*-}
    stage=$RUNNER_TEMP/mesa-stage-$driver-$label
    if [[ ${MESA_PAIR_ORDER:-cold-warm} == cold-warm ]]; then
      stage=$RUNNER_TEMP/mesa-stage-$driver-cold
    fi
    pipeline_dir=$stage/pipelines
    export MESA_SHADER_CACHE_DIR=$stage/shaders MTLVK_PIPELINE_CACHE=$pipeline_dir
    if [[ $label != warm ]]; then
      mkdir "$stage"
      mkdir "$MESA_SHADER_CACHE_DIR" "$pipeline_dir"
    fi
    if [[ $phase == warm && $label != warm ]]; then
      seed=$RUNNER_TEMP/mesa-stage-$driver-seed
      cp -a "$seed/shaders/." "$MESA_SHADER_CACHE_DIR/"
      cp -a "$seed/pipelines/." "$pipeline_dir/"
    fi
    (( ! disable_mtlvk_cache )) || export MTLVK_PIPELINE_CACHE=0
    leg=$base/$driver-$label
    mkdir "$leg"
    printf 'expected_lvp build_id=%s\n' "$id" > "$leg/modules.txt"
    export X86SIM_CACHE=$RUNNER_TEMP/cache-$driver-$label
    mkdir "$X86SIM_CACHE"
    cache_files > "$leg/cache-before.txt"
    if [[ "$phase" == warm ]] && (( ! disable_mesa_cache )); then
      payload=$(find "$MESA_SHADER_CACHE_DIR" -type f -size +0c ! -name index -print -quit)
      if [[ -z "$payload" ]]; then
        echo "no Mesa shader cache payload from cold; collecting warm leg without a Mesa disk seed" >> "$leg/invalid.txt"
        failed=1
      fi
    fi
    if [[ "$phase" == warm ]] && (( ! disable_mtlvk_cache )); then
      payload=$(find "$pipeline_dir" -type f -size +0c \
        \( -path '*/translations/*' -o -path '*/renders/*' -o -regex '.*/pipelines-[0-9a-f]+' \) -print -quit)
      if [[ -z "$payload" ]]; then
        echo "no Metal2Vulkan cache artifacts from cold; collecting warm leg without a runtime disk seed" >> "$leg/invalid.txt"
        failed=1
      fi
    fi
    if pgrep -x mtlvk >/dev/null; then echo "previous renderer still active"; exit 1; fi
    cp "$RUNNER_TEMP/compose-evidence/x86sim-build.json" "$leg/x86sim-build.json"
    marker=$(mktemp "$leg/.renderer-marker.XXXXXX")
    MESA_PAIR_MARKER="$marker" MESA_PAIR_CAPTURE=1 bash scripts/qualification/x86sim-compose-qualification.sh run "$leg" "$RUNNER_TEMP/compose-app" 1 "$QUALIFICATION_SECONDS" || failed=1
    find "$X86SIM_CACHE" "$X86SIM_DATA" -name '*.workdir' -prune -o -newer "$marker" -name 'mtlvk*.log' -exec grep -hE '^mtlvk (diag|progress):' {} + > "$leg/renderer.raw" || true
    rm -f -- "$marker"
    expected_threads=None
    [[ "$THREADS" == unset ]] || expected_threads="Some(\"$THREADS\")"
    raw="$leg/renderer.raw"
    {
      if grep -Fq "mapped=$(realpath "$dso") build_id=$id" "$raw"; then
        printf 'mtlvk diag: mapped=%s build_id=%s\n' "$(realpath "$dso")" "$id"
      else
        failed=1
      fi
      if grep -F "manifest=Some(\"$VK_DRIVER_FILES\")" "$raw" |
          grep -F "threads=$expected_threads" | grep -F "$ver" >/dev/null; then
        printf 'mtlvk diag: version=%s threads=%s manifest=Some("%s")\n' "$ver" "$expected_threads" "$VK_DRIVER_FILES"
      else
        failed=1
      fi
      grep -Ex 'mtlvk progress: commits=[0-9]+ completions=[0-9]+ last_retired=[0-9]+' "$raw" || true
    } > "$leg/renderer.txt"
    rm -f "$raw"
    # Only one device exists on this disposable runner. Exit 3 can occur on root-owned Darling overlay workdir.
    timeout 60 x86sim stop compose-1 >/dev/null 2>&1 || true
    timeout 120 x86sim device delete compose-1 --stop || {
      sudo rm -rf "$X86SIM_DATA"/var/device-*-compose-1 "$X86SIM_DATA"/devices/compose-1
    }
    sudo find /mnt/mesa-faults -name '*.stack' -exec mv -t "$leg" {} +
    sudo chown -R "$(id -u):$(id -g)" "$leg"
    if ! grep -Fqx "mapped libvulkan_lvp.so build_id=$id" "$leg/modules.txt" "$leg"/*.stack 2>/dev/null; then
      echo 'No live or fault mapping matched the expected lavapipe build ID' >> "$leg/invalid.txt"
      failed=1
    fi
    printf 'lvp_llvm_dependency=%s\n' "${llvm_needed:-no-direct-LLVM-DSO}" >> "$leg/modules.txt"
    if [[ -n $llvm_needed ]] && ! grep -Ehq '^mapped libLLVM[^ ]* build_id=[[:xdigit:]]+$' "$leg/modules.txt" "$leg"/*.stack; then
      echo 'Dynamic LLVM dependency with no observed build ID' >> "$leg/invalid.txt"
      failed=1
    fi
    if grep -qh 'build_id=unavailable' "$leg/modules.txt" "$leg"/*.stack; then
      echo 'Missing mapped ELF build ID' >> "$leg/invalid.txt"
      failed=1
    fi
    cache_files > "$leg/cache-after.txt"
    for state in before after; do
      if (( disable_mesa_cache )) && ! grep -Fxq 'mesa files=0 bytes=0' "$leg/cache-$state.txt"; then
        echo "Disabled Mesa cache populated ($state)" >> "$leg/invalid.txt"
        failed=1
      fi
      if (( disable_mtlvk_cache )) && ! grep -Fxq 'mtlvk files=0 bytes=0' "$leg/cache-$state.txt"; then
        echo "Disabled mtlvk cache populated ($state)" >> "$leg/invalid.txt"
        failed=1
      fi
    done
    stacks=("$leg"/*.stack); (( ${#stacks[@]} == 0 )) || failed=1
    # Reclaim per-leg cache/prefix dirs (including root-owned Darling overlay workdirs) so
    # 10-leg matrix runs do not exhaust runner disk space.
    sudo rm -rf --one-file-system -- "$X86SIM_CACHE"
    if [[ "$label" != seed && "${MESA_PAIR_ORDER:-cold-warm}" != cold-warm ]]; then
      rm -rf -- "$stage"
    fi
  done
  rm -rf -- "$RUNNER_TEMP/mesa-stage-$driver-seed" "$RUNNER_TEMP/mesa-stage-$driver-cold"
done
exit "$failed"
