#!/usr/bin/env bash
# Build the unified Linux 6.12 LTS kernel for DarwinKit Windows SimBackend:
#   - x86_64: exports BOTH uncompressed ELF `darwinkit-vmlinux` (WSL2 `.wslconfig kernel=`)
#             AND `darwinkit-bzImage` (OpenVMM WHPX direct Linux kernel boot)
#   - arm64 : applies `patches/0001-arm64-prctl-set-tpidrro-el0.patch` + `config-arm64-16k-6.12`
#             (`CONFIG_ARM64_16K_PAGES=y`) and exports BOTH `darwinkit-arm64-vmlinux`
#             AND `darwinkit-arm64-Image` (OpenVMM WHPX ARM64 direct boot)
#
# Executes strictly on free GitHub Actions runners (`ubuntu-24.04` / `ubuntu-24.04-arm`).
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
KERNEL_VER="${KERNEL_VER:-6.12.28}"
# Official SHA-256 from https://cdn.kernel.org/pub/linux/kernel/v6.x/sha256sums.asc for linux-6.12.28.tar.xz
# (matches engine/build/release/build-kernel.sh).
KERNEL_SHA256="${KERNEL_SHA256:-e8a099182562aecff781de72ce769461e706d97af42d740dff20eb450dd5771e}"
KERNEL_URL="https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-${KERNEL_VER}.tar.xz"

ARCH="x86_64"
OUT_DIR=""
JOBS="${JOBS:-}"
DRY_RUN=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --arch)
      ARCH="${2:?--arch requires x86_64 or arm64}"
      shift 2
      ;;
    --out-dir)
      OUT_DIR="${2:?--out-dir requires a directory}"
      shift 2
      ;;
    --kernel-version)
      KERNEL_VER="${2:?--kernel-version requires a version}"
      KERNEL_URL="https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-${KERNEL_VER}.tar.xz"
      shift 2
      ;;
    --jobs)
      JOBS="${2:?--jobs requires an integer}"
      shift 2
      ;;
    --dry-run)
      DRY_RUN=1
      shift
      ;;
    -h|--help)
      echo "Usage: build-kernel.sh [--arch x86_64|arm64] [--out-dir DIR] [--kernel-version VER] [--jobs N] [--dry-run] [out_dir]"
      echo "Exports BOTH uncompressed ELF vmlinux (WSL2) and bzImage/Image (OpenVMM WHPX)."
      exit 0
      ;;
    *)
      if [[ -z "$OUT_DIR" ]]; then
        OUT_DIR="$1"
      else
        echo "build-kernel.sh: unexpected argument '$1'" >&2
        exit 2
      fi
      shift
      ;;
  esac
done

case "$ARCH" in
  x86_64)
    CONFIG_FRAG="$SCRIPT_DIR/config-x86_64-6.12"
    KARCH="x86_64"
    BOOT_TARGET="bzImage"
    BOOT_SRC="arch/x86/boot/bzImage"
    BOOT_OUT="darwinkit-bzImage"
    VMLINUX_OUT="darwinkit-vmlinux"
    APPLY_ARM64_PATCH=0
    ;;
  arm64|aarch64)
    ARCH="arm64"
    CONFIG_FRAG="$SCRIPT_DIR/config-arm64-16k-6.12"
    KARCH="arm64"
    BOOT_TARGET="Image"
    BOOT_SRC="arch/arm64/boot/Image"
    BOOT_OUT="darwinkit-arm64-Image"
    VMLINUX_OUT="darwinkit-arm64-vmlinux"
    APPLY_ARM64_PATCH=1
    ;;
  *)
    echo "build-kernel.sh: unsupported --arch '$ARCH' (expected x86_64 or arm64)" >&2
    exit 2
    ;;
esac

if [[ ! -f "$CONFIG_FRAG" ]]; then
  echo "build-kernel.sh: missing config fragment $CONFIG_FRAG" >&2
  exit 1
fi

if [[ "$DRY_RUN" -eq 1 ]]; then
  echo "arch=$ARCH kernel=$KERNEL_VER config=$CONFIG_FRAG boot_out=$BOOT_OUT vmlinux_out=$VMLINUX_OUT arm64_patch=$APPLY_ARM64_PATCH"
  exit 0
fi

if [[ -z "$OUT_DIR" ]]; then
  echo "Usage: build-kernel.sh [--arch x86_64|arm64] [--dry-run] <out_dir>" >&2
  exit 2
fi

WORK_DIR="${WORK_DIR:-${RUNNER_TEMP:-/tmp}/darwinkit-kernel-build-${ARCH}}"
mkdir -p "$OUT_DIR" "$WORK_DIR"
OUT_DIR="$(cd "$OUT_DIR" && pwd)"

tarball="$WORK_DIR/linux-${KERNEL_VER}.tar.xz"
if [[ ! -s "$tarball" ]]; then
  curl -fsSL --retry 5 --retry-all-errors --connect-timeout 15 --max-time 300 "$KERNEL_URL" -o "$tarball.part"
  mv "$tarball.part" "$tarball"
fi
echo "${KERNEL_SHA256}  ${tarball}" | sha256sum -c -

src="$WORK_DIR/linux-${KERNEL_VER}"
rm -rf "$src"
tar -xf "$tarball" -C "$WORK_DIR"

cd "$src"

if [[ "$APPLY_ARM64_PATCH" -eq 1 ]]; then
  patch_file="$SCRIPT_DIR/patches/0001-arm64-prctl-set-tpidrro-el0.patch"
  echo "Applying $patch_file ..."
  patch -p1 --forward --fuzz=0 < "$patch_file"
fi

MAKE_ARGS=(ARCH="$KARCH")
HOST_ARCH="$(uname -m)"
if [[ "$ARCH" == "arm64" && "$HOST_ARCH" != "aarch64" ]]; then
  MAKE_ARGS+=(CROSS_COMPILE="${CROSS_COMPILE:-aarch64-linux-gnu-}")
fi

make "${MAKE_ARGS[@]}" defconfig
scripts/kconfig/merge_config.sh -m .config "$CONFIG_FRAG"
make "${MAKE_ARGS[@]}" olddefconfig

# Verify critical 6.12 / OpenVMM / ARM64-16K invariants before building
grep -q '^CONFIG_PROC_PAGE_MONITOR=y$' .config
grep -q '^CONFIG_VIRTIO_NET=y$' .config
grep -q '^CONFIG_VIRTIO_BLK=y$' .config
grep -q '^CONFIG_VIRTIO_PMEM=y$' .config
grep -q '^CONFIG_HYPERV_VSOCKETS=y$' .config
if [[ "$ARCH" == "arm64" ]]; then
  grep -q '^CONFIG_ARM64_16K_PAGES=y$' .config
fi

# Build BOTH uncompressed ELF vmlinux (WSL2) and bootable bzImage/Image (OpenVMM WHPX)
make "${MAKE_ARGS[@]}" -j"${JOBS:-$(nproc)}" vmlinux "$BOOT_TARGET"

cp vmlinux "$OUT_DIR/$VMLINUX_OUT"
cp "$BOOT_SRC" "$OUT_DIR/$BOOT_OUT"
cp .config "$OUT_DIR/${BOOT_OUT}.config"
(
  cd "$OUT_DIR"
  sha256sum "$VMLINUX_OUT" "$BOOT_OUT" > "darwinkit-kernel-${ARCH}.sha256"
  sha256sum "$BOOT_OUT" > "${BOOT_OUT}.sha256"
  sha256sum "$VMLINUX_OUT" > "${VMLINUX_OUT}.sha256"
)

ls -lh "$OUT_DIR/$VMLINUX_OUT" "$OUT_DIR/$BOOT_OUT"
cat "$OUT_DIR/darwinkit-kernel-${ARCH}.sha256"
