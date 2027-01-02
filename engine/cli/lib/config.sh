# x86Sim: the configuration, its one implementation (sourced, POSIX sh): the Makefile and build scripts source it before
# any Rust is built; the Rust core (core/src/config.rs) reads what it settles. The caller sets
# X86SIM_ROOT (the repo root).
# Order: environment > config file ($X86SIM_CONFIG, default $X86SIM_ROOT/x86sim.env) > defaults below.
# The sudo password is never configured here: scripts that need root read SUDO_PASS from the environment
# (or use a cached sudo).
: "${X86SIM_ROOT:?X86SIM_ROOT must be set}"
_x86sim_keys="X86SIM_ARCH X86SIM_PREFIX X86SIM_RUNTIME X86SIM_DEVICE X86SIM_STATE X86SIM_SCRATCH X86SIM_MTLVK X86SIM_MAC X86SIM_FM_RELAY X86SIM_SCREENS X86SIM_BOOT_SECS X86SIM_DPREFIX X86SIM_DARLING_BUILD X86SIM_METAL MTLVK_DEVICE MTLVK_DEVICE_ID VK_ICD_FILENAMES MESA_VK_DEVICE_SELECT DISPLAY X86SIM_MAX_DEVICES X86SIM_COUNT_WATCHES X86SIM_MIN_FREE_MEM X86SIM_MAX_LOAD X86SIM_TOTAL_MEM_MAX X86SIM_MEM_MAX X86SIM_CPU_QUOTA X86SIM_CPU_WEIGHT X86SIM_IO_MAX X86SIM_IO_BOOT_MAX X86SIM_IO_TEST_MAX X86SIM_IO_TEST_IOPS X86SIM_IO_IOPS X86SIM_DEVICE_SWAP"
_x86sim_lim_keys="X86SIM_MAX_DEVICES X86SIM_COUNT_WATCHES X86SIM_MIN_FREE_MEM X86SIM_MAX_LOAD X86SIM_TOTAL_MEM_MAX X86SIM_MEM_MAX X86SIM_CPU_QUOTA X86SIM_CPU_WEIGHT X86SIM_IO_MAX X86SIM_IO_BOOT_MAX X86SIM_IO_TEST_MAX X86SIM_IO_TEST_IOPS X86SIM_IO_IOPS X86SIM_DEVICE_SWAP"
# limit values an earlier config.sh exported only because limits.env (or x86sim.env) had them, not the caller: dropped,
# so a long-lived parent (the hub's x86sim serve) never freezes them and a saved change applies to the next command.
# A value the caller set differs from the recorded one and is kept.
# Records are newline-delimited (preserving spaces inside values such as X86SIM_IO_MAX="/dev/sda 400M"), and every key
# is strictly allowlisted against ^[A-Z0-9_]+$ and $_x86sim_lim_keys before eval.
_x86sim_nl='
'
if [ -n "${X86SIM_LIMITS_FROM_FILE:-}" ]; then
	_x86sim_ifs_set=${IFS+set}
	_x86sim_old_ifs=${IFS-}
	case $- in *f*) _x86sim_noglob=1 ;; *) _x86sim_noglob=0; set -f ;; esac
	case "$X86SIM_LIMITS_FROM_FILE" in
		*"$_x86sim_nl"*) IFS=$_x86sim_nl ;;
		*)
			# Single-line value: treat as one KEY=VALUE record if it starts with a known limit key,
			# otherwise split on spaces for legacy multi-key callers without spaces in values.
			_x86sim_head=${X86SIM_LIMITS_FROM_FILE# }
			_x86sim_hk=${_x86sim_head%%=*}
			case "$_x86sim_head" in
				*" X86SIM_"*=*) IFS=' ' ;;
				*) IFS=$_x86sim_nl ;;
			esac
			unset _x86sim_head _x86sim_hk
			;;
	esac
	for _kv in $X86SIM_LIMITS_FROM_FILE; do
		case "$_kv" in *=*) ;; *) continue ;; esac
		_k=${_kv%%=*}
		case "$_k" in ''|*[!A-Z0-9_]*) continue ;; esac
		case " $_x86sim_lim_keys " in *" $_k "*) ;; *) continue ;; esac
		eval "_v=\${$_k-}"
		if [ "$_v" = "${_kv#*=}" ]; then unset "$_k"; fi
	done
	if [ "$_x86sim_ifs_set" = set ]; then IFS=$_x86sim_old_ifs; else unset IFS; fi
	if [ "$_x86sim_noglob" = 0 ]; then set +f; fi
	unset _x86sim_ifs_set _x86sim_old_ifs _x86sim_noglob
fi
unset X86SIM_LIMITS_FROM_FILE
_x86sim_saved=""
for _k in $_x86sim_keys; do
	eval "_v=\${$_k+set}"
	if [ "$_v" = set ]; then eval "_x86sim_env_$_k=\$$_k"; _x86sim_saved="$_x86sim_saved $_k"; fi
done
# host-wide resource limits (x86sim ctl limits, docs/LIMITS.md; x86sim limits set, the web hub): the user's, shared by every
# checkout; x86sim.env may set the same keys (it is read after)
_lim=${X86SIM_LIMITS_CONFIG:-${XDG_CONFIG_HOME:-$HOME/.config}/x86sim/limits.env}
if [ -f "$_lim" ]; then . "$_lim"; fi
_cfg=${X86SIM_CONFIG:-$X86SIM_ROOT/x86sim.env}
if [ -f "$_cfg" ]; then . "$_cfg"; fi
for _k in $_x86sim_saved; do eval "$_k=\$_x86sim_env_$_k; unset _x86sim_env_$_k"; done
# Open files: a systemd user manager (Ubuntu's default) or a login shell starts processes with a soft limit of 1024.
# Darling keeps each thread's darlingserver socket at the top of the soft limit (mldr's socket bitmap, at most 16384
# numbers) and other descriptors at 1000 and up, so with 1024 a process with a few dozen threads ran out (launchd_sim
# aborted, "Failed to create socket"). Raise the soft limit to the hard one (at most 65536) for everything started from
# here: darlingserver passes it on to every phone process.
_nof=$(ulimit -H -n 2>/dev/null)
case $_nof in unlimited) _nof=65536 ;; ''|*[!0-9]*) _nof= ;; esac
if [ -n "$_nof" ]; then
	[ "$_nof" -gt 65536 ] && _nof=65536
	_cur=$(ulimit -S -n 2>/dev/null)
	case $_cur in ''|*[!0-9]*) ;; *) [ "$_cur" -lt "$_nof" ] && ulimit -S -n "$_nof" 2>/dev/null ;; esac
fi
unset _nof _cur
: "${X86SIM_PREFIX:=$X86SIM_ROOT/darling-prefix}"
: "${X86SIM_ARCH:=arm64}"
: "${X86SIM_RUNTIME:=$X86SIM_ROOT/runtimes/ios-27.2-24B8117-arm64/RuntimeRoot}"
: "${X86SIM_DEVICE:=$X86SIM_ROOT/var/device-a64}"
: "${X86SIM_STATE:=$X86SIM_ROOT/var/run}"
# An AppImage install (its data dir: app/<version>/ and cli -> app/...) keeps its scratch where its AppRun puts it,
# ${XDG_CACHE_HOME:-~/.cache}/x86sim, also for tools started from a shell without AppRun (#51); a checkout: ~/scratch/x86sim
if [ -z "${X86SIM_SCRATCH:-}" ] && [ -d "$X86SIM_ROOT/app" ] && [ -L "$X86SIM_ROOT/cli" ]; then
	X86SIM_SCRATCH=${XDG_CACHE_HOME:-$HOME/.cache}/x86sim
fi
: "${X86SIM_SCRATCH:=$HOME/scratch/x86sim}"
: "${X86SIM_MTLVK:=$X86SIM_ROOT/linux/mtlvk/target/release/mtlvk}"
: "${X86SIM_MAC:=}"
: "${X86SIM_FM_RELAY:=}"   # FoundationModels through a Mac (x86sim.env.example)
: "${X86SIM_SCREENS:=$X86SIM_SCRATCH/screens}"   # working screenshots (docs/screens holds the published images only)
: "${X86SIM_BOOT_SECS:=86400}"
# Darling build directory (cmake -B)
: "${X86SIM_DARLING_BUILD:=$X86SIM_ROOT/external/darling/build}"
: "${X86SIM_DPREFIX:=${DPREFIX:-$HOME/.darling}}"   # the Darling container prefix (DPREFIX)
export X86SIM_ARCH X86SIM_ROOT X86SIM_PREFIX X86SIM_RUNTIME X86SIM_DEVICE X86SIM_STATE X86SIM_SCRATCH X86SIM_MTLVK X86SIM_MAC X86SIM_FM_RELAY \
	X86SIM_SCREENS X86SIM_BOOT_SECS X86SIM_DPREFIX X86SIM_DARLING_BUILD
# Headless hosts (no DISPLAY / WAYLAND_DISPLAY) lift boot disk cap to 400M until Home (#627/#709),
# and UI tests lift to 400M / 40000 IOPS (#707) unless explicitly configured.
if [ -z "${X86SIM_IO_BOOT_MAX+x}" ] && [ -z "${DISPLAY:-}" ] && [ -z "${WAYLAND_DISPLAY:-}" ]; then
	X86SIM_IO_BOOT_MAX=400M
fi
: "${X86SIM_IO_TEST_MAX:=400M}"
: "${X86SIM_IO_TEST_IOPS:=40000}"
# the resource limits (x86sim ctl limits; a device's scope: x86sim ctl boot) when set here or in limits.env
for _k in X86SIM_METAL MTLVK_DEVICE MTLVK_DEVICE_ID VK_ICD_FILENAMES MESA_VK_DEVICE_SELECT X86SIM_MEM_MAX X86SIM_CPU_QUOTA X86SIM_CPU_WEIGHT X86SIM_IO_MAX X86SIM_IO_BOOT_MAX X86SIM_IO_TEST_MAX X86SIM_IO_TEST_IOPS X86SIM_IO_IOPS X86SIM_TOTAL_MEM_MAX X86SIM_MAX_DEVICES X86SIM_COUNT_WATCHES X86SIM_MIN_FREE_MEM X86SIM_MAX_LOAD X86SIM_DEVICE_SWAP; do eval "if [ -n \"\${$_k+x}\" ]; then export $_k; fi"; done
# which of them came from the files, not the caller (see the top), newline-delimited so spaces stay intact
X86SIM_LIMITS_FROM_FILE=""
for _k in $_x86sim_lim_keys; do
	case " $_x86sim_saved " in *" $_k "*) continue ;; esac
	eval "if [ -n \"\${$_k+x}\" ]; then X86SIM_LIMITS_FROM_FILE=\"\${X86SIM_LIMITS_FROM_FILE:+\$X86SIM_LIMITS_FROM_FILE\$_x86sim_nl}$_k=\$$_k\"; fi"
done
export X86SIM_LIMITS_FROM_FILE
# the chosen device's frame ring unless the caller chose one: the /dev/shm link a boot makes for that device
# (var/device-a64 -> x86sim-a64-simfb.ring, var/device-a64-<name> -> x86sim-a64-<name>-simfb.ring, as mksimdevice and
# the launcher's ring_for). A fixed default made screenshot / wait / fps read the main phone's ring for every device.
if [ -z "${SIMFB_RING_LINUX+x}" ]; then
	_v=$(basename "${A64_DEVICE:-$X86SIM_DEVICE}")
	export SIMFB_RING_LINUX=/dev/shm/x86sim-${_v#device-}-simfb.ring
fi
# derived
X86SIM_DARLING="$X86SIM_PREFIX/bin/darling"
X86SIM_DVIEW=/Volumes/SystemRoot   # Linux / as seen inside Darling
mkdir -p "$X86SIM_STATE" "$X86SIM_SCRATCH" 2>/dev/null
export X86SIM_DARLING X86SIM_DVIEW
unset _k _v _kv _cfg _lim _x86sim_saved _x86sim_keys _x86sim_lim_keys _x86sim_nl
# run a command as root: SUDO_PASS from the environment, else sudo's own prompt on a terminal, else only a cached
# sudo (sudo -n: an unattended empty or wrong password, repeated, trips faillock)
x86sim_sudo() {
	if [ -n "${SUDO_PASS:-}" ]; then printf '%s\n' "$SUDO_PASS" | sudo -S -p '' "$@"
	elif [ -t 0 ]; then sudo "$@"
	else sudo -n "$@"; fi
}
