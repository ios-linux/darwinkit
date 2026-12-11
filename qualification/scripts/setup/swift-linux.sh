#!/usr/bin/env bash
set -euo pipefail

version=6.4.3
if [[ "${1:-}" != --verify-download ]] && swift --version | grep -q '^Swift version 6\.4\.3 '; then
  exit 0
fi
case "$(uname -m)" in
  x86_64) platform=ubuntu2404; suffix=ubuntu24.04 ;;
  aarch64) platform=ubuntu2404-aarch64; suffix=ubuntu24.04-aarch64 ;;
  *) exit 2 ;;
esac

work=$(mktemp -d "$RUNNER_TEMP/qualification-swift.XXXXXX")
trap 'rm -rf "$work"' EXIT
release="swift-$version-RELEASE"
archive="$release-$suffix.tar.gz"
url="https://download.swift.org/swift-$version-release/$platform/$release/$archive"
fingerprint=52BB7E3DE28A71BE22EC05FFEF80A866B47A981F
download=(curl --fail --silent --show-error --location --proto '=https' --proto-redir '=https' --retry 2)
"${download[@]}" --max-time 420 "$url" -o "$work/$archive"
"${download[@]}" --max-time 45 "$url.sig" -o "$work/$archive.sig"
mkdir -m 700 "$work/keyring"
gpg --batch --homedir "$work/keyring" --import "$GITHUB_WORKSPACE/manifests/swift-6-release-key.asc"
gpg --batch --homedir "$work/keyring" --status-fd 1 --verify "$work/$archive.sig" "$work/$archive" \
  > "$work/verification.txt"
awk -v key="$fingerprint" '$2 == "VALIDSIG" && ($3 == key || $12 == key) { print; match_key=1 } END { exit !match_key }' \
  "$work/verification.txt"
(cd "$work" && sha256sum "$archive")

destination="$RUNNER_TEMP/qualification-swift-$version"
mkdir -p "$work/toolchain"
tar --no-same-owner --no-same-permissions --strip-components=1 -xzf "$work/$archive" -C "$work/toolchain"
"$work/toolchain/usr/bin/swift" --version | grep '^Swift version 6\.4\.3 '
mv "$work/toolchain" "$destination"
printf '%s\n' "$destination/usr/bin" >> "$GITHUB_PATH"
