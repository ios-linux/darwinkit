#!/usr/bin/env bash
# Wave P (E18 / FEAT-P-REL): Build ultra-lean `darwinkit-cli` Linux tarball (<= 45 MB).
#
# Contains ONLY the build/sign/package/symbolication CLI tools (`darwinkit`, `x86sim` host CLI,
# `xtool`, `actool`, `rcodesign`) with ZERO simulator runtime (no Darling, no Lavapipe, no mtlvk,
# no WebInspector, no guest shims, no ipsw/7zz) — cutting build-only Linux CI downloads by ~85%
# compared to the full 264 MB unified AppImage!
#
# Usage:
#   engine/build/release/cli-bundle.sh [OUT_DIR] [--out DIR] [--version VER] [--xtool-appdir DIR] \
#       [--x86sim-bin PATH] [--pkgtools-bin PATH] [--shim-bin PATH] [--arch x86_64|arm64] \
#       [--build | --no-build] [--max-mb 45] [--no-budget-fail]
#
# Outputs:
#   <OUT>/darwinkit-cli-<VERSION>-linux-<ARCH>.tar.zst
#   <OUT>/darwinkit-cli-<VERSION>-linux-<ARCH>.tar.zst.sha256
set -euo pipefail

ENGINE_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
REPO_ROOT="$(cd "$ENGINE_ROOT/.." && pwd)"

OUT="${OUT:-${OUT_DIR:-$ENGINE_ROOT/build/release/out}}"
VERSION="${VERSION:-$(git -C "$REPO_ROOT" describe --tags --always --dirty 2>/dev/null || echo 0.0.0-dev)}"
XTOOL_APPDIR="${XTOOL_APPDIR:-}"
XTOOL_VERSION="${XTOOL_VERSION:-}"
X86SIM_BIN="${X86SIM_BIN:-}"
PKGTOOLS_BIN="${PKGTOOLS_BIN:-}"
SHIM_BIN="${SHIM_BIN:-}"
ARCH="${ARCH:-$(uname -m)}"
ZSTD_LEVEL="${ZSTD_LEVEL:-19}"
CLI_BUNDLE_MAX_MB="${CLI_BUNDLE_MAX_MB:-45}"
CLI_BUNDLE_ENFORCE_BUDGET="${CLI_BUNDLE_ENFORCE_BUDGET:-1}"
CLI_BUNDLE_AUTO_BUILD="${CLI_BUNDLE_AUTO_BUILD:-1}"
SOURCE_DATE_EPOCH="${SOURCE_DATE_EPOCH:-$(git -C "$REPO_ROOT" log -1 --format=%ct 2>/dev/null || echo 1704067200)}"
RCS_VER="${RCS_VER:-0.29.0}"
# Pinned SHA-256 checksums matching engine/tools/dev/pins.toml ([rcodesign] 0.29.0).
RCS_SHA_X86_64="dbe85cedd8ee4217b64e9a0e4c2aef92ab8bcaaa41f20bde99781ff02e600002"
RCS_SHA_ARM64="4af92c87ddf52f5f2d1258a3b4e56c7dcb8f1b2468df744976c5f139e031961f"
RCS_SHA="${RCS_SHA:-}"
RCS_BIN="${RCS_BIN:-}"
SKIP_RCODESIGN="${SKIP_RCODESIGN:-0}"

usage() {
  cat <<'EOF'
Usage: cli-bundle.sh [OUT_DIR] [options]
  OUT_DIR                Optional positional output directory (alias for --out)
  --out DIR              Output directory (default: $OUT / $OUT_DIR / engine/build/release/out)
  --version VER          Release version (default: $VERSION or git describe)
  --xtool-appdir DIR     Unpacked xtool AppDir containing usr/bin/xtool (optional)
  --x86sim-bin PATH      Built x86sim launcher binary (auto-discovered or built with cargo)
  --pkgtools-bin PATH    Optional darwinkit-pkgtools binary
  --shim-bin PATH        Optional darwinkit-shim binary
  --rcodesign-bin PATH   Pre-staged rcodesign binary (skips network download)
  --skip-rcodesign       Do not fetch rcodesign (offline/unit-test staging)
  --build                Allow building missing x86sim via cargo (default when cargo available)
  --no-build             Fail instead of invoking cargo if x86sim binary is missing
  --arch ARCH            Target arch: x86_64 or arm64 (default: host uname -m)
  --max-mb N             Maximum compressed archive budget in MiB (default: 45)
  --no-budget-fail       Warn instead of failing if archive exceeds --max-mb
  -h, --help             Show this help
EOF
}

POS_OUT=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --out) OUT="$2"; shift 2 ;;
    --version) VERSION="$2"; shift 2 ;;
    --xtool-appdir) XTOOL_APPDIR="$2"; shift 2 ;;
    --x86sim-bin) X86SIM_BIN="$2"; shift 2 ;;
    --pkgtools-bin) PKGTOOLS_BIN="$2"; shift 2 ;;
    --shim-bin) SHIM_BIN="$2"; shift 2 ;;
    --rcodesign-bin) RCS_BIN="$2"; shift 2 ;;
    --skip-rcodesign) SKIP_RCODESIGN=1; shift ;;
    --build) CLI_BUNDLE_AUTO_BUILD=1; shift ;;
    --no-build) CLI_BUNDLE_AUTO_BUILD=0; shift ;;
    --arch) ARCH="$2"; shift 2 ;;
    --max-mb) CLI_BUNDLE_MAX_MB="$2"; shift 2 ;;
    --no-budget-fail) CLI_BUNDLE_ENFORCE_BUDGET=0; shift ;;
    -h|--help) usage; exit 0 ;;
    -*) echo "cli-bundle.sh: unknown option '$1'" >&2; usage >&2; exit 2 ;;
    *)
      if [[ -z "$POS_OUT" ]]; then
        POS_OUT="$1"; OUT="$1"; shift
      else
        echo "cli-bundle.sh: unexpected positional argument '$1'" >&2; usage >&2; exit 2
      fi
      ;;
  esac
done

VERSION="${VERSION#v}"
case "$ARCH" in
  x86_64|amd64)
    ARCH="x86_64"
    RCS_TRIPLE="x86_64-unknown-linux-musl"
    RCS_EXPECTED_SHA="${RCS_SHA:-$RCS_SHA_X86_64}"
    ;;
  arm64|aarch64)
    ARCH="arm64"
    RCS_TRIPLE="aarch64-unknown-linux-musl"
    RCS_EXPECTED_SHA="${RCS_SHA:-$RCS_SHA_ARM64}"
    ;;
  *) echo "cli-bundle.sh: unsupported arch '$ARCH' (expected x86_64 or arm64)" >&2; exit 2 ;;
esac

export SOURCE_DATE_EPOCH
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"
DL="$OUT/downloads"
STAGE="$OUT/darwinkit-cli-stage"
mkdir -p "$DL"
rm -rf "$STAGE"
mkdir -p "$STAGE/bin" "$STAGE/lib" "$STAGE/licenses"

if [[ -z "$X86SIM_BIN" ]]; then
  for cand in \
    "$OUT/cargo-launcher/release/x86sim" \
    "$ENGINE_ROOT/tools/launcher/target/release/x86sim" \
    "$REPO_ROOT/target/release/x86sim"; do
    if [[ -x "$cand" ]]; then
      X86SIM_BIN="$cand"
      break
    fi
  done
fi
if [[ -z "$X86SIM_BIN" && "$CLI_BUNDLE_AUTO_BUILD" = "1" ]] && command -v cargo >/dev/null 2>&1; then
  echo "== Building lean x86sim CLI binary for darwinkit-cli"
  CARGO_TARGET="$OUT/cargo-launcher"
  if cargo auditable --version >/dev/null 2>&1; then
    CARGO_TARGET_DIR="$CARGO_TARGET" cargo auditable build --release --locked \
      --manifest-path "$ENGINE_ROOT/tools/launcher/Cargo.toml" --bin x86sim
  else
    CARGO_TARGET_DIR="$CARGO_TARGET" cargo build --release --locked \
      --manifest-path "$ENGINE_ROOT/tools/launcher/Cargo.toml" --bin x86sim
  fi
  X86SIM_BIN="$CARGO_TARGET/release/x86sim"
fi
if [[ -z "$X86SIM_BIN" || ! -x "$X86SIM_BIN" ]]; then
  echo "cli-bundle.sh: missing executable x86sim binary (checked --x86sim-bin, \$OUT/cargo-launcher/release/x86sim, engine/tools/launcher/target/release/x86sim)" >&2
  exit 1
fi

echo "== Staging darwinkit-cli v${VERSION} (${ARCH})"
cp "$X86SIM_BIN" "$STAGE/bin/x86sim"
chmod 0755 "$STAGE/bin/x86sim"
if command -v strip >/dev/null 2>&1; then
  strip --strip-debug "$STAGE/bin/x86sim" 2>/dev/null || true
fi

# Bundle optional darwinkit-pkgtools and darwinkit-shim binaries when present.
for spec in \
  "PKGTOOLS_BIN:darwinkit-pkgtools:$OUT/cargo-pkgtools/release/darwinkit-pkgtools:$ENGINE_ROOT/tools/pkgtools/target/release/darwinkit-pkgtools:$(dirname "$X86SIM_BIN")/darwinkit-pkgtools" \
  "SHIM_BIN:darwinkit-shim:$OUT/cargo-launcher/release/darwinkit-shim:$ENGINE_ROOT/tools/launcher/target/release/darwinkit-shim:$(dirname "$X86SIM_BIN")/darwinkit-shim"; do
  IFS=: read -r varname bname c1 c2 c3 <<< "$spec"
  chosen="${!varname:-}"
  if [[ -z "$chosen" ]]; then
    for cand in "$c1" "$c2" "$c3"; do
      if [[ -x "$cand" ]]; then chosen="$cand"; break; fi
    done
  fi
  if [[ -n "$chosen" && -x "$chosen" ]]; then
    cp "$chosen" "$STAGE/bin/$bname"
    chmod 0755 "$STAGE/bin/$bname"
    command -v strip >/dev/null 2>&1 && strip --strip-debug "$STAGE/bin/$bname" 2>/dev/null || true
  fi
done

# Minimal host build metadata needed by `x86sim dev` / `plutil` / `symbols` (zero simulator runtime).
if [[ -d "$ENGINE_ROOT/tools/dev/nosdk" ]]; then
  mkdir -p "$STAGE/share/x86sim/tools/dev"
  cp -a "$ENGINE_ROOT/tools/dev/nosdk" "$STAGE/share/x86sim/tools/dev/"
fi

# Optional xtool + actool + private Swift runtime libraries (diet-stripped).
if [[ -n "$XTOOL_APPDIR" ]]; then
  if [[ ! -x "$XTOOL_APPDIR/usr/bin/xtool" ]]; then
    echo "cli-bundle.sh: XTOOL_APPDIR has no usr/bin/xtool: $XTOOL_APPDIR" >&2
    exit 1
  fi
  mkdir -p "$STAGE/xtool"
  cp -a "$XTOOL_APPDIR/usr" "$STAGE/xtool/"
  [[ -z "$XTOOL_VERSION" ]] || echo "$XTOOL_VERSION" > "$STAGE/xtool/VERSION"
  find "$STAGE/xtool" -type f \( -name '*.a' -o -name '*.pyc' -o -name '.DS_Store' \) -delete 2>/dev/null || true
  if command -v strip >/dev/null 2>&1; then
    find "$STAGE/xtool/usr" -type f \( -perm /111 -o -name '*.so*' \) | while IFS= read -r elf; do
      [[ -L "$elf" ]] && continue
      [[ "$(od -An -tx1 -N4 "$elf" 2>/dev/null | tr -d ' \n')" = "7f454c46" ]] || continue
      strip --strip-debug "$elf" 2>/dev/null || true
    done
  fi
  cat > "$STAGE/bin/xtool" <<'EOF'
#!/bin/sh
set -e
HERE=$(dirname "$(readlink -f "$0")")
exec "$HERE/../xtool/usr/bin/xtool" "$@"
EOF
  chmod 0755 "$STAGE/bin/xtool"
  if [[ -x "$STAGE/xtool/usr/bin/actool" ]]; then
    cat > "$STAGE/bin/actool" <<'EOF'
#!/bin/sh
set -e
HERE=$(dirname "$(readlink -f "$0")")
exec "$HERE/../xtool/usr/bin/actool" "$@"
EOF
    chmod 0755 "$STAGE/bin/actool"
  fi
fi

# rcodesign (signing & notarization without macOS)
if [[ -n "$RCS_BIN" ]]; then
  [[ -x "$RCS_BIN" ]] || { echo "cli-bundle.sh: --rcodesign-bin not executable: $RCS_BIN" >&2; exit 1; }
  cp "$RCS_BIN" "$STAGE/bin/rcodesign"
  chmod 0755 "$STAGE/bin/rcodesign"
elif [[ "$SKIP_RCODESIGN" != "1" ]]; then
  if [[ -z "${RCS_EXPECTED_SHA:-}" ]]; then
    echo "cli-bundle.sh: refusing to download rcodesign for ${ARCH} without a pinned SHA-256" >&2
    exit 1
  fi
  rcs_tar="$DL/rcodesign-${RCS_VER}-${ARCH}.tar.gz"
  if [[ ! -s "$rcs_tar" ]]; then
    curl -fsSL --proto '=https' --proto-redir '=https' --retry 3 --retry-all-errors \
      -o "${rcs_tar}.part" \
      "https://github.com/indygreg/apple-platform-rs/releases/download/apple-codesign%2F${RCS_VER}/apple-codesign-${RCS_VER}-${RCS_TRIPLE}.tar.gz"
    mv -f "${rcs_tar}.part" "$rcs_tar"
  fi
  got_sha=$(sha256sum "$rcs_tar" | cut -d' ' -f1)
  if [[ "$got_sha" != "$RCS_EXPECTED_SHA" ]]; then
    echo "cli-bundle.sh: rcodesign (${ARCH}) sha256 mismatch: got $got_sha, expected $RCS_EXPECTED_SHA" >&2
    exit 1
  fi
  tmp_rcs=$(mktemp -d "$OUT/tmp-rcs.XXXXXX")
  trap 'rm -rf "$tmp_rcs"' EXIT
  tar xzf "$rcs_tar" -C "$tmp_rcs"
  cp "$tmp_rcs"/apple-codesign-*/rcodesign "$STAGE/bin/rcodesign"
  cp "$tmp_rcs"/apple-codesign-*/COPYING "$STAGE/licenses/LICENSE.rcodesign" 2>/dev/null || true
  chmod 0755 "$STAGE/bin/rcodesign"
  rm -rf "$tmp_rcs"
  trap - EXIT
fi

# Unified `darwinkit` CLI dispatcher (build-only; zero simulator runtime required)
cat > "$STAGE/bin/darwinkit" <<'EOF'
#!/bin/sh
set -e
HERE=$(dirname "$(readlink -f "$0")")
ROOT=$(dirname "$HERE")
VER=$(cat "$ROOT/VERSION" 2>/dev/null || echo "unknown")
export PATH="$HERE:$PATH"
case "${1:-}" in
  -h|--help|help|"")
    echo "darwinkit-cli $VER (lean Linux build/sign/package CLI — no simulator runtime)"
    echo "Usage: darwinkit <xtool|actool|x86sim|dev|symbols|plutil|PlistBuddy|ditto|rcodesign|version> [args...]"
    exit 0
    ;;
  -V|--version|version)
    echo "darwinkit-cli $VER"
    [ ! -f "$ROOT/xtool/VERSION" ] || echo "xtool $(cat "$ROOT/xtool/VERSION")"
    exit 0
    ;;
  xtool)
    shift
    [ -x "$HERE/xtool" ] || { echo "darwinkit-cli: xtool not bundled" >&2; exit 127; }
    exec "$HERE/xtool" "$@"
    ;;
  actool)
    shift
    [ -x "$HERE/actool" ] || { echo "darwinkit-cli: actool not bundled" >&2; exit 127; }
    exec "$HERE/actool" "$@"
    ;;
  rcodesign)
    shift
    [ -x "$HERE/rcodesign" ] || { echo "darwinkit-cli: rcodesign not bundled" >&2; exit 127; }
    exec "$HERE/rcodesign" "$@"
    ;;
  pkgtools|darwinkit-pkgtools)
    shift
    [ -x "$HERE/darwinkit-pkgtools" ] || { echo "darwinkit-cli: darwinkit-pkgtools not bundled" >&2; exit 127; }
    exec "$HERE/darwinkit-pkgtools" "$@"
    ;;
  plutil|PlistBuddy|ditto)
    tool=$1; shift
    exec "$HERE/x86sim" tool "$tool" "$@"
    ;;
  x86sim)
    shift
    exec "$HERE/x86sim" "$@"
    ;;
  dev|symbols)
    exec "$HERE/x86sim" "$@"
    ;;
  *)
    exec "$HERE/x86sim" "$@"
    ;;
esac
EOF
chmod 0755 "$STAGE/bin/darwinkit"

echo "$VERSION" > "$STAGE/VERSION"
[[ -f "$ENGINE_ROOT/LICENSE" ]] && cp "$ENGINE_ROOT/LICENSE" "$STAGE/licenses/darwinkit-LICENSE"
[[ -f "$ENGINE_ROOT/NOTICE" ]] && cp "$ENGINE_ROOT/NOTICE" "$STAGE/NOTICE"
[[ -f "$ENGINE_ROOT/xtool/LICENSE.md" ]] && cp "$ENGINE_ROOT/xtool/LICENSE.md" "$STAGE/licenses/xtool-LICENSE.md"

# Security & hygiene gates: zero setuid/setgid, zero Apple content, zero simulator runtime bloat.
find "$STAGE" ! -type l -exec chmod u-s,g-s {} +
bad_suid=$(find "$STAGE" ! -type l -perm /6000 -print | head -n 5 || true)
if [[ -n "$bad_suid" ]]; then
  echo "cli-bundle.sh: refusing to pack setuid/setgid files: $bad_suid" >&2
  exit 1
fi
bad_apple=$(find "$STAGE" \( -name 'dyld_sim_shared_cache_*' -o -name '*.simruntime' -o -name 'iPhoneSimulator.sdk' \
  -o -name 'MacOSX.sdk' -o -name 'GeoServicesData' -o -name 'RuntimeRoot' -o -path '*/CoreSimulator/Profiles/*' \) -print | head -n 5 || true)
if [[ -n "$bad_apple" ]]; then
  echo "cli-bundle.sh: refusing to pack Apple content: $bad_apple" >&2
  exit 1
fi
bad_sim=$(find "$STAGE" \( -name 'libvulkan_lvp.so' -o -name 'darlingserver' -o -name 'libarm64jit.so' -o -name 'mtlvk' \) -print | head -n 5 || true)
if [[ -n "$bad_sim" ]]; then
  echo "cli-bundle.sh: refusing to pack simulator runtime binary in lean CLI bundle: $bad_sim" >&2
  exit 1
fi

ARCHIVE="$OUT/darwinkit-cli-${VERSION}-linux-${ARCH}.tar.zst"
tar --sort=name --mtime="@${SOURCE_DATE_EPOCH}" --owner=0 --group=0 --numeric-owner -C "$STAGE" -cf - . \
  | zstd -T0 -"${ZSTD_LEVEL}" -f -o "$ARCHIVE"
(cd "$OUT" && sha256sum "$(basename "$ARCHIVE")" > "$(basename "$ARCHIVE").sha256")

size_bytes=$(stat -c %s "$ARCHIVE")
size_mb=$(( (size_bytes + 1048575) / 1048576 ))
echo "== Packed $ARCHIVE (${size_mb} MB / ${size_bytes} bytes; budget <= ${CLI_BUNDLE_MAX_MB} MB)"
if [[ "$size_mb" -gt "$CLI_BUNDLE_MAX_MB" ]]; then
  if [[ "$CLI_BUNDLE_ENFORCE_BUDGET" = "1" ]]; then
    echo "cli-bundle.sh: archive ${size_mb} MB exceeds <=${CLI_BUNDLE_MAX_MB} MB budget!" >&2
    exit 1
  else
    echo "cli-bundle.sh: warning: archive ${size_mb} MB exceeds ${CLI_BUNDLE_MAX_MB} MB budget" >&2
  fi
fi
cat "${ARCHIVE}.sha256"
