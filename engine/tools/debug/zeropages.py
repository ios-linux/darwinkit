#!/usr/bin/env python3
"""zeropages.py: a phone's resident anonymous memory that is all zero, by mapping class and by process.

Counts only pages that are really in RAM: /proc/<pid>/pagemap present (not swapped), private (bit 61 clear) and not
the kernel's shared zero page (kpageflags ZERO_PAGE). Reading /proc/<pid>/mem of an untouched anonymous range also
returns zeros without faulting anything in, so hashing whole mappings counts gigabytes of address space as "zero
pages" (docs/DEBUGGING.md, Memory). Shared pages (memfds) are counted once per page under "SHARED <class>", apart
from the per-process totals. Needs root: Yama keeps /proc/<pid>/mem of other processes closed, and pagemap gives no
page frame numbers (needed for the zero-page check) to anyone else.
Usage: sudo python3 tools/debug/zeropages.py [--json OUT] [--regions] (--scope x86sim-N.scope | --pids PID...)
  --scope    every process of a phone (its cgroup: systemctl --user list-units 'x86sim-*.scope')
  --regions  also the largest zero runs per class (address, size, size of the mapping) for drilling in
"""
import collections, json, os, re, struct, sys

PAGE = 4096
GUEST_LO, GUEST_HI = 0x1_0000_0000, 0x7f00_0000_0000

def scope_pids(scope):
    for base, dirs, files in os.walk("/sys/fs/cgroup"):
        if os.path.basename(base) == scope:
            return [int(x) for x in open(os.path.join(base, "cgroup.procs")).read().split()]
    sys.exit(f"no cgroup {scope}")

def cls(name, lo, hi):
    if not name:
        if lo < 0x1_0000_0000:
            return "anon-low"
        if lo < GUEST_HI:
            return "guest-anon"
        return "host-anon"
    if name.startswith("[anon:"):
        return name
    if name.startswith("/memfd:"):
        n = name[7:].replace("(deleted)", "").strip()
        return "memfd:" + re.sub(r"[0-9a-f]{6,}|\d+", "#", n)
    if name.startswith("["):
        return name
    if lo < GUEST_HI and lo >= 0x1_0000_0000:
        return "guest-file-cow"
    return "host-file-cow"

kpf = None
zero_pfns = {}
seen_shared = set()
errors = []

def is_zero_pfn(pfn):
    global kpf
    if pfn in zero_pfns:
        return zero_pfns[pfn]
    if kpf is None:
        kpf = open("/proc/kpageflags", "rb", buffering=0)
    kpf.seek(pfn * 8)
    f = struct.unpack("<Q", kpf.read(8))[0]
    z = bool(f & (1 << 24))
    zero_pfns[pfn] = z
    return z

def scan(pid, regions):
    comm = open(f"/proc/{pid}/comm").read().strip()
    maps = []
    for l in open(f"/proc/{pid}/maps"):
        f = l.split(None, 5)
        lo, hi = (int(x, 16) for x in f[0].split("-"))
        name = f[5].strip() if len(f) > 5 else ""
        if name in ("[vvar]", "[vdso]", "[vsyscall]", "[vvar_vclock]"):
            continue
        maps.append((lo, hi, f[1], name))
    out = collections.defaultdict(lambda: [0, 0, 0])  # class -> [anon pages, zero pages, zero pages shared(not excl)]
    runs = collections.defaultdict(list)
    pm = open(f"/proc/{pid}/pagemap", "rb", buffering=0)
    mem = open(f"/proc/{pid}/mem", "rb", buffering=0)
    for lo, hi, perm, name in maps:
        c = cls(name, lo, hi)
        a = lo
        while a < hi:
            n = min((hi - a) // PAGE, 4096)
            pm.seek((a // PAGE) * 8)
            raw = pm.read(n * 8)
            ents = struct.unpack(f"<{len(raw)//8}Q", raw)
            i = 0
            while i < len(ents):
                e = ents[i]
                if not (e >> 63) & 1 or (e >> 62) & 1:
                    i += 1
                    continue
                if (e >> 61) & 1:
                    # shared page (memfd / shmem / file): count once per PFN, only for shared-memory mappings
                    pfn = e & ((1 << 55) - 1)
                    if (name.startswith("/memfd:") or name.startswith("/dev/shm") or "SYSV" in name or (not name and perm[3] == "s")) and pfn not in seen_shared:
                        seen_shared.add(pfn)
                        try:
                            mem.seek(a + i * PAGE); pg = mem.read(PAGE)
                        except OSError:
                            pg = b"x"
                        sc = "SHARED " + c
                        out[sc][0] += 1
                        if pg.count(0) == PAGE:
                            out[sc][1] += 1
                    i += 1
                    continue
                pfn = e & ((1 << 55) - 1)
                if pfn and is_zero_pfn(pfn):
                    i += 1
                    continue
                # contiguous run of resident anon pages
                j = i
                while j < len(ents) and (ents[j] >> 63) & 1 and not (ents[j] >> 61) & 3:
                    j += 1
                try:
                    mem.seek(a + i * PAGE)
                    buf = mem.read((j - i) * PAGE)
                except OSError:
                    i = j
                    continue
                zr = None
                for k in range(len(buf) // PAGE):
                    ek = ents[i + k]
                    pk = ek & ((1 << 55) - 1)
                    if pk and is_zero_pfn(pk):
                        continue
                    out[c][0] += 1
                    pg = buf[k * PAGE:(k + 1) * PAGE]
                    if pg.count(0) == PAGE:
                        out[c][1] += 1
                        if not (ek >> 56) & 1:
                            out[c][2] += 1
                        if regions:
                            addr = a + (i + k) * PAGE
                            if zr and zr[1] == addr:
                                zr[1] = addr + PAGE
                            else:
                                zr = [addr, addr + PAGE]
                                runs[c].append((zr, lo, hi))
                i = j
            a += n * PAGE
    return comm, out, runs

def main():
    args = sys.argv[1:]
    js = None
    regions = "--regions" in args
    if regions:
        args.remove("--regions")
    if "--json" in args:
        i = args.index("--json"); js = args[i + 1]; del args[i:i + 2]
    if len(args) < 2 or args[0] not in ("--scope", "--pids"):
        sys.exit(__doc__)
    if args[0] == "--scope":
        pids = scope_pids(args[1])
    else:
        pids = [int(x) for x in args[1:]]
    byproc = {}
    bycls = collections.defaultdict(lambda: [0, 0, 0])
    byproccls = collections.defaultdict(collections.Counter)
    allruns = collections.defaultdict(list)
    for p in pids:
        try:
            comm, out, runs = scan(p, regions)
        except (OSError, ValueError) as ex:
            errors.append((p, str(ex)[:60]))
            continue
        key = f"{comm}[{p}]"
        byproc[key] = [sum(v[0] for c, v in out.items() if not c.startswith("SHARED")), sum(v[1] for c, v in out.items() if not c.startswith("SHARED"))]
        for c, v in out.items():
            for k in range(3):
                bycls[c][k] += v[k]
            byproccls[c][key] += v[1]
        for c, r in runs.items():
            for zr, lo, hi in r:
                allruns[c].append((zr[1] - zr[0], key, zr[0], hi - lo, lo))
    mb = lambda pg: pg * PAGE / 1048576
    if errors:
        print("unreadable:", errors[:5], len(errors))
    ta = sum(v[0] for v in byproc.values()); tz = sum(v[1] for v in byproc.values())
    print(f"processes {len(byproc)}  resident anon {mb(ta):.0f} MB  all-zero {mb(tz):.0f} MB")
    print("\nby class: anon MB, zero MB, zero%, (zero not-exclusive MB)  top processes by zero MB")
    for c, v in sorted(bycls.items(), key=lambda x: -x[1][1])[:30]:
        top = ", ".join(f"{k} {mb(z):.1f}" for k, z in byproccls[c].most_common(4))
        print(f"{mb(v[0]):8.1f} {mb(v[1]):7.1f} {100*v[1]/max(v[0],1):4.0f}% ({mb(v[2]):.1f})  {c[:36]:36} {top}")
    print("\nby process: anon MB, zero MB")
    for k, v in sorted(byproc.items(), key=lambda x: -x[1][1])[:25]:
        print(f"{mb(v[0]):8.1f} {mb(v[1]):7.1f}  {k}")
    if regions:
        print("\nlargest zero runs: size KB, proc, addr, mapping KB, mapping start")
        for c in sorted(allruns, key=lambda c: -bycls[c][1])[:8]:
            print(f"-- {c}")
            szh = collections.Counter()
            for s, k, a, ms, lo in allruns[c]:
                szh[ms] += s
            print("   zero KB by mapping size KB:", ", ".join(f"{ms//1024}:{s//1024}" for ms, s in szh.most_common(8)))
            for s, k, a, ms, lo in sorted(allruns[c], reverse=True)[:6]:
                print(f"   {s//1024:7} {k:28} {a:#x} {ms//1024} {lo:#x}")
    if js:
        json.dump({"byproc": byproc, "bycls": bycls, "byproccls": {c: dict(v) for c, v in byproccls.items()}}, open(js, "w"))

main()
