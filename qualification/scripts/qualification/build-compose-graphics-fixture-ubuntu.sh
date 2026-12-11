#!/usr/bin/env bash
set -euo pipefail

[[ "${GITHUB_ACTIONS:-}" == true && "${RUNNER_OS:-}" == Linux ]]
[[ "${RUNNER_ARCH:-}" == X64 ]]
root=${GITHUB_WORKSPACE:?}
cd "$root"
graphics=${COMPOSE_GRAPHICS_TEST:-true}
cinterop=${COMPOSE_CINTEROP:-false}
compose_config=${COMPOSE_BUILD_CONFIG:-debug}
case "$compose_config" in
  debug|release) ;;
  *) echo "::error::COMPOSE_BUILD_CONFIG must be debug or release (got $compose_config)." >&2; exit 2 ;;
esac

output=$(realpath -m "${1:?specify fixture output directory}")
umask 077
work=$(mktemp -d "$RUNNER_TEMP/compose-graphics-build.XXXXXX")
trap 'rm -rf -- "$work"' EXIT
start=$SECONDS

# Capture private-input command output in ephemeral storage. Publish only
# timing and synthetic fixture evidence.
run_private() {
  local stage=$1
  shift
  local started=$SECONDS status=0
  "$@" > "$work/$stage.log" 2>&1 || status=$?
  printf '%s_seconds=%d\n' "$stage" "$((SECONDS - started))"
  if (( status != 0 )); then
    printf '::error::%s failed (exit %d).\n' "$stage" "$status" >&2
    if [[ -s "$work/$stage.log" ]]; then
      echo "--- sanitized tail of $stage.log (last 60 lines) ---" >&2
      tail -n 60 "$work/$stage.log" \
        | sed -E "s|$work|<work>|g; s|${RUNNER_TEMP:-/tmp}|<runner_temp>|g; s|Xcode\.app[^[:space:]]*|<sdk>|g" >&2 || true
    fi
    return "$status"
  fi
}

mkdir -m 700 "$work/input" "$work/Xcode.app" "$work/home" "$work/tmp"
(
  export PACKAGE_REGISTRY_REF=${QUALIFICATION_COMPONENT_REGISTRY_REF:?configure the digest-pinned component store}
  export PACKAGE_AGE_IDENTITY=${QUALIFICATION_COMPONENT_AGE_IDENTITY:?configure the component store age identity}
  unset QUALIFICATION_COMPONENT_REGISTRY_REF QUALIFICATION_COMPONENT_AGE_IDENTITY
  run_private store_receive bash scripts/setup/receive-xcode-registry.sh "$work/input"
)
unset QUALIFICATION_COMPONENT_REGISTRY_REF QUALIFICATION_COMPONENT_AGE_IDENTITY GH_TOKEN

(
  cd "$work/input"
  unzip -q artifact.zip xcode-sdk-input.tar.zst sdk.sha256 manifest.json
  sha256sum --check --status sdk.sha256
  sdk_hash=$(sha256sum xcode-sdk-input.tar.zst | cut -d ' ' -f 1)
  jq -e --arg hash "$sdk_hash" '
    .xcode_version == "27.2" and .xcode_build == "27B52" and
    .host_arch == "arm64" and .sdk_sha256 == $hash
  ' manifest.json > /dev/null
  run_private sdk_extract tar --warning=no-unknown-keyword --no-same-owner \
    --zstd -xf xcode-sdk-input.tar.zst -C "$work/Xcode.app"
)
rm -rf -- "$work/input"

cp -R fixtures/compose "$work/project"
project="$work/project"
option_a="$root/integrations/option-a"
export HOME="$work/home" TMPDIR="$work/tmp"
export XDG_CACHE_HOME="$HOME/.cache" XDG_CONFIG_HOME="$HOME/.config" XDG_DATA_HOME="$HOME/.local/share"
export GRADLE_USER_HOME="$work/gradle-home" KONAN_DATA_DIR="$work/konan"
export LLVM_HOME=/usr/lib/llvm-20 APPLE_TOOLCHAIN="$work/toolchain" XTOOL_WORK="$work/native"
export APP=compose-fixture KOTLIN_VERSION=2.4.20 IOS_MIN=17.0 XTOOL_KONAN_TARGET=ios_simulator_arm64
overlay="$root/integrations/kotlin-linux-apple/scripts"
export XTOOL_NATIVE_TOOL="$overlay/native-tool"
export ORG_GRADLE_PROJECT_qualificationComposeSheet="$graphics" ORG_GRADLE_PROJECT_qualificationCInterop="$cinterop"
mkdir -p "$XTOOL_WORK" "$project/.option-a"

# Match the pinned Veyra Gradle distribution and route xtool's Gradle child through the overlay.
run_private gradle_download curl -fsSL --retry 3 https://services.gradle.org/distributions/gradle-9.7.1-bin.zip -o "$work/gradle.zip"
echo "acd53f1edaf02f1a8ff99879f8a34b302661a057d9b063ae9e35b552f804d20a  $work/gradle.zip" | sha256sum -c --status
unzip -q "$work/gradle.zip" -d "$work"
rm "$work/gradle.zip"
ln -s "$work/gradle-9.7.1/bin/gradle" "$project/gradlew"
install -m755 "$option_a/gradle-bridge" "$project/.option-a/gradle-bridge"
cp "$option_a/$APP/build.gradle.kts" "$project/shared/build.gradle.kts"

/usr/bin/python3 - "$option_a/$APP/xtool.yml" "$project" "$graphics" "$cinterop" <<'PYTHON'
from pathlib import Path
import plistlib
import sys
import yaml

template, project = map(Path, sys.argv[1:3])
spec = yaml.safe_load(template.read_text())
host = spec["host"]
plist = plistlib.loads((project / "SwiftHostInfo.plist").read_bytes())
plist["CADisableMinimumFrameDurationOnPhone"] = True
host["swiftDefines"] = []
if sys.argv[3] == "true":
    host["sources"].append("GraphicsDashboard.swift")
    host["swiftDefines"].append("QUALIFICATION_GRAPHICS_RUNTIME")
    plist["UISupportedInterfaceOrientations"] = [
        "UIInterfaceOrientationPortrait", "UIInterfaceOrientationLandscapeRight",
        "UIInterfaceOrientationLandscapeLeft",
    ]
if sys.argv[4] == "true":
    host["swiftDefines"].append("QUALIFICATION_CINTEROP_RUNTIME")
(project / "xtool.yml").write_text(yaml.safe_dump(spec, sort_keys=False))
(project / "Info.plist").write_bytes(plistlib.dumps(plist))
PYTHON
usr="$work/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr"
run_private toolchain bash "$overlay/toolchain.sh" "$APPLE_TOOLCHAIN" "$LLVM_HOME" "$usr"
run_private sdk_install xtool sdk install --slim "$work/Xcode.app"
bundle="$XDG_CONFIG_HOME/swiftpm/swift-sdks/darwin.artifactbundle"
sdk=$(jq -er '.targetTriples["arm64-apple-ios-simulator"].sdkRootPath' "$bundle/swift-sdk.json")
export SDKROOT
SDKROOT=$(realpath -e "$bundle/$sdk")
[[ $SDKROOT == "$work/"* ]]
run_private compiler_overlay "$overlay/build-fast.sh"
run_private native_prepare "$overlay/prepare.sh"
(
  cd "$project"
  run_private compose_build timeout 1800 xtool dev build --configuration "$compose_config" \
    --triple arm64-apple-ios-simulator --receipt .option-a/receipt.json
)

framework="$project/shared/build/bin/iosSimulatorArm64/${compose_config}Framework/ComposeProbe.framework"
test -s "$framework/ComposeProbe"
if [[ "$graphics" == true ]]; then
  grep -Fq makeGraphicsController "$framework/Headers/ComposeProbe.h"
fi
if [[ "$cinterop" == true ]]; then
  grep -Fq qualificationCSeed "$framework/Headers/ComposeProbe.h"
fi
llvm-ar t "$framework/ComposeProbe" > "$work/framework-members.txt"
test -s "$work/framework-members.txt"
payload="$project/xtool"
runner="$payload/Qualification.app/Qualification"
test -x "$runner"
llvm-readobj --file-headers --macho-version-min "$runner" > "$work/macho.txt"
grep -Eq '^Format: Mach-O arm64[[:space:]]*$' "$work/macho.txt"
grep -Eiq '^[[:space:]]*Platform:[[:space:]]*(iossimulator|ios simulator|7)[[:space:]]*$' "$work/macho.txt"
grep -Eq '^[[:space:]]*Version:[[:space:]]*17\.0(\.0)?[[:space:]]*$' "$work/macho.txt"
llvm-objdump --macho --private-headers "$runner" > "$work/load-commands.txt"
grep -Fq LC_CODE_SIGNATURE "$work/load-commands.txt"
if grep -Fq 'ComposeProbe.framework/ComposeProbe' "$work/load-commands.txt"; then
  printf '::error::ComposeProbe must be linked statically.\n' >&2
  exit 1
fi
if [[ "$graphics" == true ]]; then
  strings "$runner" > "$work/app-strings.txt"
  grep -Fxq graphics-display-link.csv "$work/app-strings.txt"
fi

# Export the signed host plist verbatim, together with the seal and any Compose resources.
python3 - "$payload/Qualification.app/Info.plist" <<'PYTHON'
import plistlib
import sys
with open(sys.argv[1], "rb") as source:
    info = plistlib.load(source)
assert info["CFBundleIdentifier"] == "org.ioslinuxqualification.compose"
assert info["CFBundleExecutable"] == "Qualification"
assert info["CADisableMinimumFrameDurationOnPhone"] is True
assert isinstance(info["UIApplicationSceneManifest"]["UISceneConfigurations"], dict)
PYTHON
members=(Qualification.app/Info.plist Qualification.app/Qualification Qualification.app/_CodeSignature/CodeResources)
if [[ -d "$payload/Qualification.app/compose-resources" ]]; then
  members+=(Qualification.app/compose-resources)
fi

mkdir -p "$output"
tar -cf "$output/ComposeQualification.tar" -C "$payload" \
  "${members[@]}"
(cd "$output" && sha256sum ComposeQualification.tar > app.sha256)
{
  printf 'build_platform=ubuntu\ncommit=%s\nrun_id=%s\nattempt=%s\nimage=%s\n' \
    "$GITHUB_SHA" "$GITHUB_RUN_ID" "$GITHUB_RUN_ATTEMPT" "${ImageVersion:-unknown}"
  printf 'xcode_sdk=27.2-27B52-arm64\nxtool_ref=%s\nkotlin_version=%s\n' "$XTOOL_REF" "$KOTLIN_VERSION"
  printf 'qualificationComposeSheet=%s\ncompose_cinterop=%s\ncompose_build_config=%s\nfixture_build_seconds=%d\n' \
    "$graphics" "$cinterop" "$compose_config" "$((SECONDS - start))"
  if [[ "$graphics" == true ]]; then
    printf 'swift_define=QUALIFICATION_GRAPHICS_RUNTIME\n'
  fi
  swift --version
  git ls-files -z fixtures/compose integrations/option-a/compose-fixture | xargs -0 sha256sum
  (
    cd "$payload"
    sha256sum Qualification.app/Info.plist Qualification.app/Qualification
  )
  cat "$work/macho.txt"
} > "$output/graphics-build-provenance.txt"
