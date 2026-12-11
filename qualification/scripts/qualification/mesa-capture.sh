#!/usr/bin/env bash
# Kernel invocation: PID TID signal. Live invocation: --modules|--stall PID.
set -eu
export LC_ALL=C
umask 077
mode=core
case ${1:-} in
  --modules|--stall) mode=${1#--}; shift ;;
esac
pid=${1:?}
tid=${2:-$pid}
signal=${3:-0}
[[ $pid =~ ^[1-9][0-9]*$ && $tid =~ ^[1-9][0-9]*$ && $signal =~ ^[0-9]+$ ]] || exit 2
proc=/proc/$pid
exe=$(readlink "$proc/exe") || exit 0
[[ ${exe##*/} == mtlvk ]] || exit 0

if [[ $mode == core ]]; then
  exec > "/mnt/mesa-faults/$pid.stack"
  printf 'event=crash pid=%s tid=%s signal=%s\n' "$pid" "$tid" "$signal"
elif [[ $mode == stall ]]; then
  printf 'event=live-snapshot pid=%s signal=none\n' "$pid"
fi

# Map ranges/offsets identify anonymous JIT PCs as well as ELF PCs. Drop
# arbitrary mapping names. Read the mapped inode, including replaced DSOs.
declare -A seen
while read -r range perms offset dev inode path; do
  module=${path##*/}
  module=${module%" (deleted)"}
  case $module in
    mtlvk|libvulkan_lvp.so) ;;
    libLLVM*) [[ $module =~ ^libLLVM[-.0-9a-zA-Z]*\.so([.0-9]*)$ ]] || module=other ;;
    *) module=other ;;
  esac
  if [[ $mode != modules ]]; then
    printf 'map %s %s %s %s\n' "$range" "$perms" "$offset" "$module"
  fi
  [[ $module != other && -z ${seen[$dev:$inode]:-} ]] || continue
  seen[$dev:$inode]=1
  # map_files can require CAP_CHECKPOINT_RESTORE. Verify device and inode
  # before using a pathname fallback in the renderer's mount namespace.
  file=$proc/map_files/$range
  id=$(readelf -n "$file" 2>/dev/null | awk '/Build ID:/{print $NF; exit}')
  if [[ -z $id && $path == /* ]]; then
    file=$proc/root$path
    if [[ $(stat -Lc '%Hd %Ld %i' "$file" 2>/dev/null) == "$((16#${dev%:*})) $((16#${dev#*:})) $inode" ]]; then
      id=$(readelf -n "$file" 2>/dev/null | awk '/Build ID:/{print $NF; exit}')
    fi
  fi
  [[ $id =~ ^[[:xdigit:]]+$ ]] || id=unavailable
  printf 'mapped %s build_id=%s\n' "$module" "$id"
done < "$proc/maps"

[[ $mode != modules ]] || exit 0
args=(-p "$pid")
commands=(-ex 'thread apply all x/i $pc')
if [[ $mode == core ]]; then
  tmp=$(mktemp /mnt/mesa-core.XXXXXX)
  trap 'rm -f -- "$tmp"' EXIT
  cat > "$tmp"
  args=("$proc/exe" "$tmp")
  # Select the kernel-reported LWP even when the debugger's default differs.
  commands=(-ex "python next(t for t in gdb.selected_inferior().threads() if t.ptid[1] == $tid).switch()"
            -ex 'info registers rax rbx rcx rdx rsi rdi rbp rsp r8 r9 r10 r11 r12 r13 r14 r15 rip'
            -ex 'x/i $pc')
  if [[ $signal == 11 ]]; then
    commands+=(-ex 'printf "fault_address=0x%lx\n", (unsigned long)$_siginfo._sifields._sigfault.si_addr')
  fi
fi
# Only emit numeric LWP/PC/frame data and instruction mnemonic. GDB's raw
# output can include source paths, user-controlled names and argument values.
set -o pipefail
timeout 45 gdb -nx -nh -batch -iex 'set auto-load off' -iex 'set debuginfod enabled off' \
  -iex 'set print symbol off' -iex 'set print address on' -ex 'set print frame-arguments none' \
  "${commands[@]}" -ex 'thread apply all bt 16' "${args[@]}" 2>/dev/null |
  sed -nE 's/^Thread [0-9]+ .*\(LWP ([0-9]+)\).*/thread lwp=\1/p
    /^fault_address=0x[[:xdigit:]]+$/p
    s/^(r(ax|bx|cx|dx|si|di|bp|sp|ip|[89]|1[0-5]))[[:space:]]+(0x[[:xdigit:]]+).*/\1=\3/p
    h
    s/^([=>[:space:]]*)(0x[[:xdigit:]]+)( <.*>)?:[[:space:]]+([[:alnum:].]+).*/pc=\2 instruction=\4/p
    g
    s/^([=>[:space:]]*)(0x[[:xdigit:]]+)( <.*>)?:[[:space:]]+[[:alnum:].]+[[:space:]]+([%$()0-9a-fxrispbdlwch,+*[:space:]-]+)([[:space:]]+#.*)?$/operands=\4/p
    s/^#([0-9]+)[[:space:]]+(0x[[:xdigit:]]+).*/frame=\1 pc=\2/p' || printf 'debugger=incomplete\n'
