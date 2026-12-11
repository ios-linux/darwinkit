"""Generate a unified diff against the pinned KiraBot checkout, without editing it."""
from pathlib import Path
from difflib import unified_diff
import sys

root = Path(sys.argv[1]) / "core/database"
def edit(path, pairs):
    source = (root/path).read_text()
    updated = source
    for old, new in pairs:
        if updated.count(old) != 1:
            sys.exit(f"{path}: producer changed; inspect before adapting")
        updated = updated.replace(old, new)
    rel = "core/database/" + path
    return "".join(unified_diff(source.splitlines(True), updated.splitlines(True), "a/"+rel, "b/"+rel))

patch = edit("build.gradle.kts", [
    ('onlyIf { System.getProperty("os.name").startsWith("Mac") }', '''val xtoolTarget = providers.environmentVariable("XTOOL_KONAN_TARGET")
    val xtoolSdk = providers.environmentVariable("SDKROOT")
    inputs.property("xtoolTarget", xtoolTarget.orElse(""))
    inputs.property("xtoolSdk", xtoolSdk.orElse(""))
    inputs.property("xtoolIdentity", providers.environmentVariable("XTOOL_INPUT_DIGEST").orElse(""))
    onlyIf { System.getProperty("os.name").startsWith("Mac") || xtoolTarget.isPresent }'''),
])
patch += edit("native/build-sqlite3mc.sh", [
    ('[[ -f "$stamp" ]] && exit 0', '[[ -z "${XTOOL_KONAN_TARGET:-}" && -f "$stamp" ]] && exit 0'),
    ('build iosSimulatorArm64 iphonesimulator', '''if [[ -n "${XTOOL_KONAN_TARGET:-}" ]]; then
  : "${XTOOL_INPUT_DIGEST:?toolchain and SDK content digest required}"
  case "$XTOOL_KONAN_TARGET" in
    ios_arm64) name=iosArm64 ;;
    ios_simulator_arm64) name=iosSimulatorArm64 ;;
    ios_x64) name=iosX64 ;;
    *) exit 2 ;;
  esac
  dest="$out/$name"
  mkdir -p "$dest"
  "${XTOOL_NATIVE_TOOL:?}" clang-c -c "$source_file" -o "$dest/sqlite3mc.o" "${flags[@]}"
  symbols=$("$LLVM_HOME/bin/llvm-nm" --defined-only --extern-only --just-symbol-name "$dest/sqlite3mc.o")
  if awk '/^_+(crypto_|sodium_)/ { bad=1 } END { exit !bad }' <<< "$symbols"; then
    echo "Unexpected unnamespaced crypto symbol in selected slice" >&2
    exit 1
  fi
  tmp=$(mktemp -d "$dest/.archive.XXXXXX")
  trap 'rm -rf "$tmp"' EXIT
  "$LLVM_HOME/bin/llvm-ar" rcs "$tmp/libsqlite3mc.a" "$dest/sqlite3mc.o"
  mv "$tmp/libsqlite3mc.a" "$dest/libsqlite3mc.a"
  exit 0
fi

build iosSimulatorArm64 iphonesimulator'''),
])
sys.stdout.write(patch)
