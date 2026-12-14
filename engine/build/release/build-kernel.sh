#!/usr/bin/env bash
# Build the unified minimal Linux 6.12 LTS bzImage for Windows SimBackend
# (boots under both OpenVMM WHPX direct kernel boot and WSL2).
# Executes strictly on ubuntu-24.04 GitHub Actions runners (cached by version + config hash).
set -euo pipefail

KERNEL_VER="${KERNEL_VER:-6.12.28}"
KERNEL_SHA256="${KERNEL_SHA256:-02f5d5b43f33c64378f2c290cac54a8fab2a05f4c4b768967555ebc57c60c77d}"
KERNEL_URL="https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-${KERNEL_VER}.tar.xz"
OUT_DIR="${1:?Usage: build-kernel.sh <out_dir>}"
WORK_DIR="${WORK_DIR:-${RUNNER_TEMP:-/tmp}/darwinkit-kernel-build}"

mkdir -p "$OUT_DIR" "$WORK_DIR"
OUT_DIR=$(cd "$OUT_DIR" && pwd)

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
make defconfig

# Enable unified OpenVMM (WHPX VirtIO + NVMe) + Hyper-V/WSL2 + x86sim runtime kernel features.
scripts/config \
  --enable CONFIG_64BIT \
  --enable CONFIG_SMP \
  --enable CONFIG_LOCALVERSION_AUTO \
  --enable CONFIG_DEVTMPFS \
  --enable CONFIG_DEVTMPFS_MOUNT \
  --enable CONFIG_TMPFS \
  --enable CONFIG_TMPFS_POSIX_ACL \
  --enable CONFIG_TMPFS_XATTR \
  --enable CONFIG_EXT4_FS \
  --enable CONFIG_EXT4_FS_POSIX_ACL \
  --enable CONFIG_EXT4_FS_SECURITY \
  --enable CONFIG_SQUASHFS \
  --enable CONFIG_SQUASHFS_ZSTD \
  --enable CONFIG_OVERLAY_FS \
  --enable CONFIG_FUSE_FS \
  --enable CONFIG_VIRTIO_FS \
  --enable CONFIG_9P_FS \
  --enable CONFIG_NET_9P \
  --enable CONFIG_NET_9P_VIRTIO \
  --enable CONFIG_USER_NS \
  --enable CONFIG_NAMESPACES \
  --enable CONFIG_UTS_NS \
  --enable CONFIG_IPC_NS \
  --enable CONFIG_PID_NS \
  --enable CONFIG_NET_NS \
  --enable CONFIG_CGROUPS \
  --enable CONFIG_MEMCG \
  --enable CONFIG_CGROUP_CPUACCT \
  --enable CONFIG_CGROUP_PIDS \
  --enable CONFIG_CGROUP_SCHED \
  --enable CONFIG_PROC_PAGE_MONITOR \
  --enable CONFIG_TRANSPARENT_HUGEPAGE \
  --enable CONFIG_TRANSPARENT_HUGEPAGE_MADVISE \
  --enable CONFIG_UNIX \
  --enable CONFIG_INET \
  --enable CONFIG_NET \
  --enable CONFIG_TUN \
  --enable CONFIG_WIREGUARD \
  --enable CONFIG_VSOCKETS \
  --enable CONFIG_VSOCKETS_LOOPBACK \
  --enable CONFIG_VIRTIO_VSOCKETS \
  --enable CONFIG_VHOST_VSOCK \
  --enable CONFIG_HYPERV \
  --enable CONFIG_HYPERV_UTILS \
  --enable CONFIG_HYPERV_STORAGE \
  --enable CONFIG_HYPERV_NET \
  --enable CONFIG_HYPERV_VSOCKETS \
  --enable CONFIG_PCI_HYPERV \
  --enable CONFIG_PCI_HYPERV_INTERFACE \
  --enable CONFIG_BLK_DEV_NVME \
  --enable CONFIG_VIRTIO \
  --enable CONFIG_VIRTIO_PCI \
  --enable CONFIG_VIRTIO_MMIO \
  --enable CONFIG_VIRTIO_BLK \
  --enable CONFIG_VIRTIO_NET \
  --enable CONFIG_VIRTIO_CONSOLE \
  --enable CONFIG_VIRTIO_BALLOON \
  --enable CONFIG_HW_RANDOM_VIRTIO \
  --enable CONFIG_SERIAL_8250 \
  --enable CONFIG_SERIAL_8250_CONSOLE \
  --enable CONFIG_BINFMT_ELF \
  --enable CONFIG_BINFMT_SCRIPT \
  --enable CONFIG_BINFMT_MISC \
  --enable CONFIG_SECCOMP \
  --enable CONFIG_SECCOMP_FILTER \
  --enable CONFIG_EPOLL \
  --enable CONFIG_INOTIFY_USER \
  --enable CONFIG_SIGNALFD \
  --enable CONFIG_TIMERFD \
  --enable CONFIG_EVENTFD \
  --enable CONFIG_MEMFD_CREATE \
  --disable CONFIG_MODULES \
  --disable CONFIG_DEBUG_INFO \
  --disable CONFIG_SOUND \
  --disable CONFIG_DRM \
  --disable CONFIG_WLAN \
  --disable CONFIG_BT

make olddefconfig
make -j"$(nproc)" bzImage

cp arch/x86/boot/bzImage "$OUT_DIR/darwinkit-bzImage"
cp .config "$OUT_DIR/darwinkit-bzImage.config"
(cd "$OUT_DIR" && sha256sum darwinkit-bzImage > darwinkit-bzImage.sha256)
ls -lh "$OUT_DIR/darwinkit-bzImage"
cat "$OUT_DIR/darwinkit-bzImage.sha256"
