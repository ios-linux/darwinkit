#!/usr/bin/env bash
# x86Sim in CI: the steps of the GitHub Action (action.yml, ci/cleanup/action.yml), usable as they are from GitLab CI,
# other CI systems and self-hosted runners (docs/CI.md).
#
#   x86sim-ci.sh install [latest|vX.Y.Z|PATH.AppImage|installed]
#                         the release AppImage, unpacked once (no FUSE needed) into $X86SIM_CI_DIR/appimage, with
#                         the x86sim command in $X86SIM_CI_DIR/bin (added to GITHUB_PATH when there is one)
#   x86sim-ci.sh cache-keys
#                         KEY=VALUE lines: what to cache and under which keys (runtime-path/-key, prepared-path/-key)
#   x86sim-ci.sh prepare  Darling usable without root, the runtime (downloaded from Apple when not cached), its
#                         pre-translated image, and a base device booted once to its home screen and kept as the saved
#                         state $X86SIM_CI_BASE: everything a cache can hold, so the next run boots at once
#   x86sim-ci.sh boot N   N devices of the pool $X86SIM_CI_POOL made from the saved base state and booted to their home
#                         screens; $X86SIM_CI_ENV (a file for `x86sim env`) applied to each. Prints the names; writes
#                         devices= / device= / pool= to GITHUB_OUTPUT when there is one
#   x86sim-ci.sh collect DIR
#                         each running device's capture (screen, last seconds, accessibility snapshot, logs) under
#                         DIR/devices, plus the host's limits / check / pool state, for the job's artifacts
#   x86sim-ci.sh down [--delete]
#                         stop the pool's devices (--delete: remove them too)
#
# Settings (environment): X86SIM_CI_DIR (default $RUNNER_TEMP/x86sim-ci or ~/.cache/x86sim-ci): the AppImage and the
# commands; X86SIM_DATA / X86SIM_CACHE: x86Sim's data and cache (runtimes, devices / pre-translated code; default
# ~/.local/share/x86sim, ~/.cache/x86sim); X86SIM_CI_RUNTIME (default 24B8117, iOS 27.2); X86SIM_CI_MODEL (default
# "iPhone 17 Pro"); X86SIM_CI_FIDELITY (fast|high, default fast); X86SIM_CI_POOL (default ci); X86SIM_CI_BASE (default
# ci-base); X86SIM_CI_BOOT_SECS (default 900: a boot slower than this fails the step); X86SIM_CI_DRY=1: print the
# commands that change something instead of running them (a check of the script on a machine without phones).
set -euo pipefail

REPO=${X86SIM_CI_REPO:-ios-linux/darwinkit}
CI_DIR=${X86SIM_CI_DIR:-${RUNNER_TEMP:-$HOME/.cache}/x86sim-ci}
RUNTIME=${X86SIM_CI_RUNTIME:-24B8117}
MODEL=${X86SIM_CI_MODEL:-iPhone 17 Pro}
FIDELITY=${X86SIM_CI_FIDELITY:-fast}
POOL=${X86SIM_CI_POOL:-ci}
BASE=${X86SIM_CI_BASE:-ci-base}
BOOT_SECS=${X86SIM_CI_BOOT_SECS:-900}
DATA=${X86SIM_DATA:-${XDG_DATA_HOME:-$HOME/.local/share}/x86sim}
CACHE=${X86SIM_CACHE:-${XDG_CACHE_HOME:-$HOME/.cache}/x86sim}
export X86SIM_DATA=$DATA X86SIM_CACHE=$CACHE
# no hub window in CI, no updater prompts
export X86SIM_NO_AUTO_AOT=${X86SIM_NO_AUTO_AOT:-1}

say() { printf 'x86sim-ci: %s\n' "$*" >&2; }
die() { say "$*"; [ -n "${GITHUB_ACTIONS:-}" ] && printf '::error::%s\n' "$*"; exit 1; }
assert_single_line() {
	case $2 in
		*$'\n'*|*$'\r'*) die "$1 must not contain newline characters" ;;
	esac
}
# a command that changes something: printed instead under X86SIM_CI_DRY=1
run() {
	if [ "${X86SIM_CI_DRY:-0}" = 1 ]; then printf 'would run:'; printf ' %q' "$@"; printf '\n'; return 0; fi
	"$@"
}
x86sim() { "$CI_DIR/bin/x86sim" "$@"; }
group() { if [ -n "${GITHUB_ACTIONS:-}" ]; then echo "::group::$*"; else say "$*"; fi; }
endgroup() { [ -z "${GITHUB_ACTIONS:-}" ] || echo "::endgroup::"; }

# the release's AppImage name, URL, and SHA256SUMS URL: a tag, or the newest release
release_assets() {
	local api=https://api.github.com/repos/$REPO/releases
	if [ "$1" = latest ]; then api=$api/latest; else api=$api/tags/$1; fi
	local auth=()
	[ -z "${GITHUB_TOKEN:-}" ] || auth=(-H "Authorization: Bearer $GITHUB_TOKEN")
	curl -fsSL --max-time 60 --retry 3 "${auth[@]}" "$api" |
		python3 -c '
import json, sys
assets = json.load(sys.stdin).get("assets", [])
img = next((x for x in assets if x["name"].endswith("-x86_64.AppImage")), None)
sums = next((x for x in assets if x["name"] == "SHA256SUMS"), None)
if img:
    print(img["name"])
    print(img["browser_download_url"])
    print(sums["browser_download_url"] if sums else "")
'
}

verify_appimage_sha256() {
	local file=$1 asset_name=$2 sums_file=$3 pinned=${4:-}
	local sums_digest
	sums_digest=$(awk -v f="$asset_name" '$2 == f && $1 ~ /^[0-9a-f]{64}$/ {print $1; exit}' "$sums_file")
	[ -n "$sums_digest" ] || die "SHA256SUMS does not contain a valid SHA-256 entry for $asset_name"
	if [ -n "$pinned" ]; then
		[[ "$pinned" =~ ^[0-9a-f]{64}$ ]] || die "X86SIM_CI_SHA256 must be a 64-character lowercase hex SHA-256"
		[ "$sums_digest" = "$pinned" ] || die "release SHA256SUMS digest ($sums_digest) does not match pinned X86SIM_CI_SHA256 ($pinned) for $asset_name"
	fi
	local expected=${pinned:-$sums_digest}
	printf '%s  %s\n' "$expected" "$file" | sha256sum -c - >/dev/null || die "SHA-256 verification failed for $asset_name"
}

cmd_install() {
	local want=${1:-latest}
	[ "$(uname -s)-$(uname -m)" = Linux-x86_64 ] || die "x86Sim runs on x86-64 Linux (this is $(uname -s)-$(uname -m))"
	assert_single_line "X86SIM_CI_DIR" "$CI_DIR"
	mkdir -p "$CI_DIR/bin"
	if [ "$want" = installed ]; then
		command -v x86sim >/dev/null || die "install installed: no x86sim on PATH"
		ln -sfn "$(command -v x86sim)" "$CI_DIR/bin/x86sim"
	else
		local img=$CI_DIR/x86sim.AppImage
		if [ -f "$want" ]; then
			if [ -n "${X86SIM_CI_SHA256:-}" ]; then
				[[ "$X86SIM_CI_SHA256" =~ ^[0-9a-f]{64}$ ]] || die "X86SIM_CI_SHA256 must be a 64-character lowercase hex SHA-256"
				printf '%s  %s\n' "$X86SIM_CI_SHA256" "$want" | sha256sum -c - >/dev/null || die "SHA-256 verification failed for $want"
			fi
			cp "$want" "$img"
		else
			local meta asset_name url sums_url
			meta=$(release_assets "$want") || die "no release $want of $REPO"
			asset_name=$(printf '%s\n' "$meta" | sed -n '1p')
			url=$(printf '%s\n' "$meta" | sed -n '2p')
			sums_url=$(printf '%s\n' "$meta" | sed -n '3p')
			[ -n "$url" ] || die "release $want has no x86_64 AppImage"
			[ -n "$sums_url" ] || die "release $want has no SHA256SUMS asset; refusing unverified AppImage download"
			local part="$img.part.$$" sums="$CI_DIR/SHA256SUMS.$$"
			# shellcheck disable=SC2064
			trap "rm -f -- $(printf '%q %q' "$part" "$sums")" EXIT
			group "download $url"
			run curl -fsSL --max-time 60 --retry 3 -o "$sums" "$sums_url"
			run curl -fsSL --max-time 1800 --retry 3 -o "$part" "$url"
			if [ "${X86SIM_CI_DRY:-0}" != 1 ]; then
				verify_appimage_sha256 "$part" "$asset_name" "$sums" "${X86SIM_CI_SHA256:-}"
				mv "$part" "$img"
				rm -f -- "$sums"
			fi
			trap - EXIT
			endgroup
		fi
		if [ "${X86SIM_CI_DRY:-0}" != 1 ]; then
			chmod +x "$img"
			# unpacked once: no FUSE on hosted runners, and no unpacking at every command
			rm -rf "$CI_DIR/appimage" "$CI_DIR/squashfs-root"
			(cd "$CI_DIR" && ./x86sim.AppImage --appimage-extract >/dev/null) && mv "$CI_DIR/squashfs-root" "$CI_DIR/appimage"
		fi
		local q_apprun
		printf -v q_apprun '%q' "$CI_DIR/appimage/AppRun"
		printf '#!/bin/sh\nexec %s x86sim "$@"\n' "$q_apprun" > "$CI_DIR/bin/x86sim"
		chmod +x "$CI_DIR/bin/x86sim"
	fi
	[ -z "${GITHUB_PATH:-}" ] || echo "$CI_DIR/bin" >> "$GITHUB_PATH"
	[ "${X86SIM_CI_DRY:-0}" = 1 ] || "$CI_DIR/appimage/AppRun" version 2>/dev/null || true
}

version() {
	if [ -f "$CI_DIR/appimage/usr/share/x86sim/VERSION" ]; then cat "$CI_DIR/appimage/usr/share/x86sim/VERSION"; else echo unknown; fi
}

cmd_cache_keys() {
	local v
	v=$(version)
	# Apple's runtime: the same for every x86Sim version (unpacked as x86sim runtime fetch does)
	echo "runtime-path=$DATA/runtimes"
	echo "runtime-key=x86sim-runtime-$RUNTIME-v1"
	# the pre-translated code is x86Sim's own (its translator), the base device the model's and fidelity's
	printf 'prepared-path=%s\t%s\n' "$CACHE/jitcache" "$DATA/var/saved/$(slug "$BASE")"
	echo "prepared-key=x86sim-prepared-$v-$RUNTIME-$(printf %s "$MODEL" | tr -c 'A-Za-z0-9' -)-$FIDELITY-v1"
}

# Darling without root: the user-namespace mode, which Ubuntu 24.04+ blocks through AppArmor unless allowed (one sysctl,
# with the runner's passwordless sudo); elsewhere it works as it is
darling_mode() {
	if unshare -r -m true 2>/dev/null && unshare -r -m -p -f --mount-proc true 2>/dev/null; then return 0; fi
	local f=/proc/sys/kernel/apparmor_restrict_unprivileged_userns
	if [ -r "$f" ] && [ "$(cat "$f")" = 1 ] && sudo -n true 2>/dev/null; then
		say "allowing unprivileged user namespaces (Ubuntu's AppArmor restriction; for Darling's no-root mode)"
		run sudo -n sysctl -q -w kernel.apparmor_restrict_unprivileged_userns=0
		return 0
	fi
	if [ -e /run/.containerenv ] || [ -e /.dockerenv ]; then
		say "in a container without user namespaces: Darling's nonroot mode"
		return 0
	fi
	die "Darling needs unprivileged user namespaces (or a root install: x86sim aot setup install-darling); see docs/CI.md"
}

runtime_dir() {
	local d
	for d in "$DATA"/runtimes/*-"$RUNTIME"-arm64; do [ -d "$d/RuntimeRoot" ] && { echo "$d"; return 0; }; done
	return 1
}

cmd_prepare() {
	darling_mode
	mkdir -p "$DATA" "$CACHE"
	group "setup check"
	x86sim aot setup check || true
	endgroup
	if ! runtime_dir >/dev/null; then
		group "runtime $RUNTIME from Apple (about 8 GB)"
		run timeout 5400 "$CI_DIR/bin/x86sim" runtime fetch "$RUNTIME"
		endgroup
	else
		say "runtime $RUNTIME: $(runtime_dir) (cached)"
	fi
	group "pre-translated image"
	# only stale and missing chunks are built: nothing when the cache had them
	run timeout 7200 "$CI_DIR/bin/x86sim" aot update
	endgroup
	if [ -f "$DATA/var/saved/$(slug "$BASE")/saved.json" ]; then
		say "base device: saved state $BASE (cached)"
		return 0
	fi
	group "base device $BASE ($MODEL), first boot"
	local b=ci-prep-$$
	run "$CI_DIR/bin/x86sim" device create --model "$MODEL" --ios "$RUNTIME" "$b"
	run "$CI_DIR/bin/x86sim" fidelity "$b" "$FIDELITY"
	run "$CI_DIR/bin/x86sim" start "$b" --wait 120
	if ! run timeout $((BOOT_SECS + 60)) "$CI_DIR/bin/x86sim" --phone "$b" wait home "$BOOT_SECS"; then
		x86sim device delete "$b" --stop || true
		die "the base device did not reach its home screen in $BOOT_SECS s"
	fi
	run "$CI_DIR/bin/x86sim" stop "$b"
	run "$CI_DIR/bin/x86sim" saved save "$b" "$BASE" --replace
	run "$CI_DIR/bin/x86sim" device delete "$b"
	endgroup
}

slug() { printf %s "$1" | tr '[:upper:]' '[:lower:]' | sed 's/[^a-z0-9][^a-z0-9]*/-/g; s/^-//; s/-$//' | cut -c1-24 | sed 's/-$//'; }

cmd_boot() {
	local n=${1:-1}
	case $n in '' | *[!0-9]*) die "boot N: a number of devices" ;; esac
	group "pool $POOL: $n device(s) from $BASE"
	run timeout $((BOOT_SECS * n + 300)) "$CI_DIR/bin/x86sim" pool up "$n" --pool "$POOL" --from "$BASE" --force
	endgroup
	local devs
	if [ "${X86SIM_CI_DRY:-0}" = 1 ]; then
		devs=$(seq -s, -f "$POOL-%g" 1 "$n")
	else
		devs=$(x86sim pool status --pool "$POOL" --json | python3 -c 'import json,sys; print(",".join(m["phone"] for m in json.load(sys.stdin)["members"] if m.get("ready")))')
	fi
	[ -n "$devs" ] || die "no device of pool $POOL reached its home screen"
	if [ -n "${X86SIM_CI_ENV:-}" ]; then
		local d
		for d in ${devs//,/ }; do run "$CI_DIR/bin/x86sim" env "$d" --file "$X86SIM_CI_ENV"; done
	fi
	echo "$devs"
	assert_single_line "devices" "$devs"
	assert_single_line "X86SIM_CI_POOL" "$POOL"
	if [ -n "${GITHUB_OUTPUT:-}" ]; then
		{
			echo "devices=$devs"
			echo "device=${devs%%,*}"
			echo "pool=$POOL"
		} >> "$GITHUB_OUTPUT"
	fi
	[ -z "${GITHUB_ENV:-}" ] || echo "X86SIM_POOL=$POOL" >> "$GITHUB_ENV"
}

cmd_collect() {
	local dir=${1:?collect DIR}
	mkdir -p "$dir/devices" "$dir/host"
	x86sim limits --json > "$dir/host/limits.json" 2>&1 || true
	x86sim aot check --json --no-aot > "$dir/host/check.json" 2>&1 || true
	x86sim pool status --pool "$POOL" > "$dir/host/pool.txt" 2>&1 || true
	local running
	running=$(x86sim aot sim status --json 2>/dev/null | python3 -c 'import json,sys; print(" ".join(s["id"] for s in json.load(sys.stdin)["phones"] if s.get("state") not in ("off", None)))' || true)
	local d
	for d in $running; do
		say "collecting $d"
		# a capture bundle when this x86Sim has one (screen, last seconds, snapshot, logs); else the pieces
		if timeout 180 "$CI_DIR/bin/x86sim" capture "$d" --out "$dir/devices" --label ci-end >/dev/null 2>"$dir/devices/$d.capture.log"; then
			continue
		fi
		mkdir -p "$dir/devices/$d"
		timeout 60 "$CI_DIR/bin/x86sim" --phone "$d" screenshot "$dir/devices/$d/screen.png" >/dev/null 2>&1 || true
		timeout 60 "$CI_DIR/bin/x86sim" --phone "$d" snapshot > "$dir/devices/$d/snapshot.txt" 2>&1 || true
		timeout 60 "$CI_DIR/bin/x86sim" --phone "$d" ps > "$dir/devices/$d/processes.txt" 2>&1 || true
	done
}

cmd_down() {
	local del=()
	[ "${1:-}" != --delete ] || del=(--delete)
	run timeout 600 "$CI_DIR/bin/x86sim" pool down --pool "$POOL" "${del[@]}" || say "pool down: $?"
}

c=${1:-}
[ $# -gt 0 ] && shift
case $c in
install) cmd_install "$@" ;;
cache-keys) cmd_cache_keys ;;
prepare) cmd_prepare ;;
boot) cmd_boot "$@" ;;
collect) cmd_collect "$@" ;;
down) cmd_down "$@" ;;
*) sed -n '2,/^set -euo/p' "$0" | sed '$d; s/^# \{0,1\}//'; [ -z "$c" ] || exit 2 ;;
esac
