#!/usr/bin/env bash
set -euo pipefail
umask 077

die() { printf 'Store cleanup manifest: %s\n' "$1" >&2; exit 1; }

operation=${1:?expected register or clean}
root=${2:?expected caller-owned root}
shift 2
temp=$(realpath -e -- "${RUNNER_TEMP:?}")
[[ "$root" == "$temp/"* && -d "$root" && $(realpath -e -- "$root") == "$root" ]] ||
  die 'Root must be a canonical directory below RUNNER_TEMP.'
[[ -O "$root" ]] || die 'Root must be owned by the caller.'
manifest="$root/.cleanup-manifest"
[[ ! -L "$manifest" && ( ! -e "$manifest" || -f "$manifest" ) ]] ||
  die 'Manifest must be a regular file.'

validate_names() {
  local name
  for name in "$@"; do
    [[ "$name" =~ ^[a-zA-Z0-9][a-zA-Z0-9._-]*$ ]] ||
      die 'Entries must be direct children with simple names.'
  done
}

case "$operation" in
  register)
    (( $# > 0 )) || die 'Provide at least one entry.'
    validate_names "$@"
    printf '%s\n' "$@" >> "$manifest"
    ;;
  clean)
    entries=()
    if [[ -f "$manifest" ]]; then
      mapfile -t entries < "$manifest"
    fi
    validate_names "${entries[@]}" "$@"
    if (( $# > 0 )); then
      for name in "$@"; do
        grep -Fxq -- "$name" "$manifest" || die 'Entry was not registered.'
      done
      entries=("$@")
    fi
    status=0
    for name in "${entries[@]}"; do
      target="$root/$name"
      if ! rm -rf --one-file-system -- "$target" || [[ -e "$target" || -L "$target" ]]; then
        printf '::error::Store cleanup could not remove registered entry %s\n' "$name" >&2
        status=1
      fi
    done
    exit "$status"
    ;;
  *) die 'Expected register or clean.' ;;
esac
