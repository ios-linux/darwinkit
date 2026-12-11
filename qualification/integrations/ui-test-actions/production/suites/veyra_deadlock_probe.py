"""Zero-PII deadlock tiebreaker for Veyra host-side diagnostic capture.

Strictly filters X86SIM_A64_GBT=1 dumps so ONLY allowlisted Darwin/Mach thunks,
numeric Mach headers/port counts, Linux /proc/<pid>/syscall peer daemon names,
and Apple dyld shared cache (/System/Library/, /usr/lib/) symbols are emitted.
Every non-system address or app-binary frame is collapsed to "<non-system>".
"""

import mmap
import os
from pathlib import Path
import re
import struct
import time

APPLE_CACHE_LO = 0x180000000
APPLE_CACHE_HI = 0x300000000
SYSTEM_PREFIXES = ("/System/Library/", "/usr/lib/")

ALLOWED_THUNKS = frozenset({
    "mach_msg", "mach_msg_trap", "mach_msg_overwrite_trap",
    "mach_msg2_trap", "mach_msg2_internal",
    "semaphore_wait_trap", "semaphore_timedwait_trap", "semaphore_wait_signal_trap",
    "__psynch_cvwait", "__psynch_mutexwait", "__psynch_rw_rdlock", "__psynch_rw_wrlock",
    "__ulock_wait", "__ulock_wait2",
    "kevent", "kevent64", "kevent_qos", "kevent_id",
    "__workq_kernreturn", "swtch_pri", "thread_switch",
    "__semwait_signal", "__semwait_signal_nocancel",
    "read", "write", "pread", "pwrite", "poll", "select", "recvmsg", "sendmsg",
    "objc_msgSend",
    "mach_vm_region", "mach_vm_region_recurse", "vm_region", "vm_region_64",
    "mach_vm_remap", "mach_vm_remap_new", "vm_remap", "vm_remap_new",
    "mach_vm_read", "mach_vm_read_overwrite", "vm_read", "vm_read_overwrite",
    "mach_vm_deallocate", "vm_deallocate",
    "task_info", "task_threads", "task_for_pid", "task_read_for_pid",
    "thread_suspend", "thread_resume", "proc_regionfilename",
})

ALLOWED_DAEMONS = frozenset({
    "darlingserver", "mtlvk", "metalhostd", "iosurfaced", "backboardd",
    "simax", "simaudio", "launchd", "launchd_sim", "SpringBoard", "runningboardd",
})

_TID_RE = re.compile(
    r"^--- tid (\d+) \(([^)]*)\) depth (\d+) (.*?)(?: \| wchan ([^|]*?))?(?: \| syscall (.*))?$"
)
_MSG_RE = re.compile(
    r"^\s*msg bits (0x[0-9a-fA-F]+) size (\d+) remote 0x[0-9a-fA-F]+ local 0x[0-9a-fA-F]+ voucher 0x[0-9a-fA-F]+ id (\d+)"
)
_FRAME_RE = re.compile(r"^\s*#-?\d+\s+(0x[0-9a-fA-F]+)(?:\s+(.*))?$")
_SAFE_SYM_RE = re.compile(r"^[A-Za-z0-9_.$@:+\[\]() -]{1,120}$")


def _uleb(buf, idx):
    res = shift = 0
    while idx < len(buf):
        byte = buf[idx]
        idx += 1
        res |= (byte & 0x7F) << shift
        shift += 7
        if byte < 0x80:
            return res, idx
    raise ValueError("truncated uleb128")


class AppleDyldCache:
    """Read-only export symbolizer strictly for Apple iOS simulator dyld shared cache."""

    def __init__(self, base_path):
        self.files = []
        self._handles = []
        self._export_cache = {}
        base = str(base_path)
        for suf in [""] + [f".{i:02d}" for i in range(1, 20)]:
            try:
                handle = open(base + suf, "rb")
            except OSError:
                break
            self._handles.append(handle)
            mm = mmap.mmap(handle.fileno(), 0, access=mmap.ACCESS_READ)
            mo, mc = struct.unpack_from("<II", mm, 0x10)
            maps = [struct.unpack_from("<QQQ", mm, mo + 32 * i) for i in range(mc)]
            self.files.append((mm, maps))
        if not self.files:
            raise OSError("empty dyld cache")
        m0 = self.files[0][0]
        io, ic = struct.unpack_from("<II", m0, 0x1C0)
        self.images = []
        for i in range(ic):
            addr, _, _, po, _ = struct.unpack_from("<QQQII", m0, io + 32 * i)
            end = m0.find(b"\0", po)
            if end > po:
                self.images.append((addr, m0[po:end].decode("utf-8", errors="ignore")))
        self.images.sort()

    def close(self):
        for mm, _ in self.files:
            try:
                mm.close()
            except OSError:
                pass
        for handle in self._handles:
            try:
                handle.close()
            except OSError:
                pass

    def _rd(self, addr, size):
        for mm, maps in self.files:
            for a, sz, fo in maps:
                if a <= addr < a + sz:
                    return mm[fo + addr - a:fo + addr - a + size]
        raise KeyError(hex(addr))

    def _image_of(self, addr):
        best = None
        for a, path in self.images:
            if a <= addr:
                best = (a, path)
            else:
                break
        return best

    def _exports(self, mh):
        cached = self._export_cache.get(mh)
        if cached is not None:
            return cached
        ncmds, sz = struct.unpack_from("<II", self._rd(mh, 32), 16)
        cmds = self._rd(mh + 32, sz)
        off = 0
        le = text = tr = None
        for _ in range(ncmds):
            cmd, csize = struct.unpack_from("<II", cmds, off)
            if cmd == 0x19:
                name = cmds[off + 8:off + 24].split(b"\0", 1)[0]
                vm, vs, fo = struct.unpack_from("<QQQ", cmds, off + 24)
                if name == b"__LINKEDIT":
                    le = vm - fo
                elif name == b"__TEXT":
                    text = (vm, vs)
            elif cmd == 0x80000033:
                tr = struct.unpack_from("<II", cmds, off + 8)
            off += csize
        out = []
        if tr and le is not None:
            blob = self._rd(le + tr[0], tr[1])

            def walk(i, prefix):
                ts, i2 = _uleb(blob, i)
                if ts:
                    fl, j = _uleb(blob, i2)
                    if (fl & 3) == 0 and not (fl & 8):
                        val, _ = _uleb(blob, j)
                        out.append((mh + val, prefix))
                k = i2 + ts
                count = blob[k]
                k += 1
                for _ in range(count):
                    end = blob.index(b"\0", k)
                    seg = blob[k:end].decode("utf-8", errors="ignore")
                    k = end + 1
                    child, k = _uleb(blob, k)
                    walk(child, prefix + seg)

            walk(0, "")
        result = (sorted(out), text)
        self._export_cache[mh] = result
        return result

    def symbolize(self, addr):
        if not (APPLE_CACHE_LO <= addr < APPLE_CACHE_HI):
            return None
        img = self._image_of(addr)
        if img is None:
            return None
        mh, path = img
        if not path.startswith(SYSTEM_PREFIXES):
            return None
        base = Path(path).name
        try:
            exps, text = self._exports(mh)
        except Exception:
            return f"{base}:<unexported>"
        if not text or not (text[0] <= addr < text[0] + text[1]):
            return None
        sym = None
        for a, name in exps:
            if a <= addr:
                sym = (a, name)
            else:
                break
        if sym and _SAFE_SYM_RE.match(sym[1]):
            return f"{base}:{sym[1]}+{addr - sym[0]:#x}"
        return f"{base}:<unexported>"


def _sanitize_thunk(raw_status):
    text = (raw_status or "").strip()
    if text.startswith("in thunk "):
        name = text[len("in thunk "):].strip()
        if name not in ALLOWED_THUNKS and name.startswith("_"):
            name = name[1:]
        return name if name in ALLOWED_THUNKS else "other_thunk"
    if text.startswith("idle"):
        return "idle"
    if text.startswith("running"):
        return "running_guest"
    return "unknown"


def _collapse_frames(raw_frames, symbolizer=None, max_frames=24):
    collapsed = []
    non_sys_run = 0
    for addr, where in raw_frames:
        label = None
        # Strict privacy gate: NEVER accept frames outside Apple dyld shared cache or with non-empty where().
        if not (where or "").strip() and APPLE_CACHE_LO <= addr < APPLE_CACHE_HI:
            if symbolizer is not None:
                try:
                    label = symbolizer(addr)
                except Exception:
                    label = None
            else:
                label = "apple_cache"
        if label:
            if non_sys_run:
                collapsed.append("<non-system>" if non_sys_run == 1 else f"<non-system x{non_sys_run}>")
                non_sys_run = 0
            collapsed.append(label)
        else:
            non_sys_run += 1
        if len(collapsed) >= max_frames:
            break
    if non_sys_run and len(collapsed) < max_frames:
        collapsed.append("<non-system>" if non_sys_run == 1 else f"<non-system x{non_sys_run}>")
    return collapsed


def sanitize_gbt_dump(text, main_tid=None, symbolizer=None):
    """Parse the newest === gbt section and return a strictly zero-PII dict."""
    sections = text.split("=== gbt ")
    if len(sections) < 2:
        return {"status": "empty-gbt-dump"}
    latest = sections[-1]
    threads = []
    cur = None
    for line in latest.splitlines():
        m = _TID_RE.match(line)
        if m:
            cur = {
                "tid": int(m.group(1)),
                "proc": m.group(2),
                "depth": int(m.group(3)),
                "thunk": _sanitize_thunk(m.group(4)),
                "wchan": (m.group(5) or "").strip(),
                "msg": None,
                "frames": [],
            }
            threads.append(cur)
            continue
        if cur is None:
            continue
        mm = _MSG_RE.match(line)
        if mm:
            cur["msg"] = {
                "bits": int(mm.group(1), 16),
                "size": int(mm.group(2)),
                "id": int(mm.group(3)),
            }
            continue
        mf = _FRAME_RE.match(line)
        if mf:
            cur["frames"].append((int(mf.group(1), 16), mf.group(2) or ""))

    if not threads:
        return {"status": "no-threads-in-gbt"}

    main = None
    if main_tid is not None:
        token = f"{main_tid}/task/{main_tid}"
        for t in threads:
            if t["tid"] == main_tid or t["proc"] == token:
                main = t
                break
    if main is None:
        # Fallback: first thread with depth > 0 (main thread is registered first).
        main = next((t for t in threads if t["depth"] > 0), threads[0])

    other_thunks = {}
    for t in threads:
        if t is main:
            continue
        key = t["thunk"]
        other_thunks[key] = other_thunks.get(key, 0) + 1

    out = {
        "status": "observed",
        "thread_count": len(threads),
        "main_depth": main["depth"],
        "main_in_thunk": main["thunk"],
        "apple_frames": _collapse_frames(main["frames"], symbolizer=symbolizer),
        "other_threads_thunks": other_thunks,
    }
    if main["msg"] is not None:
        out["mach_msg_header"] = main["msg"]
    return out


def sanitize_ports_dump(text):
    sections = text.split("=== ports ")
    if len(sections) < 2:
        return None
    latest = sections[-1]
    receive_ports = 0
    queued_ports = 0
    queued_in_port_set = 0
    for line in latest.splitlines():
        if "R" in line and "q=" in line:
            receive_ports += 1
            mq = re.search(r"\bq=(\d+)/", line)
            if mq and int(mq.group(1)) > 0:
                queued_ports += 1
                if "<== queued" in line or "pset=" in line:
                    queued_in_port_set += 1
    return {
        "receive_ports": receive_ports,
        "queued_ports": queued_ports,
        "queued_in_port_set": queued_in_port_set,
    }


def _find_dyld_cache():
    data = os.environ.get("X86SIM_DATA")
    if not data:
        return None
    for candidate in sorted(Path(data).glob(
        "runtimes/*/RuntimeRoot/System/Library/Caches/com.apple.dyld/dyld_sim_shared_cache_arm64"
    )):
        if candidate.is_file():
            return candidate
    return None


def _syscall_info(host_pid):
    try:
        parts = Path(f"/proc/{host_pid}/syscall").read_text(encoding="ascii", errors="ignore").split()
        if not parts or parts[0] == "running":
            return {"syscall_nr": "running"}
        nr = int(parts[0])
        fd = int(parts[1], 16) if len(parts) > 1 else None
        out = {"syscall_nr": nr}
        if fd is not None and 0 <= fd <= 4096:
            out["fd"] = fd
            try:
                target = os.readlink(f"/proc/{host_pid}/fd/{fd}")
                if target.startswith("socket:["):
                    out["fd_kind"] = "socket"
                elif target.startswith("anon_inode:"):
                    out["fd_kind"] = "anon_inode"
                elif target.startswith("pipe:["):
                    out["fd_kind"] = "pipe"
            except OSError:
                pass
        return out
    except (OSError, ValueError):
        return None


def _main_ticks(host_pid):
    try:
        stat = Path(f"/proc/{host_pid}/stat").read_text(encoding="ascii", errors="ignore")
        fields = stat.rsplit(")", 1)[1].lstrip().split()
        return int(fields[11]), int(fields[12])
    except (OSError, IndexError, ValueError):
        return None


def collect_deadlock_probe(host_pid, guest_pid):
    """Trigger X86SIM_A64_GBT once for a stuck host_pid and return sanitized diagnostics."""
    ticks0 = _main_ticks(host_pid)
    sc = _syscall_info(host_pid)
    scratch = os.environ.get("X86SIM_SCRATCH") or os.environ.get("X86SIM_CACHE")
    gbt_dir = (Path(scratch) if scratch else Path.home() / "scratch/x86sim") / "gbt"
    probe = {"status": "no-gbt-dump"}
    if sc:
        probe["linux_syscall"] = sc
    try:
        gbt_dir.mkdir(parents=True, exist_ok=True)
        (gbt_dir / "req").touch()
    except OSError:
        probe["status"] = "gbt-req-failed"
    time.sleep(2.0)
    ticks1 = _main_ticks(host_pid)
    if ticks0 is not None and ticks1 is not None:
        probe["main_utime_delta_2s"] = ticks1[0] - ticks0[0]
        probe["main_stime_delta_2s"] = ticks1[1] - ticks0[1]

    dump_files = sorted(
        (p for p in gbt_dir.glob(f"*.{host_pid}.txt") if p.is_file()),
        key=lambda p: p.stat().st_mtime,
        reverse=True,
    ) if gbt_dir.is_dir() else []
    if not dump_files and guest_pid:
        dump_files = sorted(
            (p for p in gbt_dir.glob(f"*.{guest_pid}.txt") if p.is_file()),
            key=lambda p: p.stat().st_mtime,
            reverse=True,
        ) if gbt_dir.is_dir() else []

    if dump_files:
        cache = None
        cache_path = _find_dyld_cache()
        if cache_path is not None:
            try:
                cache = AppleDyldCache(cache_path)
            except Exception:
                cache = None
        try:
            raw = dump_files[0].read_text(encoding="utf-8", errors="ignore")
            probe.update(sanitize_gbt_dump(
                raw,
                main_tid=host_pid,
                symbolizer=cache.symbolize if cache is not None else None,
            ))
            ports_file = dump_files[0].with_suffix(".ports.txt")
            if ports_file.is_file():
                ps = sanitize_ports_dump(ports_file.read_text(encoding="utf-8", errors="ignore"))
                if ps is not None:
                    probe["mach_ports_summary"] = ps
        finally:
            if cache is not None:
                cache.close()
    return probe
