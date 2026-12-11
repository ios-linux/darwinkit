#!/usr/bin/env bash
set -euo pipefail

# The Ubuntu 24.04 libimobiledevice package lacks the subscription API used by
# x86Sim's pinned xtool fork. Build the upstream dependencies on the runner.
sudo apt-get update -qq
sudo apt-get install -y --no-install-recommends autoconf automake libtool \
  libcurl4-openssl-dev libssl-dev libusb-1.0-0-dev liblzma-dev \
  libheif-examples libheif-plugin-libde265 librsvg2-bin poppler-utils python3-pil \
  mesa-vulkan-drivers vulkan-tools
prefix="$RUNNER_TEMP/imobiledevice"
work=$(mktemp -d "$RUNNER_TEMP/imobiledevice-source.XXXXXX")
trap 'rm -rf "$work"' EXIT
export PKG_CONFIG_PATH="$prefix/lib/pkgconfig${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}"
export LD_LIBRARY_PATH="$prefix/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
while read -r repository release commit; do
  git clone --quiet --depth 1 --branch "$release" \
    "https://github.com/libimobiledevice/$repository.git" "$work/$repository"
  (
    cd "$work/$repository"
    actual=$(git rev-parse HEAD)
    if [[ "$actual" != "$commit" ]]; then
      printf 'Unexpected commit for %s %s: %s\n' "$repository" "$release" "$actual" >&2
      exit 1
    fi
    printf 'Building %s %s at %s\n' "$repository" "$release" "$actual"
    ./autogen.sh --prefix="$prefix" --without-cython
    make -j"$(nproc)"
    make install
  )
done <<'RELEASES'
libplist 2.8.1 678b1a34693b86ae1787fa470dcb7203ffd0ef3f
libimobiledevice-glue 1.3.3 ecc0f1ba4fca96f3d7ef060b6c53f2e0bcfe829f
libtatsu 1.1.1 726b6fa32fc86d56c9022b260df2de525a444aea
libusbmuxd 2.1.1 adf9c22b9010490e4b55eaeb14731991db1c172c
libimobiledevice 1.4.0 149f7623c672c1fa73122c7119a12bfc0012f2ac
RELEASES
pkg-config --modversion libimobiledevice-1.0
printf 'PKG_CONFIG_PATH=%s\nLD_LIBRARY_PATH=%s\n' "$PKG_CONFIG_PATH" "$LD_LIBRARY_PATH" >> "$GITHUB_ENV"
