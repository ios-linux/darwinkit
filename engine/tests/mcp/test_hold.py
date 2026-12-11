#!/usr/bin/env python3
"""The MCP server and the devices its session holds (bin/mcp_parts/hold.rs, core queue.rs; docs/LIMITS.md): parking,
taking back by use, a device whose room went to a waiter, and the hint while others wait. No device is booted: fake
devices in a private root, the queue in a private state dir. Run: python3 tests/mcp/test_hold.py
"""
import json
import os
import shutil
import subprocess
import tempfile
import time
import unittest

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
X86SIM = os.path.join(ROOT, "tools", "launcher", "target", "release", "x86sim")


class Hold(unittest.TestCase):
    def setUp(self):
        base = os.path.join(os.path.expanduser("~"), "scratch")
        os.makedirs(base, exist_ok=True)
        self.tmp = tempfile.mkdtemp(prefix="mcp-hold-", dir=base)
        self.state = os.path.join(self.tmp, "state")
        os.makedirs(self.state)
        self.env = dict(os.environ, X86SIM_ROOT=os.path.join(self.tmp, "root"), X86SIM_LIMITS_DIR=self.state, X86SIM_LIMITS_SCAN="0",
                        X86SIM_LIMITS_CONFIG=os.path.join(self.tmp, "none.env"), X86SIM_CONFIG=os.path.join(self.tmp, "none.env"),
                        X86SIM_MAX_DEVICES="1", X86SIM_MIN_FREE_MEM="0", X86SIM_MAX_LOAD="0")
        self.a, self.b = self.dev("a"), self.dev("b")
        # their version is on this computer (a start gets as far as the limits)
        cache = os.path.join(self.tmp, "root", "runtimes", "ios-27.2-24B8117-arm64", "RuntimeRoot", "System", "Library", "Caches", "com.apple.dyld")
        os.makedirs(cache)
        open(os.path.join(cache, "dyld_sim_shared_cache_arm64"), "w").close()
        self.mcp = subprocess.Popen([X86SIM, "mcp"], env=self.env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
        self.others = []
        self.n = 0

    def tearDown(self):
        for p in [self.mcp] + self.others:
            p.kill()
            p.wait()
        self.mcp.stdin.close()
        self.mcp.stdout.close()
        shutil.rmtree(self.tmp, ignore_errors=True)

    def dev(self, name):
        d = os.path.join(self.tmp, "root", "var", "device-a64-" + name)
        os.makedirs(os.path.join(d, "data"))
        for f, text in (("runtime", "ios-27.2-24B8117-arm64"), ("name", name), ("model", "iPhone 17 Pro"),
                        ("sim.env", "SIMULATOR_UDID=00000000-0000-4000-8000-00000000000%s\nSIMULATOR_MODEL_IDENTIFIER=iPhone18,1\n" % name)):
            with open(os.path.join(d, f), "w") as fh:
                fh.write(text + "\n")
        return os.path.realpath(d)

    def call(self, name, **args):
        """a tool's answer: (its texts, whether it is an error)"""
        self.n += 1
        self.mcp.stdin.write(json.dumps({"jsonrpc": "2.0", "id": self.n, "method": "tools/call", "params": {"name": name, "arguments": args}}) + "\n")
        self.mcp.stdin.flush()
        r = json.loads(self.mcp.stdout.readline())["result"]
        return [c["text"] for c in r["content"] if c["type"] == "text"], r.get("isError", False)

    def queue(self, q=None):
        p = os.path.join(self.state, "queue.json")
        if q is not None:
            with open(p, "w") as f:
                json.dump(q, f)
        with open(p) as f:
            return json.load(f)

    def held_by_session(self, device, **more):
        """`device` is this MCP session's, as after phone_take / sim_start"""
        with open("/proc/%d/stat" % self.mcp.pid) as f:
            start = int(f.read().rsplit(")", 1)[1].split()[19])
        who = "mcp:%d" % self.mcp.pid
        hold = dict({"holder": who, "pid": self.mcp.pid, "start": start, "group": who, "priority": "normal", "t": time.time(), "ttl": 1800, "expires": time.time() + 1800}, **more)
        self.queue({"holds": {device: hold}})

    def test_park_take_back_by_use_and_a_device_given_away(self):
        self.held_by_session(self.a)
        text, err = self.call("phone_park", phone="a")
        self.assertFalse(err, text)
        self.assertEqual(json.loads(text[0])["state"], "parked")
        self.assertIsNotNone(self.queue()["holds"][self.a]["parked"])
        # any call on the device takes it back
        self.assertFalse(self.call("sim_limits", phone="a")[1])
        self.assertIsNone(self.queue()["holds"][self.a]["parked"])
        # parked again, and its room goes to a waiter: the next call on it says so, once
        self.call("phone_park", phone="a")
        self.queue({"holds": {}})
        text, err = self.call("sim_limits", phone="a")
        self.assertTrue(err)
        self.assertIn("no longer this session's", text[0])
        self.assertFalse(self.call("sim_limits", phone="a")[1])

    def test_only_its_own_device(self):
        self.queue({"holds": {self.a: {"holder": "hub", "group": "hub", "priority": "normal", "expires": time.time() + 600}}})
        text, err = self.call("phone_park", phone="a")
        self.assertTrue(err)
        self.assertIn("held by hub", text[0])
        text, err = self.call("phone_park", phone="b")
        self.assertTrue(err)
        self.assertIn("no holder", text[0])

    def test_a_holder_hears_that_others_wait(self):
        self.held_by_session(self.a)
        self.call("phone_park", phone="a")
        self.call("phone_park", phone="a", park=False)
        self.assertEqual(len(self.call("sim_limits", phone="a")[0]), 1)
        sleeper = subprocess.Popen(["sleep", "60"])
        waiter = subprocess.Popen([X86SIM, "ctl", "limits", "gate", self.b, "--owner", str(sleeper.pid), "--wait", "40"], env=self.env, stderr=subprocess.DEVNULL)
        self.others += [sleeper, waiter]
        for _ in range(100):
            if self.queue().get("waiters"):
                break
            time.sleep(0.1)
        # (the check is made at most every 10 s)
        deadline = time.time() + 25
        while True:
            text, err = self.call("sim_limits", phone="a")
            self.assertFalse(err, text)
            if len(text) == 2 or time.time() > deadline:
                break
            time.sleep(1)
        self.assertEqual(len(text), 2, text)
        self.assertIn("1 waiting for a device", text[1])
        self.assertIn("phone_park", text[1])
        # a held device keeps its slot: the waiter is refused room, not given this one
        self.assertIn(self.a, self.queue()["holds"])

    def test_a_refused_start_names_the_queue(self):
        self.held_by_session(self.a)
        text, err = self.call("sim_start", phone="b")
        self.assertTrue(err)
        self.assertIn("X86SIM_MAX_DEVICES", text[0])
        text, err = self.call("sim_start", phone="b", priority="urgent")
        self.assertTrue(err)
        self.assertIn("priority: one of background, normal, high", text[0])


if __name__ == "__main__":
    unittest.main(verbosity=2)
