#!/usr/bin/env bash
set -euo pipefail

device=$1
evidence=$2
bundle=org.ioslinuxqualification.compose
app=${3:-}
work=$(mktemp -d "$RUNNER_TEMP/x86sim-compose.XXXXXX")
trap 'rm -rf "$work"' EXIT
mkdir -p "$evidence"
fixture_run=${COMPOSE_FIXTURE_RUN:-$GITHUB_RUN_ID}
[[ "$fixture_run" =~ ^[0-9]+$ ]]
inspect_installed_app=false
initial_frame=before
if [[ "${COMPOSE_RESOURCE_TEST:-false}" == true ]]; then
  initial_frame=resources
elif [[ "${COMPOSE_KEYBOARD_TEST:-false}" == true ]]; then
  export SIMCTL_CHILD_QUALIFICATION_COMPOSE_KEYBOARD=1
  initial_frame=keyboard
elif [[ "${COMPOSE_UIKIT_INTEROP_TEST:-false}" == true ]]; then
  export SIMCTL_CHILD_QUALIFICATION_COMPOSE_UIKIT_INTEROP=1
elif [[ "${COMPOSE_SHEET_TEST:-false}" == true ]]; then
  export SIMCTL_CHILD_QUALIFICATION_COMPOSE_SHEET=1
elif [[ "${COMPOSE_APPEARANCE_TEST:-false}" == true ]]; then
  export SIMCTL_CHILD_QUALIFICATION_COMPOSE_APPEARANCE=1
elif [[ "${COMPOSE_INTERACTION:-false}" == true ]]; then
  export SIMCTL_CHILD_QUALIFICATION_COMPOSE_INTERACTION=1
  initial_frame=animation-idle
fi

verify_frame() {
  local state=$1
  for ((attempt = 0; attempt < 30; attempt++)); do
    if timeout 15 x86sim --phone "$device" screenshot "$evidence/compose-$state.png" &&
        "$work/.venv/bin/python" scripts/qualification/compose-frame-check.py \
          "$evidence/compose-$state.png" "$state"; then
      return 0
    fi
    sleep 2
  done
  return 1
}

check_interaction() {
  local label=$1
  local stage=$2
  local wait_seconds=${3:-40}
  timeout "$((wait_seconds + 10))" x86sim --phone "$device" wait-for "$label" --timeout "$wait_seconds"
  for attempt in 1 2 3; do
    if timeout 20 x86sim --phone "$device" snapshot --json > "$evidence/compose-$stage.json" &&
        jq -e --arg bundle "$bundle" --arg label "$label" '
          .front[0] == $bundle and any(.elements[]; .app == $bundle and .label == $label
            and (.ocr | not) and (.offscreen | not) and (.covered | not))
        ' "$evidence/compose-$stage.json" >/dev/null; then
      return 0
    fi
    sleep 1
  done
  return 1
}

install_for_benchmark() {
  local label attempt apps
  for attempt in 1 2; do
    printf 'compose_install_attempt=%s\n' "$attempt"
    if /usr/bin/time -p timeout 100 x86sim --phone "$device" install "$app"; then
      return 0
    fi
    for label in com.apple.mobile.installd com.apple.installcoordinationd com.apple.CoreSimulator.bridge; do
      timeout 10 x86sim --phone "$device" logs "$label" 2>&1 | tail -n 120 \
        > "$evidence/compose-install-$attempt-$label.log" || true
    done
    timeout 18 x86sim --phone "$device" spawn --timeout 15 log show --last 4m --style compact \
      --predicate 'eventMessage CONTAINS[c] "org.ioslinuxqualification.compose" OR eventMessage CONTAINS[c] "ComposeQualification"' \
      2>&1 | tail -n 150 > "$evidence/compose-install-$attempt-unified.log" || true
    if [[ "$attempt" == 1 ]] && apps=$(timeout 20 x86sim --phone "$device" listapps --json); then
      if jq -e --arg bundle "$bundle" '
        (.apps // .) | type == "object" and length > 0 and (has($bundle) | not)
      ' <<< "$apps" >/dev/null; then
        continue
      fi
    fi
    return 1
  done
}

{
  if [[ -z "$app" ]]; then
    printf 'waiting_for_fixture_run=%s\n' "$fixture_run"
    for ((attempt = 0; attempt < 18; attempt++)); do
      if timeout 20 gh run download "$fixture_run" --repo "$GITHUB_REPOSITORY" \
        --name synthetic-compose-simulator-fixture --dir "$work"; then
        break
      fi
      sleep 10
    done
    printf 'fixture_producer_run=%s\n' "$fixture_run"
    (cd "$work" && sha256sum -c app.sha256 && tar -xf ComposeQualification.tar)
    cp "$work/app.sha256" "$evidence/compose-fixture-archive.sha256"
    app="$work/Qualification.app"
    expect_marker=true
  else
    printf 'app_producer_run=%s\n' "$GITHUB_RUN_ID"
    if [[ -n "${COMPOSE_FRAMEWORK_PRODUCER_RUN:-}" ]]; then
      printf 'framework_producer_run=%s\n' "$COMPOSE_FRAMEWORK_PRODUCER_RUN"
    fi
    inspect_installed_app=true
    expect_marker=${COMPOSE_REQUIRE_STARTUP_MARKER:-false}
  fi
  executable=$(python3 -c 'import plistlib, sys; print(plistlib.load(open(sys.argv[1], "rb"))["CFBundleExecutable"])' \
    "$app/Info.plist")
  test -s "$app/$executable"
  llvm-readobj-18 --macho-version-min "$app/$executable"
  if [[ "${COMPOSE_PIPELINE_BENCHMARK:-false}" != true ]]; then
    python3 -m venv "$work/.venv"
    "$work/.venv/bin/python" -m pip --disable-pip-version-check install Pillow==12.1.1
  fi

  if [[ "${COMPOSE_APP_JIT:-false}" == true ]]; then
    printf 'compose_install_aot_update=disabled\n'
    export X86SIM_APP_AOT=0
  fi
  if [[ "${COMPOSE_INTERACTION:-false}" == true ]]; then
    export SIMCTL_CHILD_QUALIFICATION_COMPOSE_INTERACTION=1
  fi
  if [[ "${COMPOSE_PIPELINE_BENCHMARK:-false}" == true ]]; then
    sha256sum "$app/$executable"
    du -sb "$app"
    install_for_benchmark
  else
    /usr/bin/time -p x86sim --phone "$device" install "$app"
  fi
  if [[ "$inspect_installed_app" == true ]]; then
    installed=$(x86sim --phone "$device" get_app_container "$bundle" app)
    llvm-readobj-18 --macho-version-min "$installed/$executable" |
      tee "$evidence/${INSTALLED_MACHO_FILE:-compose-installed-macho.txt}"
  fi
  /usr/bin/time -p x86sim --phone "$device" launch --oslog "$bundle"
  x86sim --phone "$device" app-state "$bundle" | tee "$evidence/compose-launch-state.txt"
  if [[ "${COMPOSE_PIPELINE_BENCHMARK:-false}" == true || "${COMPOSE_UIKIT_INTEROP_TEST:-false}" == true ||
        "${COMPOSE_SHEET_TEST:-false}" == true ]]; then
    data_root=$(timeout 25 x86sim --phone "$device" get_app_container "$bundle" data)
    if [[ "${COMPOSE_UIKIT_INTEROP_TEST:-false}" == true ]]; then
      check_interaction 'Compose switch state off, UIKit events 0' native-ready 90
    elif [[ "${COMPOSE_SHEET_TEST:-false}" == true ]]; then
      check_interaction 'Sheet choices applied 0, dismissed 0' native-ready 90
    else
      timeout 100 x86sim --phone "$device" wait-for 'Compose reference 42' --timeout 90
    fi
    grep -Fx compose-effect-executed "$data_root/Documents/qualification.txt" |
      tee "$evidence/compose-startup-marker.txt"
    exit 0
  fi
  if [[ "${COMPOSE_APPEARANCE_TEST:-false}" == true ]]; then
    data_root=$(x86sim --phone "$device" get_app_container "$bundle" data)
    bash scripts/qualification/compose-appearance-evidence.sh x86sim "$device" "$bundle" "$data_root" "$evidence"
    exit 0
  fi
  render_status=0
  verify_frame "$initial_frame" || render_status=$?
  timeout 20 x86sim --phone "$device" snapshot --json > "$evidence/compose-before.json" || true
  timeout 15 x86sim --phone "$device" logs "$bundle" > "$evidence/compose-app.log" 2>&1 || true
  timeout 15 x86sim --phone "$device" app-state "$bundle" > "$evidence/compose-final-state.txt" 2>&1 || true
  data_root=''
  if [[ "$expect_marker" == true ]]; then
    data_root=$(timeout 15 x86sim --phone "$device" get_app_container "$bundle" data) || true
  fi
  if [[ "${COMPOSE_CINTEROP:-false}" == true && -n "$data_root" && -s "$data_root/Documents/qualification-cinterop.txt" ]]; then
    interop_result=$(<"$data_root/Documents/qualification-cinterop.txt")
    printf 'swift_to_kotlin_to_c_result=%s\n' "$interop_result" | tee "$evidence/compose-cinterop.txt"
  fi
  if [[ "${COMPOSE_OBJC_INTEROP:-false}" == true && -n "$data_root" && -s "$data_root/Documents/qualification-objcinterop.txt" ]]; then
    objc_result=$(<"$data_root/Documents/qualification-objcinterop.txt")
    printf 'swift_to_kotlin_to_objc_result=%s\n' "$objc_result" | tee "$evidence/compose-objcinterop.txt"
  fi
  if ((render_status != 0)); then
    timeout 55 x86sim --phone "$device" launch --terminate-running-process --oslog --console \
      "$bundle" > "$evidence/compose-relaunch-console.log" 2>&1 || true
    timeout 15 x86sim --phone "$device" app-state "$bundle" > "$evidence/compose-relaunch-state.txt" 2>&1 || true
  fi
  [[ "$render_status" == 0 ]]
  if [[ "$expect_marker" == true ]]; then
    test -n "$data_root"
    expected_marker=compose-effect-executed
    if [[ "${COMPOSE_RESOURCE_TEST:-false}" == true ]]; then
      expected_marker=compose-resource-bytes-verified
    fi
    grep -Fx "$expected_marker" "$data_root/Documents/qualification.txt" |
      tee "$evidence/compose-startup-marker.txt"
    if [[ "${COMPOSE_CINTEROP:-false}" == true ]]; then
      [[ "${interop_result:-}" == 42 ]]
    fi
    if [[ "${COMPOSE_OBJC_INTEROP:-false}" == true ]]; then
      [[ "${objc_result:-}" == 46 ]]
    fi
    if [[ "${COMPOSE_XXHASH_INTEROP:-false}" == true ]]; then
      cp "$data_root/Documents/qualification-xxhash.txt" "$evidence/compose-xxhash.txt"
      diff -u <(printf '%s\n' ef46db3751d8e999 44bc2cf5ad770999) "$evidence/compose-xxhash.txt"
    fi
  fi

  if [[ "${COMPOSE_RESOURCE_TEST:-false}" == true ]]; then
    check_interaction 'Bundled Compose resource text' resource-string
    check_interaction 'Bundled two-color image' resource-image
    check_interaction 'Bundled resource bytes verified' resource-bytes
    exit 0
  fi
  if [[ "${COMPOSE_KEYBOARD_TEST:-false}" == true ]]; then
    check_interaction 'Compose keyboard probe' keyboard-ready
    exit 0
  fi
  if [[ "${COMPOSE_INTERACTION:-false}" == true ]]; then
    check_interaction 'Scroll row 1' scroll-before
    read -r width height < <("$work/.venv/bin/python" -c \
      'from PIL import Image; import sys; print(*Image.open(sys.argv[1]).size)' \
      "$evidence/compose-animation-idle.png")
    timeout 40 x86sim --phone "$device" swipe "$((width / 2))" "$((height * 85 / 100))" \
      "$((width / 2))" "$((height * 39 / 100))" 550
    scroll_deadline=$((SECONDS + 25))
    while (( SECONDS < scroll_deadline )); do
      timeout 12 x86sim --phone "$device" snapshot --json > "$evidence/compose-scroll-after.json"
      if jq -er --arg bundle "$bundle" --slurpfile before "$evidence/compose-scroll-before.json" '
        def visible_rows: [.elements[] | select(.app == $bundle and ((.label // "") | test("^Scroll row [0-9]+$"))
          and (.ocr | not) and (.offscreen | not) and (.covered | not)) | .label];
        (visible_rows - ($before[0] | visible_rows))[]
      ' "$evidence/compose-scroll-after.json" > "$evidence/compose-visible-rows.txt"; then
        break
      fi
      sleep 1
    done
    test -s "$evidence/compose-visible-rows.txt"
    cat "$evidence/compose-visible-rows.txt"
    timeout 20 x86sim --phone "$device" screenshot "$evidence/compose-scroll-after.png"
    timeout 40 x86sim --phone "$device" tap 'Open dialog'
    check_interaction 'Compose dialog is open' dialog
    timeout 20 x86sim --phone "$device" screenshot "$evidence/compose-dialog.png"
    timeout 40 x86sim --phone "$device" tap 'Close dialog'
    check_interaction 'Run animation' dialog-closed
    jq -e --arg bundle "$bundle" '
      all(.elements[]; .app != $bundle or .label != "Compose dialog is open" or .covered == true)
    ' "$evidence/compose-dialog-closed.json" >/dev/null
    /usr/bin/time -p timeout 40 x86sim --phone "$device" tap 'Run animation'
    check_interaction 'Animation completed' animation-completed
    verify_frame animation-completed
    exit 0
  fi

  time -p check_interaction 'Compose reference 42' before 90
  /usr/bin/time -p timeout 40 x86sim --phone "$device" tap 'Compose reference 42'
  check_interaction 'Compose reference 43' after 30
  verify_frame after
} 2>&1 | tee "$evidence/compose-linux.log"
