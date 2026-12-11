#!/usr/bin/env python3
"""Holders and the queue on real devices (core queue.rs, pool.rs; docs/LIMITS.md), through three MCP sessions.

Needs a pool of 3 with 2 booted, made under a 2-device limit (it boots and stops real devices, minutes each):

    X86SIM_MAX_DEVICES=2 x86sim pool up 3 --pool dq
    python3 tests/pool/queue_e2e.py dq
    x86sim pool down --pool dq --delete

What it shows:
  1. a full pool: a take is refused; the holder parks one, and the take gets that one, reset (the pool's queue)
  2. the former holder's next call on it says it is no longer its own
  3. a take that waits has the member that is off booted for it: at the device limit it waits in the host's queue,
     the holder of the other device hears that someone waits, parks, and its device is stopped for that boot
  4. the member stopped that way is cleaned and left off
  5. a pool's free member is stopped for another device's boot
X86SIM_BIN: the x86sim to run (default: this checkout's build); X86SIM_ROOT: the checkout with the devices.
"""
import json
import os
import subprocess
import sys
import threading
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
X86SIM = os.environ.get("X86SIM_BIN") or os.path.join(ROOT, "tools", "launcher", "target", "release", "x86sim")
POOL = sys.argv[1] if len(sys.argv) > 1 else "dq"
ENV = dict(os.environ, X86SIM_MAX_DEVICES="2", X86SIM_POOL=POOL)
failed = 0
T0 = time.time()


def ok(cond, what):
    global failed
    failed += 0 if cond else 1
    print("%4d s  %s %s" % (time.time() - T0, "ok  " if cond else "FAIL", what), flush=True)
    return cond


class Session:
    """an agent: its own x86sim mcp"""

    def __init__(self, name):
        self.name, self.n = name, 0
        self.p = subprocess.Popen([X86SIM, "mcp"], env=ENV, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)

    def call(self, tool, **args):
        """(the answer: its JSON when it has one, else its text; whether it is an error; the further texts)"""
        self.n += 1
        self.p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": self.n, "method": "tools/call", "params": {"name": tool, "arguments": args}}) + "\n")
        self.p.stdin.flush()
        r = json.loads(self.p.stdout.readline())["result"]
        texts = [c["text"] for c in r["content"] if c["type"] == "text"]
        return r.get("structuredContent", texts[0] if texts else ""), r.get("isError", False), texts[1:]

    def end(self):
        self.p.stdin.close()
        self.p.wait(timeout=30)


def cli(*args):
    return subprocess.run([X86SIM] + list(args), env=ENV, capture_output=True, text=True, timeout=120)


def members():
    return {m["phone"]: m for m in json.loads(cli("pool", "status", "--pool", POOL, "--json").stdout)["members"]}


def wait_for(what, cond, secs):
    t = time.time()
    while time.time() - t < secs:
        if cond():
            return ok(True, "%s (%.0f s)" % (what, time.time() - t))
        time.sleep(2)
    return ok(False, "%s: not within %d s" % (what, secs))


m = members()
up = sorted(n for n, x in m.items() if x["ready"] and x["state"] == "free")
off = sorted(n for n, x in m.items() if x["phase"] == "off")
if len(m) != 3 or len(up) != 2 or len(off) != 1:
    sys.exit("pool %s: 3 members with 2 free at home and 1 off are needed (see this file's head): %s" % (POOL, {n: (x["state"], x["phase"]) for n, x in m.items()}))
a, b, c = Session("a"), Session("b"), Session("c")

print("1. a full pool: a parked device goes to the take that waits for it")
p1 = a.call("phone_take")[0]["phone"]
p2 = a.call("phone_take")[0]["phone"]
ok({p1, p2} == set(up), "a holds both booted devices: %s, %s" % (p1, p2))
r, err, _ = b.call("phone_take")
ok(err and "no free device" in r, "b's take is refused: %s" % str(r)[:90])
r, err, _ = a.call("phone_park", phone=p1)
ok(not err and r["state"] == "parked", "a parks %s" % p1)
ok(members()[p1]["parked"], "pool status: %s is parked" % p1)
t = time.time()
r, err, _ = b.call("phone_take")
ok(not err and r.get("phone") == p1, "b's take gets %s, reset first (%.0f s): %s" % (p1, time.time() - t, "" if not err else str(r)[:200]))
ok(members()[p1]["holder"] == "mcp:%d" % b.p.pid, "pool status: %s is b's" % p1)

print("2. its former holder is told")
r, err, _ = a.call("app_list", phone=p1)
ok(err and "no longer this session's" in r, "a's next call on %s: %s" % (p1, str(r)[:80]))

print("3. a take that waits: the off member is booted for it, in the host's queue; a parked device makes room")
p3 = off[0]
got = {}
th = threading.Thread(target=lambda: got.update(zip(("r", "err", "more"), c.call("phone_take", wait_s=900))))
th.start()


def waiting():
    return json.loads(cli("limits", "status", "--json").stdout)["waiting"]


wait_for("c waits for a device slot to boot %s" % p3, lambda: any(w["phones"] == [p3] and w["holder"] == "mcp:%d" % c.p.pid for w in waiting()), 60)
ok(th.is_alive(), "c's take is still waiting (2 of 2 devices run)")
hint = []
wait_for("a, holding %s, is told that someone waits" % p2, lambda: hint.extend(a.call("sim_limits", phone=p2)[2]) or bool(hint), 40)
ok(bool(hint) and "waiting for a device" in hint[0] and "phone_park" in hint[0], "the hint: %s" % (hint[0][:100] if hint else ""))
ok(not a.call("phone_park", phone=p2)[1], "a parks %s" % p2)
t = time.time()
th.join(900)
ok(not th.is_alive() and not got.get("err") and got["r"].get("phone") == p3, "c's take gets %s, booted for it (%.0f s after the park): %s" % (p3, time.time() - t, "" if not got.get("err") else str(got.get("r"))[:300]))
m = members()
ok(m[p3]["ready"] and m[p3]["holder"] == "mcp:%d" % c.p.pid, "pool status: %s is at home and c's" % p3)
ok(m[p2]["phase"] == "off", "%s was stopped for it" % p2)
r, err, _ = a.call("app_list", phone=p2)
ok(err and "no longer this session's" in r, "a's next call on %s says so" % p2)

print("4. the member that was stopped is cleaned and left off")
wait_for("%s is free and off" % p2, lambda: (lambda x: x["state"] == "free" and x["phase"] == "off")(members()[p2]), 240)

print("5. a pool's free member is stopped for another device's boot")
r, err, _ = b.call("phone_release", phone=p1)
ok(not err, "b gives %s back" % p1)
wait_for("%s is free and at home again" % p1, lambda: (lambda x: x["state"] == "free" and x["ready"])(members()[p1]), 240)
t = time.time()
r, err, _ = a.call("sim_start", phone=p2, wait_s=300)
ok(not err, "a's start of %s is let through (%.0f s): %s" % (p2, time.time() - t, "" if not err else str(r)[:300]))
m = members()
ok(m[p1]["phase"] == "off", "%s (free) was stopped for it" % p1)
ok(m[p3]["phase"] != "off" and m[p3]["holder"] == "mcp:%d" % c.p.pid, "%s (c's, held) was not touched" % p3)
wait_for("%s boots" % p2, lambda: members()[p2]["phase"] != "off", 120)

for s in (a, b, c):
    s.end()
print("%d failed" % failed if failed else "all ok")
sys.exit(1 if failed else 0)
