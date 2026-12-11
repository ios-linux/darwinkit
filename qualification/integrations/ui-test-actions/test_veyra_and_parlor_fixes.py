"""Regression tests for Veyra UITA startup/install budgets and Parlor multi-seat boot helpers."""

from contextlib import ExitStack
import importlib.util
import json
import os
from pathlib import Path
import sys
import tempfile
import types
import unittest
from unittest import mock


def load_module_with_stubs(mod_name, path, stubs):
    saved = {}
    for name, mod in stubs.items():
        saved[name] = sys.modules.get(name)
        sys.modules[name] = mod
    try:
        spec = importlib.util.spec_from_file_location(mod_name, path)
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        return module
    finally:
        for name, prev in saved.items():
            if prev is None:
                sys.modules.pop(name, None)
            else:
                sys.modules[name] = prev


class TestVeyraUitaFixes(unittest.TestCase):
    def _load_veyra(self):
        qual = types.ModuleType("qualification_uita")
        qual.Blocked = type("Blocked", (Exception,), {})
        qual.data_container = lambda *a, **kw: Path("/nonexistent")
        qual.dump = lambda *a, **kw: None
        qual.gate_summary = lambda *a, **kw: {}
        qual.reply_result = lambda reply, _cmd: reply

        obs = types.ModuleType("veyra_observations")
        obs.SnapshotUnavailable = type("SnapshotUnavailable", (Exception,), {})
        obs.file_stamp = lambda *a, **kw: None
        obs.room_path = lambda *a, **kw: Path("/nonexistent")
        obs.room_snapshot = lambda *a, **kw: None

        ui_sdk = types.ModuleType("ui_sdk")
        ui_sdk.LiveUI = object
        pil = types.ModuleType("PIL")
        pil.Image = types.SimpleNamespace(open=lambda *_a, **_kw: None)

        veyra_path = Path(__file__).parent / "production/suites/veyra-uita-suite.py"
        return load_module_with_stubs(
            "veyra_uita_suite_test",
            veyra_path,
            {"qualification_uita": qual, "veyra_observations": obs, "ui_sdk": ui_sdk, "PIL": pil},
        )

    def test_install_timeout_and_home_poll_cadence(self):
        mod = self._load_veyra()

        recorded_timeouts = {}

        class FakeUI:
            def capabilities(self):
                return {"commands": ["app.install", "app.status", "app.launch", "tree.snapshot"]}

            def device_info(self):
                return {"result": {"driver": {"name": "ios_x86sim"}}}

            def action(self, name, params, timeout=80):
                recorded_timeouts[name] = timeout
                if name == "app.status":
                    installed = "app.install" in recorded_timeouts
                    running = "app.launch" in recorded_timeouts
                    return {"installed": installed, "running": running, "process_ids": [123] if running else []}
                return {"ok": True}

            def inspect(self, **_kw):
                return {
                    "result": {
                        "snapshot_id": "s1",
                        "truncated": False,
                        "nodes": [
                            {"owner_app": mod.APP, "visible": True, "label": "Home", "role": "button", "id": "b1"},
                            {"owner_app": mod.APP, "visible": True, "accessibility_id": "home-search", "role": "button", "id": "b2"},
                        ],
                    }
                }

        seen_calls = []
        orig_until = mod.until

        def spy_until(probe, seconds=45, description="condition", interval=0.35):
            seen_calls.append((seconds, interval, description))
            return orig_until(probe, seconds=seconds, description=description, interval=interval)

        with tempfile.TemporaryDirectory() as tmp:
            args = types.SimpleNamespace(output=Path(tmp), media_recipe=None, device="dev-1",
                                         build_source="ubuntu-option-a", app=Path(tmp), receipt=Path(tmp))
            journey = mod.Journey(args, FakeUI())
            journey.screen = lambda _name: None
            with mock.patch.object(mod, "app_receipt", lambda _a: {}), \
                 mock.patch.object(mod, "until", spy_until):
                journey.install()

        self.assertEqual(recorded_timeouts["app.install"], 230)
        self.assertTrue(any(sec >= 150 and iv >= 1.5 for sec, iv, _ in seen_calls))
        self.assertTrue(any(sec >= 90 and iv >= 1.0 for sec, iv, _ in seen_calls))

    def test_settings_offline_and_recovery_avoid_non_leaf_and_native_button_ids(self):
        # Verify veyra-uita-suite.py never queries SIMAX-omitted container/NativeButton IDs.
        suite_path = Path(__file__).parent / "production/suites/veyra-uita-suite.py"
        src = suite_path.read_text()
        for bad_id in ("settings-list", "podcast-offline-notice", "recovery-restore"):
            self.assertNotIn(f'identifier="{bad_id}"', src)

        mod = self._load_veyra()
        journey = object.__new__(mod.Journey)
        journey.args = types.SimpleNamespace(app=Path("/tmp/Veyra.app"), build_source="ubuntu-option-a")
        journey.observed = []
        swipes = []

        # Simulate SIMAX leaf walk: Settings heading is leaf, no settings-list container id;
        # ToggleSetting settings-offline appears after 1 swipe.
        def fake_tree():
            nodes = [
                {"id": "h-settings", "owner_app": mod.APP, "visible": True, "role": "heading", "label": "Settings"},
            ]
            if len(swipes) >= 1:
                nodes.append({
                    "id": "sw-offline", "owner_app": mod.APP, "visible": True,
                    "role": "switch", "accessibility_id": "settings-offline", "label": "Offline only",
                })
            return {"foreground_app": mod.APP, "truncated": False, "nodes": nodes}

        def fake_command(cmd, params=None, *, timeout=80):
            if cmd == "device.info":
                return {"viewport": {"width": 390, "height": 844}}
            if cmd == "pointer.swipe":
                swipes.append(params)
                return {"ok": True}
            return {"ok": True}

        journey.home = lambda: None
        journey.tap = lambda **_kw: None
        journey.tree = fake_tree
        journey.command = fake_command

        with mock.patch.object(mod.time, "sleep", lambda _s: None):
            journey.settings_target("settings-offline")

        self.assertEqual(len(swipes), 1)

        # Verify recovery() polls Restore last valid backup by native button label/role with >=180s, >=1.5s cadence.
        self.assertIn('self._wait_launch_target(label="Restore last valid backup", role="button", seconds=180, interval=1.5)', src)
        self.assertIn('self.seen(label="Online sources are unavailable. Your saved library and downloaded audio remain here.")', src)

    def test_guest_pcm_app_attribution_filters_foreign_pid_streams(self):
        import array
        import math
        import socket
        import struct
        import threading

        obs_path = Path(__file__).parent / "production/suites/veyra_observations.py"
        obs = load_module_with_stubs("veyra_obs_test", obs_path, {})

        def make_440hz(rate, seconds=0.15):
            n = int(rate * seconds)
            samples = array.array("f", (0.25 * math.sin(2.0 * math.pi * 440.0 * i / rate) for i in range(n)))
            if sys.byteorder != "little":
                samples.byteswap()
            return samples.tobytes()

        def tap_msg(op, sid, payload):
            return struct.pack("<BII", op, sid, len(payload)) + payload

        pcm_bytes = make_440hz(48000, 0.15)
        with tempfile.TemporaryDirectory() as tmp:
            tap_path = Path(tmp) / "simaudio-tap.sock"
            streams_path = Path(tmp) / "simaudio-streams.json"
            streams_path.write_text(json.dumps({
                "schema": 1,
                "streams": {
                    "1": {"host_pid": 9999, "rate": 48000, "channels": 1},
                    "2": {"host_pid": 4242, "rate": 48000, "channels": 1},
                },
            }))

            def serve_held(server_sock, include_target, release):
                conn, _ = server_sock.accept()
                with conn:
                    conn.sendall(tap_msg(1, 1, struct.pack("<II", 48000, 1)))
                    conn.sendall(tap_msg(2, 1, pcm_bytes))
                    conn.sendall(tap_msg(3, 1, b""))
                    if include_target:
                        conn.sendall(tap_msg(1, 2, struct.pack("<II", 48000, 1)))
                        conn.sendall(tap_msg(2, 2, pcm_bytes))
                        conn.sendall(tap_msg(3, 2, b""))
                    release.wait(2.0)

            for include_target, expected_status in ((False, "no-app-output-frames"), (True, "app-pcm")):
                release = threading.Event()
                with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as srv:
                    srv.bind(str(tap_path))
                    srv.listen(1)
                    t = threading.Thread(target=serve_held, args=(srv, include_target, release), daemon=True)
                    t.start()
                    try:
                        res = obs.guest_pcm(tap_path, streams_path=streams_path, target_host_pid=4242)
                    finally:
                        release.set()
                        t.join(timeout=2)
                        tap_path.unlink(missing_ok=True)
                self.assertEqual(res["pcm_scope"], "app")
                self.assertEqual(res["status"], expected_status)
                self.assertGreater(res["device_output_frames"], 0)
                if include_target:
                    self.assertGreater(res["output_frames"], 0)
                    self.assertIsNotNone(res["tone_440_hz"])
                else:
                    self.assertEqual(res["output_frames"], 0)
                    self.assertIsNone(res["tone_440_hz"])

            # Legacy fallback when simaudio-streams.json is absent: device-scoped PCM still works.
            release = threading.Event()
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as srv:
                srv.bind(str(tap_path))
                srv.listen(1)
                t = threading.Thread(target=serve_held, args=(srv, False, release), daemon=True)
                t.start()
                try:
                    res = obs.guest_pcm(tap_path, streams_path=Path(tmp) / "missing.json", target_host_pid=4242)
                finally:
                    release.set()
                    t.join(timeout=2)
                    tap_path.unlink(missing_ok=True)
            self.assertEqual(res["pcm_scope"], "device")
            self.assertEqual(res["status"], "device-pcm")
            self.assertGreater(res["output_frames"], 0)


class TestParlorRunnerFixes(unittest.TestCase):
    def _load_runner(self):
        transport = types.ModuleType("parlor_transport")
        transport.MC_ADDRESSES = {"host": "10.204.1.1", "peer": "10.204.1.2"}
        transport.MC_INTERFACE = "ui-mc"
        transport.WG_INTERFACE = "wg0"
        transport.wireguard_snapshot = lambda: {}
        runner_path = Path(__file__).parents[2] / "scripts/qualification/parlor-multiplayer/parlor-multiplayer-runner.py"
        return load_module_with_stubs("parlor_runner_test", runner_path, {"parlor_transport": transport})

    def test_host_limits_extracts_nested_usage_and_home_frame(self):
        mod = self._load_runner()
        payload = json.dumps({
            "schema": 1,
            "can_boot": False,
            "usage": {
                "mem_available_mb": 4120,
                "load1": 3.45,
                "devices": 2,
                "nproc": 4,
                "slice": {"memory_current": 9876543210, "memory_max": 13958643712},
            },
            "limits": {"max_devices": 2, "device_swap": True},
        }).encode()
        with mock.patch.object(mod, "run", lambda *a, **kw: payload):
            limits = mod.host_limits({})
        self.assertEqual(limits["can_boot"], False)
        self.assertEqual(limits["mem_available_mb"], 4120)
        self.assertEqual(limits["load1"], 3.45)
        self.assertEqual(limits["devices"], 2)
        self.assertEqual(limits["slice_memory_current"], 9876543210)
        self.assertEqual(limits["limit_device_swap"], True)

        frame = mod.parse_wait_home_stdout(b'waiting...\n{"bright":0.01,"dark":0.986,"sat":0.0,"seq":2934}\n')
        self.assertEqual(frame, {"seq": 2934, "dark": 0.986, "bright": 0.01, "sat": 0.0})

    def test_multi_seat_runner_uses_saved_template_restore(self):
        mod = self._load_runner()
        invoked = []
        saved_names = []

        def fake_run(args, *, timeout=60, env=None):
            invoked.append(list(args))
            if args[:3] == ["x86sim", "saved", "list"]:
                name = saved_names[-1]
                # Simulate x86sim devlife::slug 24-char truncation id while preserving exact name.
                return json.dumps({"saved": [{"id": name[:24].strip("-"), "name": name, "home_reached": True}]}).encode()
            return b""

        def fake_subproc_run(args, **_kw):
            invoked.append(list(args))
            if args[:3] == ["x86sim", "saved", "save"]:
                saved_names.append(args[4])
            return types.SimpleNamespace(returncode=0, stdout="saved", stderr="")

        with tempfile.TemporaryDirectory() as tmp, \
             mock.patch.object(mod, "run", fake_run), \
             mock.patch.object(mod.subprocess, "run", fake_subproc_run), \
             mock.patch.dict(os.environ, {
                 "GITHUB_RUN_ID": "47618976099", "GITHUB_RUN_ATTEMPT": "1",
                 "IOS_BUILD": "24B8117", "GITHUB_WORKSPACE": tmp,
             }):
            report = {}
            with ExitStack() as stack:
                devices = mod.boot_owned_seats(
                    stack, Path(tmp), {"host": 1, "p2": 2},
                    ("127.0.0.1", 15354), "tok", "127.0.0.1", {}, report,
                )

        self.assertEqual(set(devices.keys()), {"host", "p2"})
        self.assertEqual(len(saved_names), 1)
        self.assertLessEqual(len(saved_names[0]), 24)
        self.assertTrue(any(cmd[:3] == ["x86sim", "saved", "save"] for cmd in invoked))
        self.assertTrue(any(cmd[:3] == ["x86sim", "saved", "restore"] for cmd in invoked))
        self.assertTrue(any(cmd[:3] == ["x86sim", "saved", "delete"] for cmd in invoked))


class TestPassVaultSecurityFinish(unittest.TestCase):
    def _load_passvault(self):
        agent_mod = types.ModuleType("agent")
        agent_mod.ClientError = type("ClientError", (Exception,), {})
        ui_sdk = types.ModuleType("ui_sdk")
        ui_sdk.LiveUI = object
        qual = types.ModuleType("qualification_uita")
        qual.Blocked = type("Blocked", (Exception,), {})
        qual.data_container = lambda *_a, **_kw: None
        qual.dump = lambda *_a, **_kw: None
        qual.gate_summary = lambda *_a, **_kw: {}
        suite_path = Path(__file__).parent / "production/suites/passvault-uita-suite.py"
        return load_module_with_stubs(
            "passvault_suite_test",
            suite_path,
            {"agent": agent_mod, "ui_sdk": ui_sdk, "qualification_uita": qual},
        )

    def test_security_finish_waits_for_argon2_before_scrolling_and_sanitizes_diagnostics(self):
        mod = self._load_passvault()
        clock = [0.0]

        def fake_monotonic():
            clock[0] += 1.0
            return clock[0]

        suite = object.__new__(mod.Suite)
        suite.step = None
        suite.step_diagnostics = {}
        suite.results = {}
        suite.keyboard_transitions = {"master": {}, "confirmation": {}}
        suite.master = "SecretMaster!9"
        suite.wrong = "WrongMaster!9"
        suite.canaries = [suite.master, suite.wrong]

        scrolls = []
        taps = []
        state = {"phase": "confirm", "argon_polls": 0, "scrolls_on_security": 0}

        def fake_tree(*, app_only=True, require_foreground=False):
            if state["phase"] == "confirm":
                return [
                    {"id": "c1", "accessibility_id": "onboard.next", "label": "Create encrypted vault",
                     "enabled": True, "visible": True, "bounds": {"x": 20, "y": 500, "width": 300, "height": 48}},
                ]
            if state["phase"] == "loading":
                state["argon_polls"] += 1
                if state["argon_polls"] >= 8:  # > 35s elapsed while Argon2id runs
                    state["phase"] = "security"
                return [{"id": "s0", "accessibility_id": "auth.loading", "label": "Creating vault",
                         "enabled": True, "visible": True, "bounds": {"x": 20, "y": 200, "width": 200, "height": 40}}]
            if state["phase"] == "security":
                return [
                    {"id": "h1", "accessibility_id": "screen.auth.security-explanation",
                     "label": "How PassVault protects you", "enabled": True, "visible": True,
                     "bounds": {"x": 20, "y": 80, "width": 300, "height": 40}},
                    {"id": "f1", "accessibility_id": "onboard.finish", "label": "Continue",
                     "enabled": True, "visible": state["scrolls_on_security"] >= 2,
                     "bounds": {"x": 20, "y": 780, "width": 300, "height": 48}},
                ]
            return [
                {"id": "v-empty-text", "label": "Your vault is empty",
                 "enabled": True, "visible": True, "bounds": {"x": 20, "y": 240, "width": 300, "height": 32}},
                {"id": "v-cta", "accessibility_id": "vault.create", "label": "Add credential",
                 "enabled": True, "visible": True, "bounds": {"x": 20, "y": 300, "width": 200, "height": 44}},
                {"id": "v-fab", "accessibility_id": "vault.create", "label": "Add credential",
                 "enabled": True, "visible": True, "bounds": {"x": 310, "y": 780, "width": 56, "height": 56}},
            ]

        def fake_scroll():
            scrolls.append(state["phase"])
            if state["phase"] == "security":
                state["scrolls_on_security"] += 1

        def fake_tap(node):
            taps.append(node["accessibility_id"])
            if node["accessibility_id"] == "onboard.next" and node["label"] == "Create encrypted vault":
                state["phase"] = "loading"
            elif node["accessibility_id"] == "onboard.finish":
                state["phase"] = "vault"

        suite.tree = fake_tree
        suite.scroll = fake_scroll
        suite.tap = fake_tap
        suite.dismiss_if_present = lambda: None
        suite.secure = lambda *_a, **_kw: None
        suite.enter_secret = lambda *_a, **_kw: None

        orig_button = mod.Suite.button

        def fake_button(tag, *labels, **kw):
            if tag == "onboard.next" and labels == ("Get started",):
                return
            if tag == "onboard.next" and labels == ("Continue",):
                return
            return orig_button(suite, tag, *labels, **kw)

        orig_find = mod.Suite.find

        def fake_find(predicate, **kw):
            if suite.step in ("master-continue", "confirmation-mismatch-indicator", "confirmation-create-disabled"):
                return {"id": "stub", "bounds": {"x": 0, "y": 0, "width": 10, "height": 10}}
            return orig_find(suite, predicate, **kw)

        suite.button = fake_button
        suite.find = fake_find

        with mock.patch.object(mod, "sleep", lambda _s: None), \
             mock.patch.object(mod, "monotonic", fake_monotonic):
            suite.onboarding()

        # Zero scrolls during Argon2id loading; exactly 2 scrolls after SecurityExplanationScreen mounted.
        self.assertEqual(scrolls, ["security", "security"])
        self.assertEqual(taps, ["onboard.next", "onboard.finish"])
        self.assertTrue(suite.keyboard_transitions["confirmation"]["vault_reached"])
        # Diagnostics schema must contain only bools/ints (zero canary or UI text).
        for val in suite.step_diagnostics.values():
            self.assertIsInstance(val, (bool, int))
        self.assertNotIn(suite.master, json.dumps(suite.step_diagnostics))

    def test_empty_vault_uniqueness_and_find_failure_diagnostics(self):
        mod = self._load_passvault()
        suite = object.__new__(mod.Suite)
        suite.step = "vault-empty"
        suite.step_diagnostics = {}
        suite.last_tree_meta = {}
        suite.canaries = []

        # Compact iPhone empty vault: no vault.empty leaf, two visible "Add credential" buttons,
        # and one unique "Your vault is empty" leaf text.
        empty_vault_nodes = [
            {"id": "t1", "owner_app": mod.BUNDLE, "label": "Your vault is empty",
             "visible": True, "bounds": {"x": 20, "y": 220, "width": 320, "height": 30}},
            {"id": "b1", "owner_app": mod.BUNDLE, "accessibility_id": "vault.create",
             "label": "Add credential", "visible": True, "bounds": {"x": 20, "y": 300, "width": 220, "height": 48}},
            {"id": "b2", "owner_app": mod.BUNDLE, "accessibility_id": "vault.create",
             "label": "Add credential", "visible": True, "bounds": {"x": 310, "y": 780, "width": 56, "height": 56}},
        ]
        suite.tree = lambda *, app_only=True, require_foreground=False: empty_vault_nodes
        suite.assert_empty_vault()

        # Sanitized find() failure diagnostics on fg_timeout / SpringBoard foreground.
        clock = [0.0]

        def fake_monotonic():
            clock[0] += 10.0
            return clock[0]

        suite.call = lambda cmd, params=None: {
            "truncated": False,
            "foreground_app": "com.apple.springboard",
            "nodes": [{"id": "sb1", "owner_app": "com.apple.springboard", "label": "Clock", "visible": True}],
            "performance": {
                "x86sim_foreground_incomplete": True,
                "x86sim_incomplete_reason": "fg_timeout",
                "x86sim_busy_count": 2,
            },
        }
        suite.tree = lambda *, app_only=True, require_foreground=False: mod.Suite.tree(
            suite, app_only=app_only, require_foreground=require_foreground
        )
        with mock.patch.object(mod, "sleep", lambda _s: None), \
             mock.patch.object(mod, "monotonic", fake_monotonic):
            with self.assertRaises(mod.CheckFailed):
                suite.find(mod.named("onboard.next", "Get started"), timeout=5, interval=1.0)
        self.assertEqual(suite.step_diagnostics["foreground_app_is_target"], False)
        self.assertEqual(suite.step_diagnostics["x86sim_foreground_incomplete"], True)
        self.assertEqual(suite.step_diagnostics["x86sim_incomplete_reason"], "fg_timeout")
        self.assertEqual(suite.step_diagnostics["x86sim_busy_count"], 2)
        self.assertEqual(suite.step_diagnostics["match_count"], 0)

    def test_plain_waits_for_focus_and_enter_secret_scrolls_below_fold(self):
        mod = self._load_passvault()
        suite = object.__new__(mod.Suite)
        suite.step = None
        suite.step_diagnostics = {}
        suite.last_tree_meta = {}
        suite.canaries = []

        # plain() must wait for focused=True after tapping before invoking text.replace.
        events = []
        state = {"focused": False, "value": ""}

        def plain_tree(*, app_only=True, require_foreground=False):
            return [{
                "id": "f1", "owner_app": mod.BUNDLE, "accessibility_id": "credential.title",
                "label": "Title", "role": "textfield", "visible": True, "enabled": True,
                "focused": state["focused"], "value": state["value"],
                "bounds": {"x": 20, "y": 140, "width": 320, "height": 48},
            }]

        def fake_tap(node):
            events.append(("tap", node["id"]))
            state["focused"] = True

        def fake_call(cmd, params=None):
            events.append((cmd, state["focused"]))
            self.assertTrue(state["focused"])
            state["value"] = params["text"]
            return {"ok": True}

        suite.tree = plain_tree
        suite.tap = fake_tap
        suite.call = fake_call
        suite.dismiss_if_present = lambda: events.append(("dismiss", True))
        with mock.patch.object(mod, "sleep", lambda _s: None):
            suite.plain("credential.title", "Title", "Example")
        self.assertEqual(events, [("tap", "f1"), ("text.replace", True), ("dismiss", True)])

        # enter_secret() must scroll to reveal a below-the-fold credential.password field.
        clock = [0.0]

        def step_clock():
            clock[0] += 4.0
            return clock[0]

        scrolls = []
        secret_state = {"visible": False, "focused": False}
        tapped_keys = []

        def secret_tree(*, app_only=True, require_foreground=False):
            if not app_only:
                nodes = []
                if secret_state["focused"]:
                    nodes.append({"id": "k-a", "owner_app": "com.apple.InputUI", "role": "key",
                                  "label": "a", "visible": True, "enabled": True,
                                  "bounds": {"x": 10, "y": 700, "width": 30, "height": 40}})
                return nodes
            return [{
                "id": "p1", "owner_app": mod.BUNDLE, "accessibility_id": "credential.password",
                "role": "textfield", "visible": secret_state["visible"], "enabled": True,
                "focused": secret_state["focused"], "password": secret_state["focused"],
                "bounds": {"x": 20, "y": 420, "width": 320, "height": 48},
            }]

        def secret_scroll():
            scrolls.append(1)
            secret_state["visible"] = True

        def secret_tap(node):
            if node["id"] == "p1":
                secret_state["focused"] = True
            else:
                tapped_keys.append(node["label"])

        suite.tree = secret_tree
        suite.scroll = secret_scroll
        suite.tap = secret_tap
        suite.keyboard_present = lambda nodes: any(n.get("role") == "key" for n in nodes)
        with mock.patch.object(mod, "sleep", lambda _s: None), \
             mock.patch.object(mod, "monotonic", step_clock):
            suite.enter_secret("a", "credential.password")
        self.assertEqual(len(scrolls), 1)
        self.assertEqual(tapped_keys, ["a"])

    def test_settings_target_scrolls_row_clear_of_floating_tab_bar_and_top_bar(self):
        mod = TestVeyraUitaFixes._load_veyra(self)
        journey = mod.Journey.__new__(mod.Journey)
        swipes = []
        # Viewport height 874 -> safe band [192.28, 629.28].
        # Start with settings-offline occluded under floating UITabBar (y=800, h=64 -> cy=832),
        # then move under NativeTopBar (y=40, h=64 -> cy=72), then land cleanly in middle (y=400 -> cy=432).
        ys = [800, 40, 400]

        def fake_tree():
            idx = min(len(swipes), len(ys) - 1)
            return {
                "foreground_app": mod.APP,
                "truncated": False,
                "nodes": [
                    {"id": "h-settings", "owner_app": mod.APP, "visible": True, "role": "heading", "label": "Settings"},
                    {
                        "id": "sw-offline", "owner_app": mod.APP, "visible": True,
                        "role": "switch", "accessibility_id": "settings-offline", "label": "Offline only",
                        "bounds": {"x": 16, "y": ys[idx], "width": 370, "height": 64},
                    },
                ],
            }

        def fake_command(cmd, params=None, *, timeout=80):
            if cmd == "device.info":
                return {"viewport": {"width": 402, "height": 874}}
            if cmd == "pointer.swipe":
                swipes.append(params)
                return {"ok": True}
            return {"ok": True}

        journey.home = lambda: None
        journey.tap = lambda **_kw: None
        journey.tree = fake_tree
        journey.command = fake_command

        with mock.patch.object(mod.time, "sleep", lambda _s: None):
            journey.settings_target("settings-offline")

        self.assertEqual(len(swipes), 2)
        # Swipe 1 moves content upward (start y > end y) to lift row above floating UITabBar.
        self.assertGreater(swipes[0]["y"], swipes[0]["end_y"])
        # Swipe 2 moves content downward (start y < end y) to pull row below NativeTopBar.
        self.assertLess(swipes[1]["y"], swipes[1]["end_y"])

    def test_veyra_native_state_pragma_table_list_uses_column_1_and_allows_busy(self):
        import sqlite3
        script_path = Path(__file__).parent / "production/fixtures/veyra-native-state.sh"
        text = script_path.read_text()
        self.assertIn('tables = {row[1] for row in db.execute("PRAGMA table_list") if row[2] == "table"}', text)
        self.assertIn('"busy"', text)
        self.assertIn("def normalize_lifecycle", text)
        self.assertIn('"linux_state": primary.get("linux_state")', text)
        self.assertIn('"linux_wchan": primary.get("linux_wchan")', text)
        self.assertIn('"linux_task_states": primary.get("linux_task_states")', text)
        acceptance_text = (Path(__file__).parent / "production/run-acceptance.sh").read_text()
        self.assertIn(
            "schema, sample_seq, pid, lifecycle, linux_state, linux_wchan, linux_task_states, deadlock_probe, room, audio, journal, now_playing, playback_telemetry",
            acceptance_text,
        )
        with tempfile.TemporaryDirectory() as tmp:
            db_path = Path(tmp) / "test.db"
            conn = sqlite3.connect(db_path)
            try:
                conn.execute("CREATE TABLE settings (id INTEGER PRIMARY KEY, offlineOnly INTEGER)")
                conn.execute("INSERT INTO settings (id, offlineOnly) VALUES (0, 1)")
                conn.commit()
                tables = {row[1] for row in conn.execute("PRAGMA table_list") if row[2] == "table"}
                self.assertIn("settings", tables)
                self.assertNotIn("main", tables)
                self.assertEqual(conn.execute("SELECT offlineOnly FROM settings WHERE id = 0").fetchone(), (1,))
            finally:
                conn.close()

    def test_veyra_failure_evidence_collected_for_recovery_and_offline_policy(self):
        mod = TestVeyraUitaFixes._load_veyra(self)
        journey = mod.Journey.__new__(mod.Journey)
        with tempfile.TemporaryDirectory() as tmp:
            journey.args = types.SimpleNamespace(
                device="phone1", strict_all_gates=False, native_state=None,
            )
            journey.output = Path(tmp)
            journey.observed = []
            journey.results = {}
            journey.ready = True
            journey.playlist_ready = True
            journey.journal_ready = False
            journey.install = lambda: {"evidence": {}}
            journey.playlist = lambda: {"evidence": {}}
            journey.playlist_lifecycle = lambda: {"evidence": {}}
            journey.journal_lifecycle = lambda: {"evidence": {}}
            journey.private_feed_rejection = lambda: {"evidence": {}}

            def fail_offline():
                raise AssertionError("Timed out waiting for committed offline setting")

            def fail_recovery():
                raise AssertionError("Timed out waiting for Restore last valid backup")

            journey.offline_policy = fail_offline
            journey.recovery = fail_recovery
            for name in ("audio", "video", "background", "now_playing", "interruption", "outage", "download"):
                setattr(journey, name, lambda: (_ for _ in ()).throw(mod.MissingMediaRoute("no fixture")))
            journey.screen = lambda _name: None
            journey.tree = lambda: {
                "foreground_app": "com.apple.springboard",
                "truncated": False,
                "performance": {
                    "x86sim_foreground_incomplete": True,
                    "x86sim_incomplete_reason": "busy",
                    "x86sim_busy_count": 1,
                },
                "nodes": [
                    {
                        "id": "sw", "owner_app": mod.APP, "visible": True,
                        "accessibility_id": "settings-offline", "role": "switch",
                        "bounds": {"x": 16, "y": 810, "width": 370, "height": 64},
                    }
                ],
            }
            journey.status = lambda: {
                "id": mod.APP,
                "installed": True,
                "running": True,
                "process_ids": [5202],
                "host_pids": [9999],
                "process_count": 1,
                "lifecycle": "busy",
            }
            with mock.patch.object(mod.subprocess, "check_output", side_effect=AssertionError("must use UITA app.status")), \
                 mock.patch.object(mod, "gate_summary", lambda *_a, **_kw: {"status": "failed"}):
                rc = journey.run()
            self.assertEqual(rc, 1)
            for case_name in ("offline-policy-local-library", "room-recovery"):
                ev = journey.results[case_name]["evidence"]
                self.assertEqual(ev["app_state"]["lifecycle"], "busy")
                self.assertEqual(ev["ax"]["x86sim_busy_count"], 1)
                self.assertEqual(ev["ax"]["x86sim_incomplete_reason"], "busy")
                self.assertEqual(ev["ax"]["visible_veyra_nodes"], 1)
                self.assertEqual(ev["ax"]["settings_offline_y"], 810.0)

    def test_veyra_replace_text_waits_for_stable_bounds_and_skips_redundant_tap(self):
        # Regression for Investigation 22 (47632343778): UIAlertController slides upward when
        # cold InputUI opens, so pre-tapping via coordinate click hit Cancel.
        mod = TestVeyraUitaFixes._load_veyra(self)
        journey = mod.Journey.__new__(mod.Journey)
        polls = [
            ({"snapshot_id": "s1"}, {"id": "e10", "bounds": {"x": 40, "y": 420, "width": 260, "height": 34}}),
            ({"snapshot_id": "s2"}, {"id": "e10", "bounds": {"x": 40, "y": 260, "width": 260, "height": 34}}),
            ({"snapshot_id": "s3"}, {"id": "e10", "bounds": {"x": 40, "y": 260, "width": 260, "height": 34}}),
        ]
        commands = []
        journey.unique = lambda **sel: polls.pop(0)
        journey.tap = lambda **_kw: (_ for _ in ()).throw(AssertionError("replace_text must not pre-tap"))
        journey.command = lambda cmd, params=None, timeout=80: commands.append((cmd, params)) or {"ok": True}

        with mock.patch.object(mod.time, "sleep", lambda _s: None):
            journey.replace_text({"label": "Playlist name", "role": "textfield"}, "QA Playlist")

        self.assertEqual(len(commands), 1)
        cmd, params = commands[0]
        self.assertEqual(cmd, "text.replace")
        self.assertEqual(params["id"], "e10")
        self.assertEqual(params["snapshot_id"], "s3")
        self.assertEqual(params["text"], "QA Playlist")
        self.assertNotIn("selector", params)

    def test_veyra_move_omits_timeout_ms_on_app_background(self):
        # Regression for Investigation 27 Bug (a) (47637817400): UITA contract.py rejects timeout_ms on app.background.
        mod = TestVeyraUitaFixes._load_veyra(self)
        journey = mod.Journey.__new__(mod.Journey)
        sent = []

        def fake_command(cmd, params=None, *, timeout=80):
            sent.append((cmd, dict(params or {})))
            fg = cmd == "app.foreground"
            return {"verified": True, "process_ids": [123], "foreground": fg,
                    "ready": fg, "backgrounded": not fg}

        journey.command = fake_command
        journey.move(foreground=False, pids={123})
        journey.move(foreground=True, pids={123})
        self.assertEqual(sent[0], ("app.background", {"id": mod.APP}))
        self.assertEqual(sent[1], ("app.foreground", {"id": mod.APP, "wait_ready": True, "timeout_ms": 30000}))

    def test_veyra_wait_launch_target_recovers_503_dead_and_suspended_processes(self):
        # Regression for Investigation 27 Bugs (b) & (d) (47637817400).
        mod = TestVeyraUitaFixes._load_veyra(self)

        class Fake503(Exception):
            status = 503

        journey = mod.Journey.__new__(mod.Journey)
        commands = []
        polls = [0]
        clock = [0.0]

        def fake_monotonic():
            clock[0] += 6.0
            return clock[0]

        def fake_tree():
            polls[0] += 1
            if polls[0] == 1:
                raise Fake503("snapshot busy")
            if polls[0] == 2:
                return {"foreground_app": "com.apple.springboard", "truncated": False, "nodes": []}
            if polls[0] == 3:
                return {"foreground_app": "com.apple.springboard", "truncated": False, "nodes": []}
            return {
                "foreground_app": mod.APP, "truncated": False,
                "nodes": [{"owner_app": mod.APP, "visible": True, "role": "button", "label": "Restore last valid backup"}],
            }

        statuses = [
            {"running": False, "process_ids": []},
            {"running": True, "lifecycle": "suspended", "process_ids": [999]},
        ]

        def fake_status():
            return statuses.pop(0) if statuses else {"running": True, "lifecycle": "foreground", "process_ids": [999]}

        journey.tree = fake_tree
        journey.status = fake_status
        journey.command = lambda cmd, params=None, timeout=80: commands.append((cmd, dict(params or {}))) or {"ok": True}

        with mock.patch.object(mod.time, "sleep", lambda _s: None), \
             mock.patch.object(mod.time, "monotonic", fake_monotonic):
            journey._wait_launch_target(label="Restore last valid backup", role="button", seconds=150, interval=1.5)

        self.assertIn(("app.launch", {"id": mod.APP, "timeout_ms": 45000}), commands)
        self.assertIn(("app.foreground", {"id": mod.APP, "wait_ready": False, "timeout_ms": 30000}), commands)

    def test_veyra_settings_target_waits_for_zero_velocity_and_toggle_offline_retries_left_region(self):
        # Regression for Investigation 27 Bug (c) (47637817400).
        mod = TestVeyraUitaFixes._load_veyra(self)
        journey = mod.Journey.__new__(mod.Journey)
        # Moving bounds inside [top_margin=185.7, bottom_margin=607.7]: 360 -> 310 -> 290 -> 290.
        ys = [360, 310, 290, 290]
        swipes = []

        def fake_tree():
            y = ys.pop(0) if len(ys) > 1 else ys[0]
            return {
                "foreground_app": mod.APP, "truncated": False,
                "nodes": [
                    {"id": "h", "owner_app": mod.APP, "visible": True, "role": "heading", "label": "Settings"},
                    {"id": "sw", "owner_app": mod.APP, "visible": True, "role": "switch",
                     "accessibility_id": "settings-offline",
                     "bounds": {"x": 16, "y": y, "width": 358, "height": 62}},
                ],
            }

        journey.tree = fake_tree
        journey.home = lambda: (_ for _ in ()).throw(AssertionError("reuse_current must not return to Home"))
        journey.tap = lambda **_kw: None
        journey.command = lambda cmd, params=None, timeout=80: (
            {"viewport": {"width": 390, "height": 844}} if cmd == "device.info"
            else (swipes.append(params) or {"ok": True})
        )
        with mock.patch.object(mod.time, "sleep", lambda _s: None):
            node = journey.settings_target("settings-offline", reuse_current=True)
        self.assertEqual(node["bounds"]["y"], 290)
        self.assertEqual(swipes, [])

        # toggle_offline: attempt 0 tap swallowed, attempt 1 taps left region (x + 0.25*w) without returning to Home.
        journey2 = mod.Journey.__new__(mod.Journey)
        db_val = [1]
        pointer_clicks = []
        reuse_flags = []
        journey2.ui = types.SimpleNamespace(screenshot=lambda: b"")
        journey2.room_read = lambda _sql: [(db_val[0],)]
        journey2.settings_target = lambda _id, *, reuse_current=False: (
            reuse_flags.append(reuse_current) or {"id": "sw", "bounds": {"x": 20, "y": 290, "width": 340, "height": 62}}
        )
        journey2.tap = lambda **_kw: None

        def fake_cmd2(cmd, params=None, *, timeout=80):
            if cmd == "pointer.click":
                pointer_clicks.append(params)
                db_val[0] = 0
            return {"ok": True}

        journey2.command = fake_cmd2
        clock = [0.0]

        def fake_monotonic():
            clock[0] += 8.0
            return clock[0]

        with mock.patch.object(mod.time, "sleep", lambda _s: None), \
             mock.patch.object(mod.time, "monotonic", fake_monotonic):
            journey2.toggle_offline("SELECT offlineOnly FROM settings WHERE id = 0", 0, "restored online")

        self.assertEqual(reuse_flags, [True, True])
        self.assertEqual(len(pointer_clicks), 1)
        self.assertEqual(pointer_clicks[0]["x"], int(20 + 340 * 0.25))
        self.assertEqual(pointer_clicks[0]["y"], int(290 + 62 / 2.0))

    def test_veyra_wait_launch_target_recovers_when_app_status_returns_503(self):
        # Regression for Investigation 30 (47642878022 room-recovery): when app.status returns 503
        # and foreground is SpringBoard past 25s, _wait_launch_target still attempts app.launch, and
        # install_failure_evidence records sanitized status error details.
        mod = TestVeyraUitaFixes._load_veyra(self)
        journey = mod.Journey.__new__(mod.Journey)
        launched = []
        clock = [0.0]

        def fake_monotonic():
            clock[0] += 15.0
            return clock[0]

        def fake_nodes(**_sel):
            if launched:
                return (
                    {"foreground_app": mod.APP, "truncated": False},
                    [{"id": "btn", "label": "Restore last valid backup", "role": "button"}],
                )
            return ({"foreground_app": "com.apple.springboard", "truncated": False}, [])

        class Err503(Exception):
            status = 503
            code = "backend_failed"
            payload = {"error": {"details": {"operation": "app-state"}}}

        journey.nodes = fake_nodes
        journey.status = lambda: (_ for _ in ()).throw(Err503())
        journey.command = lambda cmd, params=None, timeout=80: launched.append((cmd, params)) or {"ok": True}

        with mock.patch.object(mod.time, "sleep", lambda _s: None), \
             mock.patch.object(mod.time, "monotonic", fake_monotonic):
            journey._wait_launch_target(label="Restore last valid backup", role="button", seconds=150, interval=1.5)

        self.assertEqual(len(launched), 1)
        self.assertEqual(launched[0][0], "app.launch")
        self.assertEqual(launched[0][1]["timeout_ms"], 45000)

        ev = journey.install_failure_evidence(AssertionError("boom"))
        self.assertEqual(ev["app_state"]["status"], "unavailable")
        self.assertEqual(ev["app_state"]["http_status"], 503)
        self.assertEqual(ev["app_state"]["error_code"], "backend_failed")
        self.assertEqual(ev["app_state"]["backend_operation"], "app-state")

    def test_veyra_wait_launch_target_skips_relaunch_while_busy_but_wakes_suspended(self):
        # Regression for Investigation 35 (47646333417) + Investigation 40 (47650898967):
        # (a) When app.status reports lifecycle="busy", _wait_launch_target must NOT fire
        # duplicate app.launch/app.foreground even when x86sim_busy_count == 1.
        # (b) When x86sim_busy_count == 1 is caused by a stale .fg marker on a suspended
        # process (lifecycle="suspended"), _wait_launch_target MUST wake it via app.foreground.
        mod = TestVeyraUitaFixes._load_veyra(self)

        # Part A: lifecycle="busy" skips app.launch/app.foreground.
        journey = mod.Journey.__new__(mod.Journey)
        polls = [0]
        commands = []

        def fake_nodes_busy(**_sel):
            polls[0] += 1
            if polls[0] < 3:
                return (
                    {
                        "foreground_app": "com.apple.springboard",
                        "truncated": False,
                        "performance": {"x86sim_foreground_incomplete": True, "x86sim_busy_count": 1},
                    },
                    [],
                )
            return (
                {"foreground_app": mod.APP, "truncated": False},
                [{"id": "btn", "label": "Restore last valid backup", "role": "button"}],
            )

        journey.nodes = fake_nodes_busy
        journey.status = lambda: {"running": True, "lifecycle": "busy"}
        journey.command = lambda cmd, params=None, timeout=80: commands.append(cmd) or {"ok": True}
        clock = [0.0]

        def fake_monotonic():
            clock[0] += 25.0
            return clock[0]

        with mock.patch.object(mod.time, "sleep", lambda _s: None), \
             mock.patch.object(mod.time, "monotonic", fake_monotonic):
            journey._wait_launch_target(label="Restore last valid backup", role="button", seconds=180, interval=1.5)
        self.assertEqual(commands, [])

        # Part B: lifecycle="suspended" with x86sim_busy_count == 1 wakes via app.foreground.
        journey2 = mod.Journey.__new__(mod.Journey)
        polls2 = [0]
        commands2 = []

        def fake_nodes_susp(**_sel):
            polls2[0] += 1
            if not commands2:
                return (
                    {
                        "foreground_app": "com.apple.springboard",
                        "truncated": False,
                        "performance": {"x86sim_foreground_incomplete": True, "x86sim_busy_count": 1},
                    },
                    [],
                )
            return (
                {"foreground_app": mod.APP, "truncated": False},
                [{"id": "btn", "label": "Restore last valid backup", "role": "button"}],
            )

        journey2.nodes = fake_nodes_susp
        journey2.status = lambda: {"running": True, "lifecycle": "suspended"}
        journey2.command = lambda cmd, params=None, timeout=80: commands2.append(cmd) or {"ok": True}
        clock2 = [0.0]

        def fake_monotonic2():
            clock2[0] += 25.0
            return clock2[0]

        with mock.patch.object(mod.time, "sleep", lambda _s: None), \
             mock.patch.object(mod.time, "monotonic", fake_monotonic2):
            journey2._wait_launch_target(label="Restore last valid backup", role="button", seconds=180, interval=1.5)
        self.assertEqual(commands2, ["app.foreground"])

    def test_veyra_wait_launch_target_terminates_before_relaunch_when_foreground_fails(self):
        # Regression for Investigation 50 (47658553483): calling app.launch on an already-running
        # stuck PID without app.terminate is a no-op because ios_x86sim omits --terminate-running-process.
        mod = TestVeyraUitaFixes._load_veyra(self)

        class Err503(Exception):
            status = 503

        journey = mod.Journey.__new__(mod.Journey)
        events = []
        relaunched = [False]

        def fake_nodes(**_sel):
            if relaunched[0]:
                return (
                    {"foreground_app": mod.APP, "truncated": False},
                    [{"id": "btn", "label": "Restore last valid backup", "role": "button"}],
                )
            return (
                {
                    "foreground_app": "com.apple.springboard",
                    "truncated": False,
                    "performance": {"x86sim_foreground_incomplete": True, "x86sim_busy_count": 1},
                },
                [],
            )

        def fake_command(cmd, params=None, timeout=80):
            events.append(cmd)
            if cmd == "app.foreground":
                raise Err503()
            if cmd == "app.launch":
                relaunched[0] = True
            return {"ok": True}

        journey.nodes = fake_nodes
        journey.status = lambda: {"running": True, "lifecycle": "suspended"}
        journey.stop = lambda: events.append("stop") or {10168}
        journey.command = fake_command
        clock = [0.0]

        def fake_monotonic():
            clock[0] += 15.0
            return clock[0]

        with mock.patch.object(mod.time, "sleep", lambda _s: None), \
             mock.patch.object(mod.time, "monotonic", fake_monotonic):
            journey._wait_launch_target(label="Restore last valid backup", role="button", seconds=180, interval=1.5)

        self.assertEqual(events, ["app.foreground", "app.foreground", "stop", "app.launch"])
        self.assertEqual(journey._last_launch_probe, {"relaunches": 1, "fg_attempts": 2})

    def test_passvault_detail_breaks_out_when_detail_screen_arrives_during_row_retry(self):
        # Regression for Investigation 58 (47668315994): if attempt 0's tap opens CredentialDetailScreen
        # past timeout, attempt 1's row(allow_detail=True) must return None immediately instead of
        # polling for 35 s while _row_node returns None on the detail screen.
        suite_path = Path(__file__).parent / "production/suites/passvault-uita-suite.py"
        agent_stub = types.SimpleNamespace(ClientError=RuntimeError)
        ui_sdk_stub = types.SimpleNamespace(LiveUI=object)
        qual_stub = types.SimpleNamespace(
            Blocked=type("Blocked", (Exception,), {}),
            data_container=lambda *a, **kw: None,
            dump=lambda *a, **kw: None,
            gate_summary=lambda *a, **kw: {},
        )
        mod = load_module_with_stubs(
            "passvault_uita_suite_detail_test",
            suite_path,
            {"agent": agent_stub, "ui_sdk": ui_sdk_stub, "qualification_uita": qual_stub},
        )

        suite = mod.Suite.__new__(mod.Suite)
        state = {"taps": 0, "find_edit_calls": 0, "on_detail": False}
        vault_nodes = [
            {"accessibility_id": "nav.lock", "label": "Lock vault", "visible": True},
            {"accessibility_id": "vault.row.1", "role": "button", "label": mod.TITLE, "visible": True},
        ]
        detail_nodes = [
            {"accessibility_id": "credential.edit", "label": "Edit credential", "visible": True},
            {"label": mod.TITLE, "visible": True},
            {"label": "qa-user", "visible": True},
            {"label": "Password is hidden", "visible": False},
        ]
        tree_calls = [0]

        def fake_tree():
            tree_calls[0] += 1
            # Simulate CredentialDetailScreen arriving right inside attempt 1's row() poll.
            if state["taps"] >= 1 and tree_calls[0] >= 3:
                state["on_detail"] = True
            return detail_nodes if state["on_detail"] else vault_nodes

        def fake_tap(_node):
            state["taps"] += 1

        def fake_find(pred, *, visible=True, first=False, timeout=15):
            if any(pred(n) for n in detail_nodes) and state["find_edit_calls"] == 0 and not state["on_detail"]:
                state["find_edit_calls"] += 1
                raise mod.CheckFailed("slow navigation on attempt 0")
            nodes = detail_nodes if state["on_detail"] else vault_nodes
            for n in nodes:
                if (not visible or n.get("visible", True)) and pred(n):
                    return n
            raise mod.CheckFailed("not found")

        suite.tree = fake_tree
        suite.tap = fake_tap
        suite.find = fake_find
        suite.scroll = lambda: None
        suite.last_tree_meta = {}
        suite.step_diagnostics = {}

        with mock.patch.object(mod, "sleep", lambda _s: None):
            suite.detail("qa-user")

        self.assertEqual(state["taps"], 1)
        self.assertTrue(state["on_detail"])

    def test_veyra_deadlock_probe_strips_private_symbols_and_paths(self):
        import importlib.util
        probe_path = Path(__file__).parent / "production/suites/veyra_deadlock_probe.py"
        spec = importlib.util.spec_from_file_location("veyra_deadlock_probe", probe_path)
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)

        fake_dump = "\n".join([
            "=== gbt VeyraApp pid 5275 time 100.000 threads 3",
            "--- tid 5275 (5275/task/5275) depth 2 in thunk mach_msg2_trap | wchan __skb_wait_for_more_packets | syscall 47 3",
            "  pc 0x180123450 lr 0x180456780 sp 0x16f000000 fp 0x16f000040 port 0x103 pthread 0x1000",
            "  msg bits 0x1513 size 64 remote 0x1203 local 0x1303 voucher 0x0 id 40200 (0x9d08)",
            "  #-1 0x180123450 ",
            "  #0  0x180456780 ",
            "  #1  0x104abc120 /private/var/Containers/VeyraApp+0xabc120 SecretPrivateFunc",
            "  #2  0x104abc240 /private/var/Containers/VeyraApp+0xabc240 StartupFailureSecret",
            "  #3  0x182000100 ",
            "  #4  0x182000200 FakeNonEmptyWhere",
            "--- tid 5276 (5275/task/5276) depth 1 in thunk __psynch_cvwait | wchan __skb_wait_for_more_packets | syscall 47 3",
            "--- tid 5277 (5275/task/5277) depth 0 idle (no guest call) | wchan do_sys_poll | syscall 7",
        ])

        def fake_sym(addr):
            return {
                0x180123450: "libsystem_kernel.dylib:mach_msg2_trap+0x8",
                0x180456780: "QuartzCore:CA::Transaction::commit()+0x120",
                0x182000100: "UIKitCore:-[UIApplication _run]+0x40",
            }.get(addr)

        res = mod.sanitize_gbt_dump(fake_dump, main_tid=5275, symbolizer=fake_sym)
        serialized = json.dumps(res)
        self.assertEqual(res["status"], "observed")
        self.assertEqual(res["main_in_thunk"], "mach_msg2_trap")
        self.assertEqual(res["mach_msg_header"], {"bits": 0x1513, "size": 64, "id": 40200})
        self.assertEqual(res["apple_frames"], [
            "libsystem_kernel.dylib:mach_msg2_trap+0x8",
            "QuartzCore:CA::Transaction::commit()+0x120",
            "<non-system x2>",
            "UIKitCore:-[UIApplication _run]+0x40",
            "<non-system>",
        ])
        self.assertEqual(res["other_threads_thunks"], {"__psynch_cvwait": 1, "idle": 1})
        for forbidden in ("SecretPrivateFunc", "StartupFailureSecret", "VeyraApp", "FakeNonEmptyWhere", "0x104abc"):
            self.assertNotIn(forbidden, serialized)

        ports_dump = "\n".join([
            "=== ports VeyraApp pid 5275 time 100.000 kr 0 names 3",
            "  0x103 R q=0/5 s=2",
            "  0x203 R q=2/5 s=1 pset=0x303 <== queued",
        ])
        self.assertEqual(
            mod.sanitize_ports_dump(ports_dump),
            {"receive_ports": 2, "queued_ports": 1, "queued_in_port_set": 1},
        )


if __name__ == "__main__":
    unittest.main()
