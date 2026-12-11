#!/usr/bin/env bash
# Install ios-on-linux agent skills into any workspace or agent skills directory.
# Usage:
#   ./scripts/install-skills.sh --dest .agents/skills
#   ./scripts/install-skills.sh --dest ~/.codex/skills
#   curl -fsSL https://raw.githubusercontent.com/ios-linux/ios-on-linux/main/scripts/install-skills.sh | bash -s -- --dest .agents/skills
set -euo pipefail

DEST=".agents/skills"
REF="main"
while [[ $# -gt 0 ]]; do
  case "$1" in
    --dest)
      DEST="$2"
      shift 2
      ;;
    --ref)
      REF="$2"
      shift 2
      ;;
    -h|--help)
      sed -n '2,7p' "$0"
      exit 0
      ;;
    *)
      echo "Unknown argument: $1" >&2
      exit 2
      ;;
  esac
done

SCRIPT_DIR=""
if [[ -n "${BASH_SOURCE[0]:-}" && -f "${BASH_SOURCE[0]}" ]]; then
  SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
fi

mkdir -p "$DEST"
if [[ -n "$SCRIPT_DIR" && -d "$SCRIPT_DIR/skills/ios-on-linux-setup" ]]; then
  for skill in ios-on-linux-setup macos-build-on-linux ios-build-and-run-on-linux; do
    rm -rf "$DEST/$skill"
    cp -a "$SCRIPT_DIR/skills/$skill" "$DEST/$skill"
  done
else
  tmp=$(mktemp -d "${TMPDIR:-/tmp}/ios-on-linux-skills.XXXXXX")
  trap 'rm -rf -- "$tmp"' EXIT
  curl -fsSL "https://github.com/ios-linux/ios-on-linux/archive/refs/heads/${REF}.tar.gz" | tar -xz -C "$tmp" --strip-components=1
  for skill in ios-on-linux-setup macos-build-on-linux ios-build-and-run-on-linux; do
    rm -rf "$DEST/$skill"
    cp -a "$tmp/skills/$skill" "$DEST/$skill"
  done
fi

echo "Installed ios-on-linux skills into $DEST:"
ls -1 "$DEST" | grep -E '^(ios-on-linux-setup|macos-build-on-linux|ios-build-and-run-on-linux)$'
