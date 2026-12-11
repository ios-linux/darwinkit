#!/usr/bin/env bash
set -euo pipefail

work=$(mktemp -d "$RUNNER_TEMP/xtool-beta.XXXXXX")
trap 'rm -rf -- "$work"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
export XDG_CONFIG_HOME="$work/config" TMPDIR="$work/tmp"
mkdir -p "$XDG_CONFIG_HOME" "$TMPDIR"
evidence="$RUNNER_TEMP/xtool-beta-evidence"
fixtures=(xtool-probe swiftui)
if [[ "${XTOOL_BETA_RUNTIME:-false}" == true ]]; then
  evidence="$RUNNER_TEMP/runtime-evidence/xtool-beta"
  fixtures=(xtool-probe)
fi
mkdir -p "$evidence"
release=2.0.0-beta.2
commit=dd83569d75d0fde601b802f5c3666b99e0cba2a4
asset=xtool-x86_64.AppImage
digest=512fce299d48b0c59e7bd32787a07ecd018d61a529ed17757b9019d709a667fd
url="https://github.com/xtool-org/xtool/releases/download/$release/$asset"
printf 'tag=%s\nsource_commit=%s\narchive=%s\n' "$release" "$commit" "$url" | tee "$evidence/provenance.txt"
test "$(git ls-remote https://github.com/xtool-org/xtool.git "refs/tags/$release" | cut -f1)" = "$commit"
unset GH_TOKEN
curl -fsSL --retry 3 --retry-connrefused --max-time 180 "$url" -o "$work/$asset"
printf '%s  %s\n' "$digest" "$work/$asset" | sha256sum -c | tee -a "$evidence/provenance.txt"
offset=$(python3 scripts/provenance/appimage-offset.py "$work/$asset")
unsquashfs -offset "$offset" -d "$work/tool" "$work/$asset" > "$evidence/extraction.log"
xtool="$work/tool/usr/bin/xtool"
export LD_LIBRARY_PATH="$work/tool/usr/lib"
"$xtool" --version | tee "$evidence/version.txt"
swift --version | tee "$evidence/swift.txt"
/usr/bin/time -p "$xtool" sdk install --slim /mnt/qualification/Xcode.app 2>&1 | tee "$evidence/sdk-install.log"
"$xtool" sdk status | tee "$evidence/sdk-status.txt"

failed=0
for fixture in "${fixtures[@]}"; do
  cp -R "fixtures/$fixture" "$work/$fixture"
  status=0
  if [[ "$fixture" == swiftui ]]; then
    options=(--scheme Qualification)
  else
    options=()
  fi
  (
    cd "$work/$fixture"
    TERM=dumb /usr/bin/time -p "$xtool" dev build --triple arm64-apple-ios-simulator "${options[@]}"
  ) 2>&1 | tee "$evidence/$fixture-build.log" || status=$?
  printf 'fixture=%s\nexit=%s\n' "$fixture" "$status" | tee "$evidence/$fixture-result.txt"
  if (( status != 0 )); then
    failed=1
    continue
  fi
  product=$(sed -n 's/^Wrote to \(.*\.app\)$/\1/p' "$evidence/$fixture-build.log" | tail -1)
  test -d "$product"
  executable=$(python3 -c 'import plistlib,sys; print(plistlib.load(open(sys.argv[1],"rb"))["CFBundleExecutable"])' \
    "$product/Info.plist")
  sha256sum "$product/$executable" >> "$evidence/$fixture-result.txt"
  llvm-readobj-18 --file-headers --macho-version-min "$product/$executable" | tee "$evidence/$fixture-macho.txt"
  if ! grep -Ei 'Platform: (iossimulator|7)([[:space:]]|$)' "$evidence/$fixture-macho.txt"; then
    failed=1
  fi
  if [[ "${XTOOL_BETA_RUNTIME:-false}" == true ]]; then
    grep -E 'SDK: 27[.]2$' "$evidence/$fixture-macho.txt"
    test "$executable" = QualificationProbe
    mkdir -p "fixtures/$fixture/xtool"
    mv "$product" "fixtures/$fixture/xtool/QualificationProbe.app"
    cp "$evidence/$fixture-macho.txt" "$RUNNER_TEMP/build-products.txt"
  fi
done
exit "$failed"
