#!/usr/bin/env bash
# darwinkit: put the swift.org Linux toolchain that matches the staged Xcode on PATH (GitHub Actions).
#   swift-linux.sh [VERSION]
# VERSION defaults to the Swift that built the staged SDK's Swift.swiftinterface ($XCODE_APP), e.g. 6.3.2 for an
# Xcode 26 SDK: the Darwin SDK's interfaces and x86Sim's Swift Build pair with that compiler (Swift 6.3 <-> Xcode 26,
# 6.4 <-> Xcode 27). The archive is verified with the Swift 6.x release key (swift-release-key.asc, fingerprint
# below) before it is used; a patch release swift.org never published falls back to the newest one before it.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
version=${1:-}
if [[ -z "$version" ]]; then
  : "${XCODE_APP:?XCODE_APP (scripts/apple-inputs/stage-xcode.sh) or a VERSION argument}"
  iface=$(find "$XCODE_APP/Contents/Developer/Platforms/iPhoneSimulator.platform/Developer/SDKs" -path '*/usr/lib/swift/Swift.swiftmodule/*.swiftinterface' -print -quit)
  [[ -n "$iface" ]] || { echo "swift-linux: no Swift.swiftinterface in the staged SDK" >&2; exit 1; }
  version=$(sed -n 's|^// swift-compiler-version: Apple Swift version \([0-9][0-9.]*\).*|\1|p' "$iface" | head -1)
  [[ -n "$version" ]] || { echo "swift-linux: no swift-compiler-version in $iface" >&2; exit 1; }
  # Apple's interface names its own patch level (6.3.2.1 ...): the open-source release is X.Y.Z
  version=$(cut -d. -f1-3 <<< "$version")
fi
[[ "$version" =~ ^6\.[0-9]+(\.[0-9]+)?$ ]] || { echo "swift-linux: unsupported version $version" >&2; exit 1; }
if swift --version 2>/dev/null | grep -q "^Swift version $version "; then
  echo "Swift $version already on PATH"
  exit 0
fi
case "$(uname -m)" in
  x86_64) platform=ubuntu2404; suffix=ubuntu24.04 ;;
  aarch64) platform=ubuntu2404-aarch64; suffix=ubuntu24.04-aarch64 ;;
  *) exit 2 ;;
esac
url_for() { echo "https://download.swift.org/swift-$1-release/$platform/swift-$1-RELEASE/swift-$1-RELEASE-$suffix.tar.gz"; }
candidate=$version
while ! curl -fsIL --max-time 30 -o /dev/null "$(url_for "$candidate")"; do
  IFS=. read -r major minor patch <<< "$candidate"
  if [[ -n "${patch:-}" && "$patch" -gt 0 ]]; then
    patch=$((patch - 1))
    candidate=$major.$minor
    if [[ $patch -gt 0 ]]; then candidate=$candidate.$patch; fi
  else
    echo "swift-linux: swift.org publishes no Swift $version (or earlier $major.$minor) for $platform" >&2
    exit 1
  fi
done
[[ "$candidate" == "$version" ]] || echo "::notice::swift.org has no Swift $version for Linux; using $candidate"
work=$(mktemp -d "${RUNNER_TEMP:?}/darwinkit-swift.XXXXXX")
trap 'rm -rf "$work"' EXIT
url=$(url_for "$candidate")
archive=${url##*/}
fingerprint=52BB7E3DE28A71BE22EC05FFEF80A866B47A981F
download=(curl --fail --silent --show-error --location --proto '=https' --proto-redir '=https' --retry 2)
"${download[@]}" --max-time 600 "$url" -o "$work/$archive"
"${download[@]}" --max-time 60 "$url.sig" -o "$work/$archive.sig"
mkdir -m 700 "$work/keyring"
gpg --batch --homedir "$work/keyring" --import "$here/swift-release-key.asc" 2>/dev/null
gpg --batch --homedir "$work/keyring" --status-fd 1 --verify "$work/$archive.sig" "$work/$archive" > "$work/verify.txt" 2>/dev/null
awk -v key="$fingerprint" '$2 == "VALIDSIG" && ($3 == key || $12 == key) { found = 1 } END { exit !found }' "$work/verify.txt"
(cd "$work" && sha256sum "$archive")
dest="$RUNNER_TEMP/darwinkit-swift-$candidate"
mkdir -p "$work/toolchain"
tar --no-same-owner --no-same-permissions --strip-components=1 -xzf "$work/$archive" -C "$work/toolchain"
"$work/toolchain/usr/bin/swift" --version
rm -rf "$dest"
mv "$work/toolchain" "$dest"
echo "$dest/usr/bin" >> "${GITHUB_PATH:-/dev/null}"
echo "DARWINKIT_SWIFT_VERSION=$candidate" >> "${GITHUB_ENV:-/dev/null}"
