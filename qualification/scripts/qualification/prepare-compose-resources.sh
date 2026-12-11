#!/usr/bin/env bash
set -euo pipefail

tool_dir=$(mktemp -d "$RUNNER_TEMP/compose-font.XXXXXX")
trap 'rm -rf "$tool_dir"' EXIT
python3 -m venv "$tool_dir"
"$tool_dir/bin/python" -m pip --disable-pip-version-check install --only-binary=:all: fonttools==4.61.1
font=fixtures/compose/shared/src/qualificationResources/composeResources/font/qualification_marker.ttf
SOURCE_DATE_EPOCH=1703980800 "$tool_dir/bin/python" scripts/qualification/compose-fixture-font.py "$font"
shasum -a 256 "$font"
