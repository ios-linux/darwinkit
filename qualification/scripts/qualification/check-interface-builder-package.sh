#!/usr/bin/env bash
set -euo pipefail

package=$1
report=$2
cd "$package"
storyboard=$(find . -type d -name 'QualificationScene.storyboardc' -print -quit)
nib=$(find . -name 'QualificationBadge.nib' -print -quit)
test -n "$storyboard"
test -n "$nib"
find "$storyboard" "$nib" -type f -print | sort | while IFS= read -r resource; do
  shasum -a 256 "$resource"
done | tee "$report"
test -s "$report"
