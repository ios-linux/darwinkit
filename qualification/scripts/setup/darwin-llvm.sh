#!/usr/bin/env bash
set -euo pipefail

sudo apt-get update -qq
sudo apt-get install -y --no-install-recommends clang-20 llvm-20 lld-20
bin=/usr/lib/llvm-20/bin
for tool in clang clang++ llvm-ar ld64.lld llvm-libtool-darwin llvm-strip dsymutil; do
  test -x "$bin/$tool"
done
echo "$bin" >> "$GITHUB_PATH"
