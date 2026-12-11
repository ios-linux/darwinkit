"""Regression tests for ios_x86sim native focus waiting and sanitized diagnostics."""

import importlib.util
import json
import os
from pathlib import Path
import socket
import sys
import tempfile
import threading
import types
import unittest
from unittest import mock


class StubCommandError(ValueError):
    def __init__(self, code, message, status=500, details=None):
        super().__init__(message)
        self.code = code
        self.message = message
        self.status = status
        self.details = details


def load_ios_x86sim():
    contract = types.ModuleType("contract")
    contract.CommandError = StubCommandError
    sys.modules["contract"] = contract
    path = Path(__file__).with_name("ios_x86sim.py")
    spec = importlib.util.spec_from_file_location("ios_x86sim", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


ios_x86sim = load_ios_x86sim()


class FakeSimaxServer:
    """Minimal Unix-domain SIMAX stub answering info + scripted focus responses."""

    def __init__(self, sock_path, pid, bundle, focus_replies):
        self.sock_path = Path(sock_path)
        self.pid = pid
        self.bundle = bundle
        self.focus_replies = list(focus_replies)
        self.requests = []
        self._stop = threading.Event()
        self._sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self._sock.bind(str(self.sock_path))
        self._sock.listen(8)
        self._sock.settimeout(0.2)
        self._thread = threading.Thread(target=self._serve, daemon=True)
        self._thread.start()

    def _serve(self):
        while not self._stop.is_set():
            try:
                conn, _ = self._sock.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            with conn, conn.makefile("rb") as reader:
                while True:
                    line = reader.readline(65536)
                    if not line:
                        break
                    req = json.loads(line)
                    self.requests.append(req)
                    if req.get("op") == "info":
                        reply = {"pid": self.pid, "bundle": self.bundle}
                    else:
                        reply = self.focus_replies.pop(0) if len(self.focus_replies) > 1 else self.focus_replies[0]
                    conn.sendall((json.dumps(reply) + "\n").encode())

    def close(self):
        self._stop.set()
        try:
            self._sock.close()
        except OSError:
            pass
        self._thread.join(timeout=2)


class TestNativeFocusWait(unittest.TestCase):
    def _make_driver(self, tmp, device_name, udid, pid, bundle, focus_replies):
        var_dir = Path(tmp) / "data" / "var"
        # Exercise truncated directory name resolved via <dir>/name (MAX_SLUG=24).
        dev_dir = var_dir / f"device-a64-{device_name[:24]}"
        dev_dir.mkdir(parents=True)
        (dev_dir / "name").write_text(device_name + "\n")
        (dev_dir / "sim.env").write_text(f"SIMULATOR_UDID={udid}\n")
        run_dir = Path(tmp) / "run"
        run_dir.mkdir()
        sock_path = run_dir / f"x86sim-ax-{udid}-{pid}.sock"
        server = FakeSimaxServer(sock_path, pid, bundle, focus_replies)
        driver = object.__new__(ios_x86sim.X86Sim)
        driver.device = device_name
        driver.app_ids = {bundle}
        driver.secure_field_ids = set()
        driver.text_mode = "software-targeted"
        return driver, server, {"X86SIM_DATA": str(Path(tmp) / "data"), "XDG_RUNTIME_DIR": str(run_dir)}

    def _snapshot(self, device, bundle, pid, oid, value=""):
        return {
            "phone": device,
            "front": [bundle],
            "elements": [{
                "ref": "e7",
                "app": bundle,
                "pid": pid,
                "oid": oid,
                "role": "textfield",
                "enabled": True,
                "focused": True,
                "value": value,
                "frame": [20, 120, 320, 44],
            }],
        }

    def test_compose_async_focus_waits_for_first_responder_and_succeeds(self):
        device = "parlor-47612685322-1-host"
        udid = "11111111-2222-3333-4444-555555555555"
        pid, bundle, oid = 4242, "me.parlor.ios.debug", "0x1000"
        replies = [
            {"focused": False, "text_input": False, "kind": "other", "privacy": "plain"},
            {"focused": True, "text_input": False, "kind": "other", "privacy": "plain"},
            {
                "focused": True,
                "text_input": True,
                "kind": "keyinput",
                "privacy": "plain",
                "expected_oid": oid,
                "input_binding": "bind-uuid-1",
            },
            {
                "focused": True,
                "text_input": True,
                "kind": "keyinput",
                "privacy": "plain",
                "expected_oid": oid,
                "input_binding": "bind-uuid-1",
            },
        ]
        with tempfile.TemporaryDirectory() as tmp:
            driver, server, env = self._make_driver(tmp, device, udid, pid, bundle, replies)
            typed_value = [""]
            driver._snapshot = lambda timeout=15: self._snapshot(device, bundle, pid, oid, value=typed_value[0])

            def fake_run(*args, **kwargs):
                if args and args[0] == "type":
                    typed_value[0] = args[-1]
                return ""

            driver._run = fake_run
            old_env = {k: os.environ.get(k) for k in env}
            os.environ.update(env)
            try:
                result = driver.replace_text(
                    {"text": "QA Seat 1"},
                    target={"id": "e7", "owner_app": bundle},
                )
            finally:
                server.close()
                for k, v in old_env.items():
                    if v is None:
                        os.environ.pop(k, None)
                    else:
                        os.environ[k] = v

            self.assertEqual(result, {"ok": True, "verified": True, "method": "native"})
            focus_reqs = [r for r in server.requests if r.get("op") == "focus"]
            self.assertEqual(len(focus_reqs), 4)
            self.assertIn("timeout", focus_reqs[0])
            self.assertGreaterEqual(focus_reqs[0]["timeout"], 1.0)

    def test_persistent_focus_mismatch_and_busy_emit_sanitized_reason(self):
        device = "parlor-47612685322-1-host"
        udid = "11111111-2222-3333-4444-555555555555"
        pid, bundle, oid = 4242, "me.parlor.ios.debug", "0x2000"
        cases = [
            (
                {
                    "focused": True,
                    "text_input": True,
                    "kind": "keyinput",
                    "privacy": "plain",
                    "oid": "0x9999",
                    "expected_oid": oid,
                    "binding_miss": "no_scope",
                    "value": "SECRET_GUEST_TEXT_MUST_NOT_LEAK",
                },
                "owner_mismatch|f=1|t=1|o=0|b=0|m=no_scope|k=keyinput|p=plain",
            ),
            (
                {"error": "busy: the main thread did not answer in time", "value": "SECRET_GUEST_TEXT"},
                "simax_busy",
            ),
        ]
        for reply, expected_reason in cases:
            with tempfile.TemporaryDirectory() as tmp:
                driver, server, env = self._make_driver(tmp, device, udid, pid, bundle, [reply])
                snap = self._snapshot(device, bundle, pid, oid)
                driver._snapshot = lambda timeout=15, s=snap: s
                old_env = {k: os.environ.get(k) for k in env}
                os.environ.update(env)
                try:
                    with self.assertRaises(StubCommandError) as ctx:
                        driver._wait_native_focus(snap, snap["elements"][0], lambda s: s["elements"][0], timeout=0.05)
                finally:
                    server.close()
                    for k, v in old_env.items():
                        if v is None:
                            os.environ.pop(k, None)
                        else:
                            os.environ[k] = v

                err = ctx.exception
                self.assertEqual(err.status, 503)
                self.assertEqual(err.code, "backend_failed")
                self.assertEqual(err.details["operation"], "native_focus")
                self.assertEqual(err.details["stage"], "native-focus-identity")
                self.assertEqual(err.details["backend_reason"], expected_reason)
                self.assertNotIn("SECRET_GUEST_TEXT", json.dumps(err.details))

    def test_secure_focus_remains_fail_closed_422(self):
        device = "parlor-47612685322-1-host"
        udid = "11111111-2222-3333-4444-555555555555"
        pid, bundle, oid = 4242, "me.parlor.ios.debug", "0x3000"
        reply = {
            "focused": True,
            "text_input": True,
            "kind": "securefield",
            "privacy": "secure",
            "oid": oid,
        }
        with tempfile.TemporaryDirectory() as tmp:
            driver, server, env = self._make_driver(tmp, device, udid, pid, bundle, [reply])
            snap = self._snapshot(device, bundle, pid, oid)
            driver._snapshot = lambda timeout=15: snap
            typed = []
            driver._run = lambda *args, **kwargs: typed.append(args) or ""
            old_env = {k: os.environ.get(k) for k in env}
            os.environ.update(env)
            try:
                with self.assertRaises(StubCommandError) as ctx:
                    driver.replace_text(
                        {"text": "should-never-type"},
                        target={"id": "e7", "owner_app": bundle},
                    )
            finally:
                server.close()
                for k, v in old_env.items():
                    if v is None:
                        os.environ.pop(k, None)
                    else:
                        os.environ[k] = v

            self.assertEqual(ctx.exception.status, 422)
            self.assertEqual(ctx.exception.code, "element_not_actionable")
            self.assertEqual(typed, [])

    def test_audio_state_and_audio_interrupt_commands_validate_and_dispatch(self):
        driver = ios_x86sim.X86Sim.__new__(ios_x86sim.X86Sim)
        driver.app_ids = frozenset(("dev.veyra.app",))
        driver.install_paths = {}
        self.assertIn("audio.state", driver.capabilities())
        self.assertIn("audio.interrupt", driver.capabilities())
        self.assertIn("media.remote_command", driver.capabilities())

        calls = []

        def fake_run(*args, timeout=15):
            calls.append((args, timeout))
            if args[0] == "audio-state":
                return json.dumps({
                    "ok": True,
                    "pid": 4242,
                    "audio_session": {"category": "AVAudioSessionCategoryPlayback"},
                    "now_playing": {"title": "QA Tone", "playback_rate": 1.0},
                })
            if args[0] == "remote-command":
                return json.dumps({"ok": True, "pid": 4242, "command": args[1].replace("-", "_"), "via": "MediaRemote"})
            return json.dumps({"ok": True, "pid": 4242, "phase": args[1], "should_resume": "--should-resume" in args})

        driver._run = fake_run

        st = driver.execute("audio.state", {"id": "dev.veyra.app"})
        self.assertTrue(st["ok"])
        self.assertEqual(st["now_playing"]["title"], "QA Tone")
        self.assertEqual(calls[-1][0], ("audio-state", "--bundle", "dev.veyra.app"))

        began = driver.execute("audio.interrupt", {"id": "dev.veyra.app", "phase": "began"})
        self.assertEqual(began["phase"], "began")
        self.assertEqual(calls[-1][0], ("audio-interrupt", "began", "--bundle", "dev.veyra.app"))

        ended_resume = driver.execute("audio.interrupt", {"id": "dev.veyra.app", "phase": "ended", "should_resume": True})
        self.assertTrue(ended_resume["should_resume"])
        self.assertEqual(calls[-1][0], ("audio-interrupt", "ended", "--bundle", "dev.veyra.app", "--should-resume"))

        ended_hold = driver.execute("audio.interrupt", {"id": "dev.veyra.app", "phase": "ended", "should_resume": False})
        self.assertFalse(ended_hold["should_resume"])
        self.assertEqual(calls[-1][0], ("audio-interrupt", "ended", "--bundle", "dev.veyra.app", "--no-resume"))

        rc = driver.execute("media.remote_command", {"id": "dev.veyra.app", "command": "toggle_play_pause"})
        self.assertEqual(rc["command"], "toggle_play_pause")
        self.assertEqual(calls[-1][0], ("remote-command", "toggle-play-pause", "--bundle", "dev.veyra.app"))

        # Fail-closed checks: disallowed bundle ID, invalid phase, and invalid remote command.
        with self.assertRaises(StubCommandError) as ctx_app:
            driver.execute("audio.state", {"id": "com.other.app"})
        self.assertEqual(ctx_app.exception.status, 403)
        self.assertEqual(ctx_app.exception.code, "app_not_allowed")

        with self.assertRaises(StubCommandError) as ctx_phase:
            driver.execute("audio.interrupt", {"id": "dev.veyra.app", "phase": "pause"})
        self.assertEqual(ctx_phase.exception.code, "invalid_arguments")

        with self.assertRaises(StubCommandError) as ctx_rc:
            driver.execute("media.remote_command", {"id": "dev.veyra.app", "command": "rewind"})
        self.assertEqual(ctx_rc.exception.code, "invalid_arguments")

    def test_app_status_exposes_sanitized_lifecycle_host_pids_and_last_exit(self):
        driver = ios_x86sim.X86Sim.__new__(ios_x86sim.X86Sim)
        driver.device = "phone1"
        driver.app_ids = frozenset(("dev.veyra.app",))
        driver.long_install = False

        payloads = [
            {
                "schema": 1,
                "phone": "phone1",
                "apps": [{
                    "bundle_id": "dev.veyra.app",
                    "installed": True,
                    "running": True,
                    "processes": [{"pid": 5202, "host_pid": 9999, "state": "busy (main thread not answering)"}],
                    "last_exit": {"how": "SIGKILL (jetsam)", "reason": "SECRET_PATH_MUST_NOT_LEAK"},
                }],
            },
            {
                "schema": 1,
                "phone": "phone1",
                "apps": [{
                    "bundle_id": "dev.veyra.app",
                    "installed": True,
                    "running": False,
                    "processes": [],
                    "last_exit": {"how": "exit(1) abnormal", "reason": "dyld: Symbol not found: _SecretSym"},
                }],
            },
        ]
        driver._run = lambda *args, timeout=15: json.dumps(payloads.pop(0))

        first = driver.execute("app.status", {"id": "dev.veyra.app"})
        self.assertEqual(first["process_ids"], [5202])
        self.assertEqual(first["host_pids"], [9999])
        self.assertEqual(first["process_count"], 1)
        self.assertEqual(first["lifecycle"], "busy")
        self.assertEqual(first["last_exit"], {"how": "SIGKILL", "category": "unclassified"})
        self.assertNotIn("SECRET_PATH_MUST_NOT_LEAK", json.dumps(first))

        second = driver.execute("app.status", {"id": "dev.veyra.app"})
        self.assertFalse(second["running"])
        self.assertEqual(second["process_count"], 0)
        self.assertNotIn("host_pids", second)
        self.assertNotIn("lifecycle", second)
        self.assertEqual(second["last_exit"], {"how": "exit(1)", "category": "dyld-symbol-not-found"})
        self.assertNotIn("_SecretSym", json.dumps(second))

    def test_snapshot_and_app_status_preserve_command_error_details_and_move_timeout(self):
        # Regression for Investigation 21 (47631991314): CommandError subclasses ValueError, so
        # _snapshot() and _app_status() must not swallow _run() CommandError details, and
        # _move_app() must allow >=12s per snapshot (above x86sim's 6.25s simax deadline).
        driver = ios_x86sim.X86Sim.__new__(ios_x86sim.X86Sim)
        driver.device = "phone1"
        driver.app_ids = frozenset(("me.parlor.ios.debug",))
        driver.long_install = False

        snap_err = StubCommandError(
            "backend_failed", "x86Sim snapshot failed (TimeoutExpired).", 503,
            details={"operation": "snapshot", "failure": "TimeoutExpired"},
        )
        driver._run = lambda *args, timeout=15: (_ for _ in ()).throw(snap_err)
        with self.assertRaises(StubCommandError) as ctx_snap:
            driver._snapshot(timeout=12)
        self.assertEqual(ctx_snap.exception.details, {"operation": "snapshot", "failure": "TimeoutExpired"})

        status_err = StubCommandError(
            "backend_failed", "x86Sim app-state failed (TimeoutExpired).", 503,
            details={"operation": "app-state", "failure": "TimeoutExpired"},
        )
        driver._run = lambda *args, timeout=15: (_ for _ in ()).throw(status_err)
        with self.assertRaises(StubCommandError) as ctx_status:
            driver._app_status("me.parlor.ios.debug", timeout=12)
        self.assertEqual(ctx_status.exception.details, {"operation": "app-state", "failure": "TimeoutExpired"})

        seen_timeouts = []
        driver._app_status = lambda app_id, timeout=15: {
            "id": app_id, "installed": True, "running": True, "process_ids": [101],
        }

        def fake_snapshot(*, native_details=False, timeout=30):
            seen_timeouts.append(timeout)
            return {"schema": 1, "phone": "phone1", "front": [], "elements": []}

        driver._snapshot = fake_snapshot
        with self.assertRaises(StubCommandError) as ctx_move:
            driver._move_app("me.parlor.ios.debug", foreground=True, timeout=20)
        self.assertGreaterEqual(seen_timeouts[0], 11.5)
        self.assertEqual(
            ctx_move.exception.details,
            {"operation": "app_move", "backend_reason": "active_app_unidentified"},
        )

    def test_try_semantic_click_supports_unique_label_without_id_and_rejects_duplicates(self):
        # Regression for Investigation 22: native UIKit UINavigationBar / UIMenu / UITabBar controls
        # without accessibilityIdentifier should use live @ref resolution instead of stale coordinates.
        driver = ios_x86sim.X86Sim.__new__(ios_x86sim.X86Sim)
        driver.app_ids = frozenset(("dev.kira.app.uitest",))
        driver.direct_tap = False
        driver.viewport = None
        driver.capture_size = None
        calls = []
        driver._run = lambda *args, timeout=15: calls.append(args) or ""

        unique_node = {
            "id": "e17", "owner_app": "dev.kira.app.uitest", "accessibility_id": "",
            "role": "button", "label": "Settings", "visible": True, "enabled": True,
        }
        snap_unique = {
            "foreground_app": "dev.kira.app.uitest", "truncated": False,
            "nodes": [
                unique_node,
                {"id": "e18", "owner_app": "dev.kira.app.uitest", "accessibility_id": "",
                 "role": "button", "label": "New chat", "visible": True, "enabled": True},
            ],
        }
        res = driver.try_semantic_click(unique_node, snap_unique)
        self.assertIsNotNone(res)
        self.assertEqual(res["source"], "x86sim-native-element")
        self.assertEqual(calls, [("tap", "@e17", "--after", "none")])

        snap_dup = {
            "foreground_app": "dev.kira.app.uitest", "truncated": False,
            "nodes": [
                unique_node,
                {"id": "e19", "owner_app": "dev.kira.app.uitest", "accessibility_id": "",
                 "role": "button", "label": "Settings", "visible": True, "enabled": True},
            ],
        }
        self.assertIsNone(driver.try_semantic_click(unique_node, snap_dup))

    def test_device_rotate_and_orientation_invalidate_capture_size_and_verify_axis(self):
        driver = ios_x86sim.X86Sim.__new__(ios_x86sim.X86Sim)
        driver.app_ids = frozenset(("io.example.app",))
        driver.install_paths = {}
        driver.viewport = (402, 874)
        driver.capture_size = (1206, 2622)
        self.assertIn("device.rotate", driver.capabilities())
        self.assertIn("device.orientation", driver.capabilities())

        calls = []
        state = {"axis": "portrait", "locked": False}

        def fake_snapshot():
            driver.viewport = (874, 402) if state["axis"] == "landscape" else (402, 874)
            return {"screen": list(driver.viewport)}

        def fake_run(*args, timeout=15):
            calls.append(args)
            if state["locked"]:
                return ""
            if args[0] == "rotate":
                state["axis"] = "landscape" if state["axis"] == "portrait" else "portrait"
            elif args[0] == "orientation":
                state["axis"] = "landscape" if "landscape" in args[1] else "portrait"
            return ""

        driver._snapshot = fake_snapshot
        driver._run = fake_run

        res = driver.execute("device.rotate", {"direction": "left", "wait_settled_ms": 100})
        self.assertEqual(calls[-1], ("rotate", "left"))
        self.assertIsNone(driver.capture_size)
        self.assertEqual(res["previous_orientation"], "portrait")
        self.assertEqual(res["orientation"], "landscape")
        self.assertEqual(res["viewport"], [874, 402])
        self.assertTrue(res["verified"])
        self.assertFalse(res["orientation_locked"])

        # Orientation mapping + current no-op.
        cur = driver.execute("device.orientation", {"orientation": "current"})
        self.assertEqual(cur["orientation"], "landscape")
        self.assertEqual(len(calls), 1)

        rev = driver.execute("device.orientation", {"orientation": "reverse_landscape", "wait_settled_ms": 100})
        self.assertEqual(calls[-1], ("orientation", "landscapeRight"))
        self.assertTrue(rev["verified"])

        # Orientation-locked app reports verified=False, orientation_locked=True.
        state["locked"] = True
        locked_res = driver.execute("device.rotate", {"direction": "right", "wait_settled_ms": 0})
        self.assertFalse(locked_res["verified"])
        self.assertTrue(locked_res["orientation_locked"])

        with self.assertRaises(StubCommandError) as ctx_rot:
            driver.execute("device.rotate", {"direction": "up"})
        self.assertEqual(ctx_rot.exception.code, "invalid_arguments")

        with self.assertRaises(StubCommandError) as ctx_ori:
            driver.execute("device.orientation", {"orientation": "upside"})
        self.assertEqual(ctx_ori.exception.code, "invalid_arguments")

    def test_is_audio_flock_held_detects_live_lock_clean_release_and_sigkill_release(self):
        import signal
        import subprocess
        import tempfile

        cap_path = Path(__file__).parents[2] / "scripts/qualification/run-capabilities-qualify.py"
        spec = importlib.util.spec_from_file_location("run_capabilities_qualify_test", cap_path)
        cap_mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(cap_mod)

        with tempfile.TemporaryDirectory() as tmpdir:
            lock_path = Path(tmpdir) / "org.ioslinuxqualification.capabilities.lock"
            self.assertFalse(cap_mod.is_audio_flock_held(lock_path))

            holder_code = (
                "import fcntl, sys, time; "
                "f = open(sys.argv[1], 'wb'); "
                "fcntl.flock(f.fileno(), fcntl.LOCK_EX); "
                "sys.stdout.write('LOCKED\\n'); sys.stdout.flush(); "
                "time.sleep(30)"
            )
            proc = subprocess.Popen(
                [sys.executable, "-c", holder_code, str(lock_path)],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            try:
                self.assertEqual(proc.stdout.readline().strip(), "LOCKED")
                self.assertTrue(cap_mod.is_audio_flock_held(lock_path))
                proc.send_signal(signal.SIGKILL)
                proc.wait(timeout=5)
                # Lock file stays on disk (PR #19 invariant), yet flock releases immediately on SIGKILL.
                self.assertTrue(lock_path.is_file())
                self.assertFalse(cap_mod.is_audio_flock_held(lock_path))
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait(timeout=5)

    def test_app_background_defaults_to_30s_timeout_without_timeout_ms_param(self):
        captured = {}
        driver = object.__new__(ios_x86sim.X86Sim)
        driver.app_ids = {"com.example.app"}

        def fake_move_app(app_id, *, foreground, wait_ready, timeout):
            captured.update(app_id=app_id, foreground=foreground, wait_ready=wait_ready, timeout=timeout)
            return {"verified": True, "foreground": foreground, "backgrounded": not foreground}

        driver._move_app = fake_move_app
        result = driver.execute("app.background", {"id": "com.example.app"})
        self.assertTrue(result["verified"])
        self.assertFalse(captured["foreground"])
        self.assertEqual(captured["timeout"], 30.0)

    def test_tap_error_classifies_sanitized_backend_reason_without_leaking_guest_text(self):
        import subprocess
        from unittest import mock

        driver = object.__new__(ios_x86sim.X86Sim)
        driver.command = ("/usr/bin/x86sim", "--phone", "test-phone")
        driver.disable_ocr = True
        driver.long_install = False

        cases = [
            (
                subprocess.CalledProcessError(1, ["x86sim"], stderr="element @e19 (SECRET_LABEL) not found in the current view"),
                "ref_not_found",
            ),
            (
                subprocess.CalledProcessError(1, ["x86sim"], stderr="element SECRET_LABEL is covered by modal"),
                "element_covered",
            ),
            (
                subprocess.CalledProcessError(1, ["x86sim"], stderr="no app answered for SECRET_APP"),
                "no_app_answers",
            ),
            (
                subprocess.TimeoutExpired(["x86sim"], 30),
                "timeout",
            ),
        ]
        for exc, expected_reason in cases:
            with self.subTest(expected_reason=expected_reason):
                with mock.patch.object(ios_x86sim.subprocess, "run", side_effect=exc):
                    with self.assertRaises(StubCommandError) as ctx:
                        driver._run("tap", "@e19", "--after", "none")
                err = ctx.exception
                self.assertEqual(err.status, 503)
                self.assertEqual(err.details["operation"], "tap")
                self.assertEqual(err.details["backend_reason"], expected_reason)
                self.assertNotIn("SECRET_", json.dumps(err.details))

    def test_busy_snapshot_marks_foreground_incomplete_and_replace_text_retaps_on_r_not_keyinput(self):
        # Part A: busy non-empty sets x86sim_foreground_incomplete=True even when ax.rs skips the bool.
        driver = object.__new__(ios_x86sim.X86Sim)
        driver.app_ids = frozenset({"dev.veyra.app"})
        driver.secure_field_ids = frozenset()
        driver.native_secure_focus = False
        driver.native_details = False
        driver.disable_ocr = True
        driver._snapshot = lambda native_details=False, timeout=30: {
            "front": ["com.apple.springboard"],
            "busy": ["dev.veyra.app"],
            "elements": [],
        }
        tree = driver._tree({"scope": "active"})
        self.assertTrue(tree["performance"]["x86sim_foreground_incomplete"])
        self.assertEqual(tree["performance"]["x86sim_busy_count"], 1)

        # Part B: when Compose reports focused=True (kTraitIsEditing) while UIKit firstResponder
        # is non-UIKeyInput (r_not_keyinput), replace_text must force a real tap before failing.
        bundle = "me.parlor.ios.debug"
        driver2 = object.__new__(ios_x86sim.X86Sim)
        driver2.device = "parlor-host"
        driver2.app_ids = frozenset({bundle})
        driver2.secure_field_ids = frozenset()
        typed_val = [""]
        runs = []
        focus_calls = [0]

        def fake_snap(timeout=15):
            return {
                "phone": "parlor-host",
                "front": [bundle],
                "elements": [{
                    "ref": "e5", "app": bundle, "pid": 100, "oid": "0x55",
                    "role": "textfield", "enabled": True, "focused": True,
                    "value": typed_val[0], "frame": [20, 200, 320, 44],
                }],
            }

        def fake_wait_focus(_snap, _field, _match, timeout=8.0):
            focus_calls[0] += 1
            if focus_calls[0] == 1:
                raise StubCommandError(
                    "backend_failed", "not keyinput", 503,
                    details={"backend_reason": "not_text|f=1|t=0|o=0|b=0|m=r_not_keyinput|k=other|p=plain"},
                )
            return {
                "focused": True, "text_input": True, "kind": "keyinput",
                "privacy": "plain", "expected_oid": "0x55", "input_binding": "bind-1",
            }

        def fake_run(*args, **kwargs):
            runs.append(args)
            if args and args[0] == "type":
                typed_val[0] = args[-1]
            return ""

        driver2._snapshot = fake_snap
        driver2._wait_native_focus = fake_wait_focus
        driver2._native_focus = lambda *_a, **_kw: {
            "focused": True, "text_input": True, "kind": "keyinput", "privacy": "plain", "value": typed_val[0],
        }
        driver2._run = fake_run

        res = driver2.replace_text({"text": "QA Seat 1"}, target={"id": "e5", "owner_app": bundle})
        self.assertEqual(res, {"ok": True, "verified": True, "method": "native"})
        self.assertEqual(focus_calls[0], 2)
        self.assertIn(("tap", "@e5", "--after", "none"), runs)

    def test_remote_picker_biometric_and_read_only_retry(self):
        self.assertEqual(ios_x86sim.classify_remote_picker("com.apple.DocumentManagerUICore.Service"), "files")
        self.assertEqual(ios_x86sim.classify_remote_picker("com.apple.PhotosUIPrivate"), "photos")
        self.assertEqual(ios_x86sim.classify_remote_picker("com.apple.ContactsUI.ContactsViewService"), "contacts")
        self.assertIsNone(ios_x86sim.classify_remote_picker("dev.nativecmpkit.app"))

        driver = object.__new__(ios_x86sim.X86Sim)
        driver.device = "phone1"
        driver.app_ids = frozenset({"dev.nativecmpkit.app"})
        driver.install_paths = {}
        driver.secure_field_ids = frozenset()
        driver.native_secure_focus = False
        driver.native_details = False
        driver.disable_ocr = True
        driver.direct_tap = False
        driver.viewport = (390, 844)
        driver.capture_size = (1170, 2532)
        self.assertIn("device.biometric", driver.capabilities())

        # Remote picker element survives scope="active" and routes through try_semantic_click.
        driver._snapshot = lambda native_details=False, timeout=30: {
            "schema": 1, "phone": "phone1", "screen": [390, 844],
            "front": ["dev.nativecmpkit.app"],
            "elements": [{
                "ref": "e9", "app": "com.apple.PhotosUIPrivate", "role": "button",
                "label": "Cancel", "frame": [10, 40, 80, 40], "enabled": True,
            }],
        }
        tree = driver._tree({"scope": "active"})
        self.assertEqual(len(tree["nodes"]), 1)
        self.assertTrue(tree["nodes"][0]["remote"])
        self.assertEqual(tree["nodes"][0]["picker_kind"], "photos")

        taps = []
        driver._run = lambda *args, timeout=30: taps.append(args) or ""
        click = driver.try_semantic_click(tree["nodes"][0], tree)
        self.assertEqual(click["source"], "x86sim-remote-picker-element")
        self.assertEqual(click["picker_kind"], "photos")
        self.assertEqual(taps[-1], ("tap", "@e9", "--after", "none"))

        # device.biometric routes enroll and falls back from non-match to reject.
        bio_calls = []

        def fake_bio_run(*args, timeout=20):
            bio_calls.append(args)
            if args == ("biometric", "non-match", "face"):
                raise StubCommandError("backend_failed", "unsupported subcommand", 503)
            return ""

        driver._run = fake_bio_run
        self.assertEqual(
            driver.execute("device.biometric", {"action": "enroll", "biometry": "face"}),
            {"ok": True, "action": "enroll", "biometry": "face", "simulator_only": True},
        )
        self.assertEqual(
            driver.execute("device.biometric", {"action": "reject", "biometry": "face"}),
            {"ok": True, "action": "reject", "biometry": "face", "simulator_only": True},
        )
        self.assertEqual(bio_calls, [
            ("biometric", "enroll", "face"),
            ("biometric", "non-match", "face"),
            ("biometric", "reject", "face"),
        ])

        # _retry_read_only retries transient 503 once and succeeds.
        attempts = [0]

        def flaky():
            attempts[0] += 1
            if attempts[0] == 1:
                raise StubCommandError("backend_failed", "transient", 503, details={"failure": "CalledProcessError"})
            return "ok"

        with mock.patch.object(ios_x86sim, "sleep", lambda _s: None):
            self.assertEqual(driver._retry_read_only(flaky), "ok")
        self.assertEqual(attempts[0], 2)

    def test_move_app_wakes_suspended_app_when_front_empty_and_sanitizes_abort_namespace(self):
        # Regression for Veyra 47655002213 (suspended process with empty front) + Inv 45 abort-with-payload.
        driver = ios_x86sim.X86Sim.__new__(ios_x86sim.X86Sim)
        driver.device = "phone1"
        driver.app_ids = frozenset(("dev.veyra.app",))
        driver.long_install = False

        calls = []
        state = {"woke": False}

        def fake_status(app_id, timeout=15):
            return {
                "id": app_id,
                "installed": True,
                "running": True,
                "process_ids": [404],
                "lifecycle": "foreground" if state["woke"] else "suspended",
            }

        def fake_snapshot(*, native_details=False, timeout=30):
            return {
                "schema": 1,
                "phone": "phone1",
                "front": ["dev.veyra.app"] if state["woke"] else [],
                "elements": [],
            }

        def fake_run(*args, timeout=15):
            calls.append(args)
            if args == ("app", "dev.veyra.app"):
                state["woke"] = True
            return ""

        driver._app_status = fake_status
        driver._snapshot = fake_snapshot
        driver._run = fake_run

        with mock.patch.object(ios_x86sim, "sleep", lambda _s: None):
            reply = driver._move_app("dev.veyra.app", foreground=True, wait_ready=False, timeout=15)
        self.assertTrue(reply["verified"])
        self.assertEqual(calls, [("app", "dev.veyra.app")])

        # Verify numeric Darwin namespace/code are exposed while free-text reason stays redacted.
        driver2 = ios_x86sim.X86Sim.__new__(ios_x86sim.X86Sim)
        driver2.device = "phone1"
        driver2.app_ids = frozenset(("me.parlor.ios.debug",))
        driver2.long_install = False
        driver2._run = lambda *args, timeout=15: json.dumps({
            "schema": 1,
            "phone": "phone1",
            "apps": [{
                "bundle_id": "me.parlor.ios.debug",
                "installed": True,
                "running": False,
                "processes": [],
                "last_exit": {
                    "how": "SIGABRT",
                    "reason": "namespace 10 code 0x1: SECRET_TCC_DETAIL_MUST_NOT_LEAK",
                },
            }],
        })
        st = driver2.execute("app.status", {"id": "me.parlor.ios.debug"})
        self.assertEqual(
            st["last_exit"],
            {"how": "SIGABRT", "category": "abort-with-payload", "namespace": 10, "code": "0x1"},
        )
        self.assertNotIn("SECRET_TCC_DETAIL", json.dumps(st))


if __name__ == "__main__":
    unittest.main()
