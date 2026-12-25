#!/usr/bin/env bash
set -euo pipefail

artifact=$1
dest=$2
expected_sha=${3:-}

mkdir -p "$(dirname "$dest")"

cache_dir=""
if [[ -n "${KOTLIN_MAVEN_CACHE:-}" ]]; then
  case "${KOTLIN_MAVEN_CACHE,,}" in
    0|none|false|off) cache_dir="" ;;
    *) cache_dir="$KOTLIN_MAVEN_CACHE" ;;
  esac
elif [[ -n "${XTOOL_WORK:-}" ]]; then
  cache_dir="$XTOOL_WORK/.maven-cache"
fi

if [[ -n "$expected_sha" && -f "$dest" ]]; then
  if printf '%s  %s\n' "$expected_sha" "$dest" | sha256sum -c - >/dev/null 2>&1; then
    exit 0
  fi
  rm -f -- "$dest"
fi

cache_file=""
if [[ -n "$expected_sha" && -n "$cache_dir" ]]; then
  cache_file="$cache_dir/$artifact"
  if [[ -f "$cache_file" ]]; then
    if printf '%s  %s\n' "$expected_sha" "$cache_file" | sha256sum -c - >/dev/null 2>&1; then
      part="${dest}.$$.part"
      cp -f -- "$cache_file" "$part"
      mv -f -- "$part" "$dest"
      exit 0
    fi
    rm -f -- "$cache_file"
  fi
fi

part="${dest}.$$.part"
cleanup() { rm -f -- "$part"; }
trap cleanup EXIT

# Both callers check the downloaded bytes against the release pins before use.
for repo in https://repo.maven.apache.org/maven2 https://maven-central.storage-download.googleapis.com/maven2; do
  if curl -fsSL --retry 5 --retry-all-errors --retry-delay 5 --retry-max-time 60 --connect-timeout 10 --max-time 180 "$repo/$artifact" -o "$part"; then
    if [[ -n "$expected_sha" ]] && ! printf '%s  %s\n' "$expected_sha" "$part" | sha256sum -c - >/dev/null 2>&1; then
      rm -f -- "$part"
      echo "fetch-maven.sh: SHA-256 mismatch for $artifact from $repo" >&2
      exit 1
    fi
    mv -f -- "$part" "$dest"
    if [[ -n "$cache_file" ]]; then
      mkdir -p "$(dirname "$cache_file")"
      cpart="${cache_file}.$$.part"
      if cp -f -- "$dest" "$cpart" 2>/dev/null; then
        mv -f -- "$cpart" "$cache_file" 2>/dev/null || rm -f -- "$cpart"
      fi
    fi
    trap - EXIT
    exit 0
  fi
  rm -f -- "$part"
done
exit 1
