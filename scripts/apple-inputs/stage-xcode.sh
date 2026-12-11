#!/usr/bin/env bash
# darwinkit: receive the private Apple inputs and unpack Xcode.app (the SDK subset) at XCODE_APP (default
# /mnt/darwinkit/Xcode.app). XcodeSystemResources.pkg is left at $DARWINKIT_INPUTS_DIR/XcodeSystemResources.pkg when
# KEEP_SYSTEM_RESOURCES=true (x86sim ctl xip applesim). Everything is private to the job (umask 077) and removed by
# scripts/apple-inputs/cleanup.sh.
set -euo pipefail
umask 077
XCODE_APP=${XCODE_APP:-/mnt/darwinkit/Xcode.app}
root=$(dirname "$XCODE_APP")
here=$(cd "$(dirname "$0")" && pwd)
sudo install -d -o "$(id -u)" -g "$(id -g)" -m 0700 "$root"
inputs="$root/inputs"
bash "$here/receive.sh" "$inputs"
cd "$inputs"
unzip -q artifact.zip
rm -f artifact.zip
grep -Ex '[0-9a-f]{64}  (\./)?xcode-sdk-input.tar.zst' sdk.sha256 | sha256sum --check -
grep -Ex '[0-9a-f]{64}  (\./)?XcodeSystemResources.pkg' package.sha256 | sha256sum --check -
mkdir -p "$XCODE_APP"
tar --warning=no-unknown-keyword --zstd -xf xcode-sdk-input.tar.zst -C "$XCODE_APP"
rm -f xcode-sdk-input.tar.zst
[[ "${KEEP_SYSTEM_RESOURCES:-false}" == true ]] || rm -f XcodeSystemResources.pkg
{
  echo "XCODE_APP=$XCODE_APP"
  echo "DARWINKIT_INPUTS_DIR=$inputs"
} >> "${GITHUB_ENV:-/dev/null}"
jq -c . manifest.json
