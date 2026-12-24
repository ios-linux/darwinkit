#!/usr/bin/env bash
set -euo pipefail
[[ ${GITHUB_ACTIONS:-} == true ]]
base=$(cd "$(dirname "$0")/.." && pwd)
case "$KOTLIN_VERSION" in
  2.2.21) commit=2146684dcba708e5a304758b41a9e4ec9c7eff71 ;;
  2.4.10) commit=5687445832cd835b4509b9fbc264cdf1a8201093 ;;
  2.4.20) commit=890ac1d94fdb80eb85f0eeb5be5e4352df987b2f ;;
  2.4.21) commit=9180ce6a7a7d3627f88b424717583f28ddca052d ;;
  2.5.0-Beta2) commit=071abf683c83fa8b2a7d1f9ebf4675ae05f7dfd5 ;;
  2.5.0) commit=9e595e8c8769c928d75875e38cf9daa27f10105e ;;
  *) exit 2 ;;
esac
sources="$XTOOL_WORK/src/native/utils/src/org/jetbrains/kotlin/konan/target"
mkdir -p "$sources"
raw="https://raw.githubusercontent.com/JetBrains/kotlin/$commit/native/utils/src/org/jetbrains/kotlin/konan/target"
curl -fsSL --retry 3 "$raw/Apple.kt" -o "$sources/Apple.kt"
curl -fsSL --retry 3 "$raw/HostManager.kt" -o "$sources/HostManager.kt"
curl -fsSL --retry 3 "$raw/ClangArgs.kt" -o "$sources/ClangArgs.kt"
case "$KOTLIN_VERSION" in
  2.2.21)
    clang_args_sha=1db87b65c6ebaebb18fe9a0cedecc15e567effb424970b0e4fafdbff57de2adb
    apple_sha=5bfe25797857c6f751ff21d37bb89dfacb25a0c91dfd31722ed2d92cfa16d0ff
    host_manager_sha=8d5abc69b03e1854a856670e903066797db7cbc23e491ce65fab4ef57749bd24
    ;;
  2.4.10)
    clang_args_sha=fd48656faaf5d2c2c665d928cea2d0860b43a37de75ec7997e5e4950eea04eca
    apple_sha=79c1fd6f37c9b83cb9dd643a1a30d262532cfebfd143e474f9d47cd62797ed62
    host_manager_sha=acc6c767c189f8989ccf24d5623239e051bc670d01772a048958a42fd96192f2
    ;;
  2.4.20|2.4.21)
    clang_args_sha=81daa6cd6d0b4b9ca6864c4b38cbb0bc29ab43e564753585426181861a63e77d
    apple_sha=79c1fd6f37c9b83cb9dd643a1a30d262532cfebfd143e474f9d47cd62797ed62
    host_manager_sha=acc6c767c189f8989ccf24d5623239e051bc670d01772a048958a42fd96192f2
    ;;
  2.5.0-Beta2|2.5.0)
    clang_args_sha=6415eb395f1b5be710b333b353271749d70ee6dda1790934f140b23caf991b70
    apple_sha=bb92a130baca891f43348625738e49891e752f36aacf805010e3308d4402693d
    host_manager_sha=5c70bf62fa03b3cb1428acc6810e27cba082b6f1f792ed05105095499e88d6b7
    ;;
esac
cat <<EOF | sha256sum --check -
$clang_args_sha  $sources/ClangArgs.kt
$apple_sha  $sources/Apple.kt
$host_manager_sha  $sources/HostManager.kt
EOF
(cd "$XTOOL_WORK/src" && patch --batch --fuzz=0 -p1 < "$base/kotlin-$KOTLIN_VERSION.patch")
(cd "$XTOOL_WORK/src" && patch --batch --fuzz=0 -p1 < "$base/xtool-libclang.patch")
python3 "$base/patch-compiler/compile.py"
