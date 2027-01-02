#!/bin/sh
# x86Sim: Darling without root (the AppImage's "userns" mode, docs/RELEASE.md). Installed as bin/darling of
# <data>/app/<version>/darling-userns, which <data>/darling-prefix points at.
# Darling's binaries carry their install prefix (/opt/x86sim/darling) and bin/darling wants to be root to set up a
# container (namespaces, overlay mount). Here a long-lived "holder" process owns an unprivileged user namespace (the
# user is root inside it, nobody else outside) with its own mount namespace, where the AppImage's Darling tree is
# bind-mounted at /opt/x86sim/darling; every darling command joins it with nsenter. Containers live in that namespace,
# so the holder is kept per Darling build (pidfile in the cache dir) and restarted if gone.
# Inside the namespace /opt shows only x86sim/ (the rest of the host's /opt is hidden from Darling, not from Linux).
set -e
W=$(cd "$(dirname "$0")/.." && pwd -P)
TREE=$(cd "$W/../darling" && pwd -P)
ID=$(cat "$W/.x86sim-complete")
C=${X86SIM_SCRATCH:-${XDG_CACHE_HOME:-$HOME/.cache}/x86sim}
PIDF=$C/userns-$ID.pid
O=$C/userns-opt-$ID
holder() {
	p=$(cat "$PIDF" 2>/dev/null) || return 1
	[ -n "$p" ] && [ -e "/proc/$p/root/opt/x86sim/.holder-$ID" ] && echo "$p"
}
# /opt/x86sim/darling is a link in $O (bind-mounted at /opt): pointed at this version's tree on every call. A holder
# outlives app versions with the same Darling build (the updater installs new ones, AppRun keeps the newest two): its
# link went on naming the version that started it, and once that one was removed every boot failed ("nsenter: failed
# to execute /opt/x86sim/darling/bin/darling"). Same build id, same tree.
# Phones started at the same time run this concurrently (#376): serialize relink + holder creation
# under flock, replace the symlink atomically via rename, and close fd 9 before exec nsenter.
mkdir -p "$O/x86sim/device/data"
if command -v flock > /dev/null 2>&1; then exec 9> "$C/userns-$ID.lock"; flock 9; fi
relink() {
	[ -L "$2" ] && [ "$(readlink "$2")" = "$1" ] && return 0
	ln -sfn "$1" "$2.$$" && mv -Tf "$2.$$" "$2"
}
relink "$TREE" "$O/x86sim/darling"
if ! p=$(holder); then
	: > "$O/x86sim/.holder-$ID"
	rm -f "$PIDF"
	# the holder outlives this command: it must not keep what it inherited open. From the AppImage that is an fd on
	# its FUSE mount (and the runtime's pipe), so the AppImage process and its /tmp/.mount_* stayed for as long as
	# the holder lived. bash (cli/x86sim needs it anyway): sh may be dash, which cannot name fds above 9.
	setsid unshare -r -m bash -c 'for f in /proc/$$/fd/*; do f=${f##*/}; [ "$f" -gt 2 ] && eval "exec $f>&-"; done
		mount --bind "$1" /opt && echo $$ > "$2" && exec sleep 2147483647' sh "$O" "$PIDF" \
		< /dev/null > "$C/userns-$ID.log" 2>&1 &
	i=0
	until p=$(holder); do
		i=$((i + 1))
		[ $i -lt 50 ] || { echo "darling (userns): no namespace holder, see $C/userns-$ID.log" >&2; exit 1; }
		sleep 0.1
	done
fi
exec 9>&-
# Wave P (E8): optional single-userns OverlayFS golden clone & canonical data bind-mount.
# Uses `unshare -m` (private mount namespace inside the SAME single userns — zero nested userns, avoiding
# Ubuntu 24.04 AppArmor nested-userns & CVE-2023-0386 failures while keeping concurrent devices' canonical
# bind-mounts completely isolated).
# Live host<->guest IPC subdirs (`tmp`, `var/log`, `var/run`, `Media`, `x86sim-net`) are bind-mounted from
# `<device>/data` onto `$merged` BEFORE `mount --rbind "$merged" "$canon_dir"`, so host tools (`openurl`,
# `bootwatch`, `devctl`, `simctl`) and guest daemons share exact live inodes with zero OverlayFS upperdir
# mutation UB and full inotify delivery!
if [ -n "${X86SIM_OVERLAY_LOWER:-}" ] && [ -n "${X86SIM_OVERLAY_UPPER:-}" ] && [ -n "${X86SIM_OVERLAY_WORK:-}" ] && [ -n "${X86SIM_OVERLAY_MERGED:-}" ]; then
	exec nsenter --preserve-credentials -t "$p" -U -m -- unshare -m -- sh -e -c '
		lower=$1 upper=$2 work=$3 merged=$4 ux=$5 canon=$6 canon_dir=$7 host_data=$8
		shift 8
		mkdir -p "$upper" "$work" "$merged"
		merged_mi=$(printf "%s" "$merged" | sed -e "s/\\\\/\\\\134/g" -e "s/ /\\\\040/g" -e "s/	/\\\\011/g")
		if ! grep -Fq " $merged_mi " /proc/self/mountinfo 2>/dev/null; then
			opts="lowerdir=${lower},upperdir=${upper},workdir=${work},index=off,metacopy=off"
			[ "$ux" = "1" ] && opts="${opts},userxattr"
			mount -t overlay overlay -o "$opts" "$merged"
		fi
		# Bind-mount live host<->guest IPC directories from host_data into merged so host & guest
		# share the exact same live inodes (openurl queue/inotify, logs, launchd_bootstrap.plist, Media).
		if [ -n "$host_data" ] && [ "$host_data" != "$merged" ]; then
			for sub in tmp var/log var/run Media x86sim-net; do
				mkdir -p "$host_data/$sub" "$merged/$sub"
				mount --bind "$host_data/$sub" "$merged/$sub"
			done
		fi
		if [ "$canon" = "1" ] && [ -n "$canon_dir" ]; then
			if [ ! -d "$canon_dir" ] && ! mkdir -p "$canon_dir" 2>/dev/null; then
				canon_dir="/opt/x86sim/device/data"
				mkdir -p "$canon_dir"
			fi
			mount --rbind "$merged" "$canon_dir"
		fi
		exec /opt/x86sim/darling/bin/darling "$@"
	' sh "$X86SIM_OVERLAY_LOWER" "$X86SIM_OVERLAY_UPPER" "$X86SIM_OVERLAY_WORK" "$X86SIM_OVERLAY_MERGED" "${X86SIM_OVERLAY_USERXATTR:-1}" "${X86SIM_CANONICAL_DATA_MOUNT:-0}" "${X86SIM_CANONICAL_DATA_DIR:-/var/x86sim/device/data}" "${X86SIM_OVERLAY_HOST_DATA:-${X86SIM_DEVICE:+$X86SIM_DEVICE/data}}" "$@"
elif [ "${X86SIM_CANONICAL_DATA_MOUNT:-0}" = "1" ] && [ -n "${X86SIM_DEVICE:-}" ]; then
	exec nsenter --preserve-credentials -t "$p" -U -m -- unshare -m -- sh -e -c '
		src=$1 canon_dir=$2
		shift 2
		mkdir -p "$src"
		if [ ! -d "$canon_dir" ] && ! mkdir -p "$canon_dir" 2>/dev/null; then
			canon_dir="/opt/x86sim/device/data"
			mkdir -p "$canon_dir"
		fi
		mount --bind "$src" "$canon_dir"
		exec /opt/x86sim/darling/bin/darling "$@"
	' sh "$X86SIM_DEVICE/data" "${X86SIM_CANONICAL_DATA_DIR:-/var/x86sim/device/data}" "$@"
fi
exec nsenter --preserve-credentials -t "$p" -U -m -- /opt/x86sim/darling/bin/darling "$@"
