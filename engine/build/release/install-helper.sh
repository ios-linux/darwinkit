#!/bin/sh
# x86Sim: the one privileged step of the AppImage setup, run as root by pkexec (or sudo):
#   install-helper.sh install <staged Darling dir> <darling id> [sha256-manifest]
#   install-helper.sh uninstall
# Darling's launcher bin/darling must be setuid root (it creates the container's namespaces and overlay mount, then
# drops to the user), and its install prefix is compiled in (/opt/x86sim/darling: darling execs bin/darlingserver
# from it, darlingserver overlays libexec/darling). An AppImage can carry neither a setuid file nor a fixed path, so the
# Darling tree is copied to /opt/x86sim/darling-<id>, owned by root, and the /opt/x86sim/darling symlink is switched
# to it (atomically: running phones keep the tree they started with). The current and the previous tree are kept.
set -eu
umask 077
# X86SIM_OPT: tests only (pkexec and sudo clear the environment, so a normal run always uses /opt/x86sim)
T=${X86SIM_OPT:-/opt/x86sim}
[ "$(id -u)" = 0 ] || { echo "install-helper: must run as root" >&2; exit 1; }
[ ! -L "$T" ] || { echo "install-helper: target root $T must not be a symlink" >&2; exit 2; }

SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)

is_elf() {
	[ -f "$1" ] && [ ! -L "$1" ] && [ "$(od -An -tx1 -N4 "$1" 2>/dev/null | tr -d ' \n')" = "7f454c46" ]
}

# Computes the Darling tree content id identically to engine/build/release/appimage.sh.
# Second arg (optional): override mode for ./bin/darling (handles non-root FUSE staging stripping 4755 -> 755).
compute_darling_id() {
	_root=$1
	_darling_mode=${2:-}
	(cd "$_root" && find . -type f -o -type l | LC_ALL=C sort | while IFS= read -r _f; do
		if [ -L "$_f" ]; then
			printf '%s -> %s\n' "$_f" "$(readlink "$_f")"
		else
			_m=$(stat -c %a "$_f")
			if [ -n "$_darling_mode" ] && [ "$_f" = "./bin/darling" ]; then
				_m=$_darling_mode
			fi
			printf '%s %s %s\n' "$_f" "$_m" "$(sha256sum < "$_f" | cut -c1-16)"
		fi
	done | sha256sum | cut -c1-16)
}

verify_manifest() {
	_root=$1
	_manifest=$2
	[ -f "$_manifest" ] && [ ! -L "$_manifest" ] || { echo "install-helper: invalid manifest $_manifest" >&2; exit 2; }
	_covered_darling=0
	_covered_server=0
	while IFS= read -r _line || [ -n "$_line" ]; do
		[ -n "$_line" ] || continue
		case "$_line" in \#*) continue ;; esac
		_want=${_line%%[[:space:]]*}
		_rel=${_line#*"$_want"}
		_rel=${_rel# }
		_rel=${_rel# }
		_rel=${_rel#\*}
		_rel=${_rel#./}
		case "$_want" in
			*[!0-9a-fA-F]*) echo "install-helper: malformed digest in manifest" >&2; exit 2 ;;
		esac
		[ "${#_want}" = 64 ] || { echo "install-helper: invalid SHA-256 length in manifest" >&2; exit 2; }
		case "$_rel" in
			''|/*|*../*|*/..|..|*/./*|*\\*) echo "install-helper: unsafe manifest path $_rel" >&2; exit 2 ;;
		esac
		_walk=$_root
		_rem=$_rel
		while :; do
			case "$_rem" in
				*/*)
					_seg=${_rem%%/*}
					_rem=${_rem#*/}
					[ -n "$_seg" ] && [ "$_seg" != "." ] && [ "$_seg" != ".." ] || { echo "install-helper: unsafe manifest path $_rel" >&2; exit 2; }
					_walk="$_walk/$_seg"
					[ -d "$_walk" ] && [ ! -L "$_walk" ] || { echo "install-helper: manifest parent missing or symlink: $_rel" >&2; exit 2; }
					;;
				*)
					break
					;;
			esac
		done
		_target="$_root/$_rel"
		[ -f "$_target" ] && [ ! -L "$_target" ] || { echo "install-helper: manifest target missing or symlink: $_rel" >&2; exit 2; }
		_got=$(sha256sum < "$_target" | cut -c1-64)
		_want_lc=$(printf '%s' "$_want" | tr 'A-F' 'a-f')
		[ "$_got" = "$_want_lc" ] || { echo "install-helper: SHA-256 mismatch for $_rel (got $_got, expected $_want_lc)" >&2; exit 2; }
		[ "$_rel" = "bin/darling" ] && _covered_darling=1
		[ "$_rel" = "bin/darlingserver" ] && _covered_server=1
	done < "$_manifest"
	[ "$_covered_darling" = 1 ] && [ "$_covered_server" = 1 ] || {
		echo "install-helper: SHA-256 manifest must cover both bin/darling and bin/darlingserver" >&2
		exit 2
	}
}

case "${1:-}" in
install)
	[ "$#" -ge 3 ] || { echo "usage: install-helper.sh install <dir> <id> [sha256-manifest]" >&2; exit 2; }
	SRC=$2 ID=$3 MANIFEST=${4:-}
	case "$ID" in '' | *[!0-9a-f]*) echo "install-helper: bad id" >&2; exit 2 ;; esac
	if [ -f "$SCRIPT_DIR/DARLING_ID" ] && [ ! -L "$SCRIPT_DIR/DARLING_ID" ]; then
		EXPECTED_ID=$(tr -d ' \t\r\n' < "$SCRIPT_DIR/DARLING_ID")
		[ "$ID" = "$EXPECTED_ID" ] || { echo "install-helper: id mismatch against bundled DARLING_ID" >&2; exit 2; }
	fi
	[ -d "$SRC" ] && [ ! -L "$SRC" ] || { echo "install-helper: source must be a real directory: $SRC" >&2; exit 2; }
	[ -d "$SRC/bin" ] && [ ! -L "$SRC/bin" ] || { echo "install-helper: invalid $SRC/bin" >&2; exit 2; }
	[ -f "$SRC/bin/darling" ] && [ ! -L "$SRC/bin/darling" ] || { echo "install-helper: bin/darling missing or symlink in $SRC" >&2; exit 2; }
	[ -f "$SRC/bin/darlingserver" ] && [ ! -L "$SRC/bin/darlingserver" ] || { echo "install-helper: bin/darlingserver missing or symlink in $SRC" >&2; exit 2; }

	D=$T/darling-$ID
	mkdir -p "$T"
	chmod 755 "$T"
	if [ ! -f "$D/.x86sim-complete" ]; then
		rm -rf "$D.tmp"
		mkdir -m 0700 "$D.tmp"
		trap 'rm -rf "$D.tmp"' EXIT
		cp -a "$SRC/." "$D.tmp/"
		# Never follow symlinks when taking root ownership inside the isolated 0700 staging directory.
		chown -hR root:root "$D.tmp"

		# Re-verify inside root-owned 0700 staging dir (closes TOCTOU window during pkexec/sudo prompt).
		[ -d "$D.tmp/bin" ] && [ ! -L "$D.tmp/bin" ] || { echo "install-helper: staged bin is not a real directory" >&2; exit 2; }
		[ -f "$D.tmp/bin/darling" ] && [ ! -L "$D.tmp/bin/darling" ] || { echo "install-helper: staged bin/darling is missing or symlink" >&2; exit 2; }
		[ -f "$D.tmp/bin/darlingserver" ] && [ ! -L "$D.tmp/bin/darlingserver" ] || { echo "install-helper: staged bin/darlingserver is missing or symlink" >&2; exit 2; }
		is_elf "$D.tmp/bin/darling" || { echo "install-helper: staged bin/darling is not an ELF binary" >&2; exit 2; }
		is_elf "$D.tmp/bin/darlingserver" || { echo "install-helper: staged bin/darlingserver is not an ELF binary" >&2; exit 2; }

		# Cryptographically verify staged files before granting setuid root:
		# 1. Bundled DARLING_SHA256SUMS always takes precedence over caller-supplied $4.
		_has_bundled_id=0
		if [ -f "$SCRIPT_DIR/DARLING_ID" ] && [ ! -L "$SCRIPT_DIR/DARLING_ID" ]; then
			_has_bundled_id=1
		fi
		if [ -f "$SCRIPT_DIR/DARLING_SHA256SUMS" ] && [ ! -L "$SCRIPT_DIR/DARLING_SHA256SUMS" ]; then
			MANIFEST="$SCRIPT_DIR/DARLING_SHA256SUMS"
		fi
		if [ -n "$MANIFEST" ]; then
			verify_manifest "$D.tmp" "$MANIFEST"
		fi
		# 2. Always verify full-tree SHA-256 content hash matches DARLING_ID when bundled DARLING_ID is
		#    present (even if a manifest was passed) OR whenever no manifest was provided.
		if [ "$_has_bundled_id" = 1 ] || [ -z "$MANIFEST" ]; then
			ACTUAL_ID=$(compute_darling_id "$D.tmp")
			if [ "$ACTUAL_ID" != "$ID" ]; then
				ACTUAL_ID_SUID=$(compute_darling_id "$D.tmp" 4755)
				if [ "$ACTUAL_ID_SUID" != "$ID" ]; then
					echo "install-helper: Darling tree integrity check failed (got $ACTUAL_ID, expected $ID)" >&2
					exit 2
				fi
			fi
		fi

		# Strip any pre-existing setuid/setgid bits across all non-symlinks, then harden permissions.
		find "$D.tmp" ! -type l -exec chmod u-s,g-s,go-w,a+rX {} +
		_var_tmp="$D.tmp/libexec/darling/private/var/tmp"
		if [ -d "$_var_tmp" ] \
			&& [ ! -L "$D.tmp/libexec" ] \
			&& [ ! -L "$D.tmp/libexec/darling" ] \
			&& [ ! -L "$D.tmp/libexec/darling/private" ] \
			&& [ ! -L "$D.tmp/libexec/darling/private/var" ] \
			&& [ ! -L "$_var_tmp" ]; then
			chmod 1777 "$_var_tmp"
		fi
		[ -f "$D.tmp/bin/darling" ] && [ ! -L "$D.tmp/bin/darling" ] || { echo "install-helper: bin/darling became a symlink" >&2; exit 2; }
		chmod 4755 "$D.tmp/bin/darling"
		printf '%s\n' "$ID" > "$D.tmp/.x86sim-complete"
		chmod 644 "$D.tmp/.x86sim-complete"
		chmod 755 "$D.tmp"
		rm -rf "$D"
		mv "$D.tmp" "$D"
		trap - EXIT
	fi
	prev=$(readlink "$T/darling" 2>/dev/null || true)
	ln -sfn "darling-$ID" "$T/darling.new"
	mv -Tf "$T/darling.new" "$T/darling"
	# keep the new and the previous tree only
	for d in "$T"/darling-*; do
		b=$(basename "$d")
		[ "$b" = "darling-$ID" ] || [ "$b" = "$prev" ] || rm -rf "$d"
	done
	echo "installed $D"
	# releases up to 0.1.0-pre8 (x86Code) installed into /opt/x86code
	[ -n "${X86SIM_OPT:-}" ] || rm -rf /opt/x86code
	;;
uninstall)
	rm -rf "$T"
	[ -n "${X86SIM_OPT:-}" ] || rm -rf /opt/x86code
	echo "removed $T"
	;;
*)
	echo "usage: install-helper.sh install <dir> <id> [sha256-manifest] | uninstall" >&2
	exit 2
	;;
esac
