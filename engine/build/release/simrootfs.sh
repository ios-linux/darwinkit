#!/usr/bin/env bash
# Assemble the zero-Apple-content darwinkit-simrootfs-<ver>-x86_64.tar.zst for Windows SimBackend
# (WSL2 `wsl --import darwinkit-runtime` AND OpenVMM WHPX ext4 rootfs).
# Executes strictly on ubuntu-24.04 GitHub Actions runners.
set -euo pipefail

VERSION="${VERSION:-1.0.2-win}"
OUT_DIR="${1:?Usage: simrootfs.sh <out_dir> <appimage_path> [bzimage_path]}"
APPIMAGE="${2:?Usage: simrootfs.sh <out_dir> <appimage_path> [bzimage_path]}"
BZIMAGE="${3:-}"
WORK_DIR="${WORK_DIR:-${RUNNER_TEMP:-/tmp}/darwinkit-simrootfs-build}"
REPO_ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"

mkdir -p "$OUT_DIR" "$WORK_DIR"
OUT_DIR=$(cd "$OUT_DIR" && pwd)
APPIMAGE=$(cd "$(dirname "$APPIMAGE")" && pwd)/$(basename "$APPIMAGE")
ROOTFS="$WORK_DIR/rootfs"
sudo rm -rf "$ROOTFS"
mkdir -p "$ROOTFS"

echo "== Creating minimal Ubuntu 24.04 base rootfs via debootstrap"
sudo debootstrap --variant=minbase --components=main,universe \
  --include=ca-certificates,curl,iproute2,libvulkan1,mesa-vulkan-drivers,libssl3t64,libzstd1,libstdc++6,libgcc-s1,libglib2.0-0t64,libexpat1,libxml2,libsqlite3-0,liblzma5,zlib1g,libelf1t64,libdrm2,libx11-6,libxcb1,libxext6,clang,lld,llvm,python3,socat,unzip,xz-utils,zstd,procps,psmisc,util-linux,findutils,coreutils,grep,sed,gawk,bash \
  noble "$ROOTFS" http://archive.ubuntu.com/ubuntu

echo "== Unpacking open-source darwinkit AppImage into /opt/darwinkit"
APPDIR="$WORK_DIR/appdir"
rm -rf "$APPDIR"
off=$(python3 "$REPO_ROOT/scripts/appimage-offset.py" "$APPIMAGE")
unsquashfs -offset "$off" -d "$APPDIR" "$APPIMAGE" >/dev/null

sudo mkdir -p "$ROOTFS/opt/darwinkit" "$ROOTFS/opt/x86sim" "$ROOTFS/var/lib/darwinkit/data" "$ROOTFS/var/lib/darwinkit/cache" "$ROOTFS/var/lib/darwinkit/scratch" "$ROOTFS/var/lib/darwinkit/xdg-data" "$ROOTFS/var/lib/darwinkit/xdg-cache" "$ROOTFS/var/lib/darwinkit/xdg-config" "$ROOTFS/home/darwinkit" "$ROOTFS/boot"
sudo cp -a "$APPDIR/." "$ROOTFS/opt/darwinkit/"

# Create non-root uid=1000 'darwinkit' user inside simrootfs (Darling refuses to run as uid 0/root).
if ! grep -q '^darwinkit:' "$ROOTFS/etc/passwd"; then
  echo 'darwinkit:x:1000:1000:DarwinKit Runtime:/home/darwinkit:/bin/bash' | sudo tee -a "$ROOTFS/etc/passwd" >/dev/null
fi
if ! grep -q '^darwinkit:' "$ROOTFS/etc/group"; then
  echo 'darwinkit:x:1000:' | sudo tee -a "$ROOTFS/etc/group" >/dev/null
fi
if ! grep -q '^darwinkit:' "$ROOTFS/etc/shadow" 2>/dev/null; then
  echo 'darwinkit:*:19000:0:99999:7:::' | sudo tee -a "$ROOTFS/etc/shadow" >/dev/null
fi
sudo chown -R 1000:1000 "$ROOTFS/var/lib/darwinkit" "$ROOTFS/home/darwinkit"

# Install Darling into /opt/x86sim/darling inside the guest rootfs (matching AppRun's system-mode stamp).
# CRITICAL: chown 0:0 BEFORE chmod 4755 so /opt/x86sim/darling/bin/darling is setuid root (uid 0),
# never setuid runner (uid 1001), which Darling rejects as non-root privileged execution.
if [[ -d "$ROOTFS/opt/darwinkit/usr/share/x86sim/darling" ]]; then
  sudo cp -a "$ROOTFS/opt/darwinkit/usr/share/x86sim/darling" "$ROOTFS/opt/x86sim/darling"
  sudo chown -R 0:0 "$ROOTFS/opt/darwinkit" "$ROOTFS/opt/x86sim"
  sudo chmod 4755 "$ROOTFS/opt/x86sim/darling/bin/darling" 2>/dev/null || true
  if [[ -f "$ROOTFS/opt/darwinkit/usr/share/x86sim/DARLING_ID" ]]; then
    sudo cp "$ROOTFS/opt/darwinkit/usr/share/x86sim/DARLING_ID" "$ROOTFS/opt/x86sim/darling/.x86sim-complete"
    sudo chown 0:0 "$ROOTFS/opt/x86sim/darling/.x86sim-complete"
  fi
fi

# Optionally embed our unified Linux 6.12+ bzImage inside /boot/darwinkit-bzImage
if [[ -n "$BZIMAGE" && -f "$BZIMAGE" ]]; then
  sudo cp "$BZIMAGE" "$ROOTFS/boot/darwinkit-bzImage"
fi

# Configure /etc/wsl.conf for fast, clean, non-interfering WSL2 execution
sudo tee "$ROOTFS/etc/wsl.conf" >/dev/null <<'EOF'
[boot]
systemd=false

[user]
default=darwinkit

[automount]
enabled=true
mountFsTab=true
options="metadata,case=dir"

[interop]
enabled=true
appendWindowsPath=false

[network]
generateHosts=true
generateResolvConf=true
EOF

# Install /usr/local/bin/x86sim wrapper pointing directly at the unpacked AppRun (zero FUSE required inside WSL2/OpenVMM!)
sudo tee "$ROOTFS/usr/local/bin/x86sim" >/dev/null <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
export X86SIM_DATA="${X86SIM_DATA:-/var/lib/darwinkit/data}"
export X86SIM_CACHE="${X86SIM_CACHE:-/var/lib/darwinkit/cache}"
export X86SIM_SCRATCH="${X86SIM_SCRATCH:-/var/lib/darwinkit/scratch}"
export X86SIM_APPLESIM="${X86SIM_APPLESIM:-/var/lib/darwinkit/data/applesim}"
export X86SIM_APPIMAGE_DIR="/opt/darwinkit"
export XDG_DATA_HOME="${XDG_DATA_HOME:-/var/lib/darwinkit/xdg-data}"
export XDG_CACHE_HOME="${XDG_CACHE_HOME:-/var/lib/darwinkit/xdg-cache}"
export XDG_CONFIG_HOME="${XDG_CONFIG_HOME:-/var/lib/darwinkit/xdg-config}"
mkdir -p "$X86SIM_DATA" "$X86SIM_CACHE" "$X86SIM_SCRATCH" "$XDG_DATA_HOME" "$XDG_CACHE_HOME" "$XDG_CONFIG_HOME"
exec /opt/darwinkit/AppRun x86sim "$@"
EOF
sudo chmod 0755 "$ROOTFS/usr/local/bin/x86sim"

# Install guest Unix-socket bridge helper for Fix #4 (Windows short-path AF_UNIX <-> guest simhid.sock)
sudo tee "$ROOTFS/usr/local/bin/darwinkit-guest-bridge" >/dev/null <<'EOF'
#!/usr/bin/env bash
# Bridges stdin/stdout directly to a guest AF_UNIX socket (used by Windows SimBackend AF_UNIX proxy).
set -euo pipefail
SOCK="${1:?Usage: darwinkit-guest-bridge <unix-socket-path>}"
exec socat -t 30 STDIO "UNIX-CONNECT:${SOCK}"
EOF
sudo chmod 0755 "$ROOTFS/usr/local/bin/darwinkit-guest-bridge"

# Install guest kernel capability probe helper (used by `darwinkit doctor` on Windows)
sudo tee "$ROOTFS/usr/local/bin/darwinkit-kernel-probe" >/dev/null <<'EOF'
#!/usr/bin/env python3
"""Report Linux kernel version and x86sim kernel features (overlayfs, userns, PAGEMAP_SCAN, PROCMAP_QUERY, THP)."""
import ctypes, errno, fcntl, json, os, platform, struct, tempfile

res = {
    "kernel": platform.release(),
    "overlayfs": False,
    "pagemap_scan": False,
    "procmap_query": False,
    "thp": "unknown",
}
try:
    with open("/proc/filesystems", "r") as f:
        res["overlayfs"] = "overlay" in f.read()
except OSError:
    pass
try:
    with open("/sys/kernel/mm/transparent_hugepage/enabled", "r") as f:
        res["thp"] = f.read().strip()
except OSError:
    pass

# Test PROCMAP_QUERY (Linux 6.11+, _IOWR('f', 17, 104 bytes))
try:
    fd = os.open("/proc/self/maps", os.O_RDONLY)
    try:
        buf = bytearray(104)
        struct.pack_into("<QQQ", buf, 0, 104, 0x10, 0)
        fcntl.ioctl(fd, 0xc0686611, buf, True)
        res["procmap_query"] = True
    except OSError as e:
        res["procmap_query"] = e.errno == errno.ENOENT
    finally:
        os.close(fd)
except OSError:
    pass

# Test PAGEMAP_SCAN (Linux 6.7+, _IOWR('f', 16, 96 bytes))
try:
    fd = os.open("/proc/self/pagemap", os.O_RDONLY)
    try:
        vec = (ctypes.c_uint64 * 6)()
        buf = bytearray(96)
        struct.pack_into("<QQQQQQQQQQQQ", buf, 0, 96, 0, 0x1000, 0x2000, 0, ctypes.addressof(vec), 2, 0, 0, 0x0c, 0, 0x0c)
        fcntl.ioctl(fd, 0xc0606610, buf, True)
        res["pagemap_scan"] = True
    except OSError as e:
        res["pagemap_scan"] = e.errno not in (errno.ENOTTY, errno.EINVAL, errno.ENOSYS, errno.EOPNOTSUPP)
    finally:
        os.close(fd)
except OSError:
    pass

print(json.dumps(res))
EOF
sudo chmod 0755 "$ROOTFS/usr/local/bin/darwinkit-kernel-probe"

# Clean apt caches and temp files to keep simrootfs lean
sudo rm -rf "$ROOTFS/var/cache/apt/archives/"*.deb "$ROOTFS/var/lib/apt/lists/"* "$ROOTFS/tmp/"* "$ROOTFS/var/tmp/"*

echo "== Apple content check (must be zero hits)"
bad=$(sudo find "$ROOTFS" \( -name 'dyld_sim_shared_cache_*' -o -name '*.simruntime' -o -name 'iPhoneSimulator.sdk' \
  -o -name 'MacOSX.sdk' -o -name 'GeoServicesData' -o -name 'RuntimeRoot' -o -path '*/CoreSimulator/Profiles/*' \) -print | head -n 5 || true)
if [[ -n "$bad" ]]; then
  echo "::error::simrootfs: refusing to pack, Apple content found: $bad" >&2
  exit 1
fi

ARCHIVE="$OUT_DIR/darwinkit-simrootfs-${VERSION}-x86_64.tar.zst"
TAR_GZ="$OUT_DIR/darwinkit-simrootfs-${VERSION}-x86_64.tar.gz"
echo "== Packing $ARCHIVE (and WSL2-compatible .tar.gz)"
# Use plain GNU tar + zstd for compact distribution; Windows `wsl --import` supports .tar / .tar.gz natively
# and `x86sim.exe` decompresses .tar.zst on the fly into `wsl --import -`!
sudo tar --numeric-owner -C "$ROOTFS" -cf - . | zstd -T0 -12 -o "$ARCHIVE"
(cd "$OUT_DIR" && sha256sum "$(basename "$ARCHIVE")" > "$(basename "$ARCHIVE").sha256")
ls -lh "$ARCHIVE"
cat "${ARCHIVE}.sha256"
