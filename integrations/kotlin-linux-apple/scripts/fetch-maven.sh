#!/usr/bin/env bash
set -euo pipefail

# Both callers check the downloaded bytes against the release pins before use.
for repo in https://repo.maven.apache.org/maven2 https://maven-central.storage-download.googleapis.com/maven2; do
  if curl -fsSL --retry 5 --retry-all-errors --retry-delay 5 --retry-max-time 60 --connect-timeout 10 --max-time 180 "$repo/$1" -o "$2"; then
    exit 0
  fi
done
exit 1
