#!/usr/bin/env bash
set -euo pipefail
umask 077
tools="$RUNNER_TEMP/option-a-tools"
mkdir -p "$tools"/{xtool,bin}
export DOCKER_CONFIG
DOCKER_CONFIG=$(mktemp -d "$tools/login.XXXXXXXX")
trap 'rm -rf "$DOCKER_CONFIG"' EXIT
printf '%s' "$GH_TOKEN" | oras login ghcr.io -u "$GITHUB_ACTOR" --password-stdin
unset GH_TOKEN
resolve() {
  local repo="ghcr.io/ios-linux/qualification-$1-ci" ref=$2 digest
  [[ $ref == "$repo":* || $ref == "$repo"@* ]] || return 1
  [[ ${ref#"$repo"} =~ ^(:[A-Za-z0-9_][A-Za-z0-9_.-]{0,127}|@sha256:[0-9a-f]{64})$ ]] || return 1
  digest=$(oras resolve "$ref") || return 1
  [[ $digest =~ ^sha256:[0-9a-f]{64}$ ]] || return 1
  printf '%s@%s' "$repo" "$digest"
}
xtool=$(resolve xtool "$XTOOL_IMAGE")
oras manifest fetch "$xtool" > "$tools/manifest.json"
revision=$(jq -er '.annotations["org.opencontainers.image.revision"]' "$tools/manifest.json")
if [[ $revision != '280c93a8c2d8258a190359c17171e059df085c2b' ]]; then
  echo "xtool image revision $revision does not match required revision 280c93a8c2d8258a190359c17171e059df085c2b" >&2
  exit 1
fi
# Verify the source blobs for the pinned builder.
while read -r digest path; do
  curl -fsSL --retry 3 "https://raw.githubusercontent.com/ios-linux/xtool/$revision/$path" -o "$tools/source"
  echo "$digest  $tools/source" | sha256sum -c -
done < integrations/option-a/xtool-source.sha256
oras pull "$xtool" --output "$tools/xtool"
(
  cd "$tools/xtool"
  grep -Ex '[a-f0-9]{64}  xtool-x86_64.AppImage' SHA256SUMS | sha256sum -c -
  offset=$(python3 "$GITHUB_WORKSPACE/scripts/provenance/appimage-offset.py" xtool-x86_64.AppImage)
  unsquashfs -offset "$offset" -d extracted xtool-x86_64.AppImage >/dev/null
  rm xtool-x86_64.AppImage
)
cat > "$tools/bin/xtool" <<'WRAPPER'
#!/usr/bin/env bash
root="$RUNNER_TEMP/option-a-tools/xtool/extracted/usr"
export OPTION_A_HOST_LD_LIBRARY_PATH="${LD_LIBRARY_PATH:-}"
export LD_LIBRARY_PATH="$root/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
exec "$root/bin/xtool" "$@"
WRAPPER
chmod 755 "$tools/bin/xtool"
if [[ ${1:-} == --xtool-only ]]; then
  echo "$tools/bin" >> "$GITHUB_PATH"
  echo "XTOOL_REF=$xtool" >> "$GITHUB_ENV"
  exit 0
fi
sim=$(resolve x86sim "$X86SIM_IMAGE")
export X86SIM_CI_DIR="$tools/simulator"
python3 scripts/qualification/run-capabilities-qualify.py install --image "$sim" \
  --installer "$GITHUB_WORKSPACE/.deps/x86sim/ci/x86sim-ci.sh" --out "$tools/install"
# Resource children run outside xtool's AppImage library environment.
wrap_host_tool() {
  local name=$1 target=$2
  [[ -x $target ]]
  {
    echo '#!/usr/bin/env bash'
    echo 'if [[ -v OPTION_A_HOST_LD_LIBRARY_PATH ]]; then export LD_LIBRARY_PATH="$OPTION_A_HOST_LD_LIBRARY_PATH"; fi'
    printf 'exec %q "$@"\n' "$target"
  } > "$tools/bin/$name"
  chmod 755 "$tools/bin/$name"
}
wrap_host_tool x86sim "$X86SIM_CI_DIR/bin/x86sim"
if [[ ( $PHASE == app || $PHASE == device-ipa ) && $APP != veyra && $APP != nativecmpkit ]]; then
  pkg="$GITHUB_WORKSPACE/.deps/x86sim/tools/dev/actool"
  swift build --package-path "$pkg" --only-use-versions-from-resolved-file -c release --product actool
  bin=$(swift build --package-path "$pkg" -c release --show-bin-path)
  install -m755 "$bin/actool" "$tools/actool"
  wrap_host_tool actool "$tools/actool"
fi
printf '%s\n' "$tools/bin" >> "$GITHUB_PATH"
printf 'X86SIM=%s/bin/x86sim\nACTOOL=%s/bin/actool\nXTOOL_REF=%s\nSIM_REF=%s\n' \
  "$X86SIM_CI_DIR" "$tools" "$xtool" "$sim" >> "$GITHUB_ENV"
