#!/usr/bin/env bash
set -euo pipefail

evidence=$1
sdk_source=/mnt/qualification/Xcode.app/Contents/Developer/Platforms
agent_path=iPhoneSimulator.platform/Developer/Library/Xcode/Agents/XCTRunner.app
darwin_sdk="$HOME/.config/swiftpm/swift-sdks/darwin.artifactbundle"
template="$darwin_sdk/Developer/Platforms/$agent_path"
derived="$RUNNER_TEMP/xcuitest-development/derived"
input="$RUNNER_TEMP/xctest-input"
mkdir -p "$evidence"
test -d "$sdk_source/$agent_path"
test -d "$darwin_sdk"
if [[ -d "$template" ]]; then
  echo 'xctrunner=retained-by-sdk-setup' > "$evidence/xcuitest-template-provenance.txt"
else
  mkdir -p "$(dirname "$template")"
  cp -a "$sdk_source/$agent_path" "$template"
  echo 'xctrunner=copied-from-authorized-xcode-sdk' > "$evidence/xcuitest-template-provenance.txt"
fi

/usr/bin/time -p x86sim dev setup swiftbuild 2>&1 | tee "$evidence/xcuitest-swiftbuild-setup.log"
export X86SIM_XCODEBUILD_NOTES="$evidence/xcuitest-xcodebuild-notes.txt"
git ls-files -z fixtures/swiftui | xargs -0 sha256sum > "$evidence/xcuitest-source.sha256"
project="$PWD/fixtures/swiftui/Qualification.xcodeproj"
scheme=Qualification
test_plan_args=()
if [[ "${XCUI_PLAN_TEST:-false}" == true ]]; then
  scheme=QualificationPlan
  test_plan_args=(-testPlan QualificationPlan)
fi
build_args=(-verbose -project "$project"
  -scheme "$scheme" "${test_plan_args[@]}" -sdk iphonesimulator
  -destination 'generic/platform=iOS Simulator' -derivedDataPath "$derived" ARCHS=arm64 build-for-testing)
sweetpad="$HOME/.local/share/omarchy-apple-dev/swiftbuild/current/sweetpad"
raw="$RUNNER_TEMP/xcuitest-development"
mkdir -p "$raw/wrapped-state" "$raw/direct-state"
test -x "$sweetpad"
sha256sum "$sweetpad" > "$evidence/xcuitest-sweetpad-checksum.txt"

capture_driver_diagnostics() {
  local label=$1 state=$2 events=$3 log logs
  if [[ -s "$events" ]]; then
    jq -Rc 'fromjson? | select(.event == "result" or .event == "diagnostic") |
      {event, ok, severity, message, error: ((.error // {}) |
        if type == "object" then {message, diagnostics} else . end)}' \
      "$events" > "$evidence/xcuitest-$label-results.ndjson"
    jq -Rr 'fromjson? | .event // empty' "$events" |
      sort | uniq -c > "$evidence/xcuitest-$label-event-counts.txt"
  fi
  for logs in "$state/sweetpad/results" "$HOME/.local/state/sweetpad/results"; do
    [[ -d "$logs" ]] || continue
    while IFS= read -r -d '' log; do
      printf 'driver_log=%s line_count=%s\n' "${log##*/}" "$(wc -l < "$log")"
      grep -Ei 'error|fatal|failed|not found|no such|no compatible|cannot|denied|unexpected|invalid|missing|swbuild|CreateBuildOperation|SWBBuildService' \
        "$log" | tail -n 120 || true
    done < <(find "$logs" -maxdepth 1 -type f -name "$scheme-*-build.log" -print0)
  done > "$evidence/xcuitest-$label-driver.txt"
}

mv "$sweetpad" "$sweetpad.qualification-original"
trap 'mv -f "$sweetpad.qualification-original" "$sweetpad"' EXIT
cat > "$sweetpad" <<'SWEETPAD_DIAGNOSTICS'
#!/usr/bin/env bash
set -o pipefail
"$0.qualification-original" "$@" 2>&1 | tee -a "$QUALIFICATION_SWEETPAD_CAPTURE"
SWEETPAD_DIAGNOSTICS
chmod 755 "$sweetpad"
build_exit=0
QUALIFICATION_SWEETPAD_CAPTURE="$raw/sweetpad.ndjson" \
  XCODEBUILD_SWBUILD_EVENTS="$raw/swbuild.ndjson" \
  XDG_STATE_HOME="$raw/wrapped-state" \
  /usr/bin/time -p timeout 480 x86sim tool xcodebuild "${build_args[@]}" \
  2>&1 | tee "$evidence/xcuitest-build-for-testing.log" || build_exit=$?
mv -f "$sweetpad.qualification-original" "$sweetpad"
trap - EXIT
printf 'initial_build_exit=%s\n' "$build_exit" > "$evidence/xcuitest-build-exit.txt"
capture_driver_diagnostics sweetpad "$raw/wrapped-state" "$raw/sweetpad.ndjson"
if [[ -s "$raw/swbuild.ndjson" ]]; then
  jq -Rc 'fromjson? | select(.kind // .event // "" | tostring | ascii_downcase | contains("diagnostic"))' \
    "$raw/swbuild.ndjson" > "$evidence/xcuitest-swbuild-diagnostics.ndjson"
fi
compiler=x86sim-swift-build
if (( build_exit != 0 )) && [[ "$scheme" == Qualification ]]; then
  compiler=x86sim-toolchain-sweetpad-direct
  derived="$raw/derived-direct"
  build_exit=0
  export SWEETPAD_DARWIN_SDK="$darwin_sdk"
  export DARWIN_SDK_BUNDLE="$darwin_sdk"
  XDG_STATE_HOME="$raw/direct-state" \
    /usr/bin/time -p timeout 480 env -u SWEETPAD_SWBUILD "$sweetpad" -o ndjson test build \
      --project "$project" --scheme Qualification --configuration Debug \
      --destination 'generic/platform=iOS Simulator,arch=arm64' --non-interactive \
      -- -derivedDataPath "$derived" ARCHS=arm64 CODE_SIGNING_ALLOWED=NO \
    > "$raw/sweetpad-direct.ndjson" 2> "$evidence/xcuitest-sweetpad-direct-console.log" || build_exit=$?
  capture_driver_diagnostics sweetpad-direct "$raw/direct-state" "$raw/sweetpad-direct.ndjson"
  printf 'direct_build_exit=%s\n' "$build_exit" >> "$evidence/xcuitest-build-exit.txt"
fi
test "$build_exit" -eq 0 || exit "$build_exit"

products="$derived/Build/Products"
plan=$(find "$products" -maxdepth 1 -name '*.xctestrun' -type f -print -quit)
test -s "$plan"
app=$(find "$products" -type d -name Qualification.app -print -quit)
runner=$(find "$products" -type d -name QualificationUITests-Runner.app -print -quit)
test -d "$app"
test -d "$runner/PlugIns/QualificationUITests.xctest"
sha256sum "$plan" "$app/Qualification" "$runner/PlugIns/QualificationUITests.xctest/QualificationUITests" \
  > "$evidence/xcuitest-products.sha256"
for binary in "$app/Qualification" "$runner/PlugIns/QualificationUITests.xctest/QualificationUITests"; do
  llvm-readobj-18 --file-headers --macho-version-min "$binary" | tee -a "$evidence/xcuitest-product-macho.txt" |
    grep -Ei 'Arch: aarch64|Platform: (iossimulator|7)([[:space:]]|$)'
done
test "$(grep -c '^Arch: aarch64$' "$evidence/xcuitest-product-macho.txt")" -eq 2
test "$(grep -Eic 'Platform: (iossimulator|7)([[:space:]]|$)' "$evidence/xcuitest-product-macho.txt")" -eq 2

mkdir -m 700 "$input"
mv "$products" "$input/Products"
ln -s "$sdk_source" "$input/Platforms"
git rev-parse HEAD > "$input/fixture-revision.txt"
cp "$evidence/xcuitest-source.sha256" "$input/xcuitest-source.sha256"
printf 'compilation_host=ubuntu-24.04-x86-64\ncompiler=%s\n' "$compiler" > "$evidence/xcuitest-compilation.txt"
