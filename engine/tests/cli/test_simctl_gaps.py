"""simctl's commands that were gaps (x86sim ctl simctl appinfo / install_app_data / icloud_sync, x86sim ctl simdevice
getenv / logverbose / upgrade / monitor / diagnose / darwinup): their output and exit statuses as Xcode 27.2's simctl gives them
(captured on a Mac, 2026-11-29). Offline: fake devices in a temporary X86SIM_ROOT, nothing runs on a phone.

Rows:
  1  nsdesc: an app's info printed as simctl appinfo prints it (Apple's WebSheet answer, its paths swapped for ours):
     keys sorted, quoting, empty / nested containers; a dictionary inside an array (Foundation's double indent): a
     unit test of the Rust port (core/src/simctl.rs nsdesc_websheet, cargo test -p x86sim-core simctl)
  2  appinfo's dictionary from the bundle's files: a unit test of the Rust port (core/src/simctl.rs
     appinfo_from_bundle, cargo test -p x86sim-core simctl)
  3  exit statuses: Invalid device (148); off device: 405 -> 149 for appinfo / install_app_data / icloud_sync / logverbose
     ("Device ... is not booted!"); usage
  4  getenv: a device's variable, booted or not; a missing one "'X' not found" on stderr, exit 0; by UDID
  5  upgrade: unknown runtime "Invalid runtime: X" 145; another platform 403 -> 147; an older version 401 -> 145; the
     same version: nothing, 0
  6  monitor: device_pair_added for each pair at the start; device_added / device_renamed (the new name, as Apple's) /
     device_removed (as last seen) + availableDevices_changed; state steps a poll missed are told (Shutdown -> Booting
     -> Booted: a unit test of the Rust port, core/src/simdevice.rs state_steps)
  7  darwinup: -n prints the arguments; an unknown platform: Apple's "Unable to find rootPaths" + NSPOSIXErrorDomain 2
  8  diagnose --no-archive --all-logs on the fake devices: the folder has each device's device.plist, sim.env and logs,
     the crash reports, x86Sim's host logs
  9  spawn's program in the simulator: a unit test of the Rust port (core/src/simctl.rs spawn_runtime_program)
"""
import json, os, plistlib, re, shutil, signal, subprocess, sys, tempfile, time, unittest, uuid

REPO = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
HAVE_RT = os.path.isdir(os.path.join(REPO, "runtimes/ios-27.2-24B8117-arm64/RuntimeRoot"))


def fake_root():
    """a temporary X86SIM_ROOT: the repo's cli/ and runtimes/, a var/ of its own"""
    r = tempfile.mkdtemp(prefix="simctlgaps-", dir=os.path.expanduser("~/scratch") if os.path.isdir(os.path.expanduser("~/scratch")) else None)
    os.symlink(os.path.join(REPO, "cli"), os.path.join(r, "cli"))
    # the built tools (x86sim ctl: cli/x86sim's simctl commands)
    os.symlink(os.path.join(REPO, "tools"), os.path.join(r, "tools"))
    if os.path.isdir(os.path.join(REPO, "runtimes")):
        os.symlink(os.path.realpath(os.path.join(REPO, "runtimes")), os.path.join(r, "runtimes"))
    os.makedirs(os.path.join(r, "var"))
    open(os.path.join(r, "x86sim.env"), "w").close()
    return r


def fake_device(root, name, rt="ios-27.2-24B8117-arm64", model="iPhone 17 Pro", mid="iPhone18,1"):
    d = os.path.join(root, "var", "device-a64-" + name)
    os.makedirs(os.path.join(d, "data/Library/Logs/DiagnosticReports"))
    os.makedirs(os.path.join(d, "data/var/log"))
    udid = str(uuid.uuid5(uuid.NAMESPACE_URL, d)).upper()
    with open(os.path.join(d, "sim.env"), "w") as f:
        f.write("HOME=/Volumes/SystemRoot%s/data\nSIMULATOR_UDID=%s\nSIMULATOR_MODEL_IDENTIFIER=%s\nSIMULATOR_RUNTIME_VERSION=27.2\n"
                "SIMULATOR_LEGACY_ASSET_SUFFIX=iphone\n" % (d, udid, mid))
    for n, v in (("runtime", rt), ("name", name), ("model", model)):
        with open(os.path.join(d, n), "w") as f:
            f.write(v + "\n")
    with open(os.path.join(d, "data/Library/Logs/DiagnosticReports/App-2026-11-29-101010.ips"), "w") as f:
        f.write("{}\n")
    with open(os.path.join(d, "data/var/log/com.x86sim.openurl.log"), "w") as f:
        f.write("started\n")
    return d, udid


def x86sim(root, *args, stdin=subprocess.DEVNULL):
    env = dict(os.environ, X86SIM_ROOT=root, X86SIM_CONFIG=os.path.join(root, "x86sim.env"))
    env.pop("X86SIM_DEVICE", None)
    return subprocess.run([os.path.join(REPO, "cli/x86sim")] + list(args), env=env, capture_output=True, text=True,
                          stdin=stdin, timeout=120)




class Cli(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.root = fake_root()
        cls.dev, cls.udid = fake_device(cls.root, "gapa")
        cls.dev27, _ = fake_device(cls.root, "gapb", rt="ios-27.0-24A434-arm64")

    @classmethod
    def tearDownClass(cls):
        shutil.rmtree(cls.root)

    def test_exit_statuses(self):
        r = x86sim(self.root, "appinfo", "nope", "com.apple.mobilesafari")
        self.assertEqual((r.returncode, r.stderr.strip()), (148, "Invalid device: nope"))
        for args in (("appinfo", "gapa", "com.apple.mobilesafari"), ("install_app_data", "gapa", "/x.xcappdata"), ("icloud_sync", "gapa")):
            r = x86sim(self.root, *args)
            self.assertEqual(r.returncode, 149, args)
            self.assertEqual(r.stderr, "An error was encountered processing the command (domain=com.apple.CoreSimulator.SimError, "
                                       "code=405):\nUnable to lookup in current state: Shutdown\n", args)
        r = x86sim(self.root, "logverbose", "gapa", "enable")
        self.assertEqual(r.returncode, 149)
        self.assertTrue(r.stderr.startswith("Device iOS 27.2 (24B8117) - iPhone 17 Pro is not booted!\n"), r.stderr)
        r = x86sim(self.root, "logverbose", "enable")
        self.assertEqual(r.returncode, 149)
        self.assertTrue(r.stderr.startswith("There are no booted devices!\n"), r.stderr)
        self.assertEqual(x86sim(self.root, "logverbose", "gapa", "maybe").returncode, 2)

    def test_getenv(self):
        r = x86sim(self.root, "getenv", "gapa", "SIMULATOR_UDID")
        self.assertEqual((r.returncode, r.stdout), (0, self.udid + "\n"))
        r = x86sim(self.root, "getenv", self.udid, "HOME")
        self.assertEqual(r.stdout, "/Volumes/SystemRoot%s/data\n" % self.dev)
        r = x86sim(self.root, "getenv", "gapa", "NOPE_X")
        self.assertEqual((r.returncode, r.stdout, r.stderr), (0, "", "'NOPE_X' not found\n"))

    @unittest.skipUnless(HAVE_RT, "no iOS 27.2 runtime in runtimes/")
    def test_upgrade_refusals(self):
        r = x86sim(self.root, "upgrade", "gapa", "com.apple.CoreSimulator.SimRuntime.iOS-99-0")
        self.assertEqual((r.returncode, r.stderr), (145, "Invalid runtime: com.apple.CoreSimulator.SimRuntime.iOS-99-0\n"))
        r = x86sim(self.root, "upgrade", "gapa", "com.apple.CoreSimulator.SimRuntime.iOS-27-2")
        self.assertEqual((r.returncode, r.stderr), (0, ""))
        if os.path.isdir(os.path.join(REPO, "runtimes/tvos-27.2-24K150-arm64/RuntimeRoot")):
            r = x86sim(self.root, "upgrade", "gapa", "com.apple.CoreSimulator.SimRuntime.tvOS-27-2")
            self.assertEqual(r.returncode, 147)
            self.assertIn("code=403):\nIncompatible device", r.stderr)
        if os.path.isdir(os.path.join(REPO, "runtimes/ios-27.0-24A434-arm64/RuntimeRoot")):
            r = x86sim(self.root, "upgrade", "gapa", "com.apple.CoreSimulator.SimRuntime.iOS-27-0")
            self.assertEqual(r.returncode, 145)
            self.assertIn("code=401):\nInvalid runtime", r.stderr)
        self.assertEqual(open(os.path.join(self.dev, "runtime")).read().strip(), "ios-27.2-24B8117-arm64")

    def test_darwinup(self):
        r = x86sim(self.root, "darwinup", "bogus", "list")
        self.assertEqual(r.returncode, 2)
        self.assertTrue(r.stderr.startswith("Unable to find rootPaths for platform: bogus\nAn error was encountered processing the "
                                            "command (domain=NSPOSIXErrorDomain, code=2):"), r.stderr)
        if HAVE_RT:
            r = x86sim(self.root, "darwinup", "-n", "iphonesimulator", "list")
            self.assertEqual(r.returncode, 0)
            self.assertRegex(r.stdout, r"^Would have run darwinup with arguments: -dv -p \S+/ios-27\.2-24B8117-arm64/RuntimeRoot list\n$")

    def test_diagnose(self):
        out = os.path.join(self.root, "diag")
        r = x86sim(self.root, "diagnose", "-b", "--no-archive", "--all-logs", "--output=" + out)
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn("Successfully wrote files to '%s'" % out, r.stdout)
        u = os.path.join(out, self.udid)
        with open(os.path.join(u, "device.plist"), "rb") as f:
            p = plistlib.load(f)
        self.assertEqual((p["UDID"], p["name"], p["runtime"], p["state"]), (self.udid, "gapa", "com.apple.CoreSimulator.SimRuntime.iOS-27-2", 1))
        for f in ("sim.env", "var_log/com.x86sim.openurl.log", "logs/DiagnosticReports/App-2026-11-29-101010.ips"):
            self.assertTrue(os.path.isfile(os.path.join(u, f)), f)
        self.assertTrue(os.path.isfile(os.path.join(out, "DiagnosticReports/App-2026-11-29-101010.ips")))
        for f in ("diagnose.log", "x86sim_version.log", "host_version.log", "simctl_list.log", "device_set.plist"):
            self.assertTrue(os.path.isfile(os.path.join(out, f)), f)
        # the archive
        out2 = os.path.join(self.root, "diag2")
        r = x86sim(self.root, "diagnose", "--udid=" + self.udid, "--output=" + out2)
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn("Successfully wrote simctl diagnose archive to '%s.tar.gz'" % out2, r.stdout)
        self.assertTrue(os.path.isfile(out2 + ".tar.gz") and not os.path.exists(out2))


def nsdesc_dicts(text):
    """simctl monitor's dictionaries (Foundation's description: flat, one key = value; per line)"""
    out = []
    for block in re.findall(r"^\{\n(.*?)\n\}$", text, re.S | re.M):
        d = {}
        for m in re.finditer(r'^\s*"?([^"=]+?)"? = (?:"([^"]*)"|([^;]*));$', block, re.M):
            v = m.group(2) if m.group(2) is not None else m.group(3)
            d[m.group(1)] = int(v) if v.isdigit() else v
        out.append(d)
    return out


class Monitor(unittest.TestCase):
    def test_notifications(self):
        root = fake_root()
        try:
            with open(os.path.join(root, "var/device_pairs.json"), "w") as f:
                json.dump({"pairs": {"P1": {"companion": "PHONE", "gizmo": "WATCH", "active": True}}}, f)
            env = dict(os.environ, X86SIM_ROOT=root, X86SIM_CONFIG=os.path.join(root, "x86sim.env"))
            env.pop("X86SIM_DEVICE", None)
            p = subprocess.Popen([os.path.join(REPO, "cli/x86sim"), "monitor"], env=env, stdout=subprocess.PIPE, text=True)
            try:
                time.sleep(1.5)
                d, udid = fake_device(root, "mon")
                time.sleep(2.5)
                with open(os.path.join(d, "name"), "w") as f:
                    f.write("mon2\n")
                time.sleep(2.5)
                shutil.rmtree(d)
                time.sleep(2.5)
            finally:
                p.send_signal(signal.SIGINT)
                text = p.communicate(timeout=10)[0]
            self.assertEqual(p.returncode, 0)
            got = nsdesc_dicts(text)
        finally:
            shutil.rmtree(root)
        kinds = [g["notification"] for g in got]
        self.assertEqual(got[0], {"devicePair": "P1 => (WATCH, PHONE)", "notification": "device_pair_added"})
        self.assertIn({"device": "mon (%s, iOS 27.2, Shutdown)" % udid, "notification": "device_added"}, got)
        # as Apple's: the device under its new name
        self.assertIn({"device": "mon2 (%s, iOS 27.2, Shutdown)" % udid, "new_name": "mon2", "notification": "device_renamed",
                       "prev_name": "mon"}, got)
        self.assertIn({"device": "mon2 (%s, iOS 27.2, Shutdown)" % udid, "notification": "device_removed"}, got)
        self.assertEqual(kinds.count("availableDevices_changed"), 3)


if __name__ == "__main__":
    unittest.main()
