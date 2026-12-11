#!/usr/bin/env bash
set -euo pipefail

directory=$1
version=1.4.0
case "$(uname -s)/$(uname -m)" in
  Darwin/arm64)
    platform=darwin-arm64
    checksum=4df1e454ac5385da12332df159e74c1c834cd59aac80dc084d0dcac3a9ce4876
    ;;
  Linux/x86_64)
    platform=linux-amd64
    checksum=63d2f666efd5456eff86c956449ecb322f2b6eb6c5a5af4714ebb318650867cd
    ;;
  Linux/aarch64)
    platform=linux-arm64
    checksum=2d6f8a8c3eb30f365103993601a71fce71e57eeccf6a4c43c42192f899eab436
    ;;
  *) echo "No pinned age build for this host" >&2; exit 1 ;;
esac
archive="age-v$version-$platform.tar.gz"
mkdir -p "$directory"
cd "$directory"
trap 'rm -f "$archive"' EXIT
curl --fail --silent --show-error --location --proto '=https' --proto-redir '=https' \
  --retry 2 --max-time 60 -o "$archive" \
  "https://github.com/FiloSottile/age/releases/download/v$version/$archive"
printf '%s  %s\n' "$checksum" "$archive" | shasum -a 256 -c
tar -xzf "$archive" age/age age/age-keygen
