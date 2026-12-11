#!/bin/sh
# x86Sim release build: packages for building Darling + our Linux pieces on Ubuntu 24.04 (the CI runner and the local
# docker check in build/release/README in docs/RELEASE.md). Run as root (CI: sudo). LLVM_VERSION picks clang from
# apt.llvm.org (our Darling fork is developed with clang 23; -fno-objc-constant-literals needs a recent clang).
# --pack: only appimage.sh's tools, no toolchain (CI, when every component comes from its cache).
set -e
LLVM_VERSION=${LLVM_VERSION:-23}
export DEBIAN_FRONTEND=noninteractive
# a stalled mirror (GitHub's runners fetch through a mirror list; on 2026-11-11 one stopped answering mid-download and
# apt-get waited for 20+ minutes) times out after 30 s and is retried / the next mirror is tried, instead of hanging
cat > /etc/apt/apt.conf.d/80x86sim-retries <<'APT'
Acquire::Retries "5";
Acquire::http::Timeout "30";
Acquire::https::Timeout "30";
APT
# 2026-11-11 the runners' resolver (Azure DNS, via systemd-resolved) stopped answering for the Ubuntu archives while
# other names resolved: then use public resolvers as well
if ! getent hosts archive.ubuntu.com >/dev/null && [ -d /run/systemd/resolve ]; then
	echo "deps: archive.ubuntu.com does not resolve; adding public DNS servers"
	mkdir -p /etc/systemd/resolved.conf.d
	printf '[Resolve]\nDNS=1.1.1.1 8.8.8.8\nFallbackDNS=1.0.0.1 8.8.4.4\n' > /etc/systemd/resolved.conf.d/80-x86sim.conf
	systemctl restart systemd-resolved
	for i in 1 2 3 4 5; do getent hosts archive.ubuntu.com >/dev/null && break; sleep 2; done
	getent hosts archive.ubuntu.com || echo "deps: archive.ubuntu.com still does not resolve"
fi
# GitHub's runners fetch Ubuntu through a mirror list (/etc/apt/apt-mirrors.txt: azure.archive.ubuntu.com, since
# 2026-11 us-east-2.ec2.archive.ubuntu.com). A dead mirror (2026-11-11) and a slow one (2026-11-24: ~50 kB/s, the
# Packages step timed out on every run) both stall the build; apt only fails over on errors, not on slowness. So time
# a ~1.5 MB download from the runner's mirrors and a few others and put the fastest first.
if [ -f /etc/apt/apt-mirrors.txt ]; then
	best= best_speed=0
	for m in $(cut -f1 /etc/apt/apt-mirrors.txt) http://archive.ubuntu.com/ubuntu/ http://azure.archive.ubuntu.com/ubuntu/ \
		http://us.archive.ubuntu.com/ubuntu/ http://mirrors.edge.kernel.org/ubuntu/; do
		case $m in */) ;; *) m=$m/ ;; esac
		s=$(curl -fsS --max-time 10 -o /dev/null -w '%{speed_download}' "${m}dists/noble/main/binary-amd64/Packages.gz" \
			2>/dev/null) || s=0
		s=${s%.*}
		echo "deps: mirror $m: $((s / 1024)) kB/s"
		[ "${s:-0}" -gt "$best_speed" ] && best=$m best_speed=$s
	done
	if [ -n "$best" ]; then
		echo "deps: using $best"
		{ printf '%s\tpriority:1\n' "$best"; printf '%s\tpriority:2\n' http://archive.ubuntu.com/ubuntu/; } \
			> /etc/apt/apt-mirrors.txt
	fi
fi
apt-get update -q
# --pack: only what appimage.sh needs (CI runs that restore every built component from its cache and only pack)
if [ "${1:-}" = --pack ]; then
	apt-get install -y -q --no-install-recommends curl git python3 file desktop-file-utils squashfs-tools zsync zstd libglib2.0-bin
	exit 0
fi
# Darling's own list (external/darling/debian/control), minus i386 (TARGET_i386=OFF), plus what our pieces and the
# AppImage need (boost for dynarmic, squashfs/zsync for packing, file/desktop-file-utils for appimagetool's checks)
apt-get install -y -q --no-install-recommends \
	ca-certificates curl wget gnupg lsb-release software-properties-common git cmake ninja-build bison flex pkg-config python3 \
	libfuse-dev libudev-dev libcairo2-dev libgl1-mesa-dev libglu1-mesa-dev libtiff5-dev libfreetype-dev libelf-dev \
	libxml2-dev libegl1-mesa-dev libfontconfig1-dev libbsd-dev libxrandr-dev libxcursor-dev libxi-dev libgif-dev libavutil-dev \
	libpulse-dev libavformat-dev libavcodec-dev libswresample-dev libswscale-dev libdbus-1-dev libxkbfile-dev libssl-dev libcap-dev \
	libcap2-bin libvulkan-dev libboost-dev xz-utils file desktop-file-utils squashfs-tools zsync patchelf build-essential ccache \
	zstd libglib2.0-bin \
	llvm-20-dev libpolly-20-dev python3-pip python3-mako python3-yaml python3-packaging glslang-tools libdrm-dev \
	libzstd-dev zlib1g-dev libvulkan1
# build/lavapipe.sh (Mesa wants meson 1.4 or newer; noble has 1.3): LLVM 20 is Ubuntu's, with static libraries
pip3 install --break-system-packages -q 'meson==1.12.1'
if ! command -v clang-$LLVM_VERSION >/dev/null; then
	curl -fsSL https://apt.llvm.org/llvm.sh -o /tmp/llvm.sh
	bash /tmp/llvm.sh "$LLVM_VERSION"
	apt-get install -y -q --no-install-recommends lld-$LLVM_VERSION llvm-$LLVM_VERSION-dev libclang-$LLVM_VERSION-dev
fi
for t in clang clang++ ld.lld ld64.lld llvm-ar llvm-nm llvm-ranlib llvm-strip llvm-objcopy llvm-config lld; do
	[ -x /usr/bin/$t-$LLVM_VERSION ] && ln -sfn /usr/bin/$t-$LLVM_VERSION /usr/local/bin/$t
done
clang --version | head -1
# Darling's fseventsd (fanotify) includes <linux/types.h> with Darling's include path, which misses Debian's multiarch
# asm/ dir (Arch and Fedora have /usr/include/asm)
[ -e /usr/include/asm ] || ln -s x86_64-linux-gnu/asm /usr/include/asm
