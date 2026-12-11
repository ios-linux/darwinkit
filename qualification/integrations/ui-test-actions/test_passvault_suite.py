"""Regression tests for PassVault UITA direct-to-vault onboarding and diagnostics."""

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


def load_passvault_suite():
    saved = {}
    stubs = {}

    agent_mod = types.ModuleType("agent")
    agent_mod.ClientError = StubClientError
    stubs["agent"] = agent_mod

    ui_sdk = types.ModuleType("ui_sdk")
    ui_sdk.LiveUI = object
    stubs["ui_sdk"] = ui_sdk

    qual = types.ModuleType("qualification_uita")
    qual.Blocked = type("Blocked", (Exception,), {})
    qual.data_container = lambda *a, **kw: None
    qual.dump = lambda *a, **kw: None
    qual.gate_summary = lambda *a, **kw: {}
    stubs["qualification_uita"] = qual

    for name, mod in stubs.items():
        saved[name] = sys.modules.get(name)
        sys.modules[name] = mod
    try:
        path = Path(__file__).parent / "production/suites/passvault-uita-suite.py"
        spec = importlib.util.spec_from_file_location("passvault_uita_suite_test", path)
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        return module
    finally:
        for name, prev in saved.items():
            if prev is None:
                sys.modules.pop(name, None)
            else:
                sys.modules[name] = prev


pv_mod = load_passvault_suite()


def make_node(node_id, *, aid=None, label="", role="button", visible=True, enabled=True, y=200):
    node = {
        "id": node_id,
        "role": role,
        "label": label,
        "visible": visible,
        "enabled": enabled,
        "bounds": {"x": 20, "y": y, "width": 320, "height": 44},
        "owner_app": pv_mod.BUNDLE,
    }
    if aid is not None:
        node["accessibility_id"] = aid
    return node


def vault_screen_nodes():
    return [
        make_node("v-root", aid="screen.vault.root", label="", role="group", y=0),
        make_node("v-lock", aid="nav.lock", label="Lock vault", role="button", y=60),
        make_node("v-empty-box", aid="vault.empty", label="", role="group", y=300),
        make_node("v-empty-text", label="Your vault is empty", role="text", y=340),
        make_node("v-create-1", aid="vault.create", label="Add credential", role="button", y=420),
        make_node("v-create-2", aid="vault.create", label="Add credential", role="button", y=780),
    ]


class TestPassVaultOnboarding(unittest.TestCase):
    def _make_stub_suite(self, frames):
        suite = object.__new__(pv_mod.Suite)
        suite.master = "QaMaster#2026!"
        suite.wrong = "QaWrong#2026!"
        suite.step = None
        suite.step_diagnostics = None
        suite.last_tree_meta = {}
        suite.keyboard_transitions = {"master": {}, "confirmation": {}}
        state = {"idx": 0, "tapped": [], "scrolls": 0, "buttons": []}

        def next_tree(app_only=True):
            idx = min(state["idx"], len(frames) - 1)
            nodes = frames[idx]
            state["idx"] += 1
            return nodes

        suite.tree = next_tree
        suite.secure = lambda name, secret, *, erase=0, check_blur=True: None
        suite.enter_secret = lambda secret, tag, *, erase=0: None
        suite.dismiss_if_present = lambda: None
        suite.scroll = lambda: state.__setitem__("scrolls", state["scrolls"] + 1)
        suite.tap = lambda node: state["tapped"].append(node.get("accessibility_id") or node.get("label"))

        def fake_button(aid, *labels, scroll=False, exact=False, timeout=35, interval=0.4):
            state["buttons"].append((aid, labels))

        suite.button = fake_button
        return suite, state

    def test_onboarding_direct_to_vault_skips_security_explanation(self):
        # ConfirmPassword -> loading -> transient Unlock -> VaultScreen (with BOTH vault.empty box
        # and "Your vault is empty" text, verifying first=True prevents uniqueness failure).
        frames = [
            # master-continue confirmation field check
            [make_node("c-fld", aid=pv_mod.MASKED_EDITORS["confirmation"], role="textfield", label="Confirm")],
            # confirmation-mismatch-indicator
            [make_node("m-err", aid="onboard.mismatch", role="text", label="Passwords do not match")],
            # confirmation-create-disabled
            [make_node("c-btn", aid="onboard.next", label="Create encrypted vault", enabled=False)],
            # confirmation-create poll: button hidden/loading
            [make_node("c-load", label="Creating", role="progress")],
            # security-finish poll 1: transient Unlock screen during create() -> unlock()
            [
                make_node("u-root", aid="screen.auth.unlock", role="group"),
                make_node("u-sub", aid="unlock.submit", label="Unlock vault"),
            ],
            # security-finish poll 2: direct arrival on empty VaultScreen
            vault_screen_nodes(),
            # vault-empty check (2 matches for named("vault.empty", "Your vault is empty") -> first=True)
            vault_screen_nodes(),
        ]
        suite, state = self._make_stub_suite(frames)
        clock = [0.0]

        def fake_monotonic():
            clock[0] += 0.2
            return clock[0]

        with mock.patch.object(pv_mod, "sleep", lambda _s: None), \
             mock.patch.object(pv_mod, "monotonic", fake_monotonic):
            suite.onboarding()

        self.assertTrue(suite.keyboard_transitions["confirmation"]["vault_reached"])
        self.assertNotIn("onboard.finish", state["tapped"])
        self.assertEqual(state["scrolls"], 0)
        self.assertIsNone(suite.step)

    def test_onboarding_still_taps_security_explanation_when_present(self):
        sec_offscreen = [
            make_node("s-root", aid="screen.auth.security-explanation", label="How PassVault protects you", role="text"),
            make_node("s-fin", aid="onboard.finish", label="Continue", visible=False, enabled=True),
        ]
        sec_visible = [
            make_node("s-root", aid="screen.auth.security-explanation", label="How PassVault protects you", role="text"),
            make_node("s-fin", aid="onboard.finish", label="Continue", visible=True, enabled=True),
        ]
        prefix_frames = [
            [make_node("c-fld", aid=pv_mod.MASKED_EDITORS["confirmation"], role="textfield", label="Confirm")],
            [make_node("m-err", aid="onboard.mismatch", role="text", label="Passwords do not match")],
            [make_node("c-btn", aid="onboard.next", label="Create encrypted vault", enabled=False)],
        ]
        suite, state = self._make_stub_suite(prefix_frames)

        def stateful_tree(app_only=True):
            if state["idx"] < len(prefix_frames):
                nodes = prefix_frames[state["idx"]]
                state["idx"] += 1
                return nodes
            if "onboard.finish" in state["tapped"]:
                return vault_screen_nodes()
            return sec_visible if state["scrolls"] >= 1 else sec_offscreen

        suite.tree = stateful_tree
        clock = [0.0]

        def fake_monotonic():
            clock[0] += 2.5
            return clock[0]

        with mock.patch.object(pv_mod, "sleep", lambda _s: None), \
             mock.patch.object(pv_mod, "monotonic", fake_monotonic):
            suite.onboarding()

        self.assertIn("onboard.finish", state["tapped"])
        self.assertEqual(state["scrolls"], 1)
        self.assertTrue(suite.keyboard_transitions["confirmation"]["vault_reached"])

    def test_onboarding_fails_fast_on_confirm_error_banner(self):
        err_frame = [
            make_node("c-err", role="text", label="The vault could not be created. Please try again."),
        ]
        frames = [
            [make_node("c-fld", aid=pv_mod.MASKED_EDITORS["confirmation"], role="textfield", label="Confirm")],
            [make_node("m-err", aid="onboard.mismatch", role="text", label="Passwords do not match")],
            [make_node("c-btn", aid="onboard.next", label="Create encrypted vault", enabled=False)],
            err_frame,  # confirmation-create sees button hidden
            err_frame,  # security-finish sees confirm_error_visible -> fails immediately
        ]
        suite, _state = self._make_stub_suite(frames)
        calls = [0]

        def fake_monotonic():
            calls[0] += 1
            return calls[0] * 0.1

        with mock.patch.object(pv_mod, "sleep", lambda _s: None), \
             mock.patch.object(pv_mod, "monotonic", fake_monotonic):
            with self.assertRaises(pv_mod.CheckFailed) as ctx:
                suite.onboarding()

        self.assertIn("error banner", str(ctx.exception))
        self.assertLess(calls[0], 30)

    def test_onboarding_diagnostics_reports_vault_and_unlock_booleans_without_text(self):
        suite = object.__new__(pv_mod.Suite)
        vault_diag = suite._onboarding_diagnostics(vault_screen_nodes())
        self.assertTrue(vault_diag["on_vault_screen"])
        self.assertFalse(vault_diag["on_unlock_screen"])
        self.assertFalse(vault_diag["on_security_screen"])

        unlock_diag = suite._onboarding_diagnostics([
            make_node("u-root", aid="screen.auth.unlock", role="group", label="SecretPhraseShouldNotLeak"),
            make_node("u-btn", aid="unlock.submit", label="Unlock vault"),
        ])
        self.assertTrue(unlock_diag["on_unlock_screen"])
        self.assertFalse(unlock_diag["on_vault_screen"])
        self.assertNotIn("SecretPhraseShouldNotLeak", str(unlock_diag))

    def test_row_resolves_credential_card_leaf_title_when_container_id_omitted(self):
        # Regression for run 47629493954: CredentialCard has a child IconButton(vault.rowFavorite),
        # so SIMAX leaf walk descends past vault.row.<id> to leaf Text(TITLE).
        frames = [[
            make_node("fav", aid="vault.rowFavorite", role="button", label="Favorite", y=240),
            make_node("title-leaf", role="text", label=pv_mod.TITLE, y=242),
            make_node("user-leaf", role="text", label=pv_mod.USER, y=268),
        ]]
        suite, _ = self._make_stub_suite(frames)
        node = suite.row(timeout=2)
        self.assertEqual(node["id"], "title-leaf")

        # Also still prefers vault.row.<id> when exposed directly.
        frames_direct = [[
            make_node("row-card", aid="vault.row.abc123", role="button", label=pv_mod.TITLE, y=240),
        ]]
        suite2, _ = self._make_stub_suite(frames_direct)
        self.assertEqual(suite2.row(timeout=2)["id"], "row-card")

    def test_assert_frame_accepts_credential_edit_screen_positive_controls(self):
        suite = object.__new__(pv_mod.Suite)
        suite.args = types.SimpleNamespace(ocr="/usr/bin/tesseract")
        suite.canaries = ("secretcanaryvalue",)
        suite.frames_checked = 0
        suite.screenshot = lambda: b"PNG-BYTES"
        fake_proc = types.SimpleNamespace(returncode=0, stdout=b"Username\nqa.user\nWebsite\nFavorite\n")
        with mock.patch.object(pv_mod.subprocess, "run", return_value=fake_proc):
            suite.assert_frame("credential-unfocused")
        self.assertEqual(suite.frames_checked, 1)

        blank_proc = types.SimpleNamespace(returncode=0, stdout=b"\n\n")
        with mock.patch.object(pv_mod.subprocess, "run", return_value=blank_proc):
            with self.assertRaises(pv_mod.CheckFailed):
                suite.assert_frame("credential-unfocused")

    def test_plain_retries_transient_503_and_504_on_text_replace(self):
        # Regression for run 47631622210: credential-title hit a transient HTTP 503 backend_failed
        # on text.replace while plain() only retried HTTP 422.
        state = {"replace_calls": 0, "value": ""}

        def fake_tree(*, app_only=True, require_foreground=False):
            return [
                {
                    "id": "t1", "owner_app": pv_mod.BUNDLE, "accessibility_id": "credential.title",
                    "role": "textfield", "label": "Title", "value": state["value"],
                    "visible": True, "enabled": True, "focused": True,
                    "bounds": {"x": 20, "y": 220, "width": 320, "height": 48},
                },
            ]

        def fake_call(command, params=None):
            if command == "text.replace":
                state["replace_calls"] += 1
                if state["replace_calls"] == 1:
                    err = types.SimpleNamespace(status=503, code="backend_failed", details=None)
                    raise pv_mod.SessionRequestFailed("text.replace", err)
                state["value"] = params["text"]
            return {"ok": True}

        suite = object.__new__(pv_mod.Suite)
        suite.tree = fake_tree
        suite.tap = lambda _node: None
        suite.call = fake_call
        suite.dismiss_if_present = lambda: None
        suite.step = "credential-title"
        suite.step_diagnostics = {}
        suite.last_tree_meta = {}

        with mock.patch.object(pv_mod, "sleep", lambda _s: None):
            suite.plain("credential.title", "Title", pv_mod.TITLE)

        self.assertEqual(state["replace_calls"], 2)
        self.assertEqual(state["value"], pv_mod.TITLE)

    def test_assert_frame_accepts_totp_controls_and_retries_once_without_hiding_leaks(self):
        suite = object.__new__(pv_mod.Suite)
        suite.args = types.SimpleNamespace(ocr="tesseract")
        suite.canaries = ("secretcanaryvalue",)
        suite.frames_checked = 0
        suite.screenshot = lambda: b"PNG-BYTES"
        outputs = [
            types.SimpleNamespace(returncode=0, stdout=b"\n"),
            types.SimpleNamespace(returncode=0, stdout=b"Two-factor authentication\nAlgorithm\nSHA1\n"),
        ]
        with mock.patch.object(pv_mod.subprocess, "run", side_effect=outputs), \
             mock.patch.object(pv_mod, "sleep", lambda _s: None):
            suite.assert_frame("credential-unfocused")
        self.assertEqual(suite.frames_checked, 1)

        leak_proc = types.SimpleNamespace(returncode=0, stdout=b"Two-factor secretcanaryvalue\n")
        with mock.patch.object(pv_mod.subprocess, "run", return_value=leak_proc), \
             mock.patch.object(pv_mod, "sleep", lambda _s: None):
            with self.assertRaises(pv_mod.LeakFound):
                suite.assert_frame("credential-unfocused")

    def test_row_ignores_outgoing_detail_screen_and_detail_handles_duplicate_title(self):
        # Regression for Investigation 23 (47634121466): row() must ignore CredentialDetailScreen's
        # own TITLE text, and detail() must accept both EditorialPageHeader and CredentialField TITLE.
        suite = object.__new__(pv_mod.Suite)
        suite.step = None
        suite.step_diagnostics = {}
        suite.last_tree_meta = {}
        detail_tree = [
            make_node("edit", aid="credential.edit", role="button", label="Edit credential", y=54),
            make_node("hdr", aid="", role="text", label=pv_mod.TITLE, y=140),
            make_node("fld", aid="", role="text", label=pv_mod.TITLE, y=220),
            make_node("usr", aid="", role="text", label=pv_mod.USER, y=280),
            make_node("hid", aid="", role="text", label="Password is hidden", y=340, visible=False),
        ]
        vault_tree = [
            make_node("srch", aid="vault.searchOpen", role="button", label="Search credentials", y=54),
            make_node("row", aid="", role="text", label=pv_mod.TITLE, y=220),
            make_node("usr", aid="", role="text", label=pv_mod.USER, y=250),
        ]
        state = {"opened": False, "polls": 0}
        tapped = []

        def fake_tree(*, app_only=True, require_foreground=False):
            state["polls"] += 1
            if state["opened"]:
                return detail_tree
            # First poll still shows outgoing CredentialDetailScreen; second lands on VaultScreen.
            return detail_tree if state["polls"] == 1 else vault_tree

        def fake_tap(node):
            tapped.append(node["id"])
            if node["id"] == "row":
                state["opened"] = True

        suite.tree = fake_tree
        suite.tap = fake_tap
        with mock.patch.object(pv_mod, "sleep", lambda _s: None):
            suite.detail(pv_mod.USER)
        self.assertEqual(tapped, ["row"])

    def test_biometric_security_delete_confirm_and_resume_vault_avoid_collisions(self):
        suite = object.__new__(pv_mod.Suite)
        suite.step = None
        suite.step_diagnostics = {}
        suite.last_tree_meta = {}
        tapped = []
        suite.tap = lambda node: tapped.append(node["id"])

        # D1: SettingsSection("Security") must not collide with SettingsItem(settings.security, "Security Settings").
        settings_tree = [
            make_node("sec-hdr", aid="", role="text", label="Security", y=120),
            make_node("sec-row", aid="settings.security", role="button", label="Security Settings", y=160),
            make_node("nav-set", aid="nav.settings", role="button", label="Settings", y=800),
            make_node("bio-ctl", aid="settings.biometric", role="switch", label="Biometric", y=520, visible=False, enabled=False),
            make_node("bio-msg", aid="", role="text", label="Set up biometrics in your device settings first.", y=560, visible=False),
        ]
        suite.tree = lambda *, app_only=True, require_foreground=False: settings_tree
        suite.back = lambda: None
        suite.lock = lambda: None
        suite.unlock = lambda: None
        with mock.patch.object(pv_mod, "sleep", lambda _s: None):
            suite.biometric_unavailable_fallback()
        self.assertIn("sec-row", tapped)

        # D2: dialog.confirm ("Move to trash") must not collide with toolbar credential.delete ("Delete credential").
        delete_tree = [
            make_node("del-bar", aid="credential.delete", role="button", label="Delete credential", y=54),
            make_node("del-ok", aid="dialog.confirm", role="button", label="Move to trash", y=480),
        ]
        tapped.clear()
        suite.detail = lambda _u: None
        suite.assert_empty_vault = lambda: None
        suite.relaunch_locked = lambda _p: None
        suite.terminated = lambda: set()
        suite.tree = lambda *, app_only=True, require_foreground=False: delete_tree
        with mock.patch.object(pv_mod, "sleep", lambda _s: None):
            suite.delete()
        self.assertEqual(tapped, ["del-bar", "del-ok"])

        # D5: resume_vault from SettingsScreen uses nav.vault and recognizes leaf TITLE on VaultScreen.
        tapped.clear()
        on_vault = [False]

        def fake_resume_tree(*, app_only=True, require_foreground=False):
            if on_vault[0]:
                return [
                    make_node("srch", aid="vault.searchOpen", role="button", label="Search credentials", y=54),
                    make_node("leaf", aid="", role="text", label=pv_mod.TITLE, y=220),
                ]
            return [make_node("nav-v", aid="nav.vault", role="button", label="Vault", y=800)]

        suite.lifecycle = lambda cmd: {"running": True}
        suite.tree = fake_resume_tree
        suite.tap = lambda node: (tapped.append(node["id"]), on_vault.__setitem__(0, node["id"] == "nav-v"))
        suite.back = lambda: (_ for _ in ()).throw(AssertionError("must not call back() on SettingsScreen"))
        with mock.patch.object(pv_mod, "sleep", lambda _s: None):
            suite.resume_vault()
        self.assertEqual(tapped, ["nav-v"])

    def test_plain_append_waits_for_async_username_hydration_before_insert(self):
        # Regression for 47638027655: CredentialEditScreen hydrates existing username asynchronously
        # from encrypted Room; plain(append=True) must wait for USER instead of failing on empty first frame.
        suite = object.__new__(pv_mod.Suite)
        suite.step = "credential-edit-username"
        suite.step_diagnostics = {}
        suite.last_tree_meta = {}
        state = {"polls": 0, "focused": False, "value": ""}
        calls = []

        def fake_tree(*, app_only=True, require_foreground=False):
            state["polls"] += 1
            if state["polls"] == 2 and not state["value"]:
                state["value"] = pv_mod.USER
            node = make_node("usr", aid="credential.username", role="textfield", label="Username", y=240)
            node["value"] = state["value"]
            node["focused"] = state["focused"]
            return [node]

        def fake_tap(node):
            state["focused"] = True

        def fake_call(cmd, params=None):
            calls.append((cmd, params))
            if cmd == "text.insert":
                state["value"] += params["text"]
            return {"ok": True}

        suite.tree = fake_tree
        suite.tap = fake_tap
        suite.call = fake_call
        suite.dismiss_if_present = lambda: None
        with mock.patch.object(pv_mod, "sleep", lambda _s: None):
            suite.plain("credential.username", "Username", ".updated", append=True)
        self.assertEqual(calls[0][0], "text.insert")
        self.assertEqual(calls[0][1]["text"], ".updated")
        self.assertEqual(state["value"], pv_mod.EDITED)

    def test_plain_append_focuses_unfocused_field_to_read_hydrated_username(self):
        # Regression for 47640089431: unfocused Compose iOS OutlinedTextField may withhold value
        # until native UITextField focus is acquired; focusing must expose USER before insert.
        suite = object.__new__(pv_mod.Suite)
        suite.step = "credential-edit-username"
        suite.step_diagnostics = {}
        suite.last_tree_meta = {}
        state = {"focused": False, "value": pv_mod.USER}
        calls = []

        def fake_tree(*, app_only=True, require_foreground=False):
            node = make_node("usr", aid="credential.username", role="textfield", label="Username", y=240)
            node["value"] = state["value"] if state["focused"] else ""
            node["focused"] = state["focused"]
            return [node]

        def fake_tap(node):
            state["focused"] = True

        def fake_call(cmd, params=None):
            calls.append((cmd, params))
            if cmd == "text.insert":
                state["value"] += params["text"]
            return {"ok": True}

        suite.tree = fake_tree
        suite.tap = fake_tap
        suite.call = fake_call
        suite.dismiss_if_present = lambda: None
        clock = [0.0]

        def fake_monotonic():
            clock[0] += 2.0
            return clock[0]

        with mock.patch.object(pv_mod, "sleep", lambda _s: None), \
             mock.patch.object(pv_mod, "monotonic", fake_monotonic):
            suite.plain("credential.username", "Username", ".updated", append=True)
        self.assertEqual(calls[0][0], "text.insert")
        self.assertEqual(state["value"], pv_mod.EDITED)

    def test_plain_append_falls_back_to_replace_when_caret_inserts_mid_string(self):
        # Regression for 47661389166: center-tapping a pre-filled Compose OutlinedTextField
        # can place the caret mid-string so text.insert splices ".updated" inside USER.
        # plain(append=True) must detect the mismatch and fall back to text.replace(EDITED).
        suite = object.__new__(pv_mod.Suite)
        suite.step = "credential-edit-username"
        suite.step_diagnostics = {}
        suite.last_tree_meta = {}
        state = {"focused": False, "value": pv_mod.USER}
        calls = []

        def fake_tree(*, app_only=True, require_foreground=False):
            node = make_node("usr", aid="credential.username", role="textfield", label="Username", y=240)
            node["value"] = state["value"]
            node["focused"] = state["focused"]
            return [node]

        def fake_tap(node):
            state["focused"] = True

        def fake_call(cmd, params=None):
            calls.append((cmd, params))
            if cmd == "text.insert":
                mid = len(state["value"]) // 2
                state["value"] = state["value"][:mid] + params["text"] + state["value"][mid:]
            elif cmd == "text.replace":
                state["value"] = params["text"]
            return {"ok": True}

        suite.tree = fake_tree
        suite.tap = fake_tap
        suite.call = fake_call
        suite.dismiss_if_present = lambda: None
        clock = [0.0]

        def fake_monotonic():
            clock[0] += 3.0
            return clock[0]

        with mock.patch.object(pv_mod, "sleep", lambda _s: None), \
             mock.patch.object(pv_mod, "monotonic", fake_monotonic):
            suite.plain("credential.username", "Username", ".updated", append=True)
        self.assertEqual([c[0] for c in calls], ["text.insert", "text.replace"])
        self.assertEqual(calls[1][1]["text"], pv_mod.EDITED)
        self.assertEqual(state["value"], pv_mod.EDITED)

    def test_lock_retries_nav_lock_when_first_tap_lands_during_pop_transition(self):
        # Regression for 47663128810: tapping nav.lock immediately after credential-back-2 can
        # miss during the pop transition; lock() must retry nav.lock before failing.
        suite = object.__new__(pv_mod.Suite)
        taps = [0]
        locked = [False]

        def fake_button(tag, *labels, **_kw):
            self.assertEqual(tag, "nav.lock")
            taps[0] += 1
            if taps[0] >= 2:
                locked[0] = True

        def fake_assert_locked(*, timeout=35, interval=0.4):
            if not locked[0]:
                raise pv_mod.CheckFailed("still on vault home")

        suite.button = fake_button
        suite.assert_locked = fake_assert_locked
        suite.lock()
        self.assertEqual(taps[0], 2)

    def test_stage_records_last_exit_and_sanitized_snapshot_backend_details(self):
        # Regression for Investigation 30 (47642248434): SessionRequestFailed records sanitized
        # snapshot backend_operation/backend_failure, and stage() preserves last_exit + lifecycle.
        err = StubClientError(503, "backend_failed", "SECRET_CANARY_SHOULD_NOT_LEAK")
        err.details = {
            "operation": "snapshot",
            "failure": "TimeoutExpired",
            "backend_reason": "busy_timeout",
        }
        srf = pv_mod.SessionRequestFailed("tree.snapshot", err)
        self.assertEqual(srf.report["backend_operation"], "snapshot")
        self.assertEqual(srf.report["backend_failure"], "TimeoutExpired")
        self.assertEqual(srf.report["backend_reason"], "busy_timeout")
        self.assertNotIn("SECRET_CANARY", str(srf.report))

        suite = object.__new__(pv_mod.Suite)
        suite.results = {}
        suite.step = None
        suite.step_diagnostics = {}
        suite.last_tree_meta = {}
        suite.lifecycle = lambda _cmd: {
            "running": False,
            "lifecycle": "other",
            "last_exit": {"how": "SIGKILL", "category": "unclassified"},
        }

        def fail_dead():
            suite.step = "credential-password"
            suite.step_diagnostics = {"foreground_app_is_target": False, "foreground_app_kind": "springboard", "app_nodes": 0}
            raise srf

        ok = suite.stage("credential-create-read-edit", fail_dead)
        self.assertFalse(ok)
        entry = suite.results["credential-create-read-edit"]
        self.assertEqual(entry["backend_operation"], "snapshot")
        self.assertEqual(entry["diagnostics"]["app_running"], False)
        self.assertEqual(entry["diagnostics"]["last_exit"], {"how": "SIGKILL", "category": "unclassified"})

    def test_find_recovers_suspended_springboard_but_fails_closed_on_dead_process(self):
        # Regression for 47646336828 (credential-title suspended on SpringBoard).
        suite = object.__new__(pv_mod.Suite)
        suite.step = "credential-title"
        suite.step_diagnostics = {}
        suite.last_tree_meta = {}
        calls = []
        recovered = [False]

        def fake_tree(*, app_only=True, require_foreground=False):
            if not recovered[0]:
                suite.last_tree_meta = {
                    "foreground_app_is_target": False,
                    "foreground_app_kind": "springboard",
                    "x86sim_foreground_incomplete": False,
                    "app_nodes": 0,
                }
                return []
            suite.last_tree_meta = {
                "foreground_app_is_target": True,
                "foreground_app_kind": "target",
                "x86sim_foreground_incomplete": False,
                "app_nodes": 1,
            }
            return [make_node("t1", aid="credential.title", role="textfield", label="Title", y=180)]

        def fake_call(cmd, params=None):
            calls.append((cmd, params))
            if cmd == "app.status":
                return {"running": True, "lifecycle": "suspended"}
            if cmd == "app.foreground":
                recovered[0] = True
                return {"ok": True}
            return {}

        suite.tree = fake_tree
        suite.call = fake_call
        with mock.patch.object(pv_mod, "sleep", lambda _s: None):
            node = suite.find(pv_mod.named("credential.title", "Title"), timeout=5)
        self.assertEqual(node["id"], "t1")
        self.assertEqual([c[0] for c in calls], ["app.status", "app.foreground"])

        # Real crash (running=False) must NOT call app.foreground or app.launch.
        calls.clear()
        recovered[0] = False
        suite.call = lambda cmd, params=None: (
            calls.append((cmd, params)) or {"running": False, "lifecycle": "other"}
        )
        clock = [0.0]

        def fake_monotonic():
            clock[0] += 3.0
            return clock[0]

        with mock.patch.object(pv_mod, "sleep", lambda _s: None), \
             mock.patch.object(pv_mod, "monotonic", fake_monotonic):
            with self.assertRaises(pv_mod.CheckFailed):
                suite.find(pv_mod.named("credential.title", "Title"), timeout=5)
        self.assertEqual([c[0] for c in calls], ["app.status"])

    def test_master_continue_does_not_reclick_continue_once_on_confirm_screen(self):
        # Regression for 47648899747: if attempt 0 navigated to Confirmation screen and the
        # masked editor wait timed out once, do not retry clicking missing "Continue".
        confirm_screen = [
            make_node("c-btn", aid="onboard.next", label="Create encrypted vault", enabled=False),
        ]
        frames = [
            confirm_screen,  # find(masked_editor) times out -> _onboarding_diagnostics sees on_confirm_screen=True
            confirm_screen,
            [make_node("m-err", aid="onboard.mismatch", role="text", label="Passwords do not match")],
            [make_node("c-btn", aid="onboard.next", label="Create encrypted vault", enabled=False)],
            [make_node("c-load", label="Creating", role="progress")],
            vault_screen_nodes(),
            vault_screen_nodes(),
        ]
        suite, state = self._make_stub_suite(frames)
        clock = [0.0]

        def fake_monotonic():
            clock[0] += 25.0
            return clock[0]

        with mock.patch.object(pv_mod, "sleep", lambda _s: None), \
             mock.patch.object(pv_mod, "monotonic", fake_monotonic):
            suite.onboarding()

        continue_clicks = [b for b in state["buttons"] if b == ("onboard.next", ("Continue",))]
        self.assertEqual(len(continue_clicks), 1)
        self.assertTrue(suite.keyboard_transitions["confirmation"]["vault_reached"])

    def test_back_to_vault_home_retries_dropped_back_tap_and_emits_diagnostics(self):
        # Regression for Investigation 40 (47651439732): if nav.back is dropped while
        # CredentialDetailScreen isBusy == true, back_to_vault_home retries nav.back.
        detail_busy = [
            make_node("b1", aid="nav.back", label="Go back"),
            make_node("e1", aid="credential.edit", label="Edit credential", enabled=False),
        ]
        back_clicks = [0]
        suite = pv_mod.Suite.__new__(pv_mod.Suite)
        suite.last_tree_meta = {"foreground_app": pv_mod.BUNDLE}
        suite.step_diagnostics = {}
        suite.back = lambda: back_clicks.__setitem__(0, back_clicks[0] + 1)
        suite.tree = lambda: vault_screen_nodes() if back_clicks[0] >= 2 else detail_busy
        clock = [0.0]

        def fake_monotonic():
            clock[0] += 6.0
            return clock[0]

        with mock.patch.object(pv_mod, "sleep", lambda _s: None), \
             mock.patch.object(pv_mod, "monotonic", fake_monotonic):
            suite.back_to_vault_home(attempts=3, per_attempt_timeout=10, final_timeout=25)
        self.assertEqual(back_clicks[0], 2)

        # On timeout, wait_vault_home populates sanitized step_diagnostics.
        suite2 = pv_mod.Suite.__new__(pv_mod.Suite)
        suite2.last_tree_meta = {"foreground_app": pv_mod.BUNDLE}
        suite2.step_diagnostics = {}
        suite2.tree = lambda: detail_busy
        clock2 = [0.0]

        def fake_monotonic2():
            clock2[0] += 15.0
            return clock2[0]

        with mock.patch.object(pv_mod, "sleep", lambda _s: None), \
             mock.patch.object(pv_mod, "monotonic", fake_monotonic2):
            with self.assertRaises(pv_mod.CheckFailed):
                suite2.wait_vault_home(timeout=10)
        self.assertTrue(suite2.step_diagnostics["on_detail_screen"])
        self.assertFalse(suite2.step_diagnostics["edit_enabled"])
        self.assertEqual(suite2.step_diagnostics["nav_back_count"], 1)

    def test_dismiss_if_present_waits_for_keyboard_and_unlock_retries_swallowed_submit(self):
        # Regression for run 47672277616 (18/21): cold-restart unlock(evidence=False) must wait
        # for Done keyboard dismissal to settle and retry unlock.submit if the first tap is dropped.
        suite = pv_mod.Suite.__new__(pv_mod.Suite)
        suite.master = "QaMaster#2026!"
        suite.wrong = "QaWrong#2026!"
        suite.step = None
        suite.last_tree_meta = {}
        suite.step_diagnostics = {}
        state = {"kb_polls": 0, "done_taps": 0, "submit_taps": 0}

        def fake_tree(app_only=True):
            if not app_only:
                state["kb_polls"] += 1
                if state["kb_polls"] < 2:
                    return [make_node("k1", label="a", role="key")]
                return []
            if state["done_taps"] == 0:
                return [make_node("d1", aid="nav.dismissKeyboard", label="Done", role="button")]
            if state["submit_taps"] >= 2:
                return vault_screen_nodes()
            return [make_node("u-sub", aid="unlock.submit", label="Unlock vault", role="button", enabled=True)]

        suite.tree = fake_tree
        suite.tap = lambda _n: state.__setitem__("done_taps", state["done_taps"] + 1)
        suite.enter_secret = lambda *_a, **_kw: None

        def fake_button(aid, *_labels, **_kw):
            if aid == "unlock.submit":
                state["submit_taps"] += 1

        suite.button = fake_button
        clock = [0.0]

        def fake_monotonic():
            clock[0] += 1.0
            return clock[0]

        with mock.patch.object(pv_mod, "sleep", lambda _s: None), \
             mock.patch.object(pv_mod, "monotonic", fake_monotonic):
            suite.unlock(wrong=False, evidence=False)

        self.assertEqual(state["done_taps"], 1)
        self.assertEqual(state["kb_polls"], 2)
        self.assertEqual(state["submit_taps"], 2)

    def test_delete_confirm_selects_button_over_matching_dialog_title(self):
        # Regression for runs 47674551172 & 47676474137: DeleteCredentialDialog exposes both title
        # Text("Move to trash") and Button("Move to trash") (match_count=2), and may retry if a tap
        # lands during dialog enter animation and returns to CredentialDetailScreen.
        suite = pv_mod.Suite.__new__(pv_mod.Suite)
        suite.step = None
        suite.last_tree_meta = {}
        suite.step_diagnostics = {}
        tapped = []
        state = {"confirmed": False}
        dialog_nodes = [
            make_node("dlg-title", label="Move to trash", role="text", y=300),
            make_node("dlg-body", label="You can restore this later.", role="text", y=350),
            make_node("dlg-cancel", aid="dialog.cancel", label="Cancel", role="button", y=460),
            make_node("dlg-confirm", aid="dialog.confirm", label="Move to trash", role="button", y=460),
        ]
        suite.detail = lambda _u: None
        suite.button = lambda *_a, **_kw: None
        suite.tree = lambda app_only=True: vault_screen_nodes() if state["confirmed"] else dialog_nodes

        def fake_tap(node):
            tapped.append(node["id"])
            if node["id"] == "dlg-confirm":
                state["confirmed"] = True

        suite.tap = fake_tap
        suite.assert_empty_vault = lambda: None
        suite.terminated = lambda: {101}
        suite.relaunch_locked = lambda _p: None
        suite.unlock = lambda: None
        with mock.patch.object(pv_mod, "sleep", lambda _s: None):
            suite.delete()
        self.assertEqual(tapped, ["dlg-confirm"])

    def test_delete_retries_when_first_confirm_returns_to_detail(self):
        suite = pv_mod.Suite.__new__(pv_mod.Suite)
        suite.step = None
        suite.last_tree_meta = {}
        suite.step_diagnostics = {}
        dialog_nodes = [
            make_node("dlg-title", label="Move to trash", role="text", y=300),
            make_node("dlg-cancel", aid="dialog.cancel", label="Cancel", role="button", y=460),
            make_node("dlg-confirm", aid="dialog.confirm", label="Move to trash", role="button", y=460),
        ]
        detail_nodes = [
            make_node("edit-btn", aid="credential.edit", label="Edit credential", role="button", y=120),
            make_node("del-btn", aid="credential.delete", label="Delete credential", role="button", y=120),
        ]
        state = {"opens": 0, "confirms": 0, "phase": "detail"}
        suite.detail = lambda _u: None

        def fake_button(tag, *_a, **_kw):
            if tag == "credential.delete":
                state["opens"] += 1
                state["phase"] = "dialog"

        def fake_tap(node):
            if node["id"] == "dlg-confirm":
                state["confirms"] += 1
                state["phase"] = "detail" if state["confirms"] == 1 else "vault"

        suite.button = fake_button
        suite.tap = fake_tap
        suite.tree = lambda app_only=True: (
            dialog_nodes if state["phase"] == "dialog"
            else (detail_nodes if state["phase"] == "detail" else vault_screen_nodes())
        )
        suite.assert_empty_vault = lambda: None
        suite.terminated = lambda: {101}
        suite.relaunch_locked = lambda _p: None
        suite.unlock = lambda: None
        with mock.patch.object(pv_mod, "sleep", lambda _s: None):
            suite.delete()
        self.assertEqual(state["opens"], 2)
        self.assertEqual(state["confirms"], 2)


if __name__ == "__main__":
    unittest.main()
