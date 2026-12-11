#!/usr/bin/env bash
set -euo pipefail

case "$(uname -m)" in
  x86_64) arch_suffix=x86_64; digest=652499a83fb316b0c13fb9f0caa83b7f6a8718b9b278fe7809b596e68e0b12e3 ;;
  aarch64) arch_suffix=aarch64; digest=6ceb294f6412afb06c9e40392676c35857988153bf61081a29bca5c5878c2449 ;;
  *) exit 1 ;;
esac
destination=$1
mkdir -p "$destination"
archive="$destination/toolset.tar.gz"
url="https://github.com/xtool-org/darwin-tools-linux-llvm/releases/download/v1.2.0/toolset-$arch_suffix.tar.gz"
if [[ -x /usr/bin/time ]]; then
  /usr/bin/time -v curl -fsSL --retry 2 --max-time 120 "$url" -o "$archive"
else
  curl -fsSL --retry 2 --max-time 120 "$url" -o "$archive"
fi
printf '%s  %s\n' "$digest" "$archive" | sha256sum -c
python3 -m tarfile --extract "$archive" "$destination" --filter data
