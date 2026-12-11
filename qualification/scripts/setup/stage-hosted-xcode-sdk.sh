#!/usr/bin/env bash
set -euo pipefail
umask 077

input=$(mktemp -d "$RUNNER_TEMP/sdk-input.XXXXXX")
trap 'rm -rf -- "$input"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
cd "$input"
case "$SDK_INPUT" in
  registry)
    bash "$GITHUB_WORKSPACE/scripts/setup/receive-xcode-registry.sh" "$input"
    unset PACKAGE_AGE_IDENTITY GH_TOKEN
    ;;
  handoff)
    : "${SDK_HANDOFF_URL:?No short-lived SDK handoff configured}"
    curl --silent --show-error --fail --proto '=https' --max-time 120 \
      --output artifact.zip --url "$SDK_HANDOFF_URL"
    ;;
  *) echo "::error::Unsupported SDK input"; exit 1 ;;
esac
unzip -q artifact.zip xcode-sdk-input.tar.zst sdk.sha256
# The sealed store and earlier handoff use the same SDK archive format.
grep -Ex '[0-9a-f]{64}  (\./)?xcode-sdk-input.tar.zst' sdk.sha256 | sha256sum --check -
sudo install -d -o "$(id -u)" -g "$(id -g)" -m 0700 /mnt/qualification
mkdir /mnt/qualification/Xcode.app
/usr/bin/time -p tar --warning=no-unknown-keyword --zstd -xf xcode-sdk-input.tar.zst -C /mnt/qualification/Xcode.app
