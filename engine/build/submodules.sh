#!/bin/sh
# submodules.sh [GIT-SUBMODULE-UPDATE-OPTION...] PATH...: git submodule update --init --recursive of PATH, without the
# nested submodules x86Sim's build never compiles (none of them is read by any build step; about 270 MB of checkout).
# Used by `make submodules` and CI (.github/workflows/engine-build.yml).
# A submodule is named by its name in its parent's .gitmodules (the setting reaches every nested `git submodule`).
set -e
cd "$(dirname "$0")/.."
skip=
for name in \
	src/external/dynarmic \
	src/external/xcbuild \
	src/external/swift-foundation src/external/swift-cmark src/external/swift-crypto src/external/swift-log \
	src/external/swift-runtime-headers src/external/OpenSwiftUI src/external/OpenAttributeGraph \
	src/external/OpenCombine src/external/OpenCoreGraphics src/external/OpenObservation src/external/OpenRenderBox \
	src/external/swift-system src/external/Quesa \
	overlays/AssetKit/vendor/AssetKit overlays/AssetKit/vendor/swift-png overlays/AssetKit/vendor/h \
	deps/indium \
	third-party/mruby third-party/neverbleed \
	catch biscuit oaknut dependencies/zycore
do
	skip="$skip -c submodule.$name.update=none"
done
# shellcheck disable=SC2086 # one word per -c option
exec git $skip submodule update --init --recursive "$@"
