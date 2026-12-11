#!/usr/bin/env bash
# Run as a step on ubuntu-24.04 with Swift >=6.3, Rust stable, CMake, NASM,
# clang, python3-pil and python3-yaml installed. Produces no repository edits.
set -euo pipefail
[[ ${GITHUB_ACTIONS:-} == true && $(uname -sm) == 'Linux x86_64' ]]
here=$(cd "$(dirname "$0")" && pwd)
job=$(mktemp -d "${RUNNER_TEMP:?}/native-resources.XXXXXXXX")
job=$(cd "$job" && pwd)
export APP_CHECKOUTS="$job/apps"
mkdir "$APP_CHECKOUTS"
fetch() {
    git init --quiet "$3"
    git -C "$3" fetch --quiet --depth=1 "https://github.com/$1.git" "$2"
    git -C "$3" checkout --quiet --detach FETCH_HEAD
    [[ $(git -C "$3" rev-parse HEAD) == "$2" ]]
}
fetch ios-linux/x86sim e11e03e41dfecf069e951119f25bdf472d0e645f "$job/x86sim"
fetch kira-bots/kirabot ce0b2cd2f69efad4aed53ba64cd792ac94e72978 "$APP_CHECKOUTS/kirabot"
fetch NativeCmpKit/NativeCmpKit 8e12f50ca9902290c211dd0908575dfc9bb5ac34 "$APP_CHECKOUTS/nativecmpkit"
fetch parlor-game/parlor 719926cb872267b2f7be3c07d2da12114bef465f "$APP_CHECKOUTS/parlor"
fetch Apdelrahman1911/passvault 78fd0144ea9b73001c2f23109f682447f0408b38 "$APP_CHECKOUTS/passvault"
pkg="$job/x86sim/tools/dev/actool"
swift build --package-path "$pkg" --scratch-path "$job/swift" --only-use-versions-from-resolved-file -c release --product actool
bin=$(swift build --package-path "$pkg" --scratch-path "$job/swift" -c release --show-bin-path)
bin=$(cd "$bin" && pwd)
export ACTOOL="$bin/actool"
(cd "$job/x86sim/tools/launcher" && cargo build --target-dir "$job/rust" --locked --release -p x86sim-core --bin x86sim)
export X86SIM="$job/rust/release/x86sim"
for platform in iphonesimulator iphoneos; do
    XTOOL_RESOURCE_PLATFORM="$platform" /usr/bin/python3 "$here/test_resources.py" -v
done
if [[ -n ${GITHUB_ENV:-} ]]; then
    printf 'ACTOOL=%s\nX86SIM=%s\n' "$ACTOOL" "$X86SIM" >> "$GITHUB_ENV"
fi
