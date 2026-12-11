"""XCTest's messaging protocols (XCTMessagingChannel_*) from XCTestCore's ObjC metadata: method names and types."""
import struct, subprocess, sys, re
path = sys.argv[1]
data = open(path, "rb").read()
# fat?
magic = struct.unpack_from(">I", data, 0)[0]
off0 = 0
if magic in (0xcafebabe,):
    n = struct.unpack_from(">I", data, 4)[0]
    for i in range(n):
        cpu, sub, off, size, align = struct.unpack_from(">IIIII", data, 8 + 20 * i)
        if cpu == 0x0100000c:
            off0 = off
d = data[off0:]
ncmds = struct.unpack_from("<I", d, 16)[0]
p = 32
segs = []
for _ in range(ncmds):
    cmd, sz = struct.unpack_from("<II", d, p)
    if cmd == 0x19:
        name = d[p + 8:p + 24].rstrip(b"\0").decode()
        vm, vms, fo, fs = struct.unpack_from("<QQQQ", d, p + 24)
        segs.append((name, vm, vms, fo, fs))
    p += sz
base = next(s[1] for s in segs if s[0] == "__TEXT")
def v2o(v):
    for n, vm, vms, fo, fs in segs:
        if vm <= v < vm + vms:
            return fo + v - vm
    return None
def ptr(o):
    raw = struct.unpack_from("<Q", d, o)[0]
    t = raw & 0xFFFFFFFFF
    return t + base if t < base else t
def cstr(v):
    o = v2o(v)
    if o is None: return "?"
    e = d.index(b"\0", o)
    return d[o:e].decode(errors="replace")
nm = subprocess.run(["llvm-nm", "--arch=arm64", "--defined-only", path], capture_output=True, text=True).stdout
syms = {}
for ln in nm.splitlines():
    parts = ln.split()
    if len(parts) >= 3:
        syms[parts[2]] = int(parts[0], 16)
want = sys.argv[2] if len(sys.argv) > 2 else "XCTMessagingChannel_"
for name, addr in sorted(syms.items()):
    m = re.match(r"__OBJC_\$_PROTOCOL_INSTANCE_METHODS(_OPT)?_(\w+)$", name)
    if not m or want not in m.group(2): continue
    o = v2o(addr)
    es, cnt = struct.unpack_from("<II", d, o)
    es &= 0xFFFF
    print("%s%s (%d)" % (m.group(2), " [optional]" if m.group(1) else "", cnt))
    for i in range(cnt):
        e = o + 8 + i * es
        if es == 12:   # relative method list
            no = struct.unpack_from("<i", d, e)[0]
            sel_ref = addr + 8 + i * es + no
            sel = cstr(ptr(v2o(sel_ref)))
            to = struct.unpack_from("<i", d, e + 4)[0]
            typ = cstr(addr + 8 + i * es + 4 + to)
        else:
            sel = cstr(ptr(e)); typ = cstr(ptr(e + 8))
        print("   ", sel, "  ", typ)

if "--channels" in sys.argv:
    print("\n== channels (roles each adopts)")
    for name, addr in sorted(syms.items()):
        m = re.match(r"__OBJC_PROTOCOL_\$_(XCTMessagingChannel_\w+)$", name)
        if not m: continue
        o = v2o(addr)
        pl = ptr(o + 16)
        roles = []
        if pl and v2o(pl) is not None:
            po = v2o(pl)
            n = struct.unpack_from("<Q", d, po)[0]
            for i in range(n):
                pp = ptr(po + 8 + 8 * i)
                roles.append(cstr(ptr(v2o(pp) + 8)))
        print(m.group(1), ":", ", ".join(roles))
