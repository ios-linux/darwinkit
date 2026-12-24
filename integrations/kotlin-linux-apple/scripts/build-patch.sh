#!/usr/bin/env bash
set -euo pipefail
[[ ${GITHUB_ACTIONS:-} == true ]]
base=$(cd "$(dirname "$0")/.." && pwd)
case "$KOTLIN_VERSION" in
  2.2.21) rev=2146684dcba708e5a304758b41a9e4ec9c7eff71 ;;
  2.4.10) rev=5687445832cd835b4509b9fbc264cdf1a8201093 ;;
  2.4.20) rev=890ac1d94fdb80eb85f0eeb5be5e4352df987b2f ;;
  2.4.21) rev=9180ce6a7a7d3627f88b424717583f28ddca052d ;;
  2.5.0-Beta2) rev=071abf683c83fa8b2a7d1f9ebf4675ae05f7dfd5 ;;
  2.5.0) rev=9e595e8c8769c928d75875e38cf9daa27f10105e ;;
  *) exit 2 ;;
esac
mkdir -p "$XTOOL_WORK"
cd "$XTOOL_WORK"
git init -q kotlin
git -C kotlin fetch --depth 1 https://github.com/JetBrains/kotlin "$rev"
git -C kotlin checkout --detach FETCH_HEAD
cd kotlin
[[ $(git rev-parse HEAD) == "$rev" ]]
git apply "$base/kotlin-$KOTLIN_VERSION.patch"
git apply "$base/xtool-libclang.patch"
./gradlew --no-daemon -I "$base/scripts/export.init.gradle" :native:kotlin-native-utils:exportXtoolUtils
