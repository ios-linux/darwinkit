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
mkdir -p "$O/x86sim"
ln -sfn "$TREE" "$O/x86sim/darling"
if ! p=$(holder); then
	# Serialize holder creation so concurrent `darling` invocations (e.g. parallel
	# `CompileMetalFile` tasks) never spawn two competing user namespaces and overwrite
	# $PIDF while another process already launched a container inside the first holder.
	(
		if command -v flock >/dev/null 2>&1; then
			exec 9>"$C/userns-$ID.lock"
			flock 9
		fi
		if ! holder >/dev/null; then
			: > "$O/x86sim/.holder-$ID"
			rm -f "$PIDF"
			# the holder outlives this command: it must not keep what it inherited open. From the AppImage that is an fd on
			# its FUSE mount (and the runtime's pipe), so the AppImage process and its /tmp/.mount_* stayed for as long as
			# the holder lived. bash (cli/x86sim needs it anyway): sh may be dash, which cannot name fds above 9.
			setsid unshare -r -m bash -c 'for f in /proc/$$/fd/*; do f=${f##*/}; [ "$f" -gt 2 ] && eval "exec $f>&-"; done
				mount --bind "$1" /opt && echo $$ > "$2" && exec sleep 2147483647' sh "$O" "$PIDF" \
				< /dev/null > "$C/userns-$ID.log" 2>&1 &
			i=0
			until holder >/dev/null; do
				i=$((i + 1))
				[ $i -lt 50 ] || { echo "darling (userns): no namespace holder, see $C/userns-$ID.log" >&2; exit 1; }
				sleep 0.1
			done
		fi
	) || exit 1
	p=$(holder) || { echo "darling (userns): no namespace holder, see $C/userns-$ID.log" >&2; exit 1; }
fi
exec nsenter --preserve-credentials -t "$p" -U -m -- /opt/x86sim/darling/bin/darling "$@"
