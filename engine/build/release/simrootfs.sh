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
SOURCE_DATE_EPOCH="${SOURCE_DATE_EPOCH:-$(git -C "$REPO_ROOT" log -1 --format=%ct 2>/dev/null || echo 1704067200)}"
export SOURCE_DATE_EPOCH
ZSTD_LEVEL="${ZSTD_LEVEL:-19}"
SIMROOTFS_DIET="${SIMROOTFS_DIET:-1}"
SIMROOTFS_KEEP_XTOOL="${SIMROOTFS_KEEP_XTOOL:-0}"
SIMROOTFS_MAX_MB="${SIMROOTFS_MAX_MB:-210}"
SIMROOTFS_ENFORCE_BUDGET="${SIMROOTFS_ENFORCE_BUDGET:-0}"

mkdir -p "$OUT_DIR" "$WORK_DIR"
OUT_DIR=$(cd "$OUT_DIR" && pwd)
APPIMAGE=$(cd "$(dirname "$APPIMAGE")" && pwd)/$(basename "$APPIMAGE")
ROOTFS="$WORK_DIR/rootfs"
sudo rm -rf "$ROOTFS"
mkdir -p "$ROOTFS"

echo "== Creating minimal Ubuntu 24.04 base rootfs via debootstrap"
sudo debootstrap --variant=minbase --components=main,universe \
  --include=ca-certificates,curl,iproute2,libvulkan1,libssl3t64,libzstd1,libstdc++6,libgcc-s1,libglib2.0-0t64,libexpat1,libxml2,libsqlite3-0,liblzma5,zlib1g,libelf1t64,libdrm2,libx11-6,libxcb1,libxext6,libudev1,libegl1,libegl-mesa0,libgbm1,libgl1,libglx-mesa0,libgl1-mesa-dri,libgles2,libdbus-1-3,libbsd0,libcap2,libcairo2,libfontconfig1,libfreetype6,libxrandr2,libxcursor1,libxi6,libxkbfile1,libxrender1,libxfixes3,libpulse0,tzdata,clang,lld,llvm,python3,socat,unzip,xz-utils,zstd,procps,psmisc,util-linux,findutils,coreutils,grep,sed,gawk,bash \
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

# Ensure /opt/darwinkit is readable by uid 1000 (darwinkit) with zero setuid/setgid bits so AppRun uses
# unprivileged `userns` mode (identical to ubuntu-24.04 CI; avoids setuid PR_SET_DUMPABLE=0
# blocking darlingserver OOL Mach IPC / process_vm_readv on WSL2, and allows `cp -a` of 0700 cups backends).
sudo chown -hR 1000:1000 "$ROOTFS/opt/darwinkit" "$ROOTFS/opt/x86sim"
sudo find "$ROOTFS/opt/darwinkit" "$ROOTFS/opt/x86sim" ! -type l -exec chmod u-s,g-s,a+rX {} +
remaining_suid=$(sudo find "$ROOTFS/opt/darwinkit" "$ROOTFS/opt/x86sim" ! -type l -perm /6000 -print)
if [[ -n "$remaining_suid" ]]; then
  echo "::error::simrootfs: setuid/setgid bit remained under /opt after stripping: $remaining_suid" >&2
  exit 1
fi

# Wave P (E18) simrootfs diet (486 MB -> <=210 MB): strip docs, man/info, non-English locales,
# C/C++ development headers, static archives (*.a), unused LLVM binaries/dev artifacts, Python
# bytecode/tests, hardware-only standalone DRI drivers, debug sections, and Linux-only xtool
# (Windows hosts run native xtool.exe from darwinkit-<ver>-windows-x86_64.zip). All required
# runtime libraries, LLVM tools, and bundled Mesa 26.x Lavapipe are verified AFTER the diet pass.
if [[ "$SIMROOTFS_DIET" = "1" ]]; then
  echo "== Applying simrootfs diet (target <= ${SIMROOTFS_MAX_MB} MB)"
  before_kb=$(sudo du -sk "$ROOTFS" | awk '{print $1}')

  # 1. Remove docs (preserving license/copyright notices), manpages, info, lintian, gdb, completions, i18n, non-en locales.
  sudo find "$ROOTFS/usr/share/doc" -mindepth 2 ! -name 'copyright*' -delete 2>/dev/null || true
  sudo rm -rf \
    "$ROOTFS/usr/share/man/"* \
    "$ROOTFS/usr/share/info/"* \
    "$ROOTFS/usr/share/lintian/"* \
    "$ROOTFS/usr/share/linda/"* \
    "$ROOTFS/usr/share/gdb/"* \
    "$ROOTFS/usr/share/bash-completion/"* \
    "$ROOTFS/usr/share/zsh/"* \
    "$ROOTFS/usr/share/gtk-doc/"* \
    "$ROOTFS/usr/share/i18n/"* \
    "$ROOTFS/usr/lib/firmware/"* \
    "$ROOTFS/usr/share/bug/"* \
    "$ROOTFS/usr/share/pixmaps/"* \
    "$ROOTFS/usr/share/icons/"*
  if [[ -d "$ROOTFS/usr/share/locale" ]]; then
    sudo find "$ROOTFS/usr/share/locale" -mindepth 1 -maxdepth 1 \
      ! -name 'en' ! -name 'en_*' ! -name 'C' ! -name 'C.*' -exec rm -rf {} + 2>/dev/null || true
  fi

  # 2. Remove C/C++ development headers, static archives (*.a), CMake/pkg-config metadata, and unused LLVM tools.
  sudo rm -rf \
    "$ROOTFS/usr/include/"* \
    "$ROOTFS/usr/lib/llvm-"*/include \
    "$ROOTFS/usr/lib/llvm-"*/lib/cmake \
    "$ROOTFS/usr/lib/llvm-"*/share \
    "$ROOTFS/usr/lib/x86_64-linux-gnu/cmake" \
    "$ROOTFS/usr/lib/x86_64-linux-gnu/pkgconfig" \
    "$ROOTFS/usr/share/pkgconfig"
  # Keep compiler-rt/clang resource headers under /usr/lib/llvm-*/lib/clang/*/include for clang, remove host *.a archives.
  sudo find "$ROOTFS/usr/lib" "$ROOTFS/lib" -type f -name '*.a' \
    ! -path '*/lib/clang/*' ! -path '*/gcc/*' -delete 2>/dev/null || true
  for llvm_bin in "$ROOTFS"/usr/lib/llvm-*/bin; do
    [[ -d "$llvm_bin" ]] || continue
    for tool_path in "$llvm_bin"/*; do
      tname=$(basename "$tool_path")
      case "$tname" in
        clang|clang-*|clang++|lld|ld.lld|ld64.lld|wasm-ld|llvm-lipo|llvm-ar|llvm-ranlib|dsymutil|llvm-dsymutil|llvm-dwarfdump|llvm-nm|llvm-objdump|llvm-strip|llvm-symbolizer|llvm-cov|llvm-profdata|llvm-readobj|llvm-readelf|llvm-objcopy|llvm-install-name-tool|llvm-rc|opt|llc)
          ;;
        *)
          sudo rm -f "$tool_path"
          ;;
      esac
    done
  done

  # 3. Strip Python bytecode caches & unused stdlib test/GUI trees (python3 stdlib remains intact).
  sudo find "$ROOTFS/usr/lib/python3"* -type d \( -name '__pycache__' -o -name 'test' -o -name 'tests' -o -name 'idlelib' -o -name 'tkinter' -o -name 'ensurepip' -o -name 'turtledemo' \) -prune -exec rm -rf {} + 2>/dev/null || true
  sudo find "$ROOTFS/usr/lib/python3"* -type f \( -name '*.pyc' -o -name '*.pyo' \) -delete 2>/dev/null || true

  # 4. Remove standalone hardware-only DRI drivers unused in WSL2/OpenVMM (only when nlink == 1 so shared megadriver/swrast is never broken).
  if [[ -d "$ROOTFS/usr/lib/x86_64-linux-gnu/dri" ]]; then
    for drv in nouveau_dri.so radeonsi_dri.so r300_dri.so r600_dri.so iris_dri.so crocus_dri.so i915_dri.so vmwgfx_dri.so vc4_dri.so v3d_dri.so etnaviv_dri.so freedreno_dri.so lima_dri.so panfrost_dri.so tegra_dri.so zink_dri.so; do
      p="$ROOTFS/usr/lib/x86_64-linux-gnu/dri/$drv"
      if [[ -f "$p" && ! -L "$p" ]] && [[ "$(stat -c %h "$p" 2>/dev/null || echo 2)" = "1" ]]; then
        sudo rm -f "$p"
      fi
    done
  fi

  # 5. Strip debug sections from Linux ELF binaries/shared libraries (--strip-debug preserves .symtab/.dynsym).
  if command -v strip >/dev/null 2>&1; then
    sudo find "$ROOTFS/usr/lib" "$ROOTFS/usr/bin" "$ROOTFS/lib" -type f \( -name '*.so*' -o -perm /111 \) 2>/dev/null | while IFS= read -r elf; do
      [[ -L "$elf" ]] && continue
      [[ "$(od -An -tx1 -N4 "$elf" 2>/dev/null | tr -d ' \n')" = "7f454c46" ]] || continue
      sudo strip --strip-debug "$elf" 2>/dev/null || true
    done
  fi

  # 6. Trim Linux-only xtool Swift runtime & opt-in diagnostic shims inside /opt/darwinkit when not requested.
  if [[ "$SIMROOTFS_KEEP_XTOOL" != "1" ]]; then
    sudo rm -rf "$ROOTFS/opt/darwinkit/usr/share/x86sim/xtool"
  fi
  sudo rm -rf \
    "$ROOTFS/opt/darwinkit/usr/share/x86sim/payload/host/simshim/diag/arm64" \
    "$ROOTFS/opt/darwinkit/usr/share/x86sim/payload/linux/mtlvk/src"
  sudo find "$ROOTFS/opt/darwinkit" -type d -name '__pycache__' -exec rm -rf {} + 2>/dev/null || true

  after_kb=$(sudo du -sk "$ROOTFS" | awk '{print $1}')
  echo "== simrootfs diet: $((before_kb / 1024)) MB -> $((after_kb / 1024)) MB uncompressed"
fi

# Ensure unversioned LLVM cross & DWARF/symbol tool symlinks (darwinkit#43).
sudo chroot "$ROOTFS" /bin/bash -c '
  set -euo pipefail
  llvm_bin=$(ls -d /usr/lib/llvm-*/bin 2>/dev/null | sort -V | tail -n 1 || true)
  for tool in llvm-lipo ld64.lld lld clang llvm-ar llvm-ranlib dsymutil llvm-dwarfdump llvm-nm llvm-objdump llvm-strip; do
    if ! command -v "$tool" >/dev/null 2>&1; then
      if [[ -n "$llvm_bin" && -x "$llvm_bin/$tool" ]]; then
        ln -sfn "$llvm_bin/$tool" "/usr/local/bin/$tool"
      fi
    fi
    command -v "$tool" >/dev/null 2>&1 || { echo "::error::simrootfs missing required tool: $tool" >&2; exit 1; }
  done
  ln -sfn "$(command -v llvm-lipo)" /usr/local/bin/lipo
  ln -sfn "$(command -v dsymutil)" /usr/local/bin/llvm-dsymutil
  ln -sfn "$(command -v llvm-dwarfdump)" /usr/local/bin/dwarfdump
'

# Verify Darling / iokitd / x86sim / mtlvk Linux shared-library dependencies are present inside simrootfs
# (missing libEGL.so.1 / libudev.so.1 prevents Darling's iokitd from starting and stalls IOKit/backboardd/lsd).
echo "== Verifying Linux shared-library dependencies inside simrootfs"
for req_lib in libEGL.so.1 libGL.so.1 libgbm.so.1 libudev.so.1 libvulkan.so.1 libdbus-1.so.3; do
  if ! find "$ROOTFS/usr/lib/x86_64-linux-gnu" "$ROOTFS/lib/x86_64-linux-gnu" -name "$req_lib" 2>/dev/null | grep -q .; then
    echo "::error::simrootfs missing required runtime library: $req_lib" >&2
    exit 1
  fi
done
missing_ldd=$(sudo chroot "$ROOTFS" /bin/bash -c '
  {
    printf "%s\n" \
      /opt/darwinkit/usr/share/x86sim/darling/bin/darling \
      /opt/darwinkit/usr/share/x86sim/darling/bin/darlingserver \
      /opt/darwinkit/usr/share/x86sim/payload/linux/mtlvk/target/release/mtlvk \
      /opt/darwinkit/usr/share/x86sim/payload/tools/launcher/target/release/x86sim
    find /opt/darwinkit/usr/share/x86sim/darling/libexec/darling/usr/libexec/darling \
         /opt/darwinkit/usr/share/x86sim/darling/lib \
         /opt/darwinkit/usr/share/x86sim/darling/lib64 \
         -maxdepth 3 -type f -name "*.so*" 2>/dev/null || true
  } | while IFS= read -r bin; do
    if [[ -f "$bin" ]]; then
      ldd "$bin" 2>&1 | grep "not found" | sed "s|^|$bin: |" || true
    fi
  done
')
if [[ -n "$missing_ldd" ]]; then
  echo "::error::simrootfs has unresolved ELF shared libraries:" >&2
  echo "$missing_ldd" >&2
  exit 1
fi

# Verify no stock Ubuntu system Lavapipe ICD exists, then register our bundled Wave L Mesa 26.2.5+ LLVM-20
# Lavapipe at /etc/vulkan/icd.d/lvp_icd.darwinkit.json so EVERY Vulkan client (mtlvk in default "auto" mode,
# mtlvk in "cpu" mode, AND in-process X86SIM_DIRECT_VKMTL=backboardd,Qualification) loads Mesa 26.2.5 without
# duplicating the CPU adapter in gpus.rs::system_lavapipe().
if ls "$ROOTFS"/usr/share/vulkan/icd.d/lvp_icd* >/dev/null 2>&1; then
  echo "::error::simrootfs must not ship stock Ubuntu lvp_icd* (would shadow bundled Wave L Mesa 26.2.5 Lavapipe)" >&2
  exit 1
fi
lvp_dir="$ROOTFS/opt/darwinkit/usr/share/x86sim/payload/linux/mtlvk/target/lavapipe"
lvp_ver="$lvp_dir/VERSION"
test -f "$lvp_ver" || { echo "::error::bundled lavapipe VERSION missing at $lvp_ver" >&2; exit 1; }
test -f "$lvp_dir/libvulkan_lvp.so" || { echo "::error::bundled libvulkan_lvp.so missing at $lvp_dir" >&2; exit 1; }
echo "== simrootfs bundled lavapipe VERSION: $(cat "$lvp_ver")"
lvp_api=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["ICD"]["api_version"])' "$lvp_dir/lvp_icd.json")
sudo mkdir -p "$ROOTFS/etc/vulkan/icd.d"
sudo tee "$ROOTFS/etc/vulkan/icd.d/lvp_icd.darwinkit.json" >/dev/null <<EOF
{
    "ICD": {
        "api_version": "$lvp_api",
        "library_arch": "64",
        "library_path": "/opt/darwinkit/usr/share/x86sim/payload/linux/mtlvk/target/lavapipe/libvulkan_lvp.so"
    },
    "file_format_version": "1.0.1"
}
EOF
sudo chmod 0644 "$ROOTFS/etc/vulkan/icd.d/lvp_icd.darwinkit.json"
# Mount /proc briefly so std::env::current_exe() (/proc/self/exe) inside mtlvk works identically to WSL2.
sudo mkdir -p "$ROOTFS/proc"
sudo mount -t proc proc "$ROOTFS/proc"
gpu_json=$(sudo chroot --userspec=1000:1000 "$ROOTFS" /opt/darwinkit/usr/share/x86sim/payload/linux/mtlvk/target/release/mtlvk --list-gpus 2>&1 || true)
sudo umount "$ROOTFS/proc"
echo "== simrootfs bundled mtlvk --list-gpus: $gpu_json"
if ! echo "$gpu_json" | grep -q 'Mesa 26\.'; then
  echo "::error::simrootfs mtlvk did not select bundled Wave L Mesa 26.x Lavapipe: $gpu_json" >&2
  exit 1
fi
gpu_count=$(python3 -c 'import json,sys; print(len(json.loads(sys.argv[1])))' "$gpu_json")
if [[ "$gpu_count" != "1" ]]; then
  echo "::error::expected exactly 1 bundled Lavapipe adapter in simrootfs, got $gpu_count: $gpu_json" >&2
  exit 1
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
export X86SIM_DARLING_MODE="${X86SIM_DARLING_MODE:-userns}"
export XDG_DATA_HOME="${XDG_DATA_HOME:-/var/lib/darwinkit/xdg-data}"
export XDG_CACHE_HOME="${XDG_CACHE_HOME:-/var/lib/darwinkit/xdg-cache}"
export XDG_CONFIG_HOME="${XDG_CONFIG_HOME:-/var/lib/darwinkit/xdg-config}"
case "${1:-}" in
  -h|--help|help|-V|--version|version) ;;
  *) mkdir -p "$X86SIM_DATA" "$X86SIM_CACHE" "$X86SIM_SCRATCH" "$XDG_DATA_HOME" "$XDG_CACHE_HOME" "$XDG_CONFIG_HOME" ;;
esac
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

res["fallback_ok"] = True
if not res["pagemap_scan"] or not res["procmap_query"]:
    res["note"] = (
        "Stock WSL2 kernel lacks optional 6.7+/6.11+ ioctls; x86sim uses its built-in "
        "fallback path cleanly (no custom kernel required)."
    )
else:
    res["note"] = "Full 6.11+ kernel fast-path ioctls available."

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
echo "== Packing $ARCHIVE (zstd -${ZSTD_LEVEL}, SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH})"
# Plain deterministic GNU tar + zstd for compact distribution; `x86sim.exe` decompresses .tar.zst on the fly into `wsl --import -`.
sudo tar --sort=name --mtime="@${SOURCE_DATE_EPOCH}" --numeric-owner -C "$ROOTFS" -cf - . \
  | zstd -T0 -"${ZSTD_LEVEL}" -f -o "$ARCHIVE"
(cd "$OUT_DIR" && sha256sum "$(basename "$ARCHIVE")" > "$(basename "$ARCHIVE").sha256")
size_bytes=$(stat -c %s "$ARCHIVE")
size_mb=$(( (size_bytes + 1048575) / 1048576 ))
echo "== simrootfs archive size: ${size_mb} MB (${size_bytes} bytes; target <= ${SIMROOTFS_MAX_MB} MB)"
if [[ "$size_mb" -gt "$SIMROOTFS_MAX_MB" ]]; then
  if [[ "$SIMROOTFS_ENFORCE_BUDGET" = "1" ]]; then
    echo "::error::simrootfs exceeded ${SIMROOTFS_MAX_MB} MB diet budget (${size_mb} MB)" >&2
    exit 1
  else
    echo "::warning::simrootfs (${size_mb} MB) exceeded target diet budget (${SIMROOTFS_MAX_MB} MB)" >&2
  fi
fi
ls -lh "$ARCHIVE"
cat "${ARCHIVE}.sha256"
