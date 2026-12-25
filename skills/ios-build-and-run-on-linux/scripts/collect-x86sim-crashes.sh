#!/usr/bin/env bash
# Collect the crash reports an x86sim app run produced, and only those.
#
# Usage: collect-x86sim-crashes.sh --since MARKER --bundle-id ID --out DIR [--data DIR] [--fail-on-app-crash]
#
# `touch MARKER` right before `x86sim --phone NAME launch ID`, then run this after the run.
# A plain `find "$X86SIM_DATA" -name '*.ips'` is wrong: the x86sim release puts its own test fixtures
# (DemoApp crash.ips / weird.ips, bundle dev.omarchy.demoapp) in that tree, so every run would look
# like a crash (ios-linux/darwinkit#12). This script copies a report only if it is
#   - a regular *.ips / *.crash file under --data (default $X86SIM_DATA), modified after MARKER, and
#   - not byte-identical to a report shipped inside the x86sim AppImage ($X86SIM_APPIMAGE_DIR).
# Each copied report is classified as `app` (its header names --bundle-id) or `other` (another
# process, e.g. SpringBoard or a daemon). DIR/crash-reports/summary.tsv lists them.
# Exit status: 0, or 1 with --fail-on-app-crash when an `app` report was found; 2 on usage errors.
set -euo pipefail

usage() { sed -n '4p' "$0" | sed 's/^# //' >&2; exit 2; }

marker="" bundle_id="" out="" data="${X86SIM_DATA:-}" fail_on_app_crash=0
while (($#)); do
  case "$1" in
    --since) marker="${2:?}"; shift 2 ;;
    --bundle-id) bundle_id="${2:?}"; shift 2 ;;
    --out) out="${2:?}"; shift 2 ;;
    --data) data="${2:?}"; shift 2 ;;
    --fail-on-app-crash) fail_on_app_crash=1; shift ;;
    *) usage ;;
  esac
done
[[ -n "$marker" && -n "$bundle_id" && -n "$out" && -n "$data" ]] || usage
[[ -e "$marker" ]] || { echo "collect-x86sim-crashes: marker $marker does not exist (touch it before launch)" >&2; exit 2; }
# Strip trailing slashes BEFORE pruning subdirs and computing relative paths.
while [[ "$data" == */ && "$data" != "/" ]]; do
  data="${data%/}"
done

reports="$out/crash-reports"
mkdir -p "$reports"
summary="$reports/summary.tsv"
printf 'kind\tsource\tcopied_as\n' > "$summary"

# Hashes of the reports bundled with x86sim itself (test fixtures), so they never count as a crash.
declare -A bundled=()
if [[ -n "${X86SIM_APPIMAGE_DIR:-}" && -d "$X86SIM_APPIMAGE_DIR" ]]; then
  while IFS= read -r -d '' file; do
    bundled["$(sha256sum < "$file" | cut -d' ' -f1)"]="${file#"$X86SIM_APPIMAGE_DIR"/}"
  done < <(find "$X86SIM_APPIMAGE_DIR" -type f \( -name '*.ips' -o -name '*.crash' \) -print0 2>/dev/null)
fi

# .ips: JSON header line with "bundleID":"<id>"; .crash: "Identifier:   <id>".
# shellcheck disable=SC2016  # the $ in the sed bracket expression is a literal regex character
id_re=$(printf '%s' "$bundle_id" | sed 's/[][\.*^$()+?{}|/]/\\&/g')
header_re="\"bundleID\"[[:space:]]*:[[:space:]]*\"${id_re}\"|^Identifier:[[:space:]]+${id_re}[[:space:]]*$"

app=0 other=0 skipped=0
if [[ -d "$data" ]]; then
  while IFS= read -r -d '' file; do
    digest=$(sha256sum < "$file" | cut -d' ' -f1)
    if [[ -n "${bundled[$digest]:-}" ]]; then
      echo "collect-x86sim-crashes: skipping bundled x86sim fixture ${file} (= ${bundled[$digest]})" >&2
      skipped=$((skipped + 1))
      continue
    fi
    rel="${file#"$data"/}"
    copied="${rel//\//__}"
    cp -f -- "$file" "$reports/$copied"
    if head -n 60 -- "$file" | grep -Eq -- "$header_re"; then
      kind=app; app=$((app + 1))
    else
      kind=other; other=$((other + 1))
    fi
    printf '%s\t%s\t%s\n' "$kind" "$rel" "$copied" >> "$summary"
  done < <(find "$data" \
    \( -path "$data/runtimes" -o -path "$data/applesim" -o -path "$data/downloads" -o -path "$data/cache" \) -prune \
    -o -type f \( -name '*.ips' -o -name '*.crash' \) -newer "$marker" -print0 2>/dev/null)
fi

echo "collect-x86sim-crashes: ${app} report(s) from ${bundle_id}, ${other} from other processes," \
  "${skipped} bundled fixture(s) ignored -> ${reports}"
if ((fail_on_app_crash && app > 0)); then
  echo "::error::${bundle_id} crashed: ${app} crash report(s) in ${reports} (see summary.tsv)"
  exit 1
fi
