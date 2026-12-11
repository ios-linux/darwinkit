#!/usr/bin/env python3
"""x86sim ctl limits (core limits.rs): the host-wide boot gate (no device is booted).

Each test runs the CLI in its own state dir with /proc scanning off (X86SIM_LIMITS_SCAN=0: the devices running on
this host do not count) and its own limits in the environment. Run: python3 tests/cli/test_limits.py
"""
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
import unittest

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
X86SIM = os.path.join(ROOT, "tools", "launcher", "target", "release", "x86sim")
LIMITS = [X86SIM, "ctl", "limits"]
EXIT_LIMIT = 3   # at a limit


class Base(unittest.TestCase):
    def setUp(self):
        base = os.path.join(os.path.expanduser("~"), "scratch")
        os.makedirs(base, exist_ok=True)
        self.tmp = tempfile.mkdtemp(prefix="limits-test-", dir=base)
        self.env = dict(os.environ, X86SIM_ROOT=ROOT, X86SIM_LIMITS_DIR=os.path.join(self.tmp, "state"),
                        X86SIM_LIMITS_SCAN="0", X86SIM_LIMITS_CONFIG=os.path.join(self.tmp, "none.env"),
                        X86SIM_CONFIG=os.path.join(self.tmp, "none.env"),
                        X86SIM_MAX_DEVICES="1", X86SIM_MIN_FREE_MEM="0", X86SIM_MAX_LOAD="0", X86SIM_COUNT_WATCHES="1")
        self.holders = []

    def tearDown(self):
        for p in self.holders:
            p.kill()
            p.wait()
            if p.stderr:
                p.stderr.close()
        shutil.rmtree(self.tmp, ignore_errors=True)

    def dev(self, name, runtime="ios-27.2-24B8117-arm64"):
        d = os.path.join(self.tmp, "var", "device-a64-" + name)
        os.makedirs(d, exist_ok=True)
        with open(os.path.join(d, "runtime"), "w") as f:
            f.write(runtime)
        return d

    def run_limits(self, *args, env=None, timeout=20):
        return subprocess.run(LIMITS + list(args), env=dict(self.env, **(env or {})),
                              capture_output=True, text=True, timeout=timeout)

    def claims(self):
        with open(os.path.join(self.tmp, "state", "claims.json")) as f:
            return json.load(f)

    def holder(self):
        """a process that owns a claim (a boot still starting)"""
        p = subprocess.Popen(["sleep", "60"])
        self.holders.append(p)
        return p


class Inherited(Base):
    """a long-lived parent (the hub's x86sim serve) inherits limits config.sh read from limits.env: a later change to
    the file still applies to what it starts; a value the caller exports still wins"""

    def show(self, script, env):
        out = subprocess.run(["sh", "-c", '. "$R/cli/lib/config.sh"; ' + script], env=env, capture_output=True, text=True, timeout=20)
        self.assertEqual(out.returncode, 0, out.stderr)
        return out.stdout.strip()

    def test_file_change_reaches_children(self):
        cfg = os.path.join(self.tmp, "limits.env")
        with open(cfg, "w") as f:
            f.write("X86SIM_MAX_DEVICES=3\n")
        env = {k: v for k, v in self.env.items() if k not in ("X86SIM_MAX_DEVICES", "X86SIM_LIMITS_FROM_FILE")}
        env.update(X86SIM_LIMITS_CONFIG=cfg, R=ROOT)
        # the parent's environment after config.sh, then the file changes
        parent = dict(kv.split("=", 1) for kv in self.show("env -0", env).split("\0") if "=" in kv)
        self.assertEqual(parent["X86SIM_MAX_DEVICES"], "3")
        with open(cfg, "w") as f:
            f.write("X86SIM_MAX_DEVICES=6\n")
        self.assertEqual(self.show('echo "$X86SIM_MAX_DEVICES"', parent), "6")
        self.assertEqual(self.show('echo "$X86SIM_MAX_DEVICES"', dict(parent, X86SIM_MAX_DEVICES="2")), "2")
        open(cfg, "w").close()
        self.assertEqual(self.show('echo "${X86SIM_MAX_DEVICES-unset}"', parent), "unset")


class Units(Base):
    """sizes and loads as status reads them (the parsers' own cases: core limits.rs unit tests)"""

    def status(self, **env):
        r = self.run_limits("status", "--json", env=env)
        self.assertEqual(r.returncode, 0, r.stderr)
        return json.loads(r.stdout)["limits"]

    def test_sizes(self):
        for v, mb in (("5G", 5120), ("512M", 512), ("2048", 2048), ("", 0), ("0", 0), ("lots", 0)):
            self.assertEqual(self.status(X86SIM_MIN_FREE_MEM=v)["min_free_mb"], mb, v)

    def test_load(self):
        ncpu = os.cpu_count()
        for v, n in (("2x", 2 * ncpu), ("1.5x", 1.5 * ncpu), ("24", 24), ("0", 0), ("high", 0)):
            self.assertEqual(self.status(X86SIM_MAX_LOAD=v)["max_load"], round(n, 1), v)


class Gate(Base):
    def test_first_boot_passes_and_claims(self):
        a = self.dev("a")
        h = self.holder()
        r = self.run_limits("gate", a, "--owner", str(h.pid))
        self.assertEqual(r.returncode, 0, r.stderr)
        claims = self.claims()
        self.assertEqual(claims[os.path.realpath(a)]["pid"], h.pid)

    def test_second_boot_refused_at_max(self):
        a, b = self.dev("a"), self.dev("b")
        h = self.holder()
        self.assertEqual(self.run_limits("gate", a, "--owner", str(h.pid)).returncode, 0)
        r = self.run_limits("gate", b, "--owner", str(self.holder().pid))
        self.assertEqual(r.returncode, EXIT_LIMIT)
        self.assertIn("1 of 1 devices running", r.stderr)
        self.assertIn("X86SIM_MAX_DEVICES", r.stderr)

    def test_same_device_again_passes(self):
        # the launcher's gate claims, then its boot gates the same device and takes the claim over
        a = self.dev("a")
        launcher, boot = self.holder(), self.holder()
        self.assertEqual(self.run_limits("gate", a, "--owner", str(launcher.pid), "--ttl", "120").returncode, 0)
        self.assertEqual(self.run_limits("gate", a, "--owner", str(boot.pid)).returncode, 0)
        claims = self.claims()
        self.assertEqual(claims[os.path.realpath(a)]["pid"], boot.pid)
        self.assertEqual(claims[os.path.realpath(a)]["ttl"], 0)

    def test_claim_ends_with_its_owner(self):
        a, b = self.dev("a"), self.dev("b")
        h = self.holder()
        self.assertEqual(self.run_limits("gate", a, "--owner", str(h.pid)).returncode, 0)
        h.kill()
        h.wait()
        self.assertEqual(self.run_limits("gate", b, "--owner", str(self.holder().pid)).returncode, 0)

    def test_claim_ttl(self):
        a, b = self.dev("a"), self.dev("b")
        self.assertEqual(self.run_limits("gate", a, "--owner", str(self.holder().pid), "--ttl", "1").returncode, 0)
        self.assertEqual(self.run_limits("check", b).returncode, EXIT_LIMIT)
        time.sleep(1.2)
        self.assertEqual(self.run_limits("check", b).returncode, 0)

    def test_check_claims_nothing(self):
        a, b = self.dev("a"), self.dev("b")
        self.assertEqual(self.run_limits("check", a).returncode, 0)
        self.assertEqual(self.run_limits("check", b).returncode, 0)

    def test_wait_gets_the_slot_when_freed(self):
        a, b = self.dev("a"), self.dev("b")
        h = self.holder()
        self.assertEqual(self.run_limits("gate", a, "--owner", str(h.pid)).returncode, 0)
        p = subprocess.Popen(LIMITS + ["gate", b, "--owner", str(self.holder().pid), "--wait", "10"],
                             env=self.env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        time.sleep(1.0)
        h.kill()
        h.wait()
        out, err = p.communicate(timeout=15)
        self.assertEqual(p.returncode, 0, err)
        self.assertIn("waiting to boot", err)

    def test_wait_times_out(self):
        a, b = self.dev("a"), self.dev("b")
        self.assertEqual(self.run_limits("gate", a, "--owner", str(self.holder().pid)).returncode, 0)
        t0 = time.monotonic()
        r = self.run_limits("gate", b, "--owner", str(self.holder().pid), "--wait", "1.5")
        self.assertEqual(r.returncode, EXIT_LIMIT)
        self.assertLess(time.monotonic() - t0, 6)

    def test_watches_free_when_not_counted(self):
        a, w = self.dev("a"), self.dev("w", "watchos-27.2-24S120-arm64")
        self.assertEqual(self.run_limits("gate", a, "--owner", str(self.holder().pid)).returncode, 0)
        self.assertEqual(self.run_limits("check", w).returncode, EXIT_LIMIT)
        self.assertEqual(self.run_limits("check", w, env={"X86SIM_COUNT_WATCHES": "0"}).returncode, 0)

    def test_memory_and_load(self):
        a = self.dev("a")
        r = self.run_limits("check", a, "--json", env={"X86SIM_MIN_FREE_MEM": "5G", "X86SIM_LIMITS_MEMAVAIL_MB": "4000"})
        self.assertEqual(r.returncode, EXIT_LIMIT)
        self.assertIn("X86SIM_MIN_FREE_MEM", json.loads(r.stdout)["reasons"][0])
        r = self.run_limits("check", a, env={"X86SIM_MIN_FREE_MEM": "5G", "X86SIM_LIMITS_MEMAVAIL_MB": "6000"})
        self.assertEqual(r.returncode, 0)
        ncpu = os.cpu_count()
        r = self.run_limits("check", a, env={"X86SIM_MAX_LOAD": "2x", "X86SIM_LIMITS_LOAD": str(2 * ncpu + 1)})
        self.assertEqual(r.returncode, EXIT_LIMIT)
        self.assertIn("X86SIM_MAX_LOAD=2x", r.stderr)
        r = self.run_limits("check", a, env={"X86SIM_MAX_LOAD": "2x", "X86SIM_LIMITS_LOAD": str(2 * ncpu - 1)})
        self.assertEqual(r.returncode, 0)

    def test_limits_file_and_env_precedence(self):
        cfg = os.path.join(self.tmp, "limits.env")
        with open(cfg, "w") as f:
            f.write("X86SIM_MAX_DEVICES=7\nX86SIM_MAX_LOAD=3x\n")
        env = {k: v for k, v in self.env.items() if k not in ("X86SIM_MAX_DEVICES", "X86SIM_MAX_LOAD")}
        env["X86SIM_LIMITS_CONFIG"] = cfg
        r = subprocess.run(LIMITS + ["status", "--json"], env=env, capture_output=True, text=True, timeout=20)
        st = json.loads(r.stdout)
        self.assertEqual(st["limits"]["max_devices"], 7)
        self.assertEqual(st["limits"]["max_load"], 3 * os.cpu_count())
        env["X86SIM_MAX_DEVICES"] = "2"
        r = subprocess.run(LIMITS + ["status", "--json"], env=env, capture_output=True, text=True, timeout=20)
        self.assertEqual(json.loads(r.stdout)["limits"]["max_devices"], 2)

    def test_device_env(self):
        a = self.dev("a")
        with open(os.path.join(a, "launcher.json"), "w") as f:
            json.dump({"mem_max": "6G", "cpu_quota": "400%", "cpu_weight": "", "io_max": "x; rm -rf /"}, f)
        env = {k: v for k, v in self.env.items() if k not in ("X86SIM_MEM_MAX", "X86SIM_CPU_QUOTA", "X86SIM_IO_MAX")}
        r = subprocess.run(LIMITS + ["device-env", a], env=env, capture_output=True, text=True, timeout=20)
        self.assertEqual(r.stdout.split("\n")[:-1], ["export X86SIM_MEM_MAX=6G", "export X86SIM_CPU_QUOTA=400%"])
        env["X86SIM_MEM_MAX"] = "3G"   # the environment wins
        r = subprocess.run(LIMITS + ["device-env", a], env=env, capture_output=True, text=True, timeout=20)
        self.assertNotIn("X86SIM_MEM_MAX", r.stdout)


class Race(Base):
    def test_two_processes_race_for_the_last_slot(self):
        """N rounds: two gates started together for two devices with one slot: exactly one gets it"""
        for i in range(8):
            shutil.rmtree(os.path.join(self.tmp, "state"), ignore_errors=True)
            a, b = self.dev("ra%d" % i), self.dev("rb%d" % i)
            ha, hb = self.holder(), self.holder()
            # both wait on a barrier file, then gate at once
            go = os.path.join(self.tmp, "go%d" % i)
            code = ("import os,sys,time\n"
                    "while not os.path.exists(%r): time.sleep(0.001)\n"
                    "os.execv(%r, [%r, 'ctl', 'limits'] + sys.argv[1:])\n") % (go, X86SIM, X86SIM)
            ps = [subprocess.Popen([sys.executable, "-I", "-c", code, "gate", d, "--owner", str(h.pid)], env=self.env,
                                   stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
                  for d, h in ((a, ha), (b, hb))]
            time.sleep(0.3)
            open(go, "w").close()
            rcs = sorted(p.wait(timeout=20) for p in ps)
            for p in ps:
                p.communicate()
            self.assertEqual(rcs, [0, EXIT_LIMIT], "round %d" % i)
            claims = self.claims()
            self.assertEqual(len(claims), 1)


class Scan(Base):
    """the running devices on a fake /proc (X86SIM_LIMITS_PROC): a phone is a darlingserver that hosts launchd_sim"""

    def setUp(self):
        super().setUp()
        self.proc = os.path.join(self.tmp, "proc")

    def p(self, pid, ppid, comm, env=None):
        d = os.path.join(self.proc, str(pid))
        os.makedirs(d)
        with open(os.path.join(d, "comm"), "w") as f:
            f.write(comm + "\n")
        with open(os.path.join(d, "stat"), "w") as f:
            f.write("%d (%s) S %d 0 0\n" % (pid, comm, ppid))
        with open(os.path.join(d, "environ"), "wb") as f:
            f.write(b"".join(("%s=%s\0" % kv).encode() for kv in (env or {}).items()))

    def test_only_phones_count(self):
        # a phone: darlingserver -> launchd -> launchd_sim
        self.p(10, 1, "darlingserver", {"X86SIM_DEVICE": "/v/device-a64-phone"})
        self.p(11, 10, "launchd")
        self.p(12, 11, "launchd_sim")
        # a private prefix started from a device's shell: names the device, hosts no launchd_sim (not a phone)
        self.p(20, 1, "darlingserver", {"X86SIM_DEVICE": "/v/device-a64"})
        self.p(21, 20, "launchd")
        self.p(22, 21, "shellspawn")
        # an AOT builder prefix: names no device
        self.p(30, 1, "darlingserver")
        self.p(31, 30, "launchd_sim")
        env = {k: v for k, v in self.env.items() if k != "X86SIM_LIMITS_SCAN"}
        env.update(X86SIM_LIMITS_PROC=self.proc, X86SIM_MAX_DEVICES="0")
        r = subprocess.run(LIMITS + ["status", "--json"], env=env, capture_output=True, text=True, timeout=20)
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(json.loads(r.stdout)["usage"]["running"], ["phone"])


class Queue(Scan):
    """the queue (core queue.rs): boots that wait get room in order, and a parked device's room goes to the next"""

    def waiter(self, name, **env):
        """a gate that waits (a boot in the queue)"""
        p = subprocess.Popen(LIMITS + ["gate", self.dev(name), "--owner", str(self.holder().pid), "--wait", "30"],
                             env=dict(self.env, **env), stderr=subprocess.PIPE, text=True)
        self.holders.append(p)
        return p

    def waiting(self, n):
        """the waiters, once there are n"""
        for _ in range(100):
            w = json.loads(self.run_limits("status", "--json").stdout)["waiting"]
            if len(w) == n:
                return w
            time.sleep(0.1)
        self.fail("%d waiting, expected %d: %r" % (len(w), n, w))

    def test_a_later_boot_does_not_pass_a_waiter(self):
        first = self.holder()
        self.assertEqual(self.run_limits("gate", self.dev("a"), "--owner", str(first.pid)).returncode, 0)
        b = self.waiter("b")
        self.waiting(1)
        first.kill()
        first.wait()
        # the slot is free, and b's: c is refused whether b has looked again yet or not
        r = self.run_limits("gate", self.dev("c"), "--owner", str(self.holder().pid))
        self.assertEqual(r.returncode, EXIT_LIMIT, r.stderr)
        self.assertRegex(r.stderr, "waiting ahead|devices running")
        self.assertEqual(b.wait(timeout=20), 0, b.stderr.read())
        self.assertIn(os.path.realpath(self.dev("b")), self.claims())

    def test_priority_within_a_group_front_and_cancel(self):
        first = self.holder()
        self.assertEqual(self.run_limits("gate", self.dev("a"), "--owner", str(first.pid)).returncode, 0)
        low = self.waiter("low", X86SIM_GROUP="team", X86SIM_PRIORITY="background")
        self.waiting(1)
        self.waiter("normal", X86SIM_GROUP="team")
        self.waiting(2)
        self.waiter("high", X86SIM_GROUP="team", X86SIM_PRIORITY="high")
        w = self.waiting(3)
        self.assertEqual([x["phones"] for x in w], [["high"], ["normal"], ["low"]])
        self.assertEqual([x["place"] for x in w], [1, 2, 3])
        # another group that came later goes after team's first: a priority does not move one group ahead of another
        self.waiter("other", X86SIM_GROUP="solo", X86SIM_PRIORITY="high")
        self.assertEqual([x["phones"][0] for x in self.waiting(4)], ["high", "other", "normal", "low"])
        ticket = [x["id"] for x in w if x["phones"] == ["low"]][0]
        self.assertEqual(self.run_limits("front", ticket).returncode, 0)
        self.assertEqual(self.waiting(4)[0]["phones"], ["low"])
        self.assertEqual(self.run_limits("cancel", ticket).returncode, 0)
        self.assertEqual(low.wait(timeout=20), EXIT_LIMIT)
        self.assertIn("taken out of the queue", low.stderr.read())
        self.assertNotEqual(self.run_limits("cancel", ticket).returncode, 0)

    def running(self, name, **hold):
        """a running device (the fake /proc) of this test's own root, held as `hold` says"""
        d = os.path.realpath(self.dev(name))
        self.p(10, 1, "darlingserver", {"X86SIM_DEVICE": d})
        self.p(11, 10, "launchd_sim")
        if hold:
            state = os.path.join(self.tmp, "state")
            os.makedirs(state, exist_ok=True)
            q = {"holds": {}}
            if os.path.exists(os.path.join(state, "queue.json")):
                with open(os.path.join(state, "queue.json")) as f:
                    q = json.load(f)
            q["holds"][d] = dict({"holder": "mcp:1", "group": "mcp:1", "priority": "normal", "t": time.time()}, **hold)
            with open(os.path.join(state, "queue.json"), "w") as f:
                json.dump(q, f)
        return d

    def gate_on_proc(self, name, *args, **env):
        e = {k: v for k, v in self.env.items() if k != "X86SIM_LIMITS_SCAN"}
        # the "stop": the device's darlingserver leaves the fake /proc
        e.update(X86SIM_LIMITS_PROC=self.proc, X86SIM_ROOT=self.tmp, X86SIM_LIMITS_STOP='echo "$1" >> "%s/stopped"; rm -rf "%s/10" "%s/11"' % (self.tmp, self.proc, self.proc), **env)
        return subprocess.run(LIMITS + ["gate", self.dev(name), "--owner", str(self.holder().pid)] + list(args), env=e, capture_output=True, text=True, timeout=30)

    def stopped(self):
        p = os.path.join(self.tmp, "stopped")
        if not os.path.exists(p):
            return []
        with open(p) as f:
            return f.read().split()

    def test_a_parked_device_makes_room(self):
        a = self.running("a", parked=time.time())
        r = self.gate_on_proc("b")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn("making room", r.stderr)
        self.assertEqual(self.stopped(), [a])
        with open(os.path.join(self.tmp, "state", "queue.json")) as f:
            self.assertNotIn(a, json.load(f)["holds"])

    def test_a_lease_that_ran_out_makes_room(self):
        self.running("a", expires=time.time() - 1)
        self.assertEqual(self.gate_on_proc("b").returncode, 0)
        self.assertEqual(len(self.stopped()), 1)

    def test_a_dead_holder_makes_room(self):
        gone = subprocess.Popen(["true"])
        gone.wait()
        self.running("a", pid=gone.pid, start=1)
        self.assertEqual(self.gate_on_proc("b").returncode, 0)
        self.assertEqual(len(self.stopped()), 1)

    def test_held_kept_and_unheld_devices_are_never_stopped(self):
        for hold in ({"expires": time.time() + 600}, {"parked": time.time(), "keep": True}, {}):
            shutil.rmtree(self.proc, ignore_errors=True)
            shutil.rmtree(os.path.join(self.tmp, "state"), ignore_errors=True)
            self.running("a", **hold)
            r = self.gate_on_proc("b")
            self.assertEqual(r.returncode, EXIT_LIMIT, (hold, r.stderr))
            self.assertEqual(self.stopped(), [])

    def test_nothing_is_stopped_for_a_background_boot(self):
        self.running("a", parked=time.time())
        r = self.gate_on_proc("b", X86SIM_PRIORITY="background")
        self.assertEqual(r.returncode, EXIT_LIMIT, r.stderr)
        self.assertEqual(self.stopped(), [])

    def test_park_unpark_keep(self):
        a = self.running("a", expires=time.time() + 600, ttl=600)
        e = {"X86SIM_ROOT": self.tmp}
        self.assertIn("parked", self.run_limits("park", "a", env=e).stdout)
        held = json.loads(self.run_limits("status", "--json", env=dict(e, X86SIM_LIMITS_PROC=self.proc, X86SIM_LIMITS_SCAN="1")).stdout)["held"]
        self.assertEqual([(h["phone"], h["state"], h["parked_why"], h["path"]) for h in held], [("a", "parked", "asked", a)])
        self.assertIn("held", self.run_limits("unpark", "a", env=e).stdout)
        self.assertIn("kept", self.run_limits("keep", "a", env=e).stdout)
        self.assertIn("held", self.run_limits("keep", "a", "off", env=e).stdout)
        # a device nobody holds has nothing to park
        self.dev("b")
        self.assertNotEqual(self.run_limits("park", "b", env=e).returncode, 0)

    def test_a_held_device_keeps_its_slot_while_off(self):
        # held (a restart, a reset): not running, and still counted; parked: its slot is free
        d = os.path.realpath(self.dev("a"))
        os.makedirs(os.path.join(self.tmp, "state"))
        for hold, code in (({"expires": time.time() + 600}, EXIT_LIMIT), ({"parked": time.time()}, 0)):
            with open(os.path.join(self.tmp, "state", "queue.json"), "w") as f:
                json.dump({"holds": {d: dict({"holder": "mcp:1", "group": "g", "priority": "normal"}, **hold)}}, f)
            self.assertEqual(self.run_limits("check", self.dev("b")).returncode, code, hold)
        # and its own boot passes
        with open(os.path.join(self.tmp, "state", "queue.json"), "w") as f:
            json.dump({"holds": {d: {"holder": "mcp:1", "group": "g", "priority": "normal", "expires": time.time() + 600}}}, f)
        self.assertEqual(self.run_limits("gate", d, "--owner", str(self.holder().pid)).returncode, 0)


if __name__ == "__main__":
    unittest.main(verbosity=2)
