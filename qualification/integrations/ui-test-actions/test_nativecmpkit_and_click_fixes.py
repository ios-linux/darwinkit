"""Unit tests for Investigation 11 fixes in ios_x86sim.py and nativecmpkit-uita-suite.py."""

import importlib.util
from io import BytesIO
from pathlib import Path
import sys
import types
import unittest
from unittest import mock


def _load_module(name, path, stubs):
    saved = {}
    for k, v in stubs.items():
        saved[k] = sys.modules.get(k)
        sys.modules[k] = v
    try:
        spec = importlib.util.spec_from_file_location(name, path)
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)
        return mod
    finally:
        for k, prev in saved.items():
            if prev is None:
                sys.modules.pop(k, None)
            else:
                sys.modules[k] = prev


class TestIosX86SimHoldClickAndMultiFocus(unittest.TestCase):
    def _load_driver(self):
        class FakeCommandError(Exception):
            def __init__(self, code, message, status=400, details=None):
                super().__init__(message)
                self.code = code
                self.status = status
                self.details = details

        contract = types.ModuleType("contract")
        contract.CommandError = FakeCommandError
        path = Path(__file__).parent / "ios_x86sim.py"
        return _load_module("ios_x86sim_inv11_test", path, {"contract": contract}), FakeCommandError

    def test_pointer_click_with_hold_ms_routes_to_long_press(self):
        mod, cmd_err = self._load_driver()
        driver = object.__new__(mod.X86Sim)
        driver.viewport = (402, 874)
        driver.capture_size = (402, 874)
        driver.direct_tap = False
        calls = []
        driver._run = lambda *args, **kw: calls.append(args) or ""

        res = driver.execute("pointer.click", {"x": 120, "y": 240, "hold_ms": 700})
        self.assertTrue(res["ok"])
        self.assertEqual(calls, [("long-press", "120 240", "--ms", "700", "--after", "none")])

        with self.assertRaises(cmd_err) as ctx:
            driver.execute("pointer.click", {"x": 120, "y": 240, "count": 2, "hold_ms": 700})
        self.assertEqual(ctx.exception.code, "invalid_arguments")
        self.assertEqual(ctx.exception.status, 400)

    def test_native_secure_field_multi_focus_attaches_sanitized_details(self):
        mod, cmd_err = self._load_driver()
        driver = object.__new__(mod.X86Sim)
        driver.native_secure_focus = True
        driver.app_ids = frozenset({"com.example.app"})
        driver.secure_field_ids = frozenset()
        snapshot = {
            "front": ["com.example.app"],
            "elements": [
                {"ref": "e1", "role": "textfield", "focused": True, "app": "com.example.app"},
                {"ref": "e2", "role": "textfield", "focused": True, "app": "com.example.app"},
            ],
        }
        with self.assertRaises(cmd_err) as ctx:
            driver._native_secure_field(snapshot)
        self.assertEqual(ctx.exception.status, 503)
        self.assertEqual(ctx.exception.code, "backend_failed")
        self.assertEqual(
            ctx.exception.details,
            {
                "operation": "native_secure_field",
                "stage": "multiple-focused-fields",
                "backend_reason": "focused_count_2",
            },
        )

    def test_inputui_in_front_zero_does_not_hide_app_or_disable_secure_redaction(self):
        mod, _ = self._load_driver()
        driver = object.__new__(mod.X86Sim)
        driver.device = "qualification"
        driver.app_ids = frozenset({"com.passvault.ios.debug"})
        driver.secure_field_ids = frozenset()
        driver.native_secure_focus = True
        driver.native_details = False
        driver.disable_ocr = True
        driver._native_focus = lambda snap, field, allow_unfocused=False: {"privacy": "secure", "kind": "securefield"}
        driver._snapshot = lambda native_details=False, timeout=30: {
            "phone": "qualification",
            "front": ["com.apple.InputUI", "com.passvault.ios.debug"],
            "elements": [
                {"ref": "e1", "role": "key", "label": "a", "frame": [10, 620, 32, 42],
                 "enabled": True, "focused": False, "app": "com.apple.InputUI", "layer": "app"},
                {"ref": "e2", "role": "textfield", "id": "onboard.confirmPassword", "label": "Confirm",
                 "value": "secret", "frame": [20, 200, 350, 48], "enabled": True, "focused": True,
                 "app": "com.passvault.ios.debug", "layer": "app"},
            ],
        }
        tree = driver._tree({"scope": "active"})
        self.assertEqual(tree["foreground_app"], "com.passvault.ios.debug")
        self.assertEqual(len(tree["nodes"]), 1)
        node = tree["nodes"][0]
        self.assertEqual(node["owner_app"], "com.passvault.ios.debug")
        self.assertTrue(node["password"])
        self.assertEqual(node["label"], "Secure field")
        self.assertEqual(node["value"], "")
        self.assertEqual(node["accessibility_id"], "")

    def test_remote_picker_in_front_zero_does_not_blind_host_app_scope_active(self):
        mod, _ = self._load_driver()
        driver = object.__new__(mod.X86Sim)
        driver.device = "qualification"
        host_bundle = "io.github.apdelrahman1911.nativecmpkit.sample"
        driver.app_ids = frozenset({host_bundle})
        driver.secure_field_ids = frozenset()
        driver.native_secure_focus = False
        driver.native_details = False
        driver.disable_ocr = True
        driver._snapshot = lambda native_details=False, timeout=30: {
            "phone": "qualification",
            "front": ["com.apple.ContactsUI.ContactsViewService", host_bundle],
            "elements": [
                {"ref": "e1", "role": "button", "label": "Cancel", "frame": [16, 62, 64, 44],
                 "enabled": True, "focused": False, "app": "com.apple.ContactsUI.ContactsViewService", "layer": "app"},
                {"ref": "e2", "role": "text", "label": "Contact result: Cancelled", "frame": [20, 260, 280, 24],
                 "enabled": True, "focused": False, "app": host_bundle, "layer": "app"},
            ],
        }
        tree = driver._tree({"scope": "active"})
        self.assertEqual(tree["foreground_app"], host_bundle)
        labels = [n["label"] for n in tree["nodes"]]
        self.assertIn("Contact result: Cancelled", labels)
        self.assertIn("Cancel", labels)
        # Also verify unallowlisted fallback skips remote pickers like photospicker.
        self.assertEqual(
            mod._front_app(["com.apple.mobileslideshow.photospicker", "io.example.host"]),
            "io.example.host",
        )


class TestNativeCmpKitPhoneFixes(unittest.TestCase):
    def _load_suite(self):
        qual_path = Path(__file__).parent / "production/suites/qualification_uita.py"
        qual = _load_module("qualification_uita_inv11_test", qual_path, {})
        suite_path = Path(__file__).parent / "production/suites/nativecmpkit-uita-suite.py"
        return _load_module("nativecmpkit_suite_inv11_test", suite_path, {"qualification_uita": qual})

    def test_navigation_pop_and_webview_scroll_and_route_marker(self):
        mod = self._load_suite()
        _, nav_steps, _ = mod.CASES["navigation-pop-resets-button"]
        self.assertIn(("evidence", "clicked"), nav_steps)

        for name in (
            "webview-load-html",
            "webview-navigation-js",
            "webview-reload",
            "webview-invalid-recovery",
            "webview-javascript-toggle",
        ):
            _, steps, _ = mod.CASES[name]
            idx = steps.index(("tap", mod.WEB_SECOND_BTN))
            self.assertGreater(idx, 0)
            self.assertEqual(steps[idx - 1], ("scroll", mod.WEB_SECOND_BTN))

        for promoted in (
            "share-text", "share-url", "share-file", "share-multiple-files",
            "date-inline", "date-compact", "date-range", "date-wheels", "time-local-24h",
            "showcase-date-time", "photos-picker", "camera",
            "files-save", "files-picker-and-directory", "files-preview",
            "permission-ReadStorage", "permission-WriteStorage", "permission-ReadAudio", "permission-Notification",
            "permission-Camera", "permission-multiple", "permission-RecordAudio",
            "permission-Gallery", "permission-ReadImage", "permission-ReadVideo",
            "permission-FineLocation", "permission-CoarseLocation", "permission-BackgroundLocation",
            "permission-WriteCalendar", "permission-ReadCalendar",
            "permission-ReadContacts", "permission-WriteContacts",
        ):
            self.assertIn(promoted, mod.PHONE_CASES)
            self.assertIsNone(mod.CASES[promoted][2])
        order = list(mod.CASES)
        for dependent in ("files-picker-and-directory", "files-preview", "share-file", "share-multiple-files"):
            self.assertLess(order.index("files-save"), order.index(dependent))
        self.assertLess(order.index("permission-FineLocation"), order.index("permission-BackgroundLocation"))
        self.assertLess(order.index("permission-WriteCalendar"), order.index("permission-ReadCalendar"))
        self.assertIn("GEO-003", mod.PHONE_CASES["geo-math-verified"][1])
        self.assertIn("contacts-otp-ios-unsupported", mod.NATIVE_PHONE_CASES)

        src = (Path(__file__).parent / "production/suites/nativecmpkit-uita-suite.py").read_text()
        self.assertNotIn('"WebView": "#screen.web-view"', src)
        self.assertIn('"WebView": WEB_INITIAL', src)

    def test_photos_selection_picks_imported_fixture_over_stock_sample_content(self):
        mod = self._load_suite()

        class FakeImage:
            def __enter__(self):
                return self

            def __exit__(self, *_a):
                return False

            def convert(self, _mode):
                return self

            def getpixel(self, _xy):
                return (239, 173, 66)

        pil_img = types.SimpleNamespace(open=lambda _bio: FakeImage())
        pil_mod = types.ModuleType("PIL")
        pil_mod.Image = pil_img

        clicks = []
        captures = []

        class FakeUI:
            def capabilities(self):
                return {"commands": ["device.info", "pointer.swipe"]}

            def screenshot(self):
                return b"png"

            def action(self, cmd, params):
                clicks.append((cmd, params))
                return {"ok": True, "result": {"ok": True}}

        class FakeDevice:
            def __init__(self):
                self.ui = FakeUI()

            def scroll(self, _q):
                pass

            def tap(self, _q):
                pass

            def wait(self, _q):
                return {"bounds": {"x": 20, "y": 200, "width": 100, "height": 100}}

            def nodes(self, query, *, scope=None):
                if query == "~Photo,":
                    return [
                        {"label": "Photo, August 8, 2012, 6:52 PM", "enabled": True,
                         "bounds": {"x": 0, "y": 120, "width": 100, "height": 100}},
                        {"label": "Photo, October 9, 2009, 9:09 PM", "enabled": True,
                         "bounds": {"x": 102, "y": 120, "width": 100, "height": 100}},
                        {"label": "Photo, Today, 8:00 AM", "enabled": True,
                         "bounds": {"x": 204, "y": 222, "width": 100, "height": 100}},
                    ]
                return [{"bounds": {"x": 20, "y": 200, "width": 100, "height": 100}}]

        with mock.patch.dict(sys.modules, {"PIL": pil_mod}), \
             mock.patch.object(mod.time, "sleep", lambda _s: None):
            mod.photos_selection(FakeDevice(), None, captures.append)

        self.assertEqual(captures, ["before", "picker", "after"])
        self.assertEqual(len(clicks), 1)
        cmd, params = clicks[0]
        self.assertEqual(cmd, "pointer.click")
        # Must click center of the "Today" tile (204+50, 222+50) = (254, 272), not a 2012 stock photo.
        self.assertEqual((params["x"], params["y"]), (254, 272))

    def test_promoted_pure_ui_phone_cases_are_behavioral_recordings(self):
        mod = self._load_suite()
        promoted_steps = (
            "showcase-buttons-icons-disabled",
            "showcase-topbar-about-source-share",
            "button-variants",
            "dialog-complex-progress-actionsheet",
            "sheet-detents-nested-alert-gesture",
            "dropdown-variants",
            "navigation-topbar",
            "navigation-toolbar",
            "icons-search",
        )
        for name in promoted_steps:
            with self.subTest(case=name):
                route, steps, fixture = mod.CASES[name]
                self.assertIsNotNone(route)
                self.assertIsNone(fixture)
                self.assertTrue(mod.behavioral_recording(steps))
        for name in (
            "slider-variants", "glass-native-fallback",
            "navigation-scaffold", "navigation-tabs-badges", "progress-sizes-cupertino",
            "switch-variants", "showcase-progress", "showcase-dropdown", "showcase-switches-sliders",
            "geo-math-verified", "date-picker-bounds",
        ):
            with self.subTest(journey=name):
                self.assertIn(name, mod.PHONE_CASES)
                self.assertIsNone(mod.CASES[name][2])
        for name, rows in mod.PHONE_RECORDINGS.items():
            with self.subTest(recording=name):
                self.assertTrue(rows)
                self.assertTrue(mod.behavioral_recording(mod.CASES[name][1]))

    def test_dismiss_system_alerts_clears_leftover_springboard_permission_prompt(self):
        qual_path = Path(__file__).parent / "production/suites/qualification_uita.py"
        qual = _load_module("qualification_uita_alert_test", qual_path, {})
        clicks = []
        state = {"alerts_remaining": 1}

        class FakeUI:
            def inspect(self, scope="all", force_refresh=True):
                if state["alerts_remaining"] > 0:
                    return {
                        "ok": True,
                        "result": {
                            "foreground_app": "com.apple.springboard",
                            "nodes": [
                                {
                                    "owner_app": "com.apple.springboard",
                                    "role": "button",
                                    "label": "Allow",
                                    "visible": True,
                                    "enabled": True,
                                    "bounds": {"x": 210, "y": 500, "width": 120, "height": 44},
                                },
                                {
                                    "owner_app": "com.apple.springboard",
                                    "role": "button",
                                    "label": "Don't Allow",
                                    "visible": True,
                                    "enabled": True,
                                    "bounds": {"x": 70, "y": 500, "width": 120, "height": 44},
                                },
                            ],
                        },
                    }
                return {"ok": True, "result": {"foreground_app": "io.example.app", "nodes": []}}

            def screenshot(self):
                return b"png"

            def action(self, cmd, params, **_kw):
                clicks.append((cmd, params))
                state["alerts_remaining"] -= 1
                return {"ok": True, "result": {"ok": True}}

        with mock.patch.object(qual.time, "sleep", lambda _s: None):
            dismissed = qual.dismiss_system_alerts(FakeUI())
        self.assertEqual(dismissed, 1)
        # Must tap "Don't Allow" (70+60, 500+22) = (130, 522), never "Allow".
        self.assertEqual(clicks, [("pointer.click", {"x": 130, "y": 522, "settle": "off"})])

    def test_scroll_gutter_stays_outside_ios_edge_pop_zone(self):
        qual_path = Path(__file__).parent / "production/suites/qualification_uita.py"
        qual = _load_module("qualification_uita_gutter_test", qual_path, {})
        swipes = []
        state = {"calls": 0}

        class FakeUI:
            def capabilities(self):
                return {"commands": ["device.info", "pointer.swipe"]}

            def screenshot(self):
                return b"png"

            def action(self, cmd, params, **_kw):
                if cmd == "device.info":
                    return {"ok": True, "result": {"viewport": {"width": 393, "height": 852}}}
                if cmd == "pointer.swipe":
                    swipes.append(params)
                    return {"ok": True, "result": {"ok": True}}
                return {"ok": True, "result": {"ok": True}}

        dev = qual.Device(FakeUI())

        def fake_nodes(_q, *, scope=None):
            state["calls"] += 1
            # Return target on the 6th swipe (idx=5, after switching to gutter_x at idx=4).
            if state["calls"] >= 7:
                return [{"bounds": {"x": 20, "y": 200, "width": 300, "height": 40}}]
            return []

        dev.nodes = fake_nodes
        dev.wait = lambda _q, **_kw: {"bounds": {"x": 20, "y": 200, "width": 300, "height": 40}}

        with mock.patch.object(qual.time, "sleep", lambda _s: None):
            dev.scroll("Notification")

        self.assertGreaterEqual(len(swipes), 5)
        # Swipes 0..1 use center_x (196); swipes 2+ alternate between outer right margin
        # (width - 10 = 383, clearing full-width UIKitView date cards) and inner right gutter
        # (width - 24 = 369, inside 16dp LazyColumn padding), both clear of left-edge pop.
        self.assertEqual(swipes[0]["x"], 196)
        self.assertEqual(swipes[2]["x"], 393 - 10)
        self.assertEqual(swipes[3]["x"], 393 - 24)
        self.assertLessEqual(swipes[3]["x"], 393 - 16)
        self.assertGreaterEqual(swipes[3]["x"], 360)

    def test_picker_wheels_matches_simax_adjustable_and_excludes_sliders(self):
        mod = self._load_suite()
        view = {"width": 393, "height": 852}

        class FakeDevice:
            def nodes(self, query, *, scope=None):
                if query == {"role": "pickerwheel"}:
                    return []
                if query == {"role": "adjustable"}:
                    return [
                        # Horizontal UISlider (height 30 < 48) must be excluded.
                        {"role": "adjustable", "bounds": {"x": 20, "y": 380, "width": 350, "height": 30}},
                        # Tall UIDatePicker wheel columns (height >= 48) must match.
                        {"role": "adjustable", "bounds": {"x": 140, "y": 420, "width": 90, "height": 180}},
                        {"role": "adjustable", "bounds": {"x": 40, "y": 420, "width": 90, "height": 180}},
                    ]
                return []

        wheels = mod._picker_wheels(FakeDevice(), view, min_y=360)
        self.assertEqual(len(wheels), 2)
        self.assertEqual([w["bounds"]["x"] for w in wheels], [40, 140])

    def test_fresh_photo_tiles_tier2_and_tier3_fallbacks(self):
        mod = self._load_suite()
        view = {"width": 393, "height": 852}

        class FakeTier2Device:
            def nodes(self, query, *, scope=None):
                if query == "~Photo,":
                    return []
                if query == {}:
                    return [
                        {"label": "Pick Image", "owner_app": mod.APP, "role": "button", "enabled": True,
                         "bounds": {"x": 40, "y": 100, "width": 120, "height": 44}},
                        {"label": "Image, Today 10:00", "owner_app": "com.apple.Photos.PhotosPicker",
                         "role": "image", "enabled": True,
                         "bounds": {"x": 10, "y": 200, "width": 120, "height": 120}},
                    ]
                return []

        with mock.patch.object(mod.time, "sleep", lambda _s: None):
            tiles = mod._fresh_photo_tiles(FakeTier2Device(), view)
        self.assertEqual(len(tiles), 1)
        self.assertEqual(tiles[0]["label"], "Image, Today 10:00")

        class FakeTier3Device:
            def nodes(self, query, *, scope=None):
                if query == "~Photo,":
                    return []
                if query == {}:
                    return [
                        {"label": "Cancel", "owner_app": "com.apple.Photos.PhotosPicker",
                         "role": "button", "enabled": True,
                         "bounds": {"x": 16, "y": 50, "width": 64, "height": 36}},
                        {"label": "", "owner_app": "com.apple.Photos.PhotosPicker",
                         "role": "cell", "enabled": True,
                         "bounds": {"x": 8, "y": 140, "width": 120, "height": 120}},
                    ]
                return []

        with mock.patch.object(mod.time, "sleep", lambda _s: None):
            tiles3 = mod._fresh_photo_tiles(FakeTier3Device(), view)
        self.assertEqual(len(tiles3), 1)
        self.assertEqual(tiles3[0]["role"], "cell")

    def test_phone_share_dismiss_falls_back_to_swipe_when_sheet_has_no_close_label(self):
        mod = self._load_suite()
        view = {"width": 393, "height": 852}
        commands = []
        captures = []
        state = {"dismissed": False}

        class FakeDevice:
            def scroll(self, _q, **_kw):
                pass

            def wait(self, _q, **_kw):
                return {"bounds": {"x": 20, "y": 200, "width": 120, "height": 44}}

            def tap(self, _q):
                pass

            def nodes(self, query, *, scope=None):
                if query == "Copy" and scope == "all":
                    return [{"label": "Copy", "enabled": True, "bounds": {"x": 20, "y": 500, "width": 300, "height": 44}}]
                if query == "Last result: Dismissed":
                    return [{"label": "Last result: Dismissed"}] if state["dismissed"] else []
                return []

            def command(self, name, **kwargs):
                commands.append((name, kwargs))
                if name == "pointer.swipe":
                    state["dismissed"] = True
                return {"ok": True}

        with mock.patch.object(mod.time, "sleep", lambda _s: None):
            mod._phone_share_dismiss(FakeDevice(), view, captures.append, button_label="Share Text")

        self.assertEqual(captures, ["before", "sheet", "after"])
        self.assertEqual(commands[0][0], "pointer.swipe")
        self.assertGreater(commands[0][1]["end_y"], commands[0][1]["y"])

    def test_simulator_permission_cards_promoted_to_phone_cases(self):
        mod = self._load_suite()
        for perm in (
            "RemoteNotification", "BluetoothLe", "BluetoothScan", "BluetoothConnect",
            "BluetoothAdvertise", "WifiAccessState", "WifiChangeState", "WifiNearbyDevices",
        ):
            name = "permission-" + perm
            self.assertIn(name, mod.PHONE_CASES)
            self.assertIsNone(mod.CASES[name][2])

    def test_bucket4_nativecmpkit_fixes_sheet_icons_webview_contacts(self):
        mod = self._load_suite()
        # 1. sheet-detents-nested-alert-gesture re-enables hide before closing.
        _, sheet_steps, _ = mod.CASES["sheet-detents-nested-alert-gesture"]
        self.assertIn(("scope-tap", "Allow swipe to hide: off"), sheet_steps)
        self.assertLess(
            sheet_steps.index(("scope-tap", "Allow swipe to hide: off")),
            sheet_steps.index(("visible", "Sheet dismissals: 1")),
        )
        # 2. icons-search targets the unique textfield role, checks "1 icons" then "conversation_bubble".
        _, icon_steps, _ = mod.CASES["icons-search"]
        self.assertIn(("text", {"role": "textfield"}, "QA_NoIcon_04"), icon_steps)
        self.assertIn(("visible", "1 icons"), icon_steps)
        self.assertIn(("visible", "conversation_bubble"), icon_steps)
        self.assertLess(icon_steps.index(("visible", "1 icons")), icon_steps.index(("visible", "conversation_bubble")))
        # 3. webview-reload verifies reload clears about:blank HTML then reloads cleanly.
        _, reload_steps, _ = mod.CASES["webview-reload"]
        self.assertIn(("gone", mod.WEB_SECOND), reload_steps)
        # 4. contacts-picker-cancel uses phone_contacts_picker_cancel handler; contacts-otp promoted.
        self.assertIn("contacts-picker-cancel", mod.PHONE_CASES)
        self.assertEqual(mod.PHONE_CASES["contacts-picker-cancel"][2], mod.phone_contacts_picker_cancel)
        self.assertIn("contacts-otp", mod.PHONE_CASES)
        self.assertEqual(mod.PHONE_CASES["contacts-otp"][1], "PERM-CONTACT-PICKER-001")
        self.assertIsNone(mod.CASES["contacts-otp"][2])

    def test_no_wait_calls_use_timeout_kwarg(self):
        # Regression for runs 47673963399 & 47675348123: Device.wait() takes seconds=, not timeout=.
        import ast

        suite_path = Path(__file__).resolve().parent / "production/suites/nativecmpkit-uita-suite.py"
        tree = ast.parse(suite_path.read_text(encoding="utf-8"))
        bad = [
            node.lineno
            for node in ast.walk(tree)
            if isinstance(node, ast.Call)
            and isinstance(node.func, ast.Attribute)
            and node.func.attr == "wait"
            and any(kw.arg == "timeout" for kw in node.keywords)
        ]
        self.assertEqual(bad, [], f"Device.wait() calls must use seconds=, not timeout= (lines {bad})")

    def test_inv96_permissions_wheels_bounds_and_navigation_fixes(self):
        mod = self._load_suite()
        view = {"width": 402, "height": 874}

        # 1. _picker_wheels matches a 216pt wheel near the bottom edge when center <= height - 16.
        class ClippedWheelDevice:
            def nodes(self, query, *, scope=None):
                if query == {"role": "adjustable"}:
                    return [
                        {"role": "adjustable", "bounds": {"x": 40, "y": 700, "width": 90, "height": 216}},
                    ]
                return []

        wheels = mod._picker_wheels(ClippedWheelDevice(), view, min_y=640)
        self.assertEqual(len(wheels), 1)
        self.assertEqual(wheels[0]["bounds"]["y"], 700)

        # 2. _permission_card_controls nudges upward when "Request permission" starts below viewport.
        swipes = []
        state = {"n": 0}

        class NudgedPermDevice:
            def scroll(self, *_a, **_kw):
                pass

            def wait(self, _q, **_kw):
                y = 650 if state["n"] == 0 else 450
                return {"bounds": {"x": 20, "y": y, "width": 200, "height": 24}}

            def nodes(self, q, *, scope=None):
                if q == "ReadStorage":
                    return [self.wait(q)]
                if q == "~Is permission granted:":
                    y = 680 if state["n"] == 0 else 480
                    return [{"label": "Is permission granted: true", "bounds": {"x": 20, "y": y, "width": 240, "height": 20}}]
                if q == "~Status:":
                    y = 710 if state["n"] == 0 else 510
                    return [{"label": "Status: Granted", "bounds": {"x": 20, "y": y, "width": 200, "height": 20}}]
                if q == "Request permission":
                    if state["n"] == 0:
                        return [{"label": "Request permission", "bounds": {"x": 20, "y": 850, "width": 200, "height": 44}}]
                    return [{"label": "Request permission", "bounds": {"x": 20, "y": 560, "width": 200, "height": 44}}]
                return []

            def command(self, cmd, **kw):
                swipes.append((cmd, kw))
                state["n"] += 1
                return {"ok": True}

        with mock.patch.object(mod.time, "sleep", lambda _s: None):
            g, s, req = mod._permission_card_controls(NudgedPermDevice(), "ReadStorage", view)
        self.assertEqual(len(swipes), 1)
        self.assertEqual(g["label"], "Is permission granted: true")
        self.assertEqual(s["label"], "Status: Granted")
        self.assertEqual(req["bounds"]["y"], 560)

        # 3. Suite source checks: no Android-only "Inline display:", uses "~Dashboard", and iOS 17-27 prompt labels.
        src = (Path(__file__).resolve().parent / "production/suites/nativecmpkit-uita-suite.py").read_text(encoding="utf-8")
        self.assertNotIn("Inline display:", src)
        self.assertIn('device.scroll("~Dashboard")', src)
        self.assertIn('"Add Events Only"', src)
        self.assertIn('"~Share All"', src)
        self.assertIn('"Allow Notifications"', src)

    def test_inv107_nativecmpkit_permissions_scroll_webview_and_alert_dismissal(self):
        qual_path = Path(__file__).parent / "production/suites/qualification_uita.py"
        qual = _load_module("qualification_uita_inv107_test", qual_path, {})
        suite_path = Path(__file__).parent / "production/suites/nativecmpkit-uita-suite.py"
        mod = _load_module("nativecmpkit_suite_inv107_test", suite_path, {"qualification_uita": qual})

        # 1. dismiss_system_alerts dismisses SpringBoard alerts even when foreground_app is the host app.
        clicks = []
        alert_visible = {"on": True}

        class FakeAlertUI:
            def inspect(self, scope="all", force_refresh=True):
                nodes = [
                    {"owner_app": "io.example.host", "role": "button", "label": "Home", "visible": True,
                     "enabled": True, "bounds": {"x": 0, "y": 0, "width": 100, "height": 44}},
                ]
                if alert_visible["on"]:
                    nodes.append({
                        "owner_app": "com.apple.springboard", "role": "button", "label": "Don't Allow",
                        "visible": True, "enabled": True, "bounds": {"x": 40, "y": 420, "width": 120, "height": 44},
                    })
                return {"ok": True, "result": {"foreground_app": "io.example.host", "nodes": nodes}}

            def screenshot(self):
                return b"png"

            def action(self, cmd, params):
                clicks.append((cmd, params))
                alert_visible["on"] = False
                return {"ok": True, "result": {"ok": True}}

        with mock.patch.object(qual.time, "sleep", lambda _s: None):
            dismissed = qual.dismiss_system_alerts(FakeAlertUI())
        self.assertEqual(dismissed, 1)
        self.assertEqual(clicks[0][0], "pointer.click")
        self.assertEqual(clicks[0][1]["x"], 100)

        # 2. _wait_any succeeds when multiple matching nodes exist (e.g. WKWebView BFCache restore).
        class MultiNodeDevice:
            def nodes(self, query, *, scope="active"):
                if query == "~nickel":
                    return [{"label": "nickel title"}, {"label": "nickel-lang/nickel"}]
                return []

        hit = mod._wait_any(MultiNodeDevice(), "~nickel", seconds=1)
        self.assertEqual(hit["label"], "nickel title")

        # 3. Source checks for outer/inner gutter cycling and AssertionError picker diag propagation.
        q_src = qual_path.read_text(encoding="utf-8")
        self.assertIn("outer_gutter_x = max(center_x, width - 10)", q_src)
        self.assertIn("inner_gutter_x = max(center_x, width - 24)", q_src)
        s_src = suite_path.read_text(encoding="utf-8")
        self.assertNotIn("raise RuntimeError(f\"{exc} [{_picker_diag", s_src)
        self.assertIn("raise AssertionError(f\"{exc} [{_picker_diag", s_src)


if __name__ == "__main__":
    unittest.main()
