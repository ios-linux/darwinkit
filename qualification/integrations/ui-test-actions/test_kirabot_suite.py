"""Regression tests for KiraBot UITA menu/sheet/secure-field synchronization fixes."""

import importlib.util
from pathlib import Path
import sys
import types
import unittest
from unittest import mock


class StubClientError(Exception):
    def __init__(self, status=500, code="error", message="err", payload=None):
        super().__init__(message)
        self.status = status
        self.code = code
        self.payload = payload


def load_kirabot_suite():
    saved = {}
    stubs = {}

    kirabot_audio = types.ModuleType("kirabot_audio")
    kirabot_audio.capture_playback = lambda *a, **kw: None
    stubs["kirabot_audio"] = kirabot_audio

    qual = types.ModuleType("qualification_uita")
    qual.Blocked = type("Blocked", (Exception,), {})
    qual.Device = object
    qual.ci_only = lambda *a, **kw: None
    qual.data_container = lambda *a, **kw: None
    qual.dump = lambda *a, **kw: None
    qual.gate_summary = lambda *a, **kw: {}
    qual.reply_result = lambda reply, _cmd: reply
    stubs["qualification_uita"] = qual

    agent_mod = types.ModuleType("agent")
    agent_mod.ClientError = StubClientError
    stubs["agent"] = agent_mod

    ui_sdk = types.ModuleType("ui_sdk")
    ui_sdk.LiveUI = object
    stubs["ui_sdk"] = ui_sdk

    for name, mod in stubs.items():
        saved[name] = sys.modules.get(name)
        sys.modules[name] = mod
    try:
        path = Path(__file__).parent / "production/suites/kirabot-uita-suite.py"
        spec = importlib.util.spec_from_file_location("kirabot_uita_suite", path)
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        return module
    finally:
        for name, prev in saved.items():
            if prev is None:
                sys.modules.pop(name, None)
            else:
                sys.modules[name] = prev


kirabot_mod = load_kirabot_suite()
BUNDLE = "dev.kira.app.uitest"


def make_node(node_id, *, aid=None, label="", role="button", bounds=None, enabled=True,
              visible=True, value=None, focused=False, password=False, selected=False, owner_app=BUNDLE):
    node = {
        "id": node_id,
        "role": role,
        "label": label,
        "enabled": enabled,
        "visible": visible,
        "bounds": bounds or {"x": 10, "y": 10, "width": 80, "height": 40},
        "owner_app": owner_app,
    }
    if aid is not None:
        node["accessibility_id"] = aid
    if value is not None:
        node["value"] = value
    if focused:
        node["focused"] = True
    if password:
        node["password"] = True
    if selected:
        node["selected"] = True
    return node


class TestKiraBotSuiteFixes(unittest.TestCase):
    def _make_suite(self, ui):
        opts = types.SimpleNamespace(bundle_id=BUNDLE)
        return kirabot_mod.Suite(ui, opts, {})

    def test_theme_menu_retries_after_bar_rebuild_and_waits_for_row_bounds(self):
        # Simulate NativeBarHost Rebuild #2 swallowing the first More options click (0 rows),
        # then second click opening the UIMenu with shifting Liquid Glass bounds until settled.
        more_bounds = {"x": 338, "y": 66, "width": 44, "height": 36}
        clicks = []
        state = {"click_count": 0, "menu_polls": 0}

        class FakeUI:
            def click(self, selector=None, *, id=None, snapshot_id=None, settle="off"):
                clicks.append(selector)
                state["click_count"] += 1
                state["menu_polls"] = 0
                return {"ok": True}

            def action(self, command, params=None, timeout=80):
                if command != "tree.snapshot":
                    return {"ok": True}
                nodes = [make_node("more", aid="shell.more", label="More options", bounds=more_bounds)]
                if state["click_count"] >= 2:
                    state["menu_polls"] += 1
                    # Shift row y on first poll (mid-animation), stabilize on polls >= 2.
                    y = 110 if state["menu_polls"] == 1 else 182
                    nodes.extend([
                        make_node("n1", label="New chat", bounds={"x": 200, "y": y - 44, "width": 160, "height": 40}),
                        make_node("n2", label="Settings", bounds={"x": 200, "y": y, "width": 160, "height": 40}),
                        make_node("n3", label="Dark mode", bounds={"x": 200, "y": y + 44, "width": 160, "height": 40}),
                    ])
                return {"snapshot_id": f"s{state['click_count']}-{state['menu_polls']}",
                        "foreground_app": BUNDLE, "truncated": False, "nodes": nodes}

        suite = self._make_suite(FakeUI())
        clock = [0.0]

        def fake_monotonic():
            clock[0] += 1.0
            return clock[0]

        with mock.patch.object(kirabot_mod, "sleep", lambda _s: None), \
             mock.patch.object(kirabot_mod, "monotonic", fake_monotonic):
            action, bounds, _tree, row = suite.theme_menu("dark_to_light", "Dark mode", more_bounds)

        self.assertEqual(action, "Dark mode")
        self.assertEqual(bounds, more_bounds)
        self.assertEqual(row["bounds"]["y"], 226)
        self.assertEqual(len(clicks), 2)
        self.assertTrue(suite.menu_transitions["dark_to_light"]["ax_anchor_bounds_stable"])
        self.assertEqual(suite.menu_transitions["dark_to_light"]["row_counts"]["Dark mode"], 1)

    def test_text_passes_target_id_and_retries_422_on_modal_sheet(self):
        # Simulate modal page sheet sliding up (shifting bounds) and attempt 1 returning HTTP 422.
        calls = []
        state = {"snap": 0, "typed": ""}

        class FakeUI:
            def action(self, command, params=None, timeout=80):
                if command == "tree.snapshot":
                    state["snap"] += 1
                    y = 420 if state["snap"] == 1 else 260
                    return {
                        "snapshot_id": f"snap-{state['snap']}",
                        "foreground_app": BUNDLE,
                        "truncated": False,
                        "nodes": [make_node(
                            "fld-1", aid="inbox.reminder.title", label="Reminder title",
                            role="textfield", bounds={"x": 24, "y": y, "width": 320, "height": 44},
                            value=state["typed"],
                        )],
                    }
                if command == "text.replace":
                    calls.append(dict(params))
                    if len(calls) == 1:
                        raise StubClientError(422, "element_not_actionable", "sheet animating")
                    state["typed"] = params["text"]
                    return {"ok": True, "verified": True}
                raise AssertionError(f"Unexpected command {command}")

        suite = self._make_suite(FakeUI())
        with mock.patch.object(kirabot_mod, "sleep", lambda _s: None):
            suite.text("inbox.reminder.title", "Reminder title", "Kira fixture reminder")

        self.assertEqual(len(calls), 2)
        self.assertEqual(calls[0]["selector"]["accessibility_id"], "inbox.reminder.title")
        self.assertNotIn("id", calls[0])
        self.assertNotIn("snapshot_id", calls[0])
        self.assertEqual(calls[1]["selector"]["accessibility_id"], "inbox.reminder.title")
        self.assertEqual(calls[1]["text"], "Kira fixture reminder")

    def test_enter_fixture_key_retries_focus_when_first_tap_eaten_by_menu(self):
        # Tap #1 eaten by dismissing KiraMenu (focused stays False); Tap #2 focuses secure field and shows keys.
        state = {"taps": 0, "typed": []}

        class FakeUI:
            def screenshot(self):
                return {"ok": True}

            def click(self, selector=None, *, id=None, snapshot_id=None, settle="off"):
                state["taps"] += 1
                return {"ok": True}

            def action(self, command, params=None, timeout=80):
                if command == "pointer.click":
                    state["typed"].append((params["x"], params["y"]))
                    return {"ok": True}
                if command == "tree.snapshot":
                    focused = state["taps"] >= 2
                    nodes = [make_node(
                        "sec-1", label="Secure field", role="textfield",
                        bounds={"x": 20, "y": 300, "width": 320, "height": 44},
                        focused=focused, password=True,
                    )]
                    if focused:
                        for idx, ch in enumerate(sorted(set("kiraprobe"))):
                            nodes.append(make_node(
                                f"k-{ch}-{idx}", label=ch, role="key",
                                bounds={"x": 10 + idx * 30, "y": 600, "width": 28, "height": 40},
                            ))
                    return {"snapshot_id": f"s-{state['taps']}", "foreground_app": BUNDLE,
                            "truncated": False, "nodes": nodes}
                raise AssertionError(f"Unexpected command {command}")

        class FakeDevice:
            def scroll(self, _target):
                return None

        suite = self._make_suite(FakeUI())
        clock = [0.0]

        def fake_monotonic():
            clock[0] += 0.5
            return clock[0]

        with mock.patch.object(kirabot_mod, "sleep", lambda _s: None), \
             mock.patch.object(kirabot_mod, "monotonic", fake_monotonic):
            suite.enter_fixture_key(FakeDevice())

        self.assertEqual(state["taps"], 2)
        self.assertEqual(len(state["typed"]), len("kiraprobe"))

    def test_startup_recovers_with_single_relaunch_when_app_exits(self):
        state = {"launches": 0, "running": False}

        class FakeUI:
            def action(self, command, params=None, timeout=80):
                if command == "app.status":
                    return {"running": state["running"]}
                if command == "app.launch":
                    state["launches"] += 1
                    # Simulate launch #1 exiting before AX readiness; launch #2 stays live.
                    state["running"] = state["launches"] >= 2
                    return {"ok": True}
                if command == "tree.snapshot":
                    if state["launches"] >= 2:
                        return {
                            "snapshot_id": "ready",
                            "foreground_app": BUNDLE,
                            "truncated": False,
                            "nodes": [make_node("composer", aid="chat.composer.input", label="Message Kira", role="textfield")],
                        }
                    return {
                        "snapshot_id": "sb",
                        "foreground_app": "com.apple.springboard",
                        "truncated": False,
                        "nodes": [],
                    }
                raise AssertionError(f"Unexpected command {command}")

        suite = self._make_suite(FakeUI())
        clock = [0.0]

        def fake_monotonic():
            clock[0] += 5.0
            return clock[0]

        with mock.patch.object(kirabot_mod, "sleep", lambda _s: None), \
             mock.patch.object(kirabot_mod, "monotonic", fake_monotonic):
            suite.startup()

        self.assertEqual(state["launches"], 2)

    def test_startup_timeout_surfaces_sanitized_ax_diagnostics(self):
        class FakeUI:
            def action(self, command, params=None, timeout=80):
                if command == "app.status":
                    return {"running": True}
                if command == "tree.snapshot":
                    return {
                        "snapshot_id": "stuck",
                        "foreground_app": "com.apple.springboard",
                        "truncated": False,
                        "nodes": [],
                        "performance": {
                            "x86sim_foreground_incomplete": True,
                            "x86sim_incomplete_reason": "fg_timeout",
                            "x86sim_busy_count": 1,
                        },
                    }
                raise AssertionError(f"Unexpected command {command}")

        suite = self._make_suite(FakeUI())
        clock = [0.0]

        def fake_monotonic():
            clock[0] += 40.0
            return clock[0]

        with mock.patch.object(kirabot_mod, "sleep", lambda _s: None), \
             mock.patch.object(kirabot_mod, "monotonic", fake_monotonic):
            with self.assertRaises(AssertionError) as ctx:
                suite.startup()

        msg = str(ctx.exception)
        self.assertIn('"app_running": true', msg)
        self.assertIn('"fg_incomplete": true', msg)
        self.assertIn('"incomplete_reason": "fg_timeout"', msg)
        self.assertIn('"busy_count": 1', msg)

    def test_dismiss_system_alert_accepts_notification_prompt(self):
        state = {"alert_open": True, "pointer_clicks": [], "screenshots": 0}

        class FakeUI:
            def screenshot(self):
                state["screenshots"] += 1
                return {"ok": True}

            def action(self, command, params=None, timeout=80):
                if command == "pointer.click":
                    state["pointer_clicks"].append((params["x"], params["y"]))
                    state["alert_open"] = False
                    return {"ok": True}
                if command == "tree.snapshot":
                    nodes = [
                        make_node("composer", aid="chat.composer.input", label="Message Kira", role="textfield"),
                        make_node("status", label="100% battery", role="element", owner_app="com.apple.springboard"),
                    ]
                    if state["alert_open"]:
                        nodes.extend([
                            make_node(
                                "sb-deny", label="Don\u2019t Allow", role="button",
                                bounds={"x": 80, "y": 460, "width": 110, "height": 44},
                                owner_app="com.apple.springboard",
                            ),
                            make_node(
                                "sb-allow", label="Allow", role="button",
                                bounds={"x": 210, "y": 460, "width": 110, "height": 44},
                                owner_app="com.apple.springboard",
                            ),
                        ])
                    return {
                        "snapshot_id": "s-alert" if state["alert_open"] else "s-clear",
                        "foreground_app": BUNDLE,
                        "truncated": False,
                        "nodes": nodes,
                    }
                raise AssertionError(f"Unexpected command {command}")

        suite = self._make_suite(FakeUI())
        with mock.patch.object(kirabot_mod, "sleep", lambda _s: None):
            self.assertTrue(suite.dismiss_system_alert_if_present(timeout=1.0))
            # Second call with only status-bar SpringBoard nodes returns False without clicking.
            self.assertFalse(suite.dismiss_system_alert_if_present(timeout=0.0))

        self.assertEqual(state["screenshots"], 1)
        self.assertEqual(state["pointer_clicks"], [(265, 482)])

    def test_inbox_dismisses_notification_alert_before_snooze(self):
        state = {
            "tab": "chat",
            "sheet": False,
            "typed": "",
            "saved": False,
            "alert_open": False,
            "snoozed": False,
            "done": False,
            "allow_clicks": 0,
        }

        class FakeUI:
            def screenshot(self):
                return {"ok": True}

            def click(self, selector=None, *, id=None, snapshot_id=None, settle="off"):
                aid = (selector or {}).get("accessibility_id")
                lbl = (selector or {}).get("label")
                if aid == "nav.inbox":
                    state["tab"] = "inbox"
                elif aid == "nav.chat":
                    state["tab"] = "chat"
                elif aid == "inbox.reminder.add":
                    state["sheet"] = True
                elif aid == "inbox.reminder.tomorrow":
                    pass
                elif aid == "inbox.reminder.save":
                    state["sheet"] = False
                    state["saved"] = True
                    state["alert_open"] = True
                elif lbl == "Snooze 15m":
                    if state["alert_open"]:
                        return {"ok": True}  # Alert swallows tap if not dismissed!
                    state["snoozed"] = True
                elif lbl == "Done":
                    state["done"] = True
                return {"ok": True}

            def action(self, command, params=None, timeout=80):
                if command == "pointer.click":
                    state["allow_clicks"] += 1
                    state["alert_open"] = False
                    return {"ok": True}
                if command == "text.replace":
                    state["typed"] = params["text"]
                    return {"ok": True, "verified": True}
                if command == "tree.snapshot":
                    nodes = [
                        make_node("nav-inbox", aid="nav.inbox", label="Inbox", selected=(state["tab"] == "inbox")),
                        make_node("nav-chat", aid="nav.chat", label="Chats", selected=(state["tab"] == "chat")),
                    ]
                    if state["tab"] == "chat":
                        nodes.append(make_node("composer", aid="chat.composer.input", label="Message Kira", role="textfield"))
                    else:
                        nodes.append(make_node("add", aid="inbox.reminder.add", label="New reminder"))
                        if state["sheet"]:
                            nodes.extend([
                                make_node("title", aid="inbox.reminder.title", label="Reminder title",
                                          role="textfield", value=state["typed"]),
                                make_node("tomorrow", aid="inbox.reminder.tomorrow", label="Tomorrow at 09:00"),
                                make_node("save", aid="inbox.reminder.save", label="Schedule reminder"),
                            ])
                        if state["saved"]:
                            nodes.append(make_node("rem", label="Kira fixture reminder", role="text"))
                            if not state["done"]:
                                nodes.append(make_node("snooze", label="Snooze 15m"))
                                nodes.append(make_node("done", label="Done"))
                            if state["snoozed"]:
                                nodes.append(make_node("snz-state", label="Snoozed", role="text"))
                    if state["alert_open"]:
                        nodes.extend([
                            make_node("sb-deny", label="Don't Allow", role="button",
                                      bounds={"x": 80, "y": 460, "width": 110, "height": 44},
                                      owner_app="com.apple.springboard"),
                            make_node("sb-allow", label="Allow", role="button",
                                      bounds={"x": 210, "y": 460, "width": 110, "height": 44},
                                      owner_app="com.apple.springboard"),
                        ])
                    return {"snapshot_id": "s", "foreground_app": BUNDLE, "truncated": False, "nodes": nodes}
                raise AssertionError(f"Unexpected command {command}")

        suite = self._make_suite(FakeUI())
        suite.store_ready = True
        with mock.patch.object(kirabot_mod, "sleep", lambda _s: None):
            suite.inbox()

        self.assertEqual(state["allow_clicks"], 1)
        self.assertTrue(state["snoozed"])
        self.assertTrue(state["done"])

    def test_open_settings_retries_when_menu_closes_before_settings_tap(self):
        state = {"more_clicks": 0, "settings_clicks": 0, "menu_open": False, "in_settings": False, "screenshots": 0}

        class FakeUI:
            def screenshot(self):
                state["screenshots"] += 1
                return {"ok": True}

            def click(self, selector=None, *, id=None, snapshot_id=None, settle="off"):
                aid = (selector or {}).get("accessibility_id")
                if aid == "shell.more":
                    state["more_clicks"] += 1
                    state["menu_open"] = True
                    return {"ok": True}
                raise AssertionError(f"Unexpected element.click on menu row {selector}")

            def action(self, command, params=None, timeout=80):
                if command == "pointer.click":
                    state["settings_clicks"] += 1
                    if state["settings_clicks"] == 1:
                        # Simulate transient 503 / missed tap on UIMenu row before retry succeeds.
                        state["menu_open"] = False
                        raise StubClientError(503, "backend_failed", "menu dismissed")
                    state["menu_open"] = False
                    state["in_settings"] = True
                    return {"ok": True}
                if command != "tree.snapshot":
                    return {"ok": True}
                if state["in_settings"]:
                    nodes = [make_node("models", aid="settings.models", label="Model setup")]
                else:
                    nodes = [make_node("more", aid="shell.more", label="More options")]
                    if state["menu_open"]:
                        nodes.extend([
                            make_node("new-chat", aid="menu.new-chat", label="New chat"),
                            make_node("settings", aid="nav.settings", label="Settings",
                                      bounds={"x": 200, "y": 140, "width": 160, "height": 40}),
                        ])
                return {"snapshot_id": f"s-{state['more_clicks']}-{state['settings_clicks']}",
                        "foreground_app": BUNDLE, "truncated": False, "nodes": nodes}

        suite = self._make_suite(FakeUI())
        with mock.patch.object(kirabot_mod, "sleep", lambda _s: None):
            suite.open_settings()

        self.assertEqual(state["more_clicks"], 2)
        self.assertEqual(state["settings_clicks"], 2)
        self.assertEqual(state["screenshots"], 1)
        self.assertTrue(state["in_settings"])

    def test_found_diagnostics_record_app_running_busy_and_springboard_buttons(self):
        class FakeUI:
            def action(self, command, params=None, timeout=80):
                if command == "app.status":
                    return {"running": False}
                if command == "tree.snapshot":
                    return {
                        "snapshot_id": "sb-crash",
                        "foreground_app": "com.apple.springboard",
                        "truncated": False,
                        "performance": {"x86sim_busy_count": 2},
                        "nodes": [
                            make_node("sb-1", label="Allow", role="button", owner_app="com.apple.springboard"),
                            make_node("sb-2", label="Don't Allow", role="button", owner_app="com.apple.springboard"),
                        ],
                    }
                raise AssertionError(f"Unexpected command {command}")

        suite = self._make_suite(FakeUI())
        clock = [0.0]

        def fake_monotonic():
            clock[0] += 1.0
            return clock[0]

        with mock.patch.object(kirabot_mod, "sleep", lambda _s: None), \
             mock.patch.object(kirabot_mod, "monotonic", fake_monotonic):
            with self.assertRaises(AssertionError) as ctx:
                suite.found("shell.more", "More options", timeout=5)

        msg = str(ctx.exception)
        self.assertIn('"app_running": false', msg)
        self.assertIn('"busy": 2', msg)
        self.assertIn('"sb_btns": 2', msg)
        self.assertNotIn("Don't Allow", msg)

    def test_found_dismisses_late_onboarding_redirect(self):
        # Regression for run 47628354864: KiraBot's async DataStore redirected to onboarding
        # after startup() returned, leaving 9 downstream checks staring at onboarding.skip.
        suite = self._make_suite(types.SimpleNamespace())
        state = {"onboarded": False}
        taps = []

        def fake_tree():
            if not state["onboarded"]:
                return {
                    "foreground_app": "dev.kira.app.uitest",
                    "truncated": False,
                    "snapshot_id": "snap-onb",
                    "nodes": [
                        {"id": "o1", "owner_app": "dev.kira.app.uitest", "visible": True, "enabled": True,
                         "role": "button", "accessibility_id": "onboarding.next", "label": "Continue"},
                        {"id": "o2", "owner_app": "dev.kira.app.uitest", "visible": True, "enabled": True,
                         "role": "button", "accessibility_id": "onboarding.skip", "label": "Skip for now"},
                    ],
                }
            return {
                "foreground_app": "dev.kira.app.uitest",
                "truncated": False,
                "snapshot_id": "snap-main",
                "nodes": [
                    {"id": "m1", "owner_app": "dev.kira.app.uitest", "visible": True, "enabled": True,
                     "role": "button", "accessibility_id": "shell.more", "label": "More options"},
                ],
            }

        def fake_tap(identifier=None, label=None, *, contains=False, hold_ms=0):
            taps.append(identifier or label)
            if identifier == "onboarding.skip":
                state["onboarded"] = True

        suite.tree = fake_tree
        suite.tap = fake_tap

        with mock.patch.object(kirabot_mod, "sleep", lambda _s: None):
            _, node = suite.found("shell.more", "More options", timeout=5)

        self.assertEqual(node["accessibility_id"], "shell.more")
        self.assertEqual(taps, ["onboarding.skip"])
        self.assertFalse(suite._dismissing_onboarding)

    def test_startup_catches_late_onboarding_during_settle_window(self):
        suite = self._make_suite(types.SimpleNamespace())
        calls = [0]
        state = {"dismissed": False}
        taps = []

        def fake_tree():
            calls[0] += 1
            # First snapshot shows chat.composer.input; 3rd snapshot simulates async DataStore redirect
            # to onboarding ~1-3s after first shell paint.
            if calls[0] >= 3 and not state["dismissed"]:
                return {
                    "foreground_app": "dev.kira.app.uitest",
                    "truncated": False,
                    "snapshot_id": "snap-onb",
                    "nodes": [
                        {"id": "o1", "owner_app": "dev.kira.app.uitest", "visible": True, "enabled": True,
                         "role": "button", "accessibility_id": "onboarding.next", "label": "Continue"},
                        {"id": "o2", "owner_app": "dev.kira.app.uitest", "visible": True, "enabled": True,
                         "role": "button", "accessibility_id": "onboarding.skip", "label": "Skip for now"},
                    ],
                }
            return {
                "foreground_app": "dev.kira.app.uitest",
                "truncated": False,
                "snapshot_id": "snap-chat",
                "nodes": [
                    {"id": "c1", "owner_app": "dev.kira.app.uitest", "visible": True, "enabled": True,
                     "role": "textfield", "accessibility_id": "chat.composer.input", "label": "Message Kira"},
                ],
            }

        def fake_tap(identifier=None, label=None, *, contains=False, hold_ms=0):
            taps.append(identifier or label)
            if identifier == "onboarding.skip":
                state["dismissed"] = True

        suite.action = lambda cmd, params=None: {"running": True, "process_ids": [42]} if cmd == "app.status" else {}
        suite.tree = fake_tree
        suite.tap = fake_tap
        clock = [0.0]

        def fake_monotonic():
            clock[0] += 1.0
            return clock[0]

        with mock.patch.object(kirabot_mod, "sleep", lambda _s: None), \
             mock.patch.object(kirabot_mod, "monotonic", fake_monotonic):
            suite.startup()

        self.assertEqual(taps, ["onboarding.skip"])
        self.assertTrue(state["dismissed"])

    def test_found_preserves_503_and_onboarding_diag_and_last_exit(self):
        # Regression for Investigation 22 (47631618932): found() must report last_error when
        # tree() hits 503/504 and include last_exit when the app is not foreground.
        suite = self._make_suite(types.SimpleNamespace())
        suite._dismissing_onboarding = False
        err_503 = kirabot_mod.ClientError(503, "backend_failed")
        suite.tree = lambda: (_ for _ in ()).throw(err_503)
        suite.action = lambda cmd, params=None: (
            {"running": False, "process_ids": [], "last_exit": {"how": "SIGKILL", "category": "unclassified"}}
            if cmd == "app.status" else {}
        )
        clock = [0.0]

        def fake_monotonic():
            clock[0] += 5.0
            return clock[0]

        with mock.patch.object(kirabot_mod, "sleep", lambda _s: None), \
             mock.patch.object(kirabot_mod, "monotonic", fake_monotonic):
            with self.assertRaises(AssertionError) as ctx:
                suite.found("shell.more", "More options", timeout=12)
        self.assertIn("last_error", str(ctx.exception))
        self.assertIn("SIGKILL", str(ctx.exception))

    def test_launch_recovers_single_cold_launch_exit(self):
        # Regression for Investigation 22 (disk/secure_field cold-launch exits).
        suite = self._make_suite(types.SimpleNamespace())
        suite._dismissing_onboarding = False
        launches = []
        found_calls = []

        def fake_action(cmd, params=None):
            if cmd == "app.launch":
                launches.append(params["id"])
                return {"ok": True}
            if cmd == "app.status":
                return {"running": False, "process_ids": []}
            return {}

        def fake_found(identifier=None, label=None, **_kw):
            found_calls.append(identifier)
            if len(found_calls) == 1:
                raise AssertionError("Expected one visible app element for shell.more")
            return ({"snapshot_id": "s1"}, {"id": "e1"})

        suite.action = fake_action
        suite.found = fake_found
        suite.dismiss_onboarding_if_present = lambda: None
        suite.dismiss_system_alert_if_present = lambda timeout=1.5: None

        with mock.patch.object(kirabot_mod, "sleep", lambda _s: None):
            suite.launch()

        self.assertEqual(len(launches), 2)
        self.assertEqual(found_calls, ["shell.more", "shell.more", "chat.composer.input"])

    def test_reopen_menu_reuses_stabilized_anchor_and_emits_diag_on_timeout(self):
        suite = self._make_suite(types.SimpleNamespace())
        clicked = []
        suite.dismiss_system_alert_if_present = lambda: None
        suite.ui = types.SimpleNamespace(
            click=lambda **kw: clicked.append(kw) or {"result": {"ok": True}}
        )
        anchor_tree = {"snapshot_id": "snap-anchor", "foreground_app": "dev.kira.app.uitest", "nodes": []}
        anchor_node = {"id": "e9", "bounds": {"x": 340, "y": 54, "width": 44, "height": 44}}
        suite._wait_bounds_stable = lambda *a, **kw: (anchor_tree, anchor_node)
        suite.tree = lambda: {
            "snapshot_id": "snap-after",
            "foreground_app": "dev.kira.app.uitest",
            "truncated": False,
            "performance": {"x86sim_busy_count": 0},
            "nodes": [],
        }
        suite.action = lambda cmd, params=None: {"running": True, "process_ids": [7]} if cmd == "app.status" else {}
        clock = [0.0]

        def fake_monotonic():
            clock[0] += 6.0
            return clock[0]

        with mock.patch.object(kirabot_mod, "sleep", lambda _s: None), \
             mock.patch.object(kirabot_mod, "monotonic", fake_monotonic):
            with self.assertRaises(AssertionError) as ctx:
                suite.reopen_menu()

        self.assertGreaterEqual(len(clicked), 1)
        self.assertEqual(clicked[0]["selector"]["label"], "More options")
        self.assertNotIn("id", clicked[0])
        self.assertNotIn("snapshot_id", clicked[0])
        self.assertIn("new_chat_hits", str(ctx.exception))
        self.assertIn("anchor_bounds", str(ctx.exception))

    def test_open_tab_stabilizes_and_retries_dropped_tab_tap(self):
        suite = self._make_suite(types.SimpleNamespace())
        clicks = []
        selected_state = {"count": 0}
        suite.dismiss_system_alert_if_present = lambda: None
        suite._wait_bounds_stable = lambda *a, **kw: (
            {"snapshot_id": f"snap-{len(clicks)}"},
            {"id": "e22", "owner_app": "dev.kira.app.uitest", "label": "Agents", "visible": True, "enabled": True},
        )

        def fake_click(**kw):
            clicks.append(kw)
            selected_state["count"] += 1
            return {"result": {"ok": True}}

        suite.ui = types.SimpleNamespace(click=fake_click)
        suite.tree = lambda: {
            "foreground_app": "dev.kira.app.uitest",
            "truncated": False,
            "nodes": [{
                "id": "e22", "owner_app": "dev.kira.app.uitest", "accessibility_id": "",
                "role": "button", "label": "Agents", "visible": True, "enabled": True,
                "selected": selected_state["count"] >= 2,
            }],
        }
        clock = [0.0]

        def fake_monotonic():
            clock[0] += 2.5
            return clock[0]

        with mock.patch.object(kirabot_mod, "sleep", lambda _s: None), \
             mock.patch.object(kirabot_mod, "monotonic", fake_monotonic):
            suite.open_tab("nav.machines", "Agents")

        self.assertEqual(len(clicks), 2)

    def test_voice_message_uses_leaf_voice_tags(self):
        state = {"phase": "idle", "played": False}
        counts = {
            "transcription.offline": 0,
            "transcription.wav": 0,
            "transcription.tone733": 0,
            "voice.transcript_echo": 0,
        }

        class FakeUI:
            def click(self, selector=None, *, id=None, snapshot_id=None, settle="off"):
                aid = (selector or {}).get("accessibility_id")
                if aid == "chat.composer.record":
                    state["phase"] = "recording"
                elif aid == "chat.voice.discard":
                    state["phase"] = "idle"
                elif aid == "chat.voice.stop":
                    state["phase"] = "failure"
                    counts["transcription.offline"] += 1
                elif aid == "chat.voice.retry":
                    state["phase"] = "review"
                    counts["transcription.wav"] += 1
                    counts["transcription.tone733"] += 1
                elif aid == "chat.voice.send":
                    state["phase"] = "sent"
                    counts["voice.transcript_echo"] += 1
                elif aid == "chat.message.voice.play":
                    state["played"] = True
                return {"ok": True}

            def action(self, command, params=None, timeout=80):
                if command != "tree.snapshot":
                    return {"ok": True}
                nodes = [
                    make_node("composer", aid="chat.composer.input", label="Message Kira", role="textfield"),
                    make_node("rec", aid="chat.composer.record", label="Record a voice message"),
                ]
                # Only leaf tags exist (no chat.voice.bar / chat.voice.review / chat.message.voice containers).
                if state["phase"] == "recording":
                    nodes.extend([
                        make_node("status", aid="chat.voice.status", label="0:01", role="text"),
                        make_node("discard", aid="chat.voice.discard", label="Discard"),
                        make_node("stop", aid="chat.voice.stop", label="Stop"),
                    ])
                elif state["phase"] == "failure":
                    nodes.extend([
                        make_node("fail", aid="chat.voice.failure", label="Offline", role="text"),
                        make_node("retry", aid="chat.voice.retry", label="Retry"),
                    ])
                elif state["phase"] == "review":
                    nodes.extend([
                        make_node("tr", aid="chat.voice.transcript", label="Kira fixture audio transcript", role="text"),
                        make_node("send", aid="chat.voice.send", label="Send"),
                    ])
                elif state["phase"] == "sent":
                    nodes.extend([
                        make_node("echo", label="Fixture received reviewed voice transcript", role="text"),
                        make_node("play", aid="chat.message.voice.play", label="Play"),
                    ])
                return {"snapshot_id": state["phase"], "foreground_app": BUNDLE, "truncated": False, "nodes": nodes}

        opts = types.SimpleNamespace(bundle_id=BUNDLE, microphone_socket=None)
        suite = kirabot_mod.Suite(FakeUI(), opts, {})
        suite.store_ready = True
        suite.provider_ready = True
        suite.new_chat = lambda: None
        suite.fixture = lambda endpoint="state", *, write=False, native=False: dict(counts)
        with mock.patch.object(kirabot_mod, "sleep", lambda _s: None):
            suite.record_voice_message()

        self.assertEqual(state["phase"], "sent")
        self.assertTrue(state["played"])

    def test_agent_pairing_and_persistence_use_leaf_thread_and_raw_close_tags(self):
        state = {"tab": "chat", "pair_open": False, "paired": False, "refreshed": False, "raw_open": False,
                 "name": "", "address": ""}

        class FakeUI:
            def click(self, selector=None, *, id=None, snapshot_id=None, settle="off"):
                aid = (selector or {}).get("accessibility_id")
                lbl = (selector or {}).get("label")
                if aid == "nav.machines":
                    state["tab"] = "agents"
                elif aid == "nav.chat":
                    state["tab"] = "chat"
                elif aid == "machines.add":
                    state["pair_open"] = True
                elif aid == "machines.pair.mode.read_only":
                    pass
                elif aid == "machines.pair.start":
                    state["pair_open"] = False
                    state["paired"] = True
                elif lbl == "Refresh":
                    state["refreshed"] = True
                elif aid == "machines.thread.raw.kira-local-thread":
                    state["raw_open"] = True
                elif aid == "machines.raw.close":
                    state["raw_open"] = False
                return {"ok": True}

            def action(self, command, params=None, timeout=80):
                if command == "text.replace":
                    aid = (params.get("selector") or {}).get("accessibility_id")
                    if aid == "machines.pair.name":
                        state["name"] = params["text"]
                    elif aid == "machines.pair.address":
                        state["address"] = params["text"]
                    return {"ok": True}
                if command == "tree.snapshot":
                    nodes = [
                        make_node("nav-agents", aid="nav.machines", label="Agents", selected=(state["tab"] == "agents")),
                        make_node("nav-chat", aid="nav.chat", label="Chats", selected=(state["tab"] == "chat")),
                    ]
                    if state["tab"] == "chat":
                        nodes.append(make_node("composer", aid="chat.composer.input", label="Message Kira", role="textfield"))
                    else:
                        nodes.append(make_node("add", aid="machines.add", label="Pair machine"))
                        nodes.append(make_node("refresh", label="Refresh"))
                        if state["pair_open"]:
                            nodes.extend([
                                make_node("pair-name", aid="machines.pair.name", role="textfield", value=state["name"]),
                                make_node("pair-addr", aid="machines.pair.address", role="textfield", value=state["address"]),
                                make_node("mode-ro", aid="machines.pair.mode.read_only", label="Read only"),
                                make_node("start", aid="machines.pair.start", label="Pair"),
                            ])
                        if state["paired"]:
                            nodes.append(make_node("mach", label="Kira fixture machine", role="text"))
                        if state["refreshed"]:
                            # Only leaf button machines.thread.raw.<id> exists (no machines.thread.<id> container).
                            nodes.append(make_node("raw-btn", aid="machines.thread.raw.kira-local-thread", label="Raw"))
                        if state["raw_open"]:
                            # Only leaf button machines.raw.close exists (no machines.raw.sheet container).
                            nodes.extend([
                                make_node("raw-t1", label="Kira fixture thread", role="text"),
                                make_node("raw-t2", label="No source activity is cached for this thread.", role="text"),
                                make_node("raw-close", aid="machines.raw.close", label="Done"),
                            ])
                    return {"snapshot_id": "s", "foreground_app": BUNDLE, "truncated": False, "nodes": nodes}
                return {"ok": True}

        class FakeDevice:
            def __init__(self, _ui):
                pass

            def scroll(self, _target, **_kw):
                return None

        class FakeResponse:
            def __enter__(self):
                return self

            def __exit__(self, *_a):
                return False

            def read(self):
                return b'{"offline": true}'

        opts = types.SimpleNamespace(
            bundle_id=BUNDLE, agent_port=9123, agent_thread_id="kira-local-thread", agent_item_position=0,
        )
        suite = kirabot_mod.Suite(FakeUI(), opts, {})
        suite.store_ready = True
        suite.restart = lambda: state.update(tab="chat")
        with mock.patch.object(kirabot_mod, "Device", FakeDevice), \
             mock.patch.object(kirabot_mod, "urlopen", lambda *_a, **_kw: FakeResponse()), \
             mock.patch.dict(kirabot_mod.os.environ, {"KIRA_FIXTURE_TOKEN": "tok"}), \
             mock.patch.object(kirabot_mod, "sleep", lambda _s: None):
            suite.agent_pairing_and_thread()

        self.assertTrue(state["paired"])
        self.assertTrue(state["refreshed"])
        self.assertFalse(state["raw_open"])

    def test_theme_menu_stabilizes_inside_observe_and_reopens_on_dismissal(self):
        suite = self._make_suite(types.SimpleNamespace())
        calls = {"theme_menu": 0, "clicks": 0}
        state = {"menu_open": True, "action": "Light mode"}

        def fake_theme_menu(phase, expected=None, previous_bounds=None, **_kw):
            calls["theme_menu"] += 1
            state["menu_open"] = True
            if expected in ("Light mode", "Dark mode"):
                state["action"] = expected
            return (
                state["action"],
                {"x": 338, "y": 66, "width": 44, "height": 36},
                {"snapshot_id": f"snap-{calls['theme_menu']}"},
                {"id": "theme-row", "bounds": {"x": 200, "y": 220, "width": 160, "height": 40}},
            )

        def fake_click(selector=None, *, id=None, snapshot_id=None, settle="off"):
            raise AssertionError(f"Theme row should use pointer.click, not element.click: {selector}")

        def fake_action(command, params=None):
            if command == "pointer.click":
                calls["clicks"] += 1
                # First pointer.click is dismiss tap above composer; second is theme row attempt 1 (503).
                if calls["clicks"] == 2:
                    state["menu_open"] = False
                    raise StubClientError(503, "backend_failed", "UIMenu dismissed")
                state["menu_open"] = False
            return {"ok": True}

        suite.ui = types.SimpleNamespace(click=fake_click, screenshot=lambda: {"ok": True})
        suite.theme_menu = fake_theme_menu
        suite.found = lambda *a, **kw: ({"snapshot_id": "c"}, {"id": "c", "bounds": {"x": 16, "y": 760, "width": 340, "height": 44}})
        suite.action = fake_action
        suite.tree = lambda: {
            "snapshot_id": "t", "foreground_app": BUNDLE, "truncated": False,
            "nodes": [make_node("n", label="New chat")] if state["menu_open"] else [],
        }
        suite.open_settings = lambda **_kw: None
        suite.tap = lambda *a, **kw: None
        suite.chat_tab = lambda: None
        suite.store_ready = False
        suite.need_store = lambda: None
        suite.dismiss_system_alert_if_present = lambda: False

        with mock.patch.object(kirabot_mod, "sleep", lambda _s: None):
            suite.theme()

        # Dismiss tap + failed theme attempt 1 + two successful theme toggles = 4 pointer.clicks.
        self.assertGreaterEqual(calls["clicks"], 4)
        self.assertGreaterEqual(calls["theme_menu"], 5)

        # With store_ready=True, theme() cold-restarts after EACH toggle (mirroring upstream theme.yaml)
        # so both Dark->Light and Light->Dark persistence are verified on a fresh UINavigationBar.
        cold_state = {"restarts": 0, "keychain_checks": 0, "phases": [], "menu_open": True, "action": "Light mode"}
        suite2 = self._make_suite(types.SimpleNamespace())

        def fake_cold_theme_menu(phase, expected=None, previous_bounds=None, **_kw):
            cold_state["phases"].append((phase, expected))
            cold_state["menu_open"] = True
            if expected in ("Light mode", "Dark mode"):
                cold_state["action"] = expected
            return (
                cold_state["action"],
                {"x": 338, "y": 66, "width": 44, "height": 36},
                {"snapshot_id": f"cold-{len(cold_state['phases'])}"},
                {"id": "theme-row", "bounds": {"x": 200, "y": 220, "width": 160, "height": 40}},
            )

        suite2.ui = types.SimpleNamespace(click=fake_click, screenshot=lambda: {"ok": True})
        suite2.theme_menu = fake_cold_theme_menu
        suite2.found = lambda *a, **kw: ({"snapshot_id": "c"}, {"id": "c", "bounds": {"x": 16, "y": 760, "width": 340, "height": 44}})
        suite2.action = lambda cmd, params=None: (cold_state.update(menu_open=False) or {"ok": True}) if cmd == "pointer.click" else {"ok": True}
        suite2.tree = lambda: {
            "snapshot_id": "t", "foreground_app": BUNDLE, "truncated": False,
            "nodes": [make_node("n", label="New chat")] if cold_state["menu_open"] else [],
        }
        suite2.restart = lambda: cold_state.update(restarts=cold_state["restarts"] + 1)
        suite2.keychain_store = lambda: cold_state.update(keychain_checks=cold_state["keychain_checks"] + 1)
        suite2.open_settings = lambda **_kw: None
        suite2.tap = lambda *a, **kw: None
        suite2.chat_tab = lambda: None
        suite2.store_ready = True
        suite2.need_store = lambda: None
        suite2.dismiss_system_alert_if_present = lambda: False

        with mock.patch.object(kirabot_mod, "sleep", lambda _s: None):
            suite2.theme()

        self.assertEqual(cold_state["restarts"], 2)
        self.assertEqual(cold_state["keychain_checks"], 2)
        self.assertEqual(
            cold_state["phases"],
            [("initial", None), ("dismiss_reopen", "Light mode"), ("cold_readback", "Dark mode"), ("light_to_dark", "Light mode")],
        )
        self.assertTrue(suite2.menu_transitions["dark_to_light"]["verified_via_cold_restart"])
        self.assertTrue(suite2.menu_transitions["light_to_dark"]["verified_via_cold_restart"])

    def test_new_chat_prefers_chat_new_and_reopens_menu_when_dismissed(self):
        # Part A: populated chat exposes chat.new -> taps chat.new directly without opening shell.more.
        taps = []
        state = {"has_chat_new": True}
        suite = self._make_suite(types.SimpleNamespace())
        suite.tree = lambda: {
            "snapshot_id": "s", "foreground_app": BUNDLE, "truncated": False,
            "nodes": (
                [make_node("cn", aid="chat.new", label="New chat")] if state["has_chat_new"] else []
            ) + [make_node("comp", aid="chat.composer.input", label="Message Kira", role="textfield")],
        }

        def fake_tap(identifier=None, label=None, **_kw):
            taps.append(identifier or label)
            if identifier == "chat.new":
                state["has_chat_new"] = False

        suite.tap = fake_tap
        suite.reopen_menu = lambda: (_ for _ in ()).throw(AssertionError("Should not open menu when chat.new exists"))
        with mock.patch.object(kirabot_mod, "sleep", lambda _s: None):
            suite.new_chat()
        self.assertEqual(taps, ["chat.new"])

        # Part B: empty chat without chat.new uses tap_menu_item pointer.click from reopen_menu() and retries 503.
        menu_state = {"reopens": 0, "clicks": 0, "menu_open": False}

        class FakeMenuUI:
            def screenshot(self):
                return {"ok": True}

            def click(self, selector=None, *, id=None, snapshot_id=None, settle="off"):
                raise AssertionError(f"Menu item should use pointer.click, not element.click: {selector}")

            def action(self, command, params=None, timeout=80):
                if command == "pointer.click":
                    menu_state["clicks"] += 1
                    if menu_state["clicks"] == 1:
                        menu_state["menu_open"] = False
                        raise StubClientError(503, "backend_failed", "menu animated")
                    menu_state["menu_open"] = False
                    return {"ok": True}
                nodes = [make_node("comp", aid="chat.composer.input", label="Message Kira", role="textfield")]
                if menu_state["menu_open"]:
                    nodes.extend([
                        make_node("nc", aid="menu.new-chat", label="New chat"),
                        make_node("st", aid="nav.settings", label="Settings"),
                    ])
                return {"snapshot_id": f"m-{menu_state['reopens']}", "foreground_app": BUNDLE,
                        "truncated": False, "nodes": nodes}

        suite2 = self._make_suite(FakeMenuUI())

        def fake_reopen():
            menu_state["reopens"] += 1
            menu_state["menu_open"] = True
            return (
                {"snapshot_id": f"menu-{menu_state['reopens']}", "foreground_app": BUNDLE, "truncated": False,
                 "nodes": [
                     make_node("nc", aid="menu.new-chat", label="New chat"),
                     make_node("st", aid="nav.settings", label="Settings"),
                 ]},
                make_node("st", aid="nav.settings", label="Settings"),
            )

        suite2.reopen_menu = fake_reopen
        with mock.patch.object(kirabot_mod, "sleep", lambda _s: None):
            suite2.new_chat()
        self.assertEqual(menu_state["reopens"], 2)
        self.assertEqual(menu_state["clicks"], 2)

    def test_select_model_provider_short_circuits_and_checks_sibling_absence(self):
        state = {"selected": "OpenAI", "menu_open": False, "clicks": [], "pointer_clicks": []}

        class FakeUI:
            def screenshot(self):
                return {"ok": True}

            def click(self, selector=None, *, id=None, snapshot_id=None, settle="off"):
                aid = (selector or {}).get("accessibility_id")
                lbl = (selector or {}).get("label")
                state["clicks"].append(aid or lbl)
                if aid == "model.provider":
                    state["menu_open"] = True
                return {"ok": True}

            def action(self, command, params=None, timeout=80):
                if command == "pointer.click":
                    state["pointer_clicks"].append((params["x"], params["y"]))
                    state["selected"] = "Gemini"
                    state["menu_open"] = False
                    return {"ok": True}
                nodes = [make_node("mp", aid="model.provider", label=f"{state['selected']}, Change provider")]
                if state["menu_open"]:
                    # Native UIMenu rows have empty accessibility_id, matching by label fallback.
                    nodes.extend([
                        make_node("opt-openai", label="OpenAI"),
                        make_node("opt-anthropic", label="Anthropic"),
                        make_node("opt-gemini", label="Gemini", bounds={"x": 100, "y": 300, "width": 180, "height": 44}),
                        make_node("opt-compat", label="OpenAI-compatible"),
                    ])
                return {"snapshot_id": "s", "foreground_app": BUNDLE, "truncated": False, "nodes": nodes}

        suite = self._make_suite(FakeUI())
        with mock.patch.object(kirabot_mod, "sleep", lambda _s: None):
            # Already OpenAI -> must short-circuit with zero clicks (never hang on absent("OpenAI")).
            suite.select_model_provider("openai", "OpenAI")
            self.assertEqual(state["clicks"], [])
            # Switching to Gemini opens dropdown, pointer-clicks Gemini center, verifies sibling absence, confirms label.
            suite.select_model_provider("gemini", "Gemini")
            self.assertEqual(state["clicks"], ["model.provider"])
            self.assertEqual(state["pointer_clicks"], [(190, 322)])
            self.assertEqual(state["selected"], "Gemini")

    def test_open_tab_short_circuits_when_already_selected_and_fails_on_wrong_tab(self):
        # Part A: already selected -> zero clicks.
        clicks = []
        suite = self._make_suite(types.SimpleNamespace(click=lambda **kw: clicks.append(kw) or {"ok": True}))
        suite.dismiss_system_alert_if_present = lambda: False
        suite.tree = lambda: {
            "snapshot_id": "s", "foreground_app": BUNDLE, "truncated": False,
            "nodes": [make_node("tab-chat", aid="nav.chat", label="Chats", selected=True)],
        }
        with mock.patch.object(kirabot_mod, "sleep", lambda _s: None):
            suite.open_tab("nav.chat", "Chats")
        self.assertEqual(clicks, [])

        # Part B: tab never becomes selected -> raises AssertionError instead of silent return.
        suite2 = self._make_suite(types.SimpleNamespace(click=lambda **kw: clicks.append(kw) or {"ok": True}))
        suite2.dismiss_system_alert_if_present = lambda: False
        suite2.tree = lambda: {
            "snapshot_id": "s", "foreground_app": BUNDLE, "truncated": False,
            "nodes": [
                make_node("tab-chat", aid="nav.chat", label="Chats", selected=False),
                make_node("tab-mem", aid="nav.memory", label="Memory", selected=True),
            ],
        }
        clock = [0.0]

        def fake_monotonic():
            clock[0] += 2.5
            return clock[0]

        with mock.patch.object(kirabot_mod, "sleep", lambda _s: None), \
             mock.patch.object(kirabot_mod, "monotonic", fake_monotonic):
            with self.assertRaises(AssertionError):
                suite2.open_tab("nav.chat", "Chats")
        self.assertEqual(len(clicks), 3)

    def test_tap_stabilizes_bounds_after_409_stale_snapshot(self):
        state = {"clicks": 0, "stabilized": 0}

        class FakeUI:
            def click(self, selector=None, *, id=None, snapshot_id=None, settle="off"):
                state["clicks"] += 1
                if state["clicks"] <= 3:
                    raise StubClientError(409, "stale_snapshot", "animating")
                return {"ok": True}

            def action(self, command, params=None, timeout=80):
                return {
                    "snapshot_id": f"s-{state['clicks']}",
                    "foreground_app": BUNDLE,
                    "truncated": False,
                    "nodes": [make_node("btn", aid="model.save", label="Save provider")],
                }

        suite = self._make_suite(FakeUI())
        orig_stable = suite._wait_bounds_stable

        def tracked_stable(*args, **kwargs):
            state["stabilized"] += 1
            return orig_stable(*args, **kwargs)

        suite._wait_bounds_stable = tracked_stable
        with mock.patch.object(kirabot_mod, "sleep", lambda _s: None):
            suite.tap("model.save", "Save provider")

        self.assertEqual(state["clicks"], 4)
        self.assertGreaterEqual(state["stabilized"], 3)

    def test_chat_actions_dismisses_keyboard_and_agents_scrolls_cancel(self):
        # Part A: chat_actions dismisses keyboard via chat.composer.voice -> voice.close (zero scroll)
        # when chat.actions is hidden behind keyboardVisible.
        scroll_calls = []
        state = {
            "keys_up": True, "in_voice": False, "sheet_open": False,
            "renamed": False, "pinned": False, "empty_chat": False, "new_chat_calls": 0, "title": "Chat",
        }

        class FakeDevice:
            def __init__(self, _ui):
                pass

            def scroll(self, target, **kw):
                scroll_calls.append((target, kw))
                if target == "#machines.pair.cancel":
                    state["cancel_scrolled"] = True

        class FakeChatUI:
            def click(self, selector=None, *, id=None, snapshot_id=None, settle="off"):
                aid = (selector or {}).get("accessibility_id")
                if aid == "chat.composer.voice":
                    state["in_voice"] = True
                    state["keys_up"] = False
                elif aid == "voice.close":
                    state["in_voice"] = False
                elif aid == "chat.actions":
                    state["sheet_open"] = True
                elif aid == "chat.actions.rename":
                    state["renamed"] = True
                elif aid == "chat.actions.pin":
                    state["pinned"] = True
                elif aid == "chat.actions.close":
                    state["sheet_open"] = False
                return {"ok": True}

            def action(self, command, params=None, timeout=80):
                if command == "text.insert":
                    state["title"] += params["text"]
                    return {"ok": True}
                if state["in_voice"]:
                    nodes = [make_node("vc", aid="voice.close", label="Back")]
                    return {"snapshot_id": "s-voice", "foreground_app": BUNDLE, "truncated": False, "nodes": nodes}
                nodes = [
                    make_node("comp", aid="chat.composer.input", label="Message Kira", role="textfield"),
                    make_node("voice", aid="chat.composer.voice", label="Voice"),
                    make_node("reply", label="Fixture complete chat", role="text"),
                ]
                if state["keys_up"]:
                    nodes.append(make_node("k1", label="a", role="key", bounds={"x": 10, "y": 650, "width": 32, "height": 44}))
                else:
                    nodes.append(make_node("ca", aid="chat.actions", label="Chat options"))
                if state["sheet_open"]:
                    nodes.extend([
                        make_node("ca-title", aid="chat.actions.title", label="Chat name", role="textfield", value=state["title"]),
                        make_node("ca-rename", aid="chat.actions.rename", label="Rename", enabled=not state["renamed"]),
                        make_node("ca-pin", aid="chat.actions.pin", label="Unpin chat" if state["pinned"] else "Pin chat"),
                        make_node("ca-close", aid="chat.actions.close", label="Done"),
                    ])
                if state["renamed"] and state["empty_chat"]:
                    nodes.append(make_node("ren", label="Kira fixture renamed chat", role="text"))
                return {"snapshot_id": "s", "foreground_app": BUNDLE, "truncated": False, "nodes": nodes}

        suite = self._make_suite(FakeChatUI())
        suite.store_ready = True
        suite.provider_ready = True

        def fake_new_chat():
            state["new_chat_calls"] += 1
            state["empty_chat"] = True

        suite.new_chat = fake_new_chat
        suite.send = lambda _t: state.update(empty_chat=False)
        with mock.patch.object(kirabot_mod, "Device", FakeDevice), \
             mock.patch.object(kirabot_mod, "sleep", lambda _s: None):
            suite.chat_actions()

        self.assertEqual(scroll_calls, [])
        self.assertFalse(state["keys_up"])
        self.assertTrue(state["renamed"])
        self.assertTrue(state["pinned"])
        self.assertEqual(state["new_chat_calls"], 2)

        # Part B: agents scrolls #machines.pair.cancel and retries until machines.pair.address disappears.
        pair_state = {"open": False, "cancel_taps": 0}

        class FakeAgentUI:
            def click(self, selector=None, *, id=None, snapshot_id=None, settle="off"):
                aid = (selector or {}).get("accessibility_id")
                if aid == "machines.add":
                    pair_state["open"] = True
                elif aid == "machines.pair.cancel":
                    pair_state["cancel_taps"] += 1
                    if pair_state["cancel_taps"] >= 2:
                        pair_state["open"] = False
                return {"ok": True}

            def action(self, command, params=None, timeout=80):
                nodes = [
                    make_node("nav-a", aid="nav.machines", label="Agents", selected=True),
                    make_node("add", aid="machines.add", label="Pair machine"),
                    make_node("res", label="Fixture received t3_status result", role="text"),
                ]
                if pair_state["open"]:
                    nodes.extend([
                        make_node("addr", aid="machines.pair.address", role="textfield"),
                        make_node("cancel", aid="machines.pair.cancel", label="Cancel"),
                    ])
                return {"snapshot_id": "s", "foreground_app": BUNDLE, "truncated": False, "nodes": nodes}

        opts2 = types.SimpleNamespace(bundle_id=BUNDLE, agent_thread=None)
        suite2 = kirabot_mod.Suite(FakeAgentUI(), opts2, {})
        suite2.store_ready = True
        suite2.provider_ready = True
        suite2.chat_tab = lambda: None
        suite2.new_chat = lambda: None
        suite2.send = lambda _t: None
        suite2.count = lambda *_a, **_kw: None
        suite2.restart = lambda: None
        clock = [0.0]

        def fake_monotonic():
            clock[0] += 3.5
            return clock[0]

        with mock.patch.object(kirabot_mod, "Device", FakeDevice), \
             mock.patch.object(kirabot_mod, "sleep", lambda _s: None), \
             mock.patch.object(kirabot_mod, "monotonic", fake_monotonic):
            suite2.agents()

        self.assertEqual(pair_state["cancel_taps"], 2)
        self.assertTrue(any(call[0] == "#machines.pair.cancel" for call in scroll_calls))

    def test_secure_field_exits_settings_and_open_tab_pops_back_if_stuck_in_settings(self):
        # Regression for Investigation 29 (47642241765): secure_field() must leave Settings via
        # shell.back + chat_tab(), and open_tab() must defensively pop shell.back if nav.* is hidden.
        taps = []
        chat_tabs = []
        suite = self._make_suite(types.SimpleNamespace())
        suite.restart = lambda: None
        suite.open_settings = lambda: None
        suite.select_model_provider = lambda *_a: None
        suite.text = lambda *_a, **_kw: None
        suite.enter_fixture_key = lambda *_a: None
        suite.absent = lambda *_a, **_kw: None
        suite.chat_tab = lambda: chat_tabs.append(True)
        suite.tap = lambda identifier=None, label=None, **_kw: taps.append(identifier or label)
        found_calls = {"save": 0}

        def fake_found(identifier=None, label=None, *, enabled=False, **_kw):
            if identifier == "model.save":
                found_calls["save"] += 1
                return ({"snapshot_id": "s"}, {"id": "s", "enabled": (found_calls["save"] > 1)})
            return ({"snapshot_id": "s"}, {"id": "x", "enabled": True})

        suite.found = fake_found

        class FakeDevice:
            def __init__(self, _ui):
                pass

            def scroll(self, _target):
                return None

        with mock.patch.object(kirabot_mod, "Device", FakeDevice):
            suite.secure_field()

        self.assertIn("model.cancel", taps)
        self.assertEqual(taps[-1], "shell.back")
        self.assertEqual(len(chat_tabs), 1)

        # Defensive open_tab guard: starts on Settings screen (shell.back visible, nav.machines absent).
        nav_state = {"in_settings": True, "tab": "chat"}

        class FakeNavUI:
            def click(self, selector=None, *, id=None, snapshot_id=None, settle="off"):
                aid = (selector or {}).get("accessibility_id")
                if aid == "shell.back":
                    nav_state["in_settings"] = False
                elif aid == "nav.machines":
                    nav_state["tab"] = "agents"
                return {"ok": True}

            def action(self, command, params=None, timeout=80):
                if nav_state["in_settings"]:
                    nodes = [
                        make_node("bk", aid="shell.back", label="Back"),
                        make_node("ms", aid="settings.models", label="Model setup"),
                    ]
                else:
                    nodes = [
                        make_node("na", aid="nav.machines", label="Agents", selected=(nav_state["tab"] == "agents")),
                        make_node("nc", aid="nav.chat", label="Chats", selected=(nav_state["tab"] == "chat")),
                    ]
                return {"snapshot_id": "s", "foreground_app": BUNDLE, "truncated": False, "nodes": nodes}

        suite2 = self._make_suite(FakeNavUI())
        with mock.patch.object(kirabot_mod, "sleep", lambda _s: None):
            suite2.open_tab("nav.machines", "Agents")
        self.assertFalse(nav_state["in_settings"])
        self.assertEqual(nav_state["tab"], "agents")

    def test_theme_menu_and_provider_picker_do_not_toggle_already_open_menu(self):
        # Regression for Investigation 29: when the menu/picker is already open, neither theme_menu()
        # nor select_model_provider() clicks the toggle anchor again.
        anchor_clicks = []
        item_clicks = []

        class FakeThemeUI:
            def click(self, selector=None, *, id=None, snapshot_id=None, settle="off"):
                if (selector or {}).get("accessibility_id") == "shell.more":
                    anchor_clicks.append(selector)
                return {"ok": True}

            def action(self, command, params=None, timeout=80):
                nodes = [
                    make_node("m", aid="shell.more", label="More options", bounds={"x": 338, "y": 66, "width": 44, "height": 36}),
                    make_node("n1", label="New chat", bounds={"x": 200, "y": 130, "width": 160, "height": 40}),
                    make_node("n2", label="Settings", bounds={"x": 200, "y": 174, "width": 160, "height": 40}),
                    make_node("n3", label="Light mode", bounds={"x": 200, "y": 218, "width": 160, "height": 40}),
                ]
                return {"snapshot_id": "s", "foreground_app": BUNDLE, "truncated": False, "nodes": nodes}

        suite = self._make_suite(FakeThemeUI())
        with mock.patch.object(kirabot_mod, "sleep", lambda _s: None):
            action, _, _, _ = suite.theme_menu("dark_to_light", "Light mode", {"x": 338, "y": 66, "width": 44, "height": 36})
        self.assertEqual(action, "Light mode")
        self.assertEqual(anchor_clicks, [])

        # Provider picker already open -> pointer-clicks OpenAI-compatible directly without toggling model.provider.
        picker_state = {"selected": "OpenAI", "open": True}
        pointer_clicks = []

        class FakePickerUI:
            def screenshot(self):
                return {"ok": True}

            def click(self, selector=None, *, id=None, snapshot_id=None, settle="off"):
                item_clicks.append(selector)
                return {"ok": True}

            def action(self, command, params=None, timeout=80):
                if command == "pointer.click":
                    pointer_clicks.append((params["x"], params["y"]))
                    picker_state["selected"] = "OpenAI-compatible"
                    picker_state["open"] = False
                    return {"ok": True}
                nodes = [make_node("mp", aid="model.provider", label=f"{picker_state['selected']}, Change provider")]
                if picker_state["open"]:
                    nodes.extend([
                        make_node("p1", label="OpenAI"),
                        make_node("p2", label="Anthropic"),
                        make_node("p3", label="OpenAI-compatible", bounds={"x": 120, "y": 360, "width": 200, "height": 40}),
                    ])
                return {"snapshot_id": "s", "foreground_app": BUNDLE, "truncated": False, "nodes": nodes}

        suite2 = self._make_suite(FakePickerUI())
        with mock.patch.object(kirabot_mod, "sleep", lambda _s: None):
            suite2.select_model_provider("compatible", "OpenAI-compatible")
        self.assertEqual(item_clicks, [])
        self.assertEqual(pointer_clicks, [(220, 380)])

    def test_lifecycle_retries_transient_503_and_run_records_sanitized_frames(self):
        attempts = {"status": 0, "terminate": 0, "launch": 0}

        class FakeLifecycleUI:
            def action(self, command, params=None, timeout=80):
                if command == "app.status":
                    attempts["status"] += 1
                    if attempts["status"] == 1:
                        raise StubClientError(503, "backend_failed", "busy")
                    return {"running": attempts["terminate"] == 0, "process_ids": [101]}
                if command == "app.terminate":
                    attempts["terminate"] += 1
                    if attempts["terminate"] == 1:
                        raise StubClientError(503, "backend_failed", "busy")
                    return {"ok": True}
                if command == "app.launch":
                    attempts["launch"] += 1
                    if attempts["launch"] == 1:
                        raise StubClientError(503, "backend_failed", "busy")
                    return {"ok": True}
                return {"ok": True}

        suite = self._make_suite(FakeLifecycleUI())
        suite.found = lambda *_a, **_kw: ({"snapshot_id": "s"}, {"id": "x"})
        suite.dismiss_onboarding_if_present = lambda: False
        suite.dismiss_system_alert_if_present = lambda timeout=1.5: False
        with mock.patch.object(kirabot_mod, "sleep", lambda _s: None):
            suite.reset_shell()
        self.assertGreaterEqual(attempts["status"], 2)
        self.assertEqual(attempts["terminate"], 2)
        self.assertEqual(attempts["launch"], 2)

        # Verify run() records sanitized frames & fixed-token details without leaking UI text.
        err = StubClientError(
            503,
            "backend_failed",
            "SECRET_UI_TEXT_MUST_NOT_APPEAR",
            payload={"error": {"details": {
                "operation": "native_focus",
                "stage": "native-focus-identity",
                "backend_reason": "not_text|k=other",
                "reason": "bounds changed with secret value",
            }}},
        )

        def fail_case():
            raise err

        suite.run("provider", fail_case)
        entry = suite.results["provider"]
        self.assertEqual(entry["status"], "verification-error")
        self.assertEqual(entry["http_status"], 503)
        self.assertEqual(entry["error_code"], "backend_failed")
        self.assertEqual(entry["backend_operation"], "native_focus")
        self.assertEqual(entry["backend_stage"], "native-focus-identity")
        self.assertEqual(entry["backend_reason"], "not_text|k=other")
        self.assertNotIn("stale_reason", entry)  # spaces/arbitrary text rejected by regex
        self.assertNotIn("SECRET_UI_TEXT", str(entry))
        self.assertTrue(any(f.startswith("run:") for f in entry["suite_frames"]))

    def test_keyed_provider_and_native_fixture_fill_plain_fields_before_secure_key(self):
        order = []

        class FakeDevice:
            def __init__(self, _ui):
                pass

            def scroll(self, _target):
                return None

        opts = types.SimpleNamespace(
            bundle_id=BUNDLE,
            fixture_control="http://127.0.0.1:8765",
            base_url="http://127.0.0.1:8765/v1",
        )
        suite = kirabot_mod.Suite(types.SimpleNamespace(), opts, {})
        suite.store_ready = True
        suite.open_settings = lambda: None
        suite.tap = lambda *_a, **_kw: None
        suite.select_model_provider = lambda *_a: None
        suite.absent = lambda *_a, **_kw: None
        suite.chat_tab = lambda: None
        suite.text = lambda identifier, *_a, **_kw: order.append(f"text:{identifier}")
        suite.enter_fixture_key = lambda *_a: order.append("secure:key")

        with mock.patch.object(kirabot_mod, "Device", FakeDevice):
            suite.provider(keyed=True)
        self.assertEqual(
            order,
            ["text:model.endpoint", "text:model.id", "text:model.transcription", "secure:key"],
        )

        order.clear()
        with mock.patch.object(kirabot_mod, "Device", FakeDevice):
            suite.configure_native_fixture("OpenAI", live=True)
        self.assertEqual(order, ["text:model.id", "text:model.voice", "secure:key"])

    def test_dismiss_chat_keyboard_handles_empty_chat_and_tap_menu_node_recovers_screenshot(self):
        # Part A: empty chat with keyboard up and no shell.more dismisses via empty-canvas tap
        # and swallows RuntimeError if scroll("#chat.actions") fails.
        state = {"keys_up": True, "pointer_clicks": [], "screenshots": 0}

        class FakeEmptyChatUI:
            def screenshot(self):
                state["screenshots"] += 1
                return {"ok": True}

            def action(self, command, params=None, timeout=80):
                if command == "pointer.click":
                    state["pointer_clicks"].append((params["x"], params["y"]))
                    state["keys_up"] = False
                    return {"ok": True}
                nodes = [make_node("comp", aid="chat.composer.input", label="Message Kira",
                                   role="textfield", bounds={"x": 16, "y": 500, "width": 360, "height": 44})]
                if state["keys_up"]:
                    nodes.append(make_node("k1", label="a", role="key", bounds={"x": 10, "y": 650, "width": 32, "height": 44}))
                return {"snapshot_id": "s", "foreground_app": BUNDLE, "truncated": False, "nodes": nodes}

        suite = self._make_suite(FakeEmptyChatUI())
        with mock.patch.object(kirabot_mod, "sleep", lambda _s: None):
            self.assertTrue(suite.dismiss_chat_keyboard_if_up())
        self.assertEqual(len(state["pointer_clicks"]), 1)
        self.assertEqual(state["screenshots"], 1)

        # Part B: if keys stay up and chat.actions does not exist on an empty chat,
        # Device.scroll("#chat.actions") RuntimeError is caught cleanly (returns False).
        class FakeStuckKeyboardUI:
            def screenshot(self):
                return {"ok": True}

            def action(self, command, params=None, timeout=80):
                if command == "pointer.click":
                    return {"ok": True}
                return {
                    "snapshot_id": "s", "foreground_app": BUNDLE, "truncated": False,
                    "nodes": [
                        make_node("comp", aid="chat.composer.input", label="Message Kira",
                                  role="textfield", bounds={"x": 16, "y": 500, "width": 360, "height": 44}),
                        make_node("k1", label="a", role="key", bounds={"x": 10, "y": 650, "width": 32, "height": 44}),
                    ],
                }

        class FailingScrollDevice:
            def __init__(self, _ui):
                pass

            def scroll(self, *_a, **_kw):
                raise RuntimeError("chat.actions not found on empty chat")

        suite2 = self._make_suite(FakeStuckKeyboardUI())
        with mock.patch.object(kirabot_mod, "Device", FailingScrollDevice), \
             mock.patch.object(kirabot_mod, "sleep", lambda _s: None):
            self.assertFalse(suite2.dismiss_chat_keyboard_if_up())

        # Part C: _tap_menu_node re-initializes screenshot geometry once on HTTP 422.
        retry_state = {"screenshots": 0, "clicks": 0}

        class FakeMenuRetryUI:
            def screenshot(self):
                retry_state["screenshots"] += 1
                return {"ok": True}

            def action(self, command, params=None, timeout=80):
                if command == "pointer.click":
                    retry_state["clicks"] += 1
                    if retry_state["clicks"] == 1:
                        raise StubClientError(422, "capture_uninitialized", "need screenshot")
                    return {"ok": True}
                raise AssertionError(f"Unexpected command {command}")

        suite3 = self._make_suite(FakeMenuRetryUI())
        suite3._tap_menu_node(make_node("row", label="Light mode", bounds={"x": 100, "y": 200, "width": 160, "height": 40}))
        self.assertEqual(retry_state["screenshots"], 2)
        self.assertEqual(retry_state["clicks"], 2)

    def test_record_voice_message_focuses_unfocused_transcript_and_clears_restored_draft(self):
        # Regression for Investigation 41 (47650336409): unfocused BasicTextField omits value
        # (simax privacy=2) until tapped; failures and launch()/found() must discard restored drafts.
        state = {"phase": "idle", "transcript_focused": False, "played": False, "discarded_review": 0}
        counts = {
            "transcription.offline": 0,
            "transcription.wav": 0,
            "transcription.tone733": 0,
            "voice.transcript_echo": 0,
        }

        class FakeVoiceUI:
            def click(self, selector=None, *, id=None, snapshot_id=None, settle="off"):
                aid = (selector or {}).get("accessibility_id")
                if aid == "chat.composer.record":
                    state["phase"] = "recording"
                elif aid == "chat.voice.discard":
                    state["phase"] = "idle"
                elif aid == "chat.voice.stop":
                    state["phase"] = "failure"
                    counts["transcription.offline"] += 1
                elif aid == "chat.voice.retry":
                    state["phase"] = "review"
                    counts["transcription.wav"] += 1
                    counts["transcription.tone733"] += 1
                elif aid == "chat.voice.transcript":
                    state["transcript_focused"] = True
                elif aid == "chat.voice.review.discard":
                    state["discarded_review"] += 1
                    state["phase"] = "idle"
                elif aid == "chat.voice.send":
                    state["phase"] = "sent"
                    counts["voice.transcript_echo"] += 1
                elif aid == "chat.message.voice.play":
                    state["played"] = True
                return {"ok": True}

            def action(self, command, params=None, timeout=80):
                if command != "tree.snapshot":
                    return {"ok": True}
                nodes = [
                    make_node("composer", aid="chat.composer.input", label="Message Kira", role="textfield"),
                    make_node("rec", aid="chat.composer.record", label="Record a voice message"),
                ]
                if state["phase"] == "recording":
                    nodes.extend([
                        make_node("status", aid="chat.voice.status", label="0:01", role="text"),
                        make_node("discard", aid="chat.voice.discard", label="Discard"),
                        make_node("stop", aid="chat.voice.stop", label="Stop"),
                    ])
                elif state["phase"] == "failure":
                    nodes.extend([
                        make_node("fail", aid="chat.voice.failure", label="Offline", role="text"),
                        make_node("retry", aid="chat.voice.retry", label="Retry"),
                    ])
                elif state["phase"] == "review":
                    # Value is redacted (empty) until focused via tap("chat.voice.transcript").
                    val = "Kira fixture audio transcript" if state["transcript_focused"] else None
                    nodes.extend([
                        make_node("tr", aid="chat.voice.transcript", label="", value=val, role="textfield"),
                        make_node("rdisc", aid="chat.voice.review.discard", label="Discard"),
                        make_node("send", aid="chat.voice.send", label="Send"),
                    ])
                elif state["phase"] == "sent":
                    nodes.extend([
                        make_node("echo", label="Fixture received reviewed voice transcript", role="text"),
                        make_node("play", aid="chat.message.voice.play", label="Play"),
                    ])
                return {"snapshot_id": state["phase"], "foreground_app": BUNDLE, "truncated": False, "nodes": nodes}

        opts = types.SimpleNamespace(bundle_id=BUNDLE, microphone_socket=None)
        suite = kirabot_mod.Suite(FakeVoiceUI(), opts, {})
        suite.store_ready = True
        suite.provider_ready = True
        suite.new_chat = lambda: None
        suite.fixture = lambda endpoint="state", *, write=False, native=False: dict(counts)
        with mock.patch.object(kirabot_mod, "sleep", lambda _s: None):
            suite.record_voice_message()

        self.assertTrue(state["transcript_focused"])
        self.assertEqual(state["phase"], "sent")
        self.assertTrue(state["played"])

        # Part B: found() dismisses a restored VoiceDraftSheet overlay when searching for shell.more.
        draft_state = {"draft_open": True, "discard_taps": 0}

        class FakeRestoredDraftUI:
            def click(self, selector=None, *, id=None, snapshot_id=None, settle="off"):
                if (selector or {}).get("accessibility_id") == "chat.voice.review.discard":
                    draft_state["discard_taps"] += 1
                    draft_state["draft_open"] = False
                return {"ok": True}

            def action(self, command, params=None, timeout=80):
                if draft_state["draft_open"]:
                    nodes = [
                        make_node("tr", aid="chat.voice.transcript", label="", role="textfield"),
                        make_node("rd", aid="chat.voice.review.discard", label="Discard"),
                        make_node("sn", aid="chat.voice.send", label="Send"),
                    ]
                else:
                    nodes = [make_node("more", aid="shell.more", label="More options")]
                return {"snapshot_id": "s", "foreground_app": BUNDLE, "truncated": False, "nodes": nodes}

        suite2 = self._make_suite(FakeRestoredDraftUI())
        with mock.patch.object(kirabot_mod, "sleep", lambda _s: None):
            _, node = suite2.found("shell.more", "More options", timeout=5)
        self.assertEqual(node["accessibility_id"], "shell.more")
        self.assertEqual(draft_state["discard_taps"], 1)

    def test_theme_menu_recovers_from_accidental_settings_navigation_and_menu_without_settings(self):
        # Regression for Investigation 41 (47650336409): menu open on KiraRoute.Settings omits
        # "Settings" row; theme_menu must dismiss it, pop shell.back, and reopen on ChatScreen.
        state = {"menu_open": True, "on_settings": True, "pointer_clicks": 0, "back_taps": 0, "more_taps": 0}

        class FakeSettingsMenuUI:
            def screenshot(self):
                return {"ok": True}

            def click(self, selector=None, *, id=None, snapshot_id=None, settle="off"):
                aid = (selector or {}).get("accessibility_id")
                if aid == "shell.back":
                    state["back_taps"] += 1
                    state["on_settings"] = False
                elif aid == "shell.more":
                    state["more_taps"] += 1
                    state["menu_open"] = True
                return {"ok": True}

            def action(self, command, params=None, timeout=80):
                if command == "pointer.click":
                    state["pointer_clicks"] += 1
                    state["menu_open"] = False
                    return {"ok": True}
                nodes = []
                if state["on_settings"]:
                    if state["menu_open"]:
                        nodes.extend([
                            make_node("n1", label="New chat"),
                            make_node("n2", label="Dark mode", bounds={"x": 200, "y": 180, "width": 160, "height": 40}),
                        ])
                    else:
                        nodes.append(make_node("bk", aid="shell.back", label="Back"))
                else:
                    nodes.append(make_node("m", aid="shell.more", label="More options",
                                           bounds={"x": 338, "y": 66, "width": 44, "height": 36}))
                    if state["menu_open"]:
                        nodes.extend([
                            make_node("n1", label="New chat", bounds={"x": 200, "y": 130, "width": 160, "height": 40}),
                            make_node("n2", label="Settings", bounds={"x": 200, "y": 174, "width": 160, "height": 40}),
                            make_node("n3", label="Dark mode", bounds={"x": 200, "y": 218, "width": 160, "height": 40}),
                        ])
                return {"snapshot_id": "s", "foreground_app": BUNDLE, "truncated": False, "nodes": nodes}

        suite = self._make_suite(FakeSettingsMenuUI())
        with mock.patch.object(kirabot_mod, "sleep", lambda _s: None):
            action, _, _, _ = suite.theme_menu("light_to_dark", "Dark mode")

        self.assertEqual(action, "Dark mode")
        self.assertEqual(state["pointer_clicks"], 1)
        self.assertEqual(state["back_taps"], 1)
        self.assertEqual(state["more_taps"], 1)

    def test_dismiss_chat_keyboard_tolerates_503_and_contains_emits_sanitized_diag(self):
        # 503 on tree() inside dismiss_chat_keyboard_if_up() returns False cleanly instead of raising.
        suite = self._make_suite(types.SimpleNamespace())
        suite.tree = lambda: (_ for _ in ()).throw(StubClientError(503, "backend_failed", "busy"))
        self.assertFalse(suite.dismiss_chat_keyboard_if_up())

        # contains() timeout attaches sanitized diagnostics without leaking arbitrary UI labels.
        class FakeDiagUI:
            def action(self, command, params=None, timeout=80):
                if command == "tree.snapshot":
                    return {
                        "snapshot_id": "s",
                        "foreground_app": BUNDLE,
                        "truncated": False,
                        "nodes": [
                            make_node("c1", aid="chat.composer.input", label="SECRET_CHAT_BUBBLE_TEXT", role="textfield"),
                            make_node("k1", label="a", role="key"),
                        ],
                    }
                return {"running": True}

        suite2 = self._make_suite(FakeDiagUI())
        clock = [0.0]

        def fake_monotonic():
            clock[0] += 5.0
            return clock[0]

        with mock.patch.object(kirabot_mod, "sleep", lambda _s: None), \
             mock.patch.object(kirabot_mod, "monotonic", fake_monotonic):
            with self.assertRaises(AssertionError) as ctx:
                suite2.contains("Fixture received t3_status result", timeout=6)
        msg = str(ctx.exception)
        self.assertIn('"has_keys": true', msg)
        self.assertIn('"chat.composer.input"', msg)
        self.assertNotIn("SECRET_CHAT_BUBBLE_TEXT", msg)

    def test_text_append_reads_focused_value_and_verifies_preservation(self):
        state = {"focused": False, "text": "KIRA-QA-CHAT-ACTIONS"}

        class FakeAppendUI:
            def click(self, selector=None, *, id=None, snapshot_id=None, settle="off"):
                if (selector or {}).get("accessibility_id") == "chat.actions.title":
                    state["focused"] = True
                return {"ok": True}

            def action(self, command, params=None, timeout=80):
                if command == "text.insert":
                    state["text"] += params["text"]
                    return {"ok": True}
                if command == "tree.snapshot":
                    # Unfocused Compose BasicTextField omits accessibilityValue until tapped.
                    val = state["text"] if state["focused"] else ""
                    return {
                        "snapshot_id": "s",
                        "foreground_app": BUNDLE,
                        "truncated": False,
                        "nodes": [
                            make_node("t", aid="chat.actions.title", label="Chat name", role="textfield", value=val),
                        ],
                    }
                return {"ok": True}

        suite = self._make_suite(FakeAppendUI())
        with mock.patch.object(kirabot_mod, "sleep", lambda _s: None):
            suite.text("chat.actions.title", "Chat name", " / Kira fixture renamed chat", append=True)
        self.assertEqual(state["text"], "KIRA-QA-CHAT-ACTIONS / Kira fixture renamed chat")

    def test_open_settings_switches_to_memory_tab_and_never_uses_element_click_on_menu(self):
        # 1. open_settings always uses pointer.click on ephemeral UIMenu Settings rows and
        # switches to the lightweight Memory tab on retry instead of calling element.click.
        os_state = {"tab": "chat", "menu": False, "settings": False, "clicks": []}

        class FakeOpenSettingsUI:
            def screenshot(self):
                return {"ok": True}

            def click(self, selector=None, *, id=None, snapshot_id=None, settle="off"):
                aid = (selector or {}).get("accessibility_id")
                lbl = (selector or {}).get("label")
                os_state["clicks"].append(("element", aid, lbl))
                if aid == "nav.memory":
                    os_state["tab"] = "memory"
                    os_state["menu"] = False
                elif aid == "shell.more":
                    os_state["menu"] = True
                elif aid == "nav.settings" or lbl == "Settings":
                    raise AssertionError("open_settings must never call element.click on ephemeral UIMenu Settings row")
                return {"ok": True}

            def action(self, command, params=None, timeout=80):
                if command == "pointer.click":
                    os_state["clicks"].append(("pointer", os_state["tab"], params.get("x"), params.get("y")))
                    os_state["menu"] = False
                    if os_state["tab"] == "memory":
                        os_state["settings"] = True
                    return {"ok": True}
                if command == "tree.snapshot":
                    nodes = []
                    if os_state["settings"]:
                        nodes.append(make_node("m", aid="settings.models", label="Model setup"))
                    else:
                        nodes.extend([
                            make_node("more", aid="shell.more", label="More options",
                                      bounds={"x": 338, "y": 66, "width": 44, "height": 36}),
                            make_node("mem", aid="nav.memory", label="Memory", selected=os_state["tab"] == "memory",
                                      bounds={"x": 140, "y": 800, "width": 60, "height": 40}),
                        ])
                        if os_state["menu"]:
                            nodes.extend([
                                make_node("n1", label="New chat", bounds={"x": 200, "y": 130, "width": 160, "height": 40}),
                                make_node("n2", label="Settings", bounds={"x": 200, "y": 174, "width": 160, "height": 40}),
                            ])
                    return {"snapshot_id": "s", "foreground_app": BUNDLE, "truncated": False, "nodes": nodes}
                return {"ok": True}

        suite = self._make_suite(FakeOpenSettingsUI())
        clock = [0.0]

        def advance_sleep(_s):
            clock[0] += 4.0

        with mock.patch.object(kirabot_mod, "sleep", advance_sleep), \
             mock.patch.object(kirabot_mod, "monotonic", lambda: clock[0]):
            suite.open_settings()
        self.assertTrue(os_state["settings"])
        self.assertEqual(os_state["tab"], "memory")
        self.assertEqual(sum(1 for c in os_state["clicks"] if c[0] == "pointer"), 2)
        self.assertFalse(any(c[0] == "element" and c[2] == "Settings" for c in os_state["clicks"]))

        # 2. theme_menu uses element.click on open_attempts 0..1 and falls back to pointer.click on open_attempt 2.
        tm_state = {"menu": False, "element_clicks": 0}

        class FakeThemeFallbackUI:
            def screenshot(self):
                return {"ok": True}

            def click(self, selector=None, *, id=None, snapshot_id=None, settle="off"):
                tm_state["element_clicks"] += 1
                # Element click fails to open UIMenu after dark->light toggle.
                return {"ok": True}

            def action(self, command, params=None, timeout=80):
                if command == "pointer.click":
                    tm_state["menu"] = True
                    return {"ok": True}
                if command == "tree.snapshot":
                    nodes = [make_node("more", aid="shell.more", label="More options",
                                       bounds={"x": 338, "y": 66, "width": 44, "height": 36})]
                    if tm_state["menu"]:
                        nodes.extend([
                            make_node("n1", label="New chat", bounds={"x": 200, "y": 130, "width": 160, "height": 40}),
                            make_node("n2", label="Settings", bounds={"x": 200, "y": 174, "width": 160, "height": 40}),
                            make_node("n3", label="Dark mode", bounds={"x": 200, "y": 218, "width": 160, "height": 40}),
                        ])
                    return {"snapshot_id": "s", "foreground_app": BUNDLE, "truncated": False, "nodes": nodes}
                return {"ok": True}

        suite2 = self._make_suite(FakeThemeFallbackUI())
        clock2 = [0.0]

        def advance_sleep2(_s):
            clock2[0] += 4.0

        with mock.patch.object(kirabot_mod, "sleep", advance_sleep2), \
             mock.patch.object(kirabot_mod, "monotonic", lambda: clock2[0]):
            action, _, _, _ = suite2.theme_menu("dark_to_light", "Dark mode")
        self.assertEqual(action, "Dark mode")
        self.assertEqual(tm_state["element_clicks"], 2)
        self.assertEqual(suite2.menu_transitions["dark_to_light"]["anchor_click_mode"], "pointer")

    def test_capture_playback_converts_socket_timeout_to_assertion_error(self):
        audio_path = Path(kirabot_mod.__file__).with_name("kirabot_audio.py")
        spec = importlib.util.spec_from_file_location("kirabot_audio_test_mod", audio_path)
        audio_mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(audio_mod)

        class FakeSock:
            def __enter__(self):
                return self

            def __exit__(self, *args):
                return False

            def settimeout(self, _t):
                pass

            def connect(self, _p):
                pass

            def recv(self, _n):
                raise TimeoutError("timed out")

        with mock.patch.object(audio_mod.socket, "socket", return_value=FakeSock()):
            with self.assertRaises(AssertionError) as ctx:
                audio_mod.capture_playback("/tmp/fake.sock", lambda: None, timeout=5)
        self.assertIn("Timed out reading playback", str(ctx.exception))
        self.assertIn("peak_733=", str(ctx.exception))

    def test_kirabot_inv60_fixes_cold_menu_pointer_dismiss_503_and_send_keyboard(self):
        # 1. dismiss_system_alert_if_present swallows transient 503 instead of aborting retry loops.
        suite = self._make_suite(types.SimpleNamespace())
        suite.tree = lambda: (_ for _ in ()).throw(StubClientError(503, "no_app_answers", "busy"))
        self.assertFalse(suite.dismiss_system_alert_if_present(timeout=0.0))

        # 2. send() dismisses raised keyboard and retries contains() when reply pushes prompt above fold.
        send_state = {"dismissed": False, "contains_calls": 0}
        suite2 = self._make_suite(types.SimpleNamespace())
        suite2.text = lambda *_a, **_kw: None
        suite2.tap = lambda *_a, **_kw: None

        def fake_contains(_text, timeout=18):
            send_state["contains_calls"] += 1
            if not send_state["dismissed"]:
                raise AssertionError("Expected app text KIRA-QA-CALC")
            return ({"snapshot_id": "s"}, {"id": "n"})

        suite2.contains = fake_contains
        suite2.dismiss_chat_keyboard_if_up = lambda: send_state.__setitem__("dismissed", True)
        suite2.send("KIRA-QA-CALC")
        self.assertTrue(send_state["dismissed"])
        self.assertEqual(send_state["contains_calls"], 2)

        # 3. restart() resets _pointer_ready and cold_readback prefers pointer on attempt 0.
        suite3 = self._make_suite(types.SimpleNamespace())
        suite3._pointer_ready = True
        suite3.stop = lambda: {101}
        suite3.launch = lambda: None
        suite3._retry_backend = lambda _cmd, _params=None: {"process_ids": [202]}
        suite3.restart()
        self.assertFalse(suite3._pointer_ready)

    def test_reset_shell_retries_transient_launch_failure(self):
        suite = self._make_suite(types.SimpleNamespace())
        calls = {"launch": 0, "stop": 0}
        suite._retry_backend = lambda _cmd, _params=None: {"running": calls["launch"] == 0}
        suite.stop = lambda: calls.__setitem__("stop", calls["stop"] + 1)

        def flaky_launch():
            calls["launch"] += 1
            if calls["launch"] == 1:
                raise AssertionError("Expected one visible app element for shell.more")

        suite.launch = flaky_launch
        with mock.patch.object(kirabot_mod, "sleep", lambda _s: None):
            suite.reset_shell()
        self.assertEqual(calls["launch"], 2)
        self.assertEqual(calls["stop"], 1)

    def test_open_tab_disambiguates_duplicate_nav_title_and_selected_tab(self):
        # Regression for 47689505682 recovery:1553: when already on Memory tab, both the
        # nav bar title "Memory" and the bottom tab bar item can match (hits=2).
        suite = self._make_suite(types.SimpleNamespace())
        clicks = []
        suite.dismiss_system_alert_if_present = lambda: None
        suite.ui = types.SimpleNamespace(click=lambda **kw: clicks.append(kw) or {"result": {"ok": True}})
        suite.tree = lambda: {
            "foreground_app": "dev.kira.app.uitest",
            "truncated": False,
            "nodes": [
                {
                    "id": "e1", "owner_app": "dev.kira.app.uitest", "accessibility_id": "",
                    "role": "text", "label": "Memory", "visible": True, "enabled": True,
                    "bounds": {"x": 20, "y": 64, "width": 120, "height": 34},
                },
                {
                    "id": "e2", "owner_app": "dev.kira.app.uitest", "accessibility_id": "",
                    "role": "tab", "label": "Memory", "visible": True, "enabled": True,
                    "selected": True,
                    "bounds": {"x": 160, "y": 800, "width": 80, "height": 48},
                },
            ],
        }
        with mock.patch.object(kirabot_mod, "sleep", lambda _s: None):
            suite.open_tab("nav.memory", "Memory")
        self.assertEqual(clicks, [])

        # Also verify clicking unselected bottom tab when duplicate hits exist.
        selected = {"ok": False}
        suite.tree = lambda: {
            "foreground_app": "dev.kira.app.uitest",
            "truncated": False,
            "nodes": [
                {
                    "id": "e1", "owner_app": "dev.kira.app.uitest", "accessibility_id": "nav.memory",
                    "role": "text", "label": "Memory", "visible": True, "enabled": True,
                    "bounds": {"x": 20, "y": 64, "width": 120, "height": 34},
                },
                {
                    "id": "e2", "owner_app": "dev.kira.app.uitest", "accessibility_id": "nav.memory",
                    "role": "tab", "label": "Memory", "visible": True, "enabled": True,
                    "selected": selected["ok"],
                    "bounds": {"x": 160, "y": 800, "width": 80, "height": 48},
                },
            ],
        }
        suite._click_node = lambda node, *_a, **_kw: (
            clicks.append(node["id"]), selected.__setitem__("ok", True)
        )
        with mock.patch.object(kirabot_mod, "sleep", lambda _s: None):
            suite.open_tab("nav.memory", "Memory")
        self.assertEqual(clicks, ["e2"])


if __name__ == "__main__":
    unittest.main()
