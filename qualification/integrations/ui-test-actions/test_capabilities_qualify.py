"""Regression tests for scripts/qualification/run-capabilities-qualify.py same-host warm template."""

from contextlib import ExitStack, contextmanager
import importlib.util
import json
from pathlib import Path
import tempfile
import types
import unittest
from unittest import mock


def load_capabilities_module():
    path = Path(__file__).resolve().parents[2] / "scripts/qualification/run-capabilities-qualify.py"
    spec = importlib.util.spec_from_file_location("run_capabilities_qualify", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


caps_mod = load_capabilities_module()


class TestCapabilitiesSameHostTemplate(unittest.TestCase):
    def test_same_host_saves_home_template_restores_dev_b_with_900s_wait_and_cleans_up(self):
        calls = []
        saved_save_attempts = [0]

        def fake_command(argv, *, env=None, timeout=60, check=True, label=None, evidence=None):
            calls.append((list(argv), timeout, label))
            if argv[:4] == ["ip", "-j", "-4", "route"]:
                return types.SimpleNamespace(returncode=0, stdout=b'[{"prefsrc":"10.1.0.5"}]', stderr=b"")
            if len(argv) >= 3 and argv[0] == "x86sim" and argv[1:3] == ["device", "path"]:
                name = argv[3]
                return types.SimpleNamespace(returncode=0, stdout=f"{tmp_dir}/{name}\n".encode(), stderr=b"")
            if len(argv) >= 3 and argv[0] == "x86sim" and argv[1:3] == ["saved", "save"]:
                saved_save_attempts[0] += 1
                if saved_save_attempts[0] == 1:
                    return types.SimpleNamespace(
                        returncode=1,
                        stdout=b"",
                        stderr=b"device dev-a is running, starting or stopping",
                    )
                return types.SimpleNamespace(returncode=0, stdout=b"saved\n", stderr=b"")
            if len(argv) >= 3 and argv[0] == "x86sim" and argv[1:3] == ["saved", "list"]:
                payload = json.dumps(
                    {"saved": [{"id": "capabilities-same-host-base", "name": "capabilities-same-host-base", "home_reached": True}]}
                ).encode()
                return types.SimpleNamespace(returncode=0, stdout=payload, stderr=b"")
            return types.SimpleNamespace(returncode=0, stdout=b"", stderr=b"")

        @contextmanager
        def fake_broker(*_a, **_kw):
            yield ("127.0.0.1", 18080)

        @contextmanager
        def fake_ctx(*_a, **_kw):
            yield {}

        with tempfile.TemporaryDirectory() as tmp_dir:
            tmp = Path(tmp_dir)
            for name in ("dev-a", "dev-b"):
                (tmp / name).mkdir()
            out_dir = tmp / "out"
            out_dir.mkdir()
            args = types.SimpleNamespace(out=out_dir, app=str(tmp / "Probe.app"))

            with mock.patch.dict(caps_mod.os.environ, {"X86SIM_DATA": str(tmp / "x86sim-data")}), \
                 mock.patch.object(caps_mod, "command", side_effect=fake_command), \
                 mock.patch.object(caps_mod, "broker", fake_broker), \
                 mock.patch.object(caps_mod, "network_evidence", fake_ctx), \
                 mock.patch.object(caps_mod, "network_diagnostics", fake_ctx), \
                 mock.patch.object(caps_mod, "same_host_initial_discovery", return_value="run123"), \
                 mock.patch.object(caps_mod, "broker_auth"), \
                 mock.patch.object(caps_mod, "update"), \
                 mock.patch.object(caps_mod, "discovery"), \
                 mock.patch.object(caps_mod, "mc_result"), \
                 mock.patch.object(caps_mod.time, "sleep", lambda _s: None):
                caps_mod.same_host(args)

            launcher_b = json.loads((tmp / "dev-b" / "launcher.json").read_text())
            self.assertIs(launcher_b["share_mtlvk"], False)

        argvs = [argv for argv, _, _ in calls]
        self.assertIn(["x86sim", "saved", "save", "dev-a", "capabilities-same-host-base"], argvs)
        self.assertIn(["x86sim", "saved", "list", "--json"], argvs)
        self.assertIn(["x86sim", "saved", "restore", "capabilities-same-host-base", "dev-b"], argvs)
        self.assertIn(["x86sim", "saved", "delete", "capabilities-same-host-base"], argvs)
        self.assertNotIn(["x86sim", "device", "create", "--model", "iPhone 17 Pro", "--ios", caps_mod.BUILD, "dev-b"], argvs)
        self.assertIn(["x86sim", "--phone", "dev-a", "wait", "home", "900"], argvs)
        self.assertIn(["x86sim", "--phone", "dev-b", "wait", "home", "900"], argvs)
        self.assertEqual(saved_save_attempts[0], 2)

    def test_secure_retries_tap_on_focus_wait_timeout(self):
        # Regression for Investigation 30 (47642515476): WaitTimeout on before-type-swiftui
        # must retry tapping swiftui-secure inside the 3-attempt loop.
        src = (Path(__file__).resolve().parents[2] / "scripts/qualification/run-capabilities-qualify.py").read_text()
        self.assertIn('device.wait(f"before-type-{focus}", focused, seconds=15 if attempt < 2 else 45)', src)
        self.assertIn('except WaitTimeout:', src)
        self.assertIn('device.launch(QUAL_AUDIO="1", X86SIM_AUDIO_LOG="1")', src)


if __name__ == "__main__":
    unittest.main()
