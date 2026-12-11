#!/usr/bin/env bash
set -euo pipefail

destination=$1
[[ "$PACKAGE_REGISTRY_REF" =~ ^ghcr\.io/ios-linux/(qualification-xcode-[0-9a-z._-]+|qualification-components-[0-9]+)@sha256:[0-9a-f]{64}$ ]]
: "${PACKAGE_AGE_IDENTITY:?No age decryption identity configured}"

start_epoch=$(date +%s)
umask 077
mkdir -p -- "$destination"
cd -- "$destination"
work=$(mktemp -d "$PWD/.receive-xcode.XXXXXX")
trap 'rm -rf -- "$work"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
mkdir -- "$work/tmp"
export TMPDIR="$work/tmp"
printf '%s\n' "$PACKAGE_AGE_IDENTITY" > "$work/identity.txt"
unset PACKAGE_AGE_IDENTITY

package=${PACKAGE_REGISTRY_REF#ghcr.io/ios-linux/}
test "$(gh api "orgs/ios-linux/packages/container/${package%@*}" --jq .visibility)" = private
setup="$GITHUB_WORKSPACE/scripts/setup"
bash "$setup/qualification-age.sh" "$work/tools"
printf '%s' "$GH_TOKEN" | oras login --registry-config "$work/registry.json" \
  --username "$GITHUB_ACTOR" --password-stdin ghcr.io
unset GH_TOKEN
oras pull --registry-config "$work/registry.json" --output "$work" "$PACKAGE_REGISTRY_REF"
bash "$setup/decrypt-xcode-component.sh" "$work/tools/age/age" "$work/identity.txt" \
  "$work/inputs.zip.age" "$PWD/artifact.zip"
end_epoch=$(date +%s)
printf 'store_receive_seconds=%d ref=%s\n' "$((end_epoch - start_epoch))" "$PACKAGE_REGISTRY_REF" >&2
