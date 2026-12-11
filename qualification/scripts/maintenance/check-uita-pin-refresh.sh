#!/usr/bin/env bash
set -euo pipefail

if [[ $# != 1 || ! "$1" =~ ^[0-9a-f]{40}$ ]]; then
  printf 'Usage: %s <40-character lowercase UITA commit SHA>\n' "${0##*/}" >&2
  exit 2
fi

sha=$1
qualification_root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd -P)
patch="$qualification_root/integrations/ui-test-actions/x86sim-session.patch"
if [[ ! -s "$patch" ]]; then
  printf 'Cannot read patch: %s\n' "$patch" >&2
  exit 2
fi

# A caller's Git environment must not redirect the scratch index or objects.
while IFS= read -r var; do
  unset "$var"
done < <(git rev-parse --local-env-vars)

scratch=${RUNNER_TEMP:-${TMPDIR:-}}
if [[ -z "$scratch" ]] || ! scratch=$(cd -- "$scratch" && pwd -P); then
  printf 'Set RUNNER_TEMP or TMPDIR to an existing scratch directory.\n' >&2
  exit 2
fi
case "$scratch/" in
  "$qualification_root/"*|/tmp/*)
    printf 'Use a scratch directory outside the qualification checkout and /tmp.\n' >&2
    exit 2
    ;;
esac
work=$(mktemp -d "$scratch/uita-pin-refresh.XXXXXX") || exit 2
trap 'rm -rf -- "$work"' EXIT
if ! git init --quiet --template= -- "$work" ||
   ! git -C "$work" fetch --quiet --no-tags --depth=1 \
     https://github.com/ui-test-actions/ui-test-actions.git "$sha" ||
   [[ $(git -C "$work" rev-parse --verify 'FETCH_HEAD^{commit}') != "$sha" ]] ||
   ! git -C "$work" read-tree "$sha"; then
  printf 'Could not stage the exact upstream commit %s. Check the SHA and fetch access.\n' "$sha" >&2
  exit 2
fi

printf 'UITA candidate: %s\nPatch blob: %s\n' "$sha" "$(git -C "$work" hash-object --no-filters "$patch")"
if ! git -C "$work" apply --cached --check --whitespace=error "$patch"; then
  printf 'Patch does not apply cleanly to %s. Review the diagnostics before refreshing the pin.\n' "$sha" >&2
  exit 1
fi
printf 'Patch applies cleanly. Hosted fixture and real-guest evidence are still required.\n'
