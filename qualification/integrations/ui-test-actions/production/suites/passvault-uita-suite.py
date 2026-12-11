#!/usr/bin/env python3
"""PassVault acceptance draft. Run only inside an isolated GitHub Actions simulator job."""

import argparse
from contextlib import ExitStack
import base64
import hashlib
import json
import os
from pathlib import Path
import plistlib
import re
import secrets
import sqlite3
import string
import subprocess
from time import monotonic, sleep

from agent import ClientError
from ui_sdk import LiveUI
from qualification_uita import Blocked, data_container, dump, gate_summary


BUNDLE = "com.passvault.ios.debug"
CONTAINER_TIMEOUT = 70  # The x86Sim container lookup can wait up to 60 s.
INSTALL_TIMEOUT = 230  # x86Sim allows 145 s for install and 70 s for installed-state verification.
PINNED_COMMIT = "78fd0144ea9b73001c2f23109f682447f0408b38"
MACHO_MAGICS = {bytes.fromhex(value) for value in (
    "feedface", "cefaedfe", "feedfacf", "cffaedfe", "cafebabe", "bebafeca", "cafebabf", "bfbafeca",
)}
DYLIB_NAME = re.compile(
    rb"^[ 	]*cmd LC_(?:LOAD|LOAD_WEAK|REEXPORT|LAZY_LOAD|LOAD_UPWARD)_DYLIB[ 	]*\n"
    rb"[ 	]*cmdsize \d+[^\n]*\n[ 	]*name ([^\n]+?) \(offset \d+\)", re.MULTILINE,
)
SQLCIPHER_DYLIB = re.compile(rb"(?:^|/)(?:libsqlcipher(?:[.\d]+)?\.dylib|sqlcipher(?:\.framework|/|$))", re.I)
SODIUM_DYLIB = re.compile(rb"(?:^|/)(?:libsodium(?:[.\d]+)?\.dylib|sodium(?:\.framework|/|$))", re.I)
OLD_BUILD = (1017004,)
TITLE = "Qualification Login"
USER = "pv-qa@example.invalid"
EDITED = USER + ".updated"
RECOVERY = "PassVault cannot recover or reset the master password."
TEXT_ROLES = ("textbox", "textfield", "textview")
MASK_GLYPHS = frozenset("\u2022\u25cf")
# Pinned testTags of the masked Compose editors. With UI_TEST_IOS_SECURE_FIELD_IDS empty, x86Sim
# classifies a Compose masked editor as a secure field only while it holds native first-responder
# focus. Once focus is cleared it reports a plain text field with its testTag and no value. The
# tag is a fixed, non-secret anchor for that unfocused state. It never selects focused redaction.
MASKED_EDITORS = {
    "master": "onboard.password", "confirmation": "onboard.confirmPassword",
    "credential": "credential.password", "unlock": "unlock.password",
    "export-passphrase": "backup.password",
}


class CheckFailed(Exception):
    """A constant, safe-to-report acceptance failure."""


class SessionRequestFailed(Exception):
    def __init__(self, operation, error):
        super().__init__("ClientError")
        self.report = {"status": "verification-error", "reason": "ClientError",
                       "error_operation": operation}
        status = error.status
        if type(status) is int and 100 <= status <= 599:
            self.report["http_status"] = status
        # Only publish fixed protocol labels. Messages and arbitrary payload fields can contain UI data.
        known_codes = {
            "action_outcome_unknown", "backend_failed", "command_timeout", "driver_error",
            "element_not_actionable", "http_error", "invalid_arguments", "permission_denied",
            "session_busy",
            "session_disconnected", "session_ended", "text_mismatch", "transport_timeout",
            "unauthorized", "unsupported_command",
        }
        code = error.code
        if isinstance(code, str) and code in known_codes:
            self.report["error_code"] = code
        elif type(status) is int and 100 <= status <= 599 and not code:
            self.report["error_code"] = "http_error"
        else:
            self.report["error_code"] = "unclassified"

        details = error.details
        if isinstance(details, dict):
            op = details.get("operation")
            if op in ("snapshot", "native_focus", "tap", "type", "app-state", "launch", "terminate"):
                self.report["backend_operation"] = op
            failure = details.get("failure")
            if failure in ("TimeoutExpired", "CalledProcessError"):
                self.report["backend_failure"] = failure
            stage = details.get("stage")
            if stage in ("focused-element", "device-profile", "native-endpoint",
                         "native-app-identity", "native-focus-identity"):
                self.report["backend_stage"] = stage
            backend_reason = details.get("backend_reason")
            if isinstance(backend_reason, str) and re.fullmatch(r"[A-Za-z0-9._:|=-]{1,64}", backend_reason):
                self.report["backend_reason"] = backend_reason


def session_request(operation, callback, *args, **kwargs):
    # Tracked in ui-test-actions#87: read-only tree.snapshot can hit transient 503/504 during
    # native focus transitions (e.g. LaunchedEffect requestFocus). Never replay mutating actions.
    attempts = 10 if operation == "tree.snapshot" else 1
    for attempt in range(attempts):
        try:
            return callback(*args, **kwargs)
        except ClientError as error:
            if attempt == attempts - 1 or error.status not in (503, 504):
                raise SessionRequestFailed(operation, error) from None
            sleep(0.8)


class LeakFound(Exception):
    """Stop immediately when an observation contains a complete canary."""


def require(condition, reason):
    if not condition:
        raise CheckFailed(reason)


def marker():
    return "".join(secrets.choice(string.ascii_lowercase) for _ in range(16))


def version(value):
    return tuple(map(int, str(value).split(".")))


def focused(node):
    return node.get("focused", node.get("properties", {}).get("focused")) is True


def password(node):
    return node.get("password", node.get("properties", {}).get("password")) is True


def named(tag, *labels):
    return lambda node: node.get("accessibility_id") == tag or (
        node.get("label", "").casefold() in {label.casefold() for label in labels}
    )


def labelled(tag, *labels):
    # Outgoing onboarding screens keep their shared onboard.next tag during a transition.
    # Require the tag and the destination label together for these controls.
    return lambda node: (node.get("accessibility_id") == tag and
                         node.get("label", "").casefold() in {label.casefold() for label in labels})


def masked_editor(tag):
    """Match a masked editor whether focused (native secure field) or unfocused (tagged text field)."""
    return lambda node: password(node) or (
        node.get("accessibility_id") == tag and node.get("role") in TEXT_ROLES
    )


def value_withheld(node):
    value = node.get("value")
    return value in ("", None) or (isinstance(value, str) and set(value) <= MASK_GLYPHS)


def editor_classification(editors):
    # Fixed labels only. Never copy a label, identifier or value into the report.
    if len(editors) != 1:
        return "unresolved" if not editors else "ambiguous"
    state = "focused" if focused(editors[0]) else "unfocused"
    return ("secure-" if password(editors[0]) else "native-text-") + state


def simulator_gap(reason):
    return {"status": "simulator-prerequisite-missing", "reason": reason}


def installed_app(device):
    result = subprocess.run(["x86sim", "--phone", device, "get_app_container", BUNDLE, "app"],
                            capture_output=True, text=True, timeout=CONTAINER_TIMEOUT, check=True)
    product = Path(result.stdout.strip())
    if not product.is_absolute() or not product.is_dir():
        raise Blocked("Installed app bundle path unavailable")
    return product.resolve()


def installed_executables(product):
    with (product / "Info.plist").open("rb") as stream:
        info = plistlib.load(stream)
    name = info["CFBundleExecutable"]
    require(info["CFBundleIdentifier"] == BUNDLE, "Installed bundle identity mismatch")
    require(isinstance(name, str) and Path(name).name == name, "Invalid installed executable name")
    main = (product / name).resolve(strict=True)
    require(main.is_relative_to(product), "Installed executable resolves outside the app bundle")
    candidates = list(product.glob("*.dylib")) + list((product / "Frameworks").rglob("*"))
    inspected = set()
    for item in (main, *sorted(candidates)):
        path = item.resolve(strict=True)
        if not path.is_relative_to(product) or path in inspected or not path.is_file():
            continue
        with path.open("rb") as stream:
            if stream.read(4) not in MACHO_MAGICS:
                continue
        inspected.add(path)
        yield path
    require(main in inspected, "Installed executable is not Mach-O")


def inspect_storage_linkage(product):
    evidence = {
        "mach_o_files_inspected": 0,
        "dylib_load_commands_inspected": 0,
        "sqlcipher_load_command": False,
        "sqlcipher_defined_symbol": False,
        "sqlcipher_string_hint": False,
        "sqlite_codec_api_defined": False,
        "sqlite3_defined_symbol": False,
        "bundled_sqlite_driver_marker": False,
        "bundled_sqlite_cinterop_marker": False,
        "raw_sodium_marker": False,
        "libsodium_load_command": False,
        "libsodium_defined_symbol": False,
    }

    def scan(*command):
        return subprocess.run(command, capture_output=True, check=True, timeout=90).stdout

    for binary in installed_executables(product):
        symbols = scan("llvm-nm-18", "--defined-only", "--just-symbol-name", str(binary)).lower().splitlines()
        strings = scan("strings", "-a", str(binary)).lower()
        dependencies = DYLIB_NAME.findall(scan("llvm-objdump-18", "--macho", "--private-headers", str(binary)))
        evidence["mach_o_files_inspected"] += 1
        evidence["dylib_load_commands_inspected"] += len(dependencies)
        evidence["sqlcipher_load_command"] |= any(SQLCIPHER_DYLIB.search(name) for name in dependencies)
        evidence["sqlcipher_defined_symbol"] |= any(name.startswith(b"_sqlcipher_") for name in symbols)
        evidence["sqlcipher_string_hint"] |= b"sqlcipher" in strings or b"cipher_version" in strings
        evidence["sqlite_codec_api_defined"] |= any(name in (b"_sqlite3_key", b"_sqlite3_rekey") for name in symbols)
        evidence["sqlite3_defined_symbol"] |= b"_sqlite3_open_v2" in symbols
        evidence["bundled_sqlite_driver_marker"] |= (
            b"bundledsqlitedriver" in strings or any(b"bundledsqlitedriver" in name for name in symbols)
        )
        evidence["bundled_sqlite_cinterop_marker"] |= (
            b"__konan_init_androidx.sqlite:sqlite-bundled-cinterop-androidxbundledsqlite" in symbols
        )
        evidence["raw_sodium_marker"] |= b"rawsodium" in strings or any(b"rawsodium" in name for name in symbols)
        evidence["libsodium_load_command"] |= any(SODIUM_DYLIB.search(name) for name in dependencies)
        evidence["libsodium_defined_symbol"] |= any(
            name in (b"_sodium_init", b"_crypto_pwhash", b"_crypto_aead_xchacha20poly1305_ietf_encrypt")
            for name in symbols
        )
    return evidence


class Suite:
    def __init__(self, ui, args, resources, results):
        self.ui = ui
        self.args = args
        self.resources = resources
        self.master, self.login, self.wrong, self.backup = (marker() for _ in range(4))
        self.canaries = [self.master, self.login, self.wrong, self.backup]
        self.results = results
        self.keyboard_transitions = {}
        # A fixed, code-defined step label for failed stages. It never carries UI text.
        self.step = None
        self.step_diagnostics = {}
        self.last_tree_meta = {}
        self.frames_checked = 0
        self.capture_ready = False
        self.device = self.call("device.info")
        require(self.device.get("platform") == "ios" and
                self.device.get("form_factor_hardware") == "simulator",
                "Acceptance requires an iOS simulator session")
        require(self.device.get("driver", {}).get("name") == "ios_x86sim",
                "Expected the x86Sim adapter")

    def reject_leaks(self, data, *, extra=()):
        for secret in (*self.canaries, *extra):
            raw = secret.encode()
            variants = (raw, secret.encode("utf-16le"), secret.encode("utf-16be"),
                        raw.hex().encode(), base64.b64encode(raw).rstrip(b"="))
            if any(variant.lower() in data.lower() for variant in variants):
                raise LeakFound("Plaintext canary in a session response, screenshot, or diagnostic file")

    def call(self, command, params=None):
        timeout = INSTALL_TIMEOUT if command == "app.install" else 80
        response = session_request(command, self.ui.action, command, params or {}, timeout=timeout)
        self.reject_leaks(json.dumps(response, ensure_ascii=False).encode())
        require(response.get("ok", True), "Session command failed")
        return response["result"]

    def tree(self, *, app_only=True, require_foreground=False):
        result = self.call("tree.snapshot", {
            "scope": "active" if app_only else "all", "force_refresh": True,
            "include_hidden": True, "limit": 2500, "max_text_len": 2048,
        })
        require(not result.get("truncated"), "Accessibility observation was truncated")
        perf = result.get("performance") if isinstance(result.get("performance"), dict) else {}
        fg = result.get("foreground_app")
        app_nodes = [node for node in result["nodes"] if node.get("owner_app") == BUNDLE]
        known_reasons = {"fg_timeout", "fg_unavailable", "busy", "connect_unavailable"}
        raw_reason = perf.get("x86sim_incomplete_reason")
        if fg == BUNDLE:
            fg_kind = "target"
        elif fg == "com.apple.InputUI":
            fg_kind = "inputui"
        elif fg == "com.apple.springboard":
            fg_kind = "springboard"
        elif not fg:
            fg_kind = "empty"
        else:
            fg_kind = "other"
        self.last_tree_meta = {
            "foreground_app_is_target": fg == BUNDLE,
            "foreground_app_kind": fg_kind,
            "x86sim_foreground_incomplete": bool(perf.get("x86sim_foreground_incomplete")),
            "x86sim_incomplete_reason": raw_reason if raw_reason in known_reasons else "",
            "x86sim_busy_count": int(perf.get("x86sim_busy_count") or 0),
            "app_nodes": min(len(app_nodes), 500),
        }
        if require_foreground and fg != BUNDLE:
            return []
        if app_only and fg not in (None, "", BUNDLE):
            return []
        return app_nodes if app_only else list(result["nodes"])

    def _recover_suspended_foreground(self):
        # Restore foreground in place only if the app process is still alive but suspended/backgrounded
        # on SpringBoard; never relaunch a crashed process (running=False must remain fail-closed).
        try:
            status = self.call("app.status", {"id": BUNDLE})
        except Exception:
            return False
        if status.get("running") is True and status.get("lifecycle") in ("suspended", "background"):
            try:
                self.call("app.foreground", {"id": BUNDLE, "wait_ready": True, "timeout_ms": 30000})
                return True
            except Exception:
                return False
        return False

    def find(self, predicate, *, timeout=35, visible=True, app_only=True, first=False, interval=0.4):
        until = monotonic() + timeout
        foreground_recovered = False
        while True:
            matches = [node for node in self.tree(app_only=app_only)
                       if (not visible or node.get("visible", True)) and predicate(node)]
            if len(matches) == 1:
                return matches[0]
            if matches and first:
                return min(matches, key=lambda node: node["bounds"]["y"])
            meta = getattr(self, "last_tree_meta", {})
            if (
                app_only
                and not matches
                and not foreground_recovered
                and meta.get("foreground_app_kind") == "springboard"
                and meta.get("app_nodes") == 0
                and not meta.get("x86sim_foreground_incomplete")
            ):
                foreground_recovered = True
                if self._recover_suspended_foreground():
                    until = max(until, monotonic() + min(timeout, 20))
                    continue
            if monotonic() >= until:
                if self.step != "security-finish" or not getattr(self, "step_diagnostics", None):
                    self.step_diagnostics = {
                        **getattr(self, "last_tree_meta", {}),
                        "match_count": min(len(matches), 50),
                    }
                raise CheckFailed("Expected accessibility target did not resolve uniquely")
            sleep(interval)

    def point(self, node):
        box = node["bounds"]
        require(box["width"] > 0 and box["height"] > 0, "Target has no actionable bounds")
        return box["x"] + box["width"] // 2, box["y"] + box["height"] // 2

    def screenshot(self):
        image = session_request("screenshot", self.ui.screenshot)
        self.reject_leaks(image)
        return image

    def tap(self, node):
        require(node.get("enabled", True), "Target is disabled")
        # Bind point coordinates to the backend viewport using a session screenshot.
        if not self.capture_ready:
            self.screenshot()
            self.capture_ready = True
        x, y = self.point(node)
        self.call("pointer.click", {"x": x, "y": y, "settle": "off"})

    def scroll(self, *, upper=False):
        viewport = self.call("device.info").get("viewport", {})
        if not viewport.get("width"):
            self.screenshot()
            self.capture_ready = True
            viewport = self.call("device.info").get("viewport", {})
        require(viewport.get("width") and viewport.get("height"), "Viewport unavailable")
        x, height = viewport["width"] // 2, viewport["height"]
        start_y = height * 45 // 100 if upper else height * 7 // 10
        end_y = height * 20 // 100 if upper else height * 3 // 10
        self.call("pointer.swipe", {"x": x, "y": start_y, "end_x": x,
                                    "end_y": end_y, "settle": "off"})

    def button(self, tag, *labels, first=False, scroll=False, exact=False,
               initial_timeout=4, timeout=35, interval=0.4):
        predicate = labelled(tag, *labels) if exact else named(tag, *labels)
        for attempt in range(4 if scroll else 1):
            try:
                wait = (initial_timeout if attempt == 0 else 6) if scroll else timeout
                node = self.find(lambda node: predicate(node) and node.get("enabled", True),
                                 timeout=wait, first=first, interval=interval)
            except CheckFailed:
                if not scroll or attempt == 3:
                    raise
                self.scroll()
            else:
                self.tap(node)
                return

    def field(self, tag, label):
        target = named(tag, label)
        return lambda node: target(node) and node.get("role") in ("textbox", "textfield", "textview")

    @staticmethod
    def _field_has_text(node, expected):
        if node.get("value") == expected:
            return True
        label = str(node.get("label") or "")
        return expected == label or expected in [part.strip() for part in label.split(",")]

    def plain(self, tag, label, value, *, append=False):
        predicate = self.field(tag, label)
        already_focused = False
        if append:
            # CredentialEditScreen hydrates existing fields asynchronously from encrypted Room,
            # may start with credential.username below the fold when editing an existing item,
            # and unfocused Compose iOS OutlinedTextField nodes may report value in label or only
            # expose value once native UITextField focus is acquired.
            node = None
            for scroll_attempt in range(3):
                try:
                    node = self.find(predicate, timeout=10 if scroll_attempt < 2 else 15)
                    break
                except CheckFailed:
                    if scroll_attempt == 2:
                        all_nodes = self.tree()
                        self.step_diagnostics = {
                            **getattr(self, "step_diagnostics", {}),
                            "invisible_match_count": min(sum(1 for n in all_nodes if predicate(n)), 50),
                            "on_edit_screen": any(named("credential.save", "Save")(n) for n in all_nodes),
                        }
                        raise
                    self.scroll()
            if not self._field_has_text(node, USER):
                try:
                    node = self.find(lambda item: predicate(item) and self._field_has_text(item, USER), timeout=5)
                except CheckFailed:
                    self.tap(node)
                    try:
                        node = self.find(lambda item: predicate(item) and focused(item), timeout=8)
                        already_focused = True
                    except CheckFailed:
                        pass
                    if not self._field_has_text(node, USER):
                        try:
                            node = self.find(
                                lambda item: predicate(item) and self._field_has_text(item, USER),
                                timeout=8,
                            )
                        except CheckFailed:
                            nodes = [n for n in self.tree() if n.get("visible", True)]
                            fields = [n for n in nodes if predicate(n)]
                            sample = fields[0] if fields else {}
                            raw_val = sample.get("value")
                            val_state = (
                                "empty" if raw_val in ("", None)
                                else ("matches_user" if raw_val == USER else "other")
                            )
                            self.step_diagnostics = {
                                **getattr(self, "last_tree_meta", {}),
                                "field_matches": len(fields),
                                "value_state": val_state,
                                "label_has_user": self._field_has_text(sample, USER) if fields else False,
                                "field_focused": focused(sample) if fields else False,
                                "on_edit_screen": any(named("credential.save", "Save")(n) for n in nodes),
                            }
                            raise CheckFailed("Edit opened with an unexpected username") from None
            before = USER
        else:
            node = self.find(predicate)
            before = ""
        for attempt in range(3):
            if attempt > 0:
                node = self.find(predicate)
                already_focused = False
            if not already_focused:
                self.tap(node)
                try:
                    self.find(lambda item: predicate(item) and focused(item), timeout=8)
                except CheckFailed:
                    if attempt == 2:
                        all_nodes = self.tree()
                        fields = [n for n in all_nodes if predicate(n)]
                        self.step_diagnostics = {
                            **getattr(self, "step_diagnostics", {}),
                            "plain_phase": "focus",
                            "field_count": len(fields),
                            "focused_count": sum(1 for n in fields if focused(n)),
                        }
                        raise
                    sleep(0.4)
                    continue
            try:
                self.call("text.insert" if append else "text.replace",
                          {"text": value, "method": "native", "settle": "off"})
                break
            except SessionRequestFailed as error:
                if attempt == 2 or error.report.get("http_status") not in (422, 503, 504):
                    raise
                sleep(0.5)
        expected = before + value
        try:
            self.find(lambda item: predicate(item) and self._field_has_text(item, expected),
                      timeout=8 if append else 35)
        except CheckFailed:
            if not append:
                raise
            # Tapping a pre-filled Compose OutlinedTextField places the caret near center,
            # so text.insert can splice ".updated" mid-string instead of at the end. Once
            # hydration of `before` was verified above, fall back to native text.replace.
            for replace_attempt in range(2):
                try:
                    self.call("text.replace",
                              {"text": expected, "method": "native", "settle": "off"})
                    break
                except SessionRequestFailed as error:
                    if replace_attempt == 1 or error.report.get("http_status") not in (422, 503, 504):
                        raise
                    node = self.find(predicate)
                    self.tap(node)
                    self.find(lambda item: predicate(item) and focused(item), timeout=8)
            try:
                self.find(lambda item: predicate(item) and self._field_has_text(item, expected))
            except CheckFailed:
                all_nodes = self.tree()
                fields = [n for n in all_nodes if predicate(n)]
                sample = fields[0] if fields else {}
                raw_val = str(sample.get("value") or "")
                self.step_diagnostics = {
                    **getattr(self, "step_diagnostics", {}),
                    "plain_phase": "verify_after_edit",
                    "field_count": len(fields),
                    "focused_count": sum(1 for n in fields if focused(n)),
                    "value_len": len(raw_val),
                    "value_matches_before": raw_val == before,
                    "value_has_suffix": value in raw_val,
                }
                raise
        self.dismiss_if_present()

    def secure_node(self, wanted=None):
        # These full-width forms expose a single secure editor. The session intentionally
        # redacts its identifier as well as its label/value; unlock still has a single editor.
        return self.find(lambda node: password(node) and
                         (wanted is None or focused(node) is wanted), timeout=22)

    def unfocused_editor(self, tag):
        # Wait for the tagged editor to settle unfocused, with no secure editor still focused.
        until = monotonic() + 22
        while True:
            nodes = [node for node in self.tree() if node.get("visible", True)]
            editors = [node for node in nodes if masked_editor(tag)(node)]
            if (len(editors) == 1 and not focused(editors[0]) and
                    not any(focused(node) and password(node) for node in nodes)):
                return editors[0]
            if monotonic() >= until:
                raise CheckFailed("Expected accessibility target did not resolve uniquely")
            sleep(0.4)

    def keyboard_key(self, label):
        try:
            return self.find(lambda node: node.get("role") == "key" and
                             node.get("label") == label, timeout=30, app_only=False)
        except CheckFailed:
            raise Blocked("x86Sim software keyboard key is unavailable through the session") from None

    def enter_secret(self, secret, tag, *, erase=0):
        # An unfocused masked editor is a tagged text field; a focused one must be a native secure field.
        for focus_attempt in range(3):
            node = None
            for scroll_attempt in range(4):
                try:
                    wait = 6 if scroll_attempt < 3 else 22
                    node = self.find(masked_editor(tag), timeout=wait)
                    break
                except CheckFailed:
                    if (self.last_tree_meta.get("foreground_app_kind") == "springboard"
                            and self.last_tree_meta.get("app_nodes") == 0):
                        try:
                            if not self.lifecycle("app.status").get("running"):
                                raise CheckFailed("Target app exited before secure input") from None
                        except SessionRequestFailed:
                            pass
                    if scroll_attempt == 3:
                        raise
                    if self.keyboard_present(self.tree(app_only=False)):
                        self.scroll(upper=True)
                    else:
                        self.scroll()
            if focus_attempt > 0 and not self.keyboard_keys_present(self.tree(app_only=False)):
                # Blur stale Compose FocusManager state (e.g., after dismiss_if_present()) so the
                # next tap triggers a fresh startInput() -> CMPTextInputView.becomeFirstResponder().
                try:
                    box = node.get("bounds") or {}
                    blur_x = int(box.get("x", 180) + max(20, box.get("width", 200) // 2))
                    blur_y = max(90, int(box.get("y", 220)) - 60)
                    self.call("pointer.click", {"x": blur_x, "y": blur_y, "settle": "off"})
                    sleep(0.45)
                    node = self.find(masked_editor(tag), timeout=10)
                except Exception:
                    pass
            if (not focused(node) or not password(node) or
                    not self.keyboard_keys_present(self.tree(app_only=False))):
                self.tap(node)
            try:
                self.secure_node(True)
                kb_until = monotonic() + 20
                while not self.keyboard_keys_present(self.tree(app_only=False)) and monotonic() < kb_until:
                    sleep(0.4)
                if self.keyboard_keys_present(self.tree(app_only=False)):
                    break
                if focus_attempt == 2:
                    break
            except CheckFailed:
                if focus_attempt == 2:
                    raise
        # Secure entry uses native keyboard taps. A full canary never enters a command payload.
        for character in ["delete"] * erase + list(secret):
            self.tap(self.keyboard_key(character))
        return self.secure_node(True)

    def assert_frame(self, name):
        if not self.args.ocr:
            raise Blocked("Screenshot redaction requires a runner OCR executable")
        # Check that OCR actually sees the target app. A black or unreadable frame is inconclusive.
        # Include stable CredentialEditScreen labels ("encrypted vault", "username", "website",
        # "favorite") plus TotpEnrollmentSection copy ("two-factor", "authenticator", "algorithm",
        # "verification codes", "email") visible directly below credential.password after blur.
        positive_controls = (
            "passvault", "password", "credential", "backup", "unlock",
            "encrypted vault", "username", "website", "favorite",
            "two-factor", "authenticator", "algorithm", "verification codes", "email",
        )
        for attempt in range(2):
            image = self.screenshot()
            # Tesseract's stdin/stdout keeps pixels and recognized text off disk and out of job logs.
            completed = subprocess.run([self.args.ocr, "stdin", "stdout", "--psm", "11"],
                                       input=image, capture_output=True, check=False, timeout=60)
            require(completed.returncode == 0, "Screenshot OCR failed")
            self.reject_leaks(completed.stdout)
            text = completed.stdout.decode(errors="replace").lower()
            compact = re.sub(r"[^a-z]", "", text)
            if any(secret in compact for secret in self.canaries):
                raise LeakFound("Canary visible in screenshot OCR")
            if any(word in text for word in positive_controls):
                self.frames_checked += 1
                return
            if attempt == 0:
                sleep(0.5)
        raise CheckFailed("Screenshot has no readable PassVault positive control")

    def redaction(self, name, tag, *, focus):
        def verify():
            node = self.secure_node(True) if focus else self.unfocused_editor(tag)
            require(node.get("value") in ("", None) if focus else value_withheld(node),
                    "Secure node returned a value")
            if password(node):
                # A natively classified secure editor, focused or not, must be fully redacted.
                require(node.get("label") in ("", "Secure field", None),
                        "Secure node label was not redacted")
                require(not node.get("accessibility_id"), "Secure node identifier was not redacted")
            if not focus:
                # Native-only classification does not cover an unfocused Compose editor (see the
                # MASKED_EDITORS note). It must still expose no value, hold no focus and show no
                # canary in the session tree, OCR frame or logs.
                self.keyboard_transitions.setdefault(name.rsplit("-", 1)[0], {})[
                    "unfocused_classification"] = editor_classification([node])
            self.assert_frame(name)
        self.stage(name, verify)

    def keyboard_present(self, nodes):
        return any(node.get("role") in ("key", "keyboard") and node.get("visible", True)
                   for node in nodes)

    def keyboard_keys_present(self, nodes):
        return any(node.get("role") == "key" and node.get("visible", True)
                   for node in nodes)

    def dismiss_if_present(self):
        nodes = self.tree()
        candidates = [node for node in nodes if node.get("visible", True) and
                      (node.get("accessibility_id") == "nav.dismissKeyboard" or
                       (node.get("role") == "button" and node.get("label") == "Done"))]
        if len(candidates) == 1:
            self.tap(candidates[0])
            until = monotonic() + 5.0
            while monotonic() < until:
                if not self.keyboard_present(self.tree(app_only=False)):
                    break
                sleep(0.3)

    def blur(self, name):
        evidence = self.keyboard_transitions.setdefault(name, {})
        until = monotonic() + 8
        while True:
            before = self.tree(app_only=False, require_foreground=True)
            editors = [node for node in before if node.get("owner_app") == BUNDLE and
                       password(node) and node.get("visible")]
            done = [node for node in before if node.get("visible") and
                    node.get("role") == "button" and node.get("owner_app") == BUNDLE and
                    named("nav.dismissKeyboard", "Done")(node)]
            ready = {
                "masked_editor_focused": len(editors) == 1 and focused(editors[0]) and
                                         editors[0].get("value") in ("", None) and
                                         editors[0].get("label") in ("", "Secure field", None) and
                                         not editors[0].get("accessibility_id"),
                "ime_keys_visible": any(node.get("role") == "key" and node.get("visible") is True
                                        for node in before),
                "one_enabled_done": len(done) == 1 and done[0].get("enabled") is True,
            }
            evidence["before_tap"] = ready
            if all(ready.values()):
                self.tap(done[0])
                evidence["tap_dispatched"] = True
                break
            if monotonic() >= until:
                raise CheckFailed("Focused field, live keyboard and app Done were not jointly observable")
            sleep(0.4)
        tag = MASKED_EDITORS[name]
        until = monotonic() + 22
        while monotonic() < until:
            nodes = self.tree(app_only=False, require_foreground=True)
            app = [node for node in nodes if node.get("owner_app") == BUNDLE and node.get("visible")]
            # x86Sim drops the secure classification together with native focus, so follow the
            # same editor by its fixed tag once it is unfocused.
            editors = [node for node in app if masked_editor(tag)(node)]
            editing = [node for node in app if focused(node) and
                       (password(node) or node.get("role") in TEXT_ROLES)]
            after = {
                "editor_focus_cleared": len(editors) == 1 and not focused(editors[0]) and
                                        not editing and value_withheld(editors[0]),
                "ime_dismissed": bool(nodes) and not self.keyboard_present(nodes),
            }
            evidence["after_tap"] = after
            # Counts and fixed labels only, so a failure is diagnosable without UI text.
            evidence["after_tap_observation"] = {
                "editor": editor_classification(editors),
                "focused_editors": len(editing),
            }
            if all(after.values()):
                return
            sleep(0.4)
        raise CheckFailed("Done did not remove both keyboard and secure-field focus")

    def secure(self, name, secret, *, erase=0, check_blur=True):
        tag = MASKED_EDITORS[name]
        self.enter_secret(secret, tag, erase=erase)
        self.redaction(name + "-focused", tag, focus=True)
        if check_blur:
            self.stage(name + "-keyboard-dismiss", lambda: self.blur(name))
            self.redaction(name + "-unfocused", tag, focus=False)

    def _onboarding_diagnostics(self, nodes):
        create_pred = labelled("onboard.next", "Create encrypted vault")
        finish_pred = labelled("onboard.finish", "Continue")
        error_phrases = (
            "the vault could not be created",
            "passvault could not",
            "verification did not complete",
        )
        create_nodes = [n for n in nodes if create_pred(n)]
        finish_nodes = [n for n in nodes if finish_pred(n)]
        return {
            "app_nodes": len(nodes),
            "on_confirm_screen": any(
                n.get("accessibility_id") == MASKED_EDITORS["confirmation"] or create_pred(n)
                for n in nodes
            ),
            "create_button_visible": any(n.get("visible", True) for n in create_nodes),
            "create_button_enabled": any(n.get("enabled", True) for n in create_nodes),
            "confirm_error_visible": any(
                any(phrase in (n.get("label") or "").casefold() for phrase in error_phrases)
                for n in nodes
            ),
            "on_security_screen": bool(finish_nodes) or any(
                n.get("accessibility_id") == "screen.auth.security-explanation"
                or n.get("label") == "How PassVault protects you"
                for n in nodes
            ),
            "on_vault_screen": any(
                n.get("accessibility_id") in ("screen.vault.root", "vault.empty", "vault.create", "nav.lock")
                or (n.get("label") or "").casefold() in ("your vault is empty", "add credential", "lock vault")
                for n in nodes
            ),
            "on_unlock_screen": any(
                n.get("accessibility_id") in ("screen.auth.unlock", "unlock.submit", "unlock.password")
                or (n.get("label") or "").casefold() == "unlock vault"
                for n in nodes
            ),
            "finish_present_any": len(finish_nodes),
            "finish_visible": sum(1 for n in finish_nodes if n.get("visible", True)),
        }

    def onboarding(self):
        self.step = "welcome-continue"
        self.button("onboard.next", "Get started", timeout=90, interval=1.0)
        self.step = "master-entry"
        self.secure("master", self.master)
        self.step = "master-continue"
        for nav_attempt in range(2):
            if nav_attempt > 0 and self._onboarding_diagnostics(self.tree())["on_confirm_screen"]:
                break
            self.button("onboard.next", "Continue", scroll=True, exact=True)
            try:
                self.find(masked_editor(MASKED_EDITORS["confirmation"]), timeout=20)
                break
            except CheckFailed:
                if self._onboarding_diagnostics(self.tree())["on_confirm_screen"]:
                    break
                if nav_attempt == 1:
                    raise
        # Deliberate mismatch, then replace it with the original passphrase.
        self.step = "confirmation-mismatch-entry"
        self.enter_secret(self.wrong, MASKED_EDITORS["confirmation"])
        self.step = "confirmation-mismatch-indicator"
        self.find(named("onboard.mismatch", "Passwords do not match"), visible=False)
        self.keyboard_transitions["master"]["confirmation_reached"] = True
        self.step = "confirmation-create-disabled"
        # Mismatch supportingText can push ConfirmationSubmitButton behind the open IME viewport.
        self.dismiss_if_present()
        disabled_create = (
            lambda node: labelled("onboard.next", "Create encrypted vault")(node)
            and not node.get("enabled", True)
        )
        for attempt in range(3):
            try:
                self.find(disabled_create, timeout=8 if attempt < 2 else 25, visible=False)
                break
            except CheckFailed:
                if attempt == 2:
                    raise
                self.scroll()
        self.step = "confirmation-entry"
        self.secure("confirmation", self.master, erase=len(self.wrong))
        self.step = "confirmation-create"
        for create_attempt in range(2):
            self.button("onboard.next", "Create encrypted vault", scroll=True, exact=True)
            submitted = False
            submit_until = monotonic() + 4.0
            while monotonic() < submit_until:
                diag = self._onboarding_diagnostics(self.tree())
                if diag["on_vault_screen"] or diag["on_security_screen"] or not (
                    diag["create_button_visible"] and diag["create_button_enabled"]
                ):
                    submitted = True
                    break
                sleep(0.4)
            if submitted or create_attempt == 1:
                break
        self.step = "security-finish"
        # Wait for 3x 64 MiB Argon2id derivations (8 passes) and navigation BEFORE scrolling.
        # At pinned 78fd0144, ObserveSessionSecurity reacts to create() (Locked) -> unlock()
        # (Unlocked) by transitioning directly to VaultRoute.Vault, skipping SecurityExplanation.
        arrive_until = monotonic() + 120.0
        while True:
            diag = self._onboarding_diagnostics(self.tree())
            self.step_diagnostics = diag
            if diag["on_vault_screen"] or diag["on_security_screen"]:
                break
            if diag["confirm_error_visible"]:
                raise CheckFailed("Vault setup reported an error banner before vault arrival")
            if monotonic() >= arrive_until:
                raise CheckFailed("Neither vault home nor security explanation appeared after vault creation")
            sleep(1.0)
        if diag["on_security_screen"] and not diag["on_vault_screen"]:
            finish_pred = lambda node: labelled("onboard.finish", "Continue")(node) and node.get("enabled", True)
            for attempt in range(6):
                try:
                    node = self.find(finish_pred, timeout=4, visible=True)
                except CheckFailed:
                    self.step_diagnostics = self._onboarding_diagnostics(self.tree())
                    if self.step_diagnostics["on_vault_screen"]:
                        break
                    if attempt == 5:
                        raise
                    self.scroll()
                else:
                    self.tap(node)
                    break
        self.step = "vault-empty"
        self.find(named("vault.empty", "Your vault is empty"), first=True)
        self.keyboard_transitions["confirmation"]["vault_reached"] = True
        self.step = None

    @staticmethod
    def _is_credential_detail(nodes):
        return any(named("credential.edit", "Edit credential", "Edit")(n) for n in nodes)

    @classmethod
    def _row_node(cls, nodes):
        if cls._is_credential_detail(nodes):
            return None
        for node in nodes:
            if not node.get("visible", True):
                continue
            aid = node.get("accessibility_id", "")
            if aid.startswith("vault.row.") and node.get("role") in ("button", "cell", "group"):
                return node
        for node in nodes:
            if not node.get("visible", True):
                continue
            aid = node.get("accessibility_id", "")
            label = node.get("label") or ""
            # CredentialCard wraps a child IconButton(vault.rowFavorite), so SIMAX leaf walk
            # descends past the vault.row.<id> Card container to its leaf Text(TITLE) node
            # (matching PassVault's own e2e/scenarios.py open_credential_detail).
            if aid != "vault.rowFavorite" and (label == TITLE or label.startswith(TITLE + ",")):
                return node
        return None

    def _is_vault_home(self, nodes):
        return not self._is_credential_detail(nodes) and any(
            named("vault.searchOpen", "Search credentials")(n)
            or named("vault.empty", "Your vault is empty")(n)
            or named("nav.lock", "Lock vault", "Lock")(n)
            for n in nodes
        )

    def wait_vault_home(self, *, timeout=20):
        until = monotonic() + timeout
        while True:
            nodes = self.tree()
            if self._is_vault_home(nodes):
                return
            if monotonic() >= until:
                edit_nodes = [n for n in nodes if named("credential.edit", "Edit credential", "Edit")(n)]
                self.step_diagnostics = {
                    **getattr(self, "last_tree_meta", {}),
                    "app_nodes": len(nodes),
                    "on_detail_screen": self._is_credential_detail(nodes),
                    "edit_enabled": any(n.get("enabled", True) for n in edit_nodes),
                    "nav_back_count": sum(1 for n in nodes if named("nav.back", "Go back", "Back")(n)),
                    "on_edit_screen": any(named("credential.save", "Save")(n) for n in nodes),
                    "on_unlock_screen": any(named("unlock.submit", "Unlock vault", "Unlock")(n) for n in nodes),
                    "on_vault_screen": any(named("nav.lock", "Lock vault", "Lock")(n) for n in nodes),
                }
                raise CheckFailed("Vault home screen did not appear after navigation")
            sleep(0.35)

    def back_to_vault_home(self, *, attempts=3, per_attempt_timeout=10, final_timeout=25):
        for attempt in range(attempts):
            if self._is_vault_home(self.tree()):
                return
            self.back()
            try:
                self.wait_vault_home(timeout=per_attempt_timeout if attempt < attempts - 1 else final_timeout)
                return
            except CheckFailed:
                if attempt == attempts - 1:
                    raise

    def row(self, *, timeout=35, allow_detail=False):
        until = monotonic() + timeout
        start = monotonic()
        scrolls = 0
        while True:
            nodes = self.tree()
            if allow_detail and self._is_credential_detail(nodes):
                return None
            hit = self._row_node(nodes)
            if hit is not None:
                return hit
            if monotonic() >= until:
                self.step_diagnostics = {
                    **getattr(self, "last_tree_meta", {}),
                    "app_nodes": len(nodes),
                    "match_count": 0,
                    "detail_phase": "find_row",
                    "on_detail_screen": self._is_credential_detail(nodes),
                    "on_vault_screen": self._is_vault_home(nodes),
                    "on_vault_empty": any(named("vault.empty", "Your vault is empty")(n) for n in nodes),
                }
                raise CheckFailed("Expected accessibility target did not resolve uniquely")
            if (
                scrolls < 2
                and monotonic() - start >= 6.0 * (scrolls + 1)
                and self._is_vault_home(nodes)
                and not any(named("vault.empty", "Your vault is empty")(n) for n in nodes)
            ):
                self.scroll()
                scrolls += 1
            sleep(0.4)

    def _find_detail_field(self, pred, *, phase, visible=True):
        try:
            return self.find(pred, visible=visible, first=True, timeout=15)
        except CheckFailed:
            if visible:
                self.scroll()
                try:
                    return self.find(pred, visible=True, first=True, timeout=15)
                except CheckFailed:
                    nodes = self.tree()
                    self.step_diagnostics = {
                        **getattr(self, "step_diagnostics", {}),
                        "detail_phase": phase,
                        "on_detail_screen": self._is_credential_detail(nodes),
                        "on_vault_screen": self._is_vault_home(nodes),
                    }
                    raise
            nodes = self.tree()
            self.step_diagnostics = {
                **getattr(self, "step_diagnostics", {}),
                "detail_phase": phase,
                "on_detail_screen": self._is_credential_detail(nodes),
                "on_vault_screen": self._is_vault_home(nodes),
            }
            raise

    def detail(self, user):
        for attempt in range(3):
            if attempt > 0 and self._is_credential_detail(self.tree()):
                break
            hit = self.row(allow_detail=attempt > 0)
            if hit is None:
                break
            self.tap(hit)
            try:
                self.find(named("credential.edit", "Edit credential", "Edit"),
                          timeout=18 if attempt < 2 else 35)
                break
            except CheckFailed:
                if attempt == 2:
                    nodes = self.tree()
                    self.step_diagnostics = {
                        **getattr(self, "step_diagnostics", {}),
                        "detail_phase": "wait_edit",
                        "on_detail_screen": self._is_credential_detail(nodes),
                        "on_vault_screen": self._is_vault_home(nodes),
                    }
                    raise
        # CredentialDetailScreen renders TITLE in both EditorialPageHeader and CredentialField("Title").
        self._find_detail_field(lambda node: node.get("label") == TITLE, phase="verify_title")
        self._find_detail_field(
            lambda node: user in (node.get("label"), node.get("value")),
            phase="verify_user",
        )
        self._find_detail_field(
            lambda node: "password is hidden" in node.get("label", "").casefold(),
            phase="verify_hidden_password",
            visible=False,
        )

    def back(self):
        self.button("nav.back", "Go back", "Back")

    def create_and_edit(self):
        self.step = "credential-open"
        for attempt in range(2):
            self.button("vault.create", "Add credential", first=True)
            self.step = "credential-title"
            try:
                self.find(named("credential.title", "Title"), timeout=15 if attempt == 0 else 35)
                break
            except CheckFailed:
                if attempt == 0 and any(named("vault.create", "Add credential")(n) for n in self.tree()):
                    self.step = "credential-open"
                    continue
                raise
        self.plain("credential.title", "Title", TITLE)
        self.step = "credential-username"
        self.plain("credential.username", "Username", USER)
        self.step = "credential-password"
        self.secure("credential", self.login)
        self.step = "credential-save-1"
        self.button("credential.save", "Save")
        self.step = "credential-detail-wait"
        # CredentialDetailTopBar binds credential.edit enabled = isCredentialLoaded && !isBusy,
        # and CredentialEventRouter.requestLeave() drops nav.back while isBusy is true.
        self.find(lambda node: named("credential.edit", "Edit credential", "Edit")(node) and node.get("enabled", True))
        sleep(0.55)
        self.step = "credential-back-1"
        self.back_to_vault_home()
        self.step = "credential-detail-open"
        self.detail(USER)
        self.step = "credential-edit-open"
        for attempt in range(3):
            self.button("credential.edit", "Edit credential", "Edit")
            try:
                self.find(named("credential.save", "Save"), timeout=10 if attempt < 2 else 35)
                break
            except CheckFailed:
                if attempt == 2:
                    raise
        self.step = "credential-edit-username"
        self.plain("credential.username", "Username", ".updated", append=True)
        self.step = "credential-save-2"
        self.button("credential.save", "Save")
        self.step = "credential-edit-verify"
        self.find(lambda node: named("credential.edit", "Edit credential", "Edit")(node) and node.get("enabled", True))
        self.find(lambda node: EDITED in (node.get("label"), node.get("value")), first=True)
        sleep(0.55)
        self.step = "credential-back-2"
        self.back_to_vault_home()
        self.step = None

    def assert_locked(self, *, timeout=35, interval=0.4):
        self.find(named("unlock.submit", "Unlock vault", "Unlock"),
                  timeout=timeout, interval=interval, visible=False)
        require(not any(node.get("label") == TITLE or
                        node.get("accessibility_id", "").startswith("vault.row.")
                        for node in self.tree()), "Credential data was available while locked")

    def unlock(self, *, wrong=False, evidence=False):
        if evidence:
            self.secure("unlock", self.master)
        else:
            self.enter_secret(self.wrong if wrong else self.master, MASKED_EDITORS["unlock"])
            self.dismiss_if_present()
        submit_pred = named("unlock.submit", "Unlock vault", "Unlock")
        for attempt in range(2):
            self.button("unlock.submit", "Unlock vault", "Unlock", scroll=True)
            if wrong:
                try:
                    self.find(named("unlock.error", "Incorrect master password. Check it and try again."),
                              timeout=25 if attempt == 0 else 75, interval=0.8, first=True)
                    break
                except CheckFailed:
                    if attempt == 0 and any(
                        submit_pred(n) and n.get("enabled", True) for n in self.tree()
                    ):
                        continue
                    raise
            else:
                try:
                    self.find(named("nav.lock", "Lock vault", "Lock"),
                              timeout=30 if attempt == 0 else 75, interval=0.8)
                    break
                except CheckFailed:
                    if attempt == 0 and any(
                        submit_pred(n) and n.get("enabled", True) for n in self.tree()
                    ):
                        continue
                    raise
        if wrong:
            self.assert_locked()
            # The pinned view model clears the field on rejection and canUnlock
            # then disables this button. Verify without reading the secure value.
            self.find(lambda node: submit_pred(node) and node.get("role") == "button"
                      and node.get("enabled") is False, visible=False)

    def lock(self):
        for attempt in range(3):
            try:
                self.button("nav.lock", "Lock vault", "Lock")
            except CheckFailed:
                if attempt < 2 and any(named("nav.vault", "Vault")(n) for n in self.tree()):
                    self.button("nav.vault", "Vault", first=True)
                    continue
                raise
            try:
                self.assert_locked(timeout=12 if attempt < 2 else 35)
                return
            except CheckFailed:
                if attempt == 2:
                    raise

    def lock_and_recover(self):
        self.step = "lock-vault"
        self.lock()
        self.step = "unlock-forgot-open"
        for attempt in range(2):
            self.button("unlock.forgot", "Forgot password?", "Forgot master password?", scroll=True)
            self.step = "unlock-recovery-copy"
            try:
                self.find(lambda node: RECOVERY in node.get("label", "") or RECOVERY in node.get("value", ""),
                          timeout=15 if attempt == 0 else 35)
                break
            except CheckFailed:
                if attempt == 1:
                    raise
                self.step = "unlock-forgot-open"
        self.step = "unlock-recovery-close"
        self.button("dialog.close", "OK", "Close")
        self.step = "unlock-wrong-password"
        self.unlock(wrong=True)
        self.step = "unlock-right-password"
        self.unlock(evidence=True)
        self.step = "unlock-detail-verify"
        self.detail(EDITED)
        self.step = "unlock-back-home"
        self.back_to_vault_home()
        self.step = None

    def lifecycle(self, command):
        params = {"id": BUNDLE}
        if command == "app.launch":
            # Allow the full 50-second bridge request within UITA's 60-second command limit.
            params["timeout_ms"] = 60000
        return self.call(command, params)

    def terminated(self):
        previous = self.lifecycle("app.status")
        pids = set(previous["process_ids"])
        require(previous.get("running") is True and pids, "Expected a live PassVault process")
        self.lifecycle("app.terminate")
        until = monotonic() + 30
        while monotonic() < until:
            status = self.lifecycle("app.status")
            if status.get("running") is False and not status["process_ids"]:
                return pids
            sleep(0.5)
        raise CheckFailed("PassVault was still running after termination")

    def relaunch_locked(self, previous):
        self.lifecycle("app.launch")
        current = set(self.lifecycle("app.status")["process_ids"])
        require(current and not previous.intersection(current), "Expected a fresh PassVault process")
        self.assert_locked(timeout=90, interval=1.0)

    def cold_restart(self):
        self.step = "cold-restart-terminate"
        previous = self.terminated()
        self.step = "cold-restart-database"
        self.stage("encrypted-room-database", self.check_database)
        self.step = "cold-restart-relaunch"
        self.relaunch_locked(previous)
        self.step = "cold-restart-unlock-wrong"
        self.unlock(wrong=True)
        self.step = "cold-restart-unlock-right"
        self.unlock()
        self.step = "cold-restart-detail"
        self.detail(EDITED)
        self.step = "cold-restart-back"
        self.back_to_vault_home()
        self.step = None

    def sqlcipher(self):
        evidence = inspect_storage_linkage(installed_app(self.device["device_id"]))
        receipt = json.loads(self.args.build_receipt.read_text()) if self.args.build_receipt else {}
        pinned = receipt.get("commit") == PINNED_COMMIT and receipt.get("bundle_id") == BUNDLE
        # Kotlin/Native can inline the driver class. Its bundled SQLite cinterop
        # initializer and a defined SQLite entry point corroborate the static build.
        bundled_sqlite = evidence["bundled_sqlite_driver_marker"] or (
            evidence["bundled_sqlite_cinterop_marker"] and evidence["sqlite3_defined_symbol"]
        )
        result = {"evidence": evidence, "expected_source_commit": PINNED_COMMIT,
                  "receipt_matches_source_pin": pinned}
        if evidence["sqlcipher_load_command"] or evidence["sqlcipher_defined_symbol"]:
            result.update(status="fail", reason="Installed product has SQLCipher linkage evidence; this contradicts the pinned build.")
        elif not evidence["dylib_load_commands_inspected"]:
            result.update(status="verification-error",
                          reason="No Mach-O dylib load commands were decoded from the installed product.")
        elif evidence["sqlite_codec_api_defined"] or evidence["sqlcipher_string_hint"]:
            result.update(status="verification-error",
                          reason="Installed product has cipher markers without conclusive SQLCipher linkage evidence.")
        elif not pinned:
            result.update(status="verification-error",
                          reason="A matching producer receipt is required for a pinned-source coverage classification.")
        elif not (bundled_sqlite and
                  (evidence["libsodium_load_command"] or evidence["libsodium_defined_symbol"])):
            result.update(status="verification-error",
                          reason="Binary inspection did not corroborate both BundledSQLiteDriver and the libsodium backend.")
        else:
            result.update(status="not-shipped-at-pinned-commit",
                          reason="The pin uses Room BundledSQLiteDriver with rawSodium/libsodium encrypted records. "
                                 "Inspection corroborated bundled SQLite and libsodium linkage and found no SQLCipher markers.")
        self.results["sqlcipher"] = result

    def check_database(self):
        database = self.args.database
        if database is None:
            container = data_container(self.device["device_id"], BUNDLE, timeout=CONTAINER_TIMEOUT)
            database = container / "Library/Application Support/PassVault/passvault.db"
        if not database.is_file():
            raise Blocked("App-owned Room database file unavailable")
        for suffix in ("", "-wal", "-shm", "-journal"):
            file = database.with_name(database.name + suffix)
            if file.is_file():
                data = file.read_bytes()
                self.reject_leaks(data, extra=(TITLE, USER, EDITED))
        with sqlite3.connect(database.resolve().as_uri() + "?mode=ro", uri=True) as connection:
            cols = connection.execute(
                "SELECT count(*) FROM credential_records WHERE typeof(summary_payload)='blob' "
                "AND length(summary_payload)>0 AND typeof(secret_payload)='blob' AND length(secret_payload)>0"
            ).fetchone()
            require(cols == (1,) and
                    connection.execute("SELECT count(*) FROM credential_records").fetchone() == (1,),
                    "Expected exactly one credential with encrypted payloads in Room")
            require(connection.execute("SELECT count(*) FROM vault_metadata").fetchone() == (1,),
                    "Expected one vault metadata row")
            cipher = connection.execute("PRAGMA cipher_version").fetchone()
            require(cipher is None, "Runner database probe did not use stock SQLite")

    def pick(self, name):
        require(bool(self.args.picker.get(name)), "Configured Files picker profile lacks required selectors")
        for step in self.args.picker[name]:
            owners = set(step["owners"])
            self.tap(self.find(lambda node: node.get("owner_app") in owners and
                               node.get("label", "").casefold() == step["label"].casefold() and
                               (step.get("role") is None or node.get("role") == step["role"]),
                               app_only=False))

    def settings_backup(self, name):
        self.button("nav.settings", "Settings")
        self.button("backup." + name, "Export" if name == "export" else "Import", scroll=True)

    def delete(self):
        self.step = "delete-detail"
        self.detail(EDITED)
        confirm_pred = named("dialog.confirm", "Move to trash", "Delete permanently")
        for attempt in range(2):
            self.step = "delete-open-dialog"
            self.button("credential.delete", "Delete credential", "Delete")
            # VaultRouteAdapters passes encryptedTrash=true, so DeleteCredentialDialog labels
            # both the dialog title and dialog.confirm "Move to trash" (match_count=2 on run 47674551172).
            # Wait briefly for dialog enter animation to settle and filter to role=="button" / aid=="dialog.confirm"
            # so pointer coordinates never land on the dialog title or scrim.
            self.step = "delete-confirm"
            confirm_node = self.find(
                lambda node: confirm_pred(node) and node.get("enabled", True) and (
                    node.get("role") == "button" or node.get("accessibility_id") == "dialog.confirm"
                ),
                first=True,
            )
            sleep(0.4)
            confirm_node = self.find(
                lambda node: confirm_pred(node) and node.get("enabled", True) and (
                    node.get("role") == "button" or node.get("accessibility_id") == "dialog.confirm"
                ),
                first=True,
                timeout=10,
            )
            self.tap(confirm_node)
            # Confirm we leave CredentialDetailScreen; if the tap hit scrim during dialog animation, retry once.
            until = monotonic() + 10
            left_detail = False
            while monotonic() < until:
                nodes = self.tree()
                dialog_open = any(named("dialog.cancel", "Cancel")(n) for n in nodes)
                if not dialog_open and not self._is_credential_detail(nodes):
                    left_detail = True
                    break
                if not dialog_open and self._is_credential_detail(nodes) and attempt == 0:
                    break
                sleep(0.3)
            if left_detail:
                break
        self.step = "delete-verify-empty-1"
        self.assert_empty_vault()
        self.step = "delete-relaunch"
        self.relaunch_locked(self.terminated())
        self.step = "delete-unlock"
        self.unlock()
        self.step = "delete-verify-empty-2"
        self.assert_empty_vault()
        self.step = None

    def assert_empty_vault(self):
        empty_pred = named("vault.empty", "Your vault is empty")
        try:
            self.find(empty_pred, first=True)
        except CheckFailed:
            all_nodes = self.tree()
            if any(empty_pred(n) for n in all_nodes):
                self.scroll()
                self.find(empty_pred, first=True, timeout=15)
            else:
                self.step_diagnostics = {
                    **getattr(self, "last_tree_meta", {}),
                    "match_count": 0,
                    "on_detail": self._is_credential_detail(all_nodes),
                    "on_vault_home": self._is_vault_home(all_nodes),
                    "has_row": self._row_node(all_nodes) is not None,
                    "has_dialog": any(named("dialog.confirm", "dialog.cancel", "Cancel")(n) for n in all_nodes),
                    "has_no_results": any(named("vault.noResults", "No matching credentials")(n) for n in all_nodes),
                }
                raise
        require(not any(node.get("label") == TITLE or
                        node.get("accessibility_id", "").startswith("vault.row.")
                        for node in self.tree()), "Deleted credential remains in the vault")

    def backup_restore(self):
        backup = self.args.backup_file
        previous_digest = None
        if backup is None:
            container = data_container(self.device["device_id"], BUNDLE, timeout=CONTAINER_TIMEOUT)
            documents = container / "Documents"
            existing = set(documents.rglob("*.pvault"))
        elif backup.is_file():
            previous_digest = hashlib.sha256(backup.read_bytes()).digest()
        self.settings_backup("export")
        self.secure("export-passphrase", self.backup, check_blur=False)
        self.dismiss_if_present()
        self.button("backup.pickDestination", "Save encrypted backup", scroll=True)
        self.pick("export")
        self.find(named("backup.success"), timeout=90)
        if backup is None:
            exports = sorted(set(documents.rglob("*.pvault")) - existing)
            if len(exports) != 1:
                raise Blocked("Expected one .pvault in the app-owned Documents export location")
            backup = exports[0]
        if not backup.is_file():
            raise Blocked("Exported .pvault file unavailable for byte inspection")
        content = backup.read_bytes()
        require(previous_digest is None or hashlib.sha256(content).digest() != previous_digest,
                "Export did not replace the previous backup contents")
        require(len(content) > 32 and content[:8] in (b"PVBACK\x02\x00", b"PVBACK\x03\x00"),
                "Exported backup has an invalid header or is truncated")
        self.reject_leaks(content, extra=(TITLE, USER, EDITED))
        self.results["backup-export-canaries"] = {"status": "pass", "plaintext_matches": 0}
        self.back()
        self.button("nav.vault", "Vault")
        self.delete()
        self.results["credential-delete"] = {"status": "pass"}
        self.settings_backup("import")
        self.button("backup.pickSource", "Choose encrypted backup")
        self.pick("import")
        self.enter_secret(self.wrong, MASKED_EDITORS["export-passphrase"])
        self.dismiss_if_present()
        if any(named("backup.validate")(node) and node.get("enabled", True)
               for node in self.tree()):
            self.button("backup.validate")
        self.find(named("backup.error"), timeout=65)
        require(not any(node.get("accessibility_id") == "backup.restore" and node.get("enabled", True)
                        for node in self.tree()), "Wrong backup passphrase enabled restore")
        self.relaunch_locked(self.terminated())
        self.unlock()
        self.assert_empty_vault()
        self.results["backup-wrong-password"] = {"status": "pass"}
        self.settings_backup("import")
        self.button("backup.pickSource", "Choose encrypted backup")
        self.pick("import")
        self.enter_secret(self.backup, MASKED_EDITORS["export-passphrase"])
        self.dismiss_if_present()
        if any(named("backup.validate")(node) and node.get("enabled", True)
               for node in self.tree()):
            self.button("backup.validate")
        self.find(named("backup.summary"), timeout=90)
        self.button("backup.restore", "Restore encrypted backup", scroll=True)
        self.button("dialog.confirm", "Restore backup", "Restore")
        self.assert_locked()
        self.unlock()
        self.detail(EDITED)
        self.back()

    def runner(self, operation, **params):
        if self.args.runner is None:
            raise Blocked("Runner-side simulator capability is unavailable")
        request = {"operation": operation, "bundle_id": BUNDLE,
                   "device_id": self.device["device_id"], **params}
        result = subprocess.run([str(self.args.runner)], input=json.dumps(request).encode(),
                                capture_output=True, check=False, timeout=100)
        self.reject_leaks(result.stdout + result.stderr)
        if result.returncode == 77:
            raise Blocked("Runner reports the requested simulator capability is unsupported")
        require(result.returncode == 0, "Runner-side operation failed")
        return json.loads(result.stdout)

    def upgrade(self):
        if not self.args.upgrade_app or not self.args.base_app:
            raise Blocked("Runner did not supply both trusted .app products")
        def info(product):
            with (product / "Info.plist").open("rb") as handle:
                return plistlib.load(handle)
        old, new = map(info, (self.args.base_app, self.args.upgrade_app))
        require(old["CFBundleIdentifier"] == new["CFBundleIdentifier"] == BUNDLE,
                "Upgrade must preserve bundle identity")
        require(version(old["CFBundleVersion"]) == OLD_BUILD and
                version(new["CFBundleVersion"]) > OLD_BUILD, "Upgrade build must be strictly newer")
        if self.args.upgrade_connection is None:
            raise Blocked("Upgrade requires a second UI Test Actions session mapped to the upgrade build")
        baseline = self.runner("installed-build")
        require(baseline["build"] == str(old["CFBundleVersion"]) and baseline.get("container_id"),
                "Installed baseline or container identity unavailable")
        self.terminated()
        session_request("session.close", self.ui.close_session)
        self.ui = self.resources.enter_context(
            session_request("session.open", LiveUI.open,
                            self.args.upgrade_connection, self.args.upgrade_token_file, timeout=80)
        )
        self.capture_ready = False
        require(self.call("device.info").get("device_id") == self.device.get("device_id"),
                "Upgrade session selected a different device")
        require(self.lifecycle("app.install")["installed"], "Upgrade installation was not verified")
        installed = self.runner("installed-build")
        require(installed["container_id"] == baseline["container_id"],
                "Upgrade did not preserve the app data container")
        require(installed["build"] == str(new["CFBundleVersion"]),
                "Installed build did not change")
        self.lifecycle("app.launch")
        self.assert_locked()
        self.unlock()
        self.detail(EDITED)
        self.back()

    def biometric_availability(self):
        self.button("nav.settings", "Settings")
        self.button("settings.security", "Security Settings")
        return self.find(named("settings.biometric"), visible=False)

    def biometric_unavailable_fallback(self):
        self.step = "biometric-availability"
        availability = self.biometric_availability()
        require(not availability.get("enabled", True), "Unavailable biometric control can be enabled")
        self.step = "biometric-copy"
        self.find(lambda node: node.get("label") in (
            "Biometric authentication is not available on this device.",
            "Set up biometrics in your device settings first."), visible=False, first=True)
        self.step = "biometric-back"
        self.back()
        self.step = "biometric-lock"
        self.lock()
        self.step = "biometric-verify-absent"
        require(not any(node.get("accessibility_id") == "unlock.biometric"
                        and node.get("enabled", True) for node in self.tree()),
                "Biometric unlock was offered without enrollment")
        self.step = "biometric-unlock"
        self.unlock()
        self.step = None

    def biometrics(self):
        availability = self.biometric_availability()
        require(availability.get("enabled", True), "Enrolled biometric switch unavailable")

        def stimulus(outcome):
            receipt = self.runner("biometric", outcome=outcome)
            require(receipt.get("delivered_to_pending_challenge") is True,
                    "Biometric stimulus did not target a pending challenge")
            require(receipt.get("outcome") == outcome, "Biometric stimulus returned an unexpected outcome")

        self.tap(availability)
        stimulus("match")
        self.find(lambda node: node.get("label", "").endswith("unlock is on"))
        self.terminated()
        self.lifecycle("app.launch")
        self.assert_locked()
        self.button("unlock.biometric", "Unlock with Face ID", "Unlock with Touch ID")
        stimulus("reject")
        self.assert_locked()
        self.find(lambda node: node.get("accessibility_id") == "unlock.biometric" and
                  node.get("enabled", True))
        self.results["biometric-reject"] = {"status": "pass"}
        self.button("unlock.biometric", "Unlock with Face ID", "Unlock with Touch ID")
        stimulus("match")
        self.detail(EDITED)
        self.results["biometric-match"] = {"status": "pass"}
        self.back()
        self.button("nav.settings", "Settings")
        self.button("settings.security", "Security Settings")
        self.button("settings.biometric")
        self.find(lambda node: node.get("label", "").endswith("unlock is off"))
        self.back()
        self.lock()
        require(not any(node.get("accessibility_id") == "unlock.biometric" and node.get("enabled", True)
                        for node in self.tree()), "Biometric UI remained enabled after disabling")
        self.unlock()

    def protected_keychain(self):
        receipt = self.runner("keychain-status")
        require(receipt.get("protected_add_read_delete") is True and
                receipt.get("data_exported") is False and receipt.get("securityd_build"),
                "Protected Keychain add/read/delete receipt incomplete")

    def stage(self, name, callback):
        outer, self.step = self.step, None
        outer_diag, self.step_diagnostics = self.step_diagnostics, {}
        try:
            self.run_stage(name, callback)
            if self.results[name]["status"] != "pass":
                if self.step:
                    self.results[name]["step"] = self.step
                if self.step_diagnostics:
                    diag = dict(self.step_diagnostics)
                    if diag.get("foreground_app_is_target") is False:
                        try:
                            status_info = self.lifecycle("app.status")
                            diag["app_running"] = bool(status_info.get("running"))
                            lc = status_info.get("lifecycle")
                            if lc in ("busy", "foreground", "background", "suspended", "running", "other"):
                                diag["lifecycle"] = lc
                            exit_report = status_info.get("last_exit")
                            if isinstance(exit_report, dict):
                                how = str(exit_report.get("how", ""))
                                cat = str(exit_report.get("category", ""))
                                allowed_cats = {
                                    "dyld-library-not-loaded", "dyld-symbol-not-found", "dyld",
                                    "translator", "abort-with-payload", "unclassified",
                                }
                                diag["last_exit"] = {
                                    "how": how if re.fullmatch(r"SIG[A-Z0-9]+|exit\([0-9]{1,3}\)|other", how) else "other",
                                    "category": cat if cat in allowed_cats else "unclassified",
                                }
                        except Exception:
                            diag["app_running"] = None
                    self.results[name]["diagnostics"] = diag
        finally:
            self.step = outer
            self.step_diagnostics = outer_diag
        return self.results[name]["status"] == "pass"

    def run_stage(self, name, callback):
        try:
            callback()
        except Blocked as error:
            self.results[name] = {"status": "blocked", "reason": str(error)}
        except CheckFailed as error:
            self.results[name] = {"status": "fail", "reason": str(error)}
        except SessionRequestFailed as error:
            self.results[name] = error.report
        except (OSError, ValueError, KeyError, TypeError, sqlite3.Error,
                subprocess.SubprocessError) as error:
            self.results[name] = {"status": "verification-error", "reason": type(error).__name__}
        else:
            self.results.setdefault(name, {"status": "pass"})

    def finalized_logs(self):
        if not self.args.logs_ready:
            self.logs()
            raise Blocked("Logs scanned while live; final session and runner diagnostics were not collected")
        session_request("session.close", self.ui.close_session)
        until = monotonic() + 45
        while not self.args.logs_ready.is_file():
            if monotonic() >= until:
                raise Blocked("Owning workflow did not confirm final diagnostic log collection")
            sleep(0.4)
        self.logs()

    def logs(self):
        if not self.args.log:
            raise Blocked("No session and runner diagnostic logs supplied for canary audit")
        for log in self.args.log:
            self.reject_leaks(log.read_bytes())
        require(self.frames_checked > 0, "No positive-control screenshot was checked")

    def run(self):
        self.stage("sqlcipher", self.sqlcipher)
        baseline = self.stage("launch", lambda: self.lifecycle("app.launch"))
        onboarded = baseline and self.stage("onboarding-and-vault-creation", self.onboarding)
        created = onboarded and self.stage("credential-create-read-edit", self.create_and_edit)
        if created:
            unlocked = self.stage("lock-invalid-password-and-recovery-copy", self.lock_and_recover)
            restarted = unlocked and self.stage("cold-restart", self.cold_restart)
            if restarted:
                if "same-container-upgrade" not in self.results:
                    self.stage("same-container-upgrade", self.upgrade)
                    self.stage("return-to-vault-after-upgrade", self.resume_vault)
                if self.args.biometric == "unavailable":
                    self.stage("biometric-unavailable-fallback", self.biometric_unavailable_fallback)
                elif self.args.biometric == "enrolled" and self.stage("biometric-simulator", self.biometrics):
                    self.stage("keychain", self.protected_keychain)
                if "export-import-and-restore" not in self.results:
                    if self.stage("return-to-vault-for-backup", self.resume_vault):
                        self.stage("export-import-and-restore", self.backup_restore)
                if "credential-delete" not in self.results and self.stage("return-to-vault-for-delete", self.resume_vault):
                    self.stage("credential-delete", self.delete)
        self.stage("canary-log-scan", self.finalized_logs)

    def resume_vault(self):
        if not self.lifecycle("app.status").get("running"):
            self.lifecycle("app.launch")
        nodes = self.tree()
        if any(named("unlock.submit", "Unlock vault", "Unlock")(node) for node in nodes):
            self.unlock()
        for _ in range(4):
            nodes = self.tree()
            if self._row_node(nodes) is not None:
                return
            if any(named("nav.vault", "Vault")(node) for node in nodes):
                self.button("nav.vault", "Vault", first=True)
                self.row()
                return
            if any(named("nav.back", "Go back", "Back")(node) for node in nodes):
                self.back()
            else:
                sleep(0.4)
        raise CheckFailed("Could not restore the main vault route")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--connection", required=True, type=Path)
    parser.add_argument("--token-file", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--ocr")
    parser.add_argument("--log", action="append", type=Path, default=[])
    parser.add_argument("--logs-ready", type=Path)
    parser.add_argument("--database", type=Path)
    parser.add_argument("--backup-file", type=Path)
    parser.add_argument("--picker-profile", type=Path)
    parser.add_argument("--runner", type=Path)
    parser.add_argument("--base-app", type=Path)
    parser.add_argument("--build-receipt", type=Path)
    parser.add_argument("--strict-all-gates", action="store_true")
    parser.add_argument("--upgrade-app", type=Path)
    parser.add_argument("--upgrade-connection", type=Path)
    parser.add_argument("--upgrade-token-file", type=Path)
    parser.add_argument("--biometric", choices=("unknown", "unavailable", "enrolled"), default="unknown")
    args = parser.parse_args()
    if os.environ.get("GITHUB_ACTIONS") != "true" or not os.environ.get("GITHUB_RUN_ID"):
        parser.error("This draft is for a GitHub Actions simulator job")
    if os.environ.get("UI_TEST_IOS_SECURE_FIELD_IDS") != "":
        parser.error("Start the session and suite with UI_TEST_IOS_SECURE_FIELD_IDS set to the empty string")
    if args.logs_ready and args.logs_ready.exists():
        parser.error("The final-log receipt must be new for this run")
    if bool(args.upgrade_connection) != bool(args.upgrade_token_file):
        parser.error("Both upgrade session arguments are required together")
    args.output.parent.mkdir(parents=True, exist_ok=True)
    physical_case = "physical-device-biometry-and-keychain"
    cases = {
        physical_case: {
            "status": "physical-device-external",
            "reason": "Hardware Face ID or Touch ID and Secure Enclave-backed Keychain "
                      "access control require a physical iOS device.",
        },
    }
    if not args.upgrade_app and not args.upgrade_connection:
        cases["same-container-upgrade"] = simulator_gap(
            "The runner supplied neither a newer app nor a second allowlisted session for the same guest."
        )
    if args.biometric == "unknown":
        cases["biometric-simulator"] = simulator_gap("The job supplied no explicit x86Sim enrollment profile.")
    elif args.biometric == "unavailable":
        cases["biometric-simulator"] = simulator_gap(
            "The supplied profile declares biometry unavailable. Enrollment, match and reject need an enrolled profile."
        )
    if args.biometric != "enrolled":
        cases["keychain"] = simulator_gap("The job supplied no enrolled biometric profile for the protected SecItem probe.")
    if not args.picker_profile:
        cases["export-import-and-restore"] = simulator_gap("The runner supplied no verified English Files picker profile.")
    expected = ("sqlcipher", "launch", "onboarding-and-vault-creation", "credential-create-read-edit",
                "master-focused", "master-keyboard-dismiss", "master-unfocused", "confirmation-focused",
                "confirmation-keyboard-dismiss", "confirmation-unfocused", "credential-focused",
                "credential-keyboard-dismiss", "credential-unfocused",
                "lock-invalid-password-and-recovery-copy", "unlock-focused", "unlock-keyboard-dismiss", "unlock-unfocused",
                "cold-restart", "encrypted-room-database", "same-container-upgrade", "biometric-simulator",
                "keychain", "export-import-and-restore", "credential-delete", "canary-log-scan")
    if args.biometric == "unavailable":
        expected += ("biometric-unavailable-fallback",)
    else:
        cases["biometric-unavailable-fallback"] = simulator_gap(
            "The runner supplied no separate simulator unavailable-biometry control."
        )
    suite = None
    try:
        args.picker = json.loads(args.picker_profile.read_text()) if args.picker_profile else {}
        with ExitStack() as resources:
            ui = resources.enter_context(
                session_request("session.open", LiveUI.open, args.connection, args.token_file, timeout=80)
            )
            suite = Suite(ui, args, resources, cases)
            suite.run()
    except LeakFound:
        cases["canary-leak"] = {"status": "fail", "reason": "Complete synthetic canary observed."}
    except CheckFailed as error:
        cases["session"] = {"status": "fail", "reason": str(error)}
    except SessionRequestFailed as error:
        cases["session"] = error.report
    except Exception as error:
        cases["session"] = {"status": "verification-error", "reason": type(error).__name__}
    for parent, children in (
        ("export-import-and-restore", ("export-passphrase-focused", "backup-export-canaries", "backup-wrong-password")),
        ("biometric-simulator", ("biometric-reject", "biometric-match")),
    ):
        disposition = cases.get(parent, {})
        if disposition.get("status") == "simulator-prerequisite-missing":
            for child in children:
                cases.setdefault(child, disposition.copy())
        expected += children
    for name in expected:
        cases.setdefault(name, {"status": "blocked", "reason": "Required upstream state or capability was not established."})
    summary = gate_summary(cases, strict_all_gates=args.strict_all_gates,
                           physical_device=(physical_case,), source_exclusions=("sqlcipher",))
    report = {"bundle_id": BUNDLE, "simulator_only": True, "status": summary["status"],
              "canary_detected": "canary-leak" in cases, "ocr_frames_checked": suite.frames_checked if suite else 0,
              "keyboard_transitions": suite.keyboard_transitions if suite else {},
              "sqlcipher_product_requirement": "external-owner-ruling",
              "cases": cases, "summary": summary}
    dump(args.output, report)
    return int(summary["status"] == "failed")


if __name__ == "__main__":
    raise SystemExit(main())
