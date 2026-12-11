"""Unit tests for Investigation 28 6-device Compose soak foreground/relaunch recovery."""

import importlib.util
from pathlib import Path
import sys
import threading
import unittest
from unittest import mock


def _load_soak_module():
    script_dir = Path(__file__).parents[2] / "scripts/qualification"
    sys.path.insert(0, str(script_dir))
    try:
        spec = importlib.util.spec_from_file_location(
            "run_compose_multidevice_soak_test",
            script_dir / "run-compose-multidevice-soak.py",
        )
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)
        return mod
    finally:
        sys.path.remove(str(script_dir))


soak_mod = _load_soak_module()


class TestComposeSoakRecovery(unittest.TestCase):
    def test_await_app_ready_activates_suspended_same_pid(self):
        dev = object.__new__(soak_mod.Device)
        dev.name = "dev-1"
        activations = []
        probes = [
            {
                "started_monotonic_s": 1.0,
                "finished_monotonic_s": 2.0,
                "app_running": True,
                "app_suspended": True,
                "error": "Compose app is not running in the foreground",
            },
            {
                "started_monotonic_s": 3.0,
                "finished_monotonic_s": 4.0,
                "app_running": True,
                "app_identity": "41214:100",
                "app_ready_monotonic_s": 3.5,
                "ax_ready_monotonic_s": 3.8,
                "labels": ["Compose frame 1"],
                "clock": {"inode": 7, "bytes": 64, "frame_clock_ns": 1000},
            },
        ]

        def fake_probe(*, startup_record=None, deadline=None, expected_identity=None, snapshot_timeout=10):
            self.assertEqual(snapshot_timeout, 25)
            item = probes.pop(0)
            if startup_record is not None and item.get("app_suspended"):
                startup_record["last_app_state"] = {"running": True, "processes": [{"state": "suspended", "host_pid": 41214}]}
            return item

        dev.probe = fake_probe
        dev.activate_foreground = lambda timeout=20: activations.append(timeout)

        stop = threading.Event()
        record = {"started_monotonic_s": 0.0}
        with mock.patch.object(stop, "wait", lambda _s: False):
            res = dev.await_app_ready(stop, record)

        self.assertEqual(len(activations), 1)
        self.assertEqual(record["foreground_activations"], 1)
        self.assertEqual(res["app_identity"], "41214:100")

    def test_await_app_ready_relaunches_once_if_process_exited(self):
        dev = object.__new__(soak_mod.Device)
        dev.name = "dev-1"
        dev._last_launch_args = (600, "launch", 270)
        launches = []
        probes = [
            {
                "started_monotonic_s": 1.0,
                "finished_monotonic_s": 2.0,
                "app_running": False,
                "error": "Compose app is not running in the foreground",
            },
            {
                "started_monotonic_s": 5.0,
                "finished_monotonic_s": 6.0,
                "app_running": True,
                "app_identity": "55555:200",
                "app_ready_monotonic_s": 5.2,
                "ax_ready_monotonic_s": 5.6,
                "labels": ["Compose frame 1"],
                "clock": {"inode": 9, "bytes": 64, "frame_clock_ns": 2000},
            },
        ]

        def fake_probe(*, startup_record=None, deadline=None, expected_identity=None, snapshot_timeout=10):
            item = probes.pop(0)
            if startup_record is not None:
                startup_record["last_app_state"] = {"running": item["app_running"], "processes": []}
            return item

        dev.probe = fake_probe
        dev.launch = lambda seconds, label, extra_headroom=0: launches.append((seconds, label, extra_headroom))

        stop = threading.Event()
        record = {"started_monotonic_s": 0.0}
        with mock.patch.object(stop, "wait", lambda _s: False):
            res = dev.await_app_ready(stop, record)

        self.assertEqual(len(launches), 1)
        self.assertEqual(record["cold_launch_relaunches"], 1)
        self.assertEqual(res["app_identity"], "55555:200")

    def test_verify_still_ready_reactivates_suspended_peer_same_pid_only(self):
        # Same PID suspended -> reactivates once and succeeds.
        dev = object.__new__(soak_mod.Device)
        dev.name = "dev-1"
        activations = []
        probes = [
            {
                "app_running": True,
                "app_suspended": True,
                "suspended_identity": "41214:100",
                "error": "Compose app is not running in the foreground",
            },
            {
                "app_running": True,
                "app_identity": "41214:100",
                "labels": ["Compose frame 10"],
                "clock": {"inode": 7, "bytes": 128, "frame_clock_ns": 5000},
            },
        ]
        dev.probe = lambda **_kw: probes.pop(0)
        dev.activate_foreground = lambda timeout=20: activations.append(timeout)
        stop = threading.Event()
        with mock.patch.object(stop, "wait", lambda _s: False):
            res = soak_mod.verify_still_ready(dev, "41214:100", stop)
        self.assertEqual(len(activations), 1)
        self.assertEqual(res["app_identity"], "41214:100")

        # Changed PID suspended -> refuses reactivation and raises.
        dev2 = object.__new__(soak_mod.Device)
        dev2.name = "dev-2"
        act2 = []
        dev2.probe = lambda **_kw: {
            "app_running": True,
            "app_suspended": True,
            "suspended_identity": "99999:999",
            "error": "Compose app is not running in the foreground",
        }
        dev2.activate_foreground = lambda timeout=20: act2.append(timeout)
        with self.assertRaises(RuntimeError):
            soak_mod.verify_still_ready(dev2, "41214:100", stop)
        self.assertEqual(act2, [])

    def test_probe_passes_snapshot_timeout_to_app_state(self):
        dev = object.__new__(soak_mod.Device)
        dev.name = "dev-1"
        seen_timeouts = []

        def fake_phone(*argv, **kwargs):
            seen_timeouts.append((argv[0], kwargs.get("timeout")))
            return '{"apps":[{"running":false,"processes":[]}]}'

        dev.phone = fake_phone
        res = dev.probe(snapshot_timeout=25)
        self.assertEqual(seen_timeouts, [("app-state", 25)])
        self.assertEqual(res["error"], "Compose app is not running in the foreground")


if __name__ == "__main__":
    unittest.main()
