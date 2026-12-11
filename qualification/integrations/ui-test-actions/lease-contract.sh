#!/usr/bin/env bash
set -euo pipefail
umask 077
mode=$1 output=$2 driver=$3
shift 3
work=$(mktemp -d "$RUNNER_TEMP/uita-pair.XXXXXX")
trap 'rm -rf "$work"' EXIT
cp -a .deps/ui-test-actions "$work/source"
adapter="$PWD/integrations/ui-test-actions"
git -C "$work/source" apply "$adapter/x86sim-session.patch"
cp "$adapter/ios_x86sim.py" "$work/source/"
python3 -m venv "$work/venv"
export PATH="$work/venv/bin:$PATH" PYTHONPATH="$work/source"
python -m pip install --disable-pip-version-check Pillow==12.2.0
python "$adapter/test-lease-controls.py"
python "$adapter/lease-contract.py" "$work/source" "$work/leases" "$output" "$driver" "$mode" "$@"
