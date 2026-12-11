#!/usr/bin/env python3
"""Hosted Actions acceptance for KiraBot. All UI uses ui-test-actions LiveUI."""

import argparse
import http.client
import json
import os
from pathlib import Path
import re
import subprocess
import sys
from time import monotonic, sleep
from traceback import walk_tb
from urllib.parse import urlsplit
from urllib.request import Request, urlopen

from kirabot_audio import capture_playback
from qualification_uita import Blocked, Device, ci_only, data_container, dump, gate_summary, reply_result
from agent import ClientError
from ui_sdk import LiveUI

APP = "dev.kira.app"
LOCKED = "secure key storage is locked or unavailable"
MEMORY = "Kira fixture prefers paper notebooks"
REMINDER = "Kira fixture reminder"
CANARY = b"fixture-key-kira"
LIVE_VOICE_GAP = (
    "The hosted fixture serves POST /v1/audio/transcriptions and returns an intentional HTTP 503 "
    "from POST /v1/realtime/client_secrets. The local echo route requires a dedicated live-provider handoff."
)
DEFAULT_JOURNEYS = (
    "theme", "provider", "stream", "retry", "memory", "agents", "inbox", "recovery",
    "disk", "disk_cipher", "chat_actions", "voice_message", "voice_playback", "live_voice_setup", "secure_field",
)


class Suite:
    def __init__(self, ui, options, results):
        self.ui = ui
        self.opts = options
        self.bundle_id = options.bundle_id
        self.results = results
        self.menu_transitions = {}
        self.theme_action = None
        self.provider_ready = False
        self.store_ready = False
        self.needs_shell_reset = False
        self._dismissing_onboarding = False
        self._dismissing_voice_draft = False
        self._pointer_ready = False

    @staticmethod
    def _has_visible_keys(tree):
        return any(
            node.get("role") == "key" and node.get("visible") and node.get("enabled", True)
            for node in tree.get("nodes", [])
        )

    def _ensure_pointer_ready(self):
        if not self._pointer_ready:
            self.ui.screenshot()
            self._pointer_ready = True

    def _tap_menu_node(self, node):
        # Ephemeral iOS 27 UIKit UIMenu rows dismiss mid-flight if re-queried via element.click
        # -> x86sim tap @eNN (which takes two extra AX snapshots). Dispatch pointer.click directly
        # on the already-stabilized row bounds so zero extra AX snapshots run before the tap.
        box = node.get("bounds") or {}
        if box.get("width", 0) <= 0 or box.get("height", 0) <= 0:
            raise AssertionError("Expected non-empty menu row bounds for pointer click")
        self._ensure_pointer_ready()
        params = {
            "x": int(box["x"] + box["width"] / 2),
            "y": int(box["y"] + box["height"] / 2),
            "settle": "off",
        }
        try:
            return self.action("pointer.click", params)
        except ClientError as error:
            if error.status in (409, 422):
                self._pointer_ready = False
                self._ensure_pointer_ready()
                return self.action("pointer.click", params)
            raise

    @staticmethod
    def _is_retryable_click_error(error):
        return ((error.status == 409 and error.code in ("stale_snapshot", "ambiguous_selector"))
                or (error.status == 404 and error.code == "element_not_found")
                or (error.status == 422 and error.code == "element_not_actionable")
                or error.status in (503, 504))

    def _node_selector(self, node, identifier=None, label=None, *, contains=False, enabled=False):
        sel = {"owner_app": self.bundle_id, "visible": True}
        if identifier and node.get("accessibility_id") == identifier:
            sel["accessibility_id"] = identifier
        elif node.get("label"):
            sel["label"] = node["label"]
            if node.get("role"):
                sel["role"] = node["role"]
        elif node.get("accessibility_id"):
            sel["accessibility_id"] = node["accessibility_id"]
        elif label:
            sel["label_contains" if contains else "label"] = label
        if enabled:
            sel["enabled"] = True
        return sel

    def _click_node(self, node, identifier=None, label=None, *, contains=False, enabled=True):
        sel = self._node_selector(node, identifier, label, contains=contains, enabled=enabled)
        return reply_result(self.ui.click(selector=sel, settle="off"), "element.click")

    def _retry_backend(self, command, params=None, *, deadline_s=20.0):
        deadline = monotonic() + deadline_s
        while True:
            try:
                return self.action(command, params)
            except ClientError as error:
                if error.status not in (503, 504) or monotonic() >= deadline:
                    raise
                sleep(0.5)

    def action(self, command, params=None):
        return reply_result(self.ui.action(command, params or {}, timeout=80), command)

    def tree(self):
        budget = getattr(self, "_tree_budget", None)
        total = 18.0 if budget is None else max(1.0, float(budget))
        start = monotonic()
        deadline = start + total
        woke = False
        while True:
            try:
                return self.action("tree.snapshot", {"scope": "active", "include_hidden": False,
                                                    "limit": 1000, "format": "full"})
            except ClientError as error:
                if error.status not in (503, 504) or monotonic() >= deadline:
                    raise
                if not woke and monotonic() - start >= min(8.0, total / 2.0):
                    woke = True
                    try:
                        status = self.action("app.status", {"id": self.bundle_id})
                        if status.get("running") and status.get("lifecycle") in ("suspended", "background"):
                            self.action("app.foreground", {"id": self.bundle_id})
                    except Exception:
                        pass
                sleep(0.5)

    def nodes(self, tree, identifier=None, label=None, *, contains=False):
        if tree.get("foreground_app") != self.bundle_id or tree.get("truncated"):
            return []
        available = [node for node in tree["nodes"]
                     if node.get("owner_app") == self.bundle_id and node.get("visible")]
        if identifier:
            exact = [node for node in available if node.get("accessibility_id") == identifier]
            if exact:
                return exact
        if label is None:
            return []
        wanted = label.casefold()
        return [
            node for node in available
            if any(wanted in str(value).casefold() if contains else
                   wanted in [part.strip() for part in str(value).casefold().split(",")]
                   for value in (node.get("label"), node.get("value")))
        ]

    def until(self, predicate, description, timeout=18, *, on_error=None):
        deadline = monotonic() + timeout
        while monotonic() < deadline:
            try:
                value = predicate()
                if value:
                    return value
            except ClientError as error:
                if error.status not in (503, 504):
                    raise
                if on_error is not None:
                    on_error(error)
            sleep(0.3)
        raise AssertionError(description)

    def _attach_app_status_diag(self, diag):
        if diag.get("fg") != self.bundle_id or diag.get("app_nodes") == 0:
            try:
                status = self.action("app.status", {"id": self.bundle_id})
                diag["app_running"] = bool(status.get("running"))
                if status.get("lifecycle") in ("busy", "foreground", "background", "suspended", "running", "other"):
                    diag["lifecycle"] = status["lifecycle"]
                if isinstance(status.get("last_exit"), dict):
                    diag["last_exit"] = {
                        "how": status["last_exit"].get("how", "other"),
                        "category": status["last_exit"].get("category", "unclassified"),
                    }
            except Exception:
                pass

    def found(self, identifier=None, label=None, *, contains=False, enabled=False, timeout=18):
        last_diag = {}
        prev_budget = getattr(self, "_tree_budget", None)
        self._tree_budget = min(18.0, max(2.0, float(timeout)))

        def on_error(error):
            err_info = {"status": getattr(error, "status", None)}
            code = getattr(error, "code", None)
            if isinstance(code, str) and code:
                err_info["code"] = code[:48]
            last_diag["last_error"] = err_info

        def read():
            tree = self.tree()
            hits = self.nodes(tree, identifier, label, contains=contains)
            if enabled:
                hits = [node for node in hits if node.get("enabled")]
            if len(hits) == 1:
                return (tree, hits[0])
            app_nodes = [n for n in tree.get("nodes", []) if n.get("owner_app") == self.bundle_id and n.get("visible")]
            sb_btns = sum(
                1 for n in tree.get("nodes", [])
                if n.get("owner_app") == "com.apple.springboard" and n.get("visible") and n.get("role") == "button"
            )
            perf = tree.get("performance") or {}
            preserved_error = last_diag.get("last_error")
            preserved_onboarding = last_diag.get("onboarding_dismissed")
            last_diag.clear()
            last_diag.update({
                "fg": tree.get("foreground_app"),
                "trunc": bool(tree.get("truncated")),
                "hits": len(hits),
                "app_nodes": len(app_nodes),
                "busy": int(perf.get("x86sim_busy_count") or 0),
                "sb_btns": sb_btns,
                "ids": [str(n.get("accessibility_id"))[:40] for n in app_nodes if n.get("accessibility_id")][:12],
            })
            if preserved_error is not None:
                last_diag["last_error"] = preserved_error
            if preserved_onboarding:
                last_diag["onboarding_dismissed"] = True
            # Guard against Kira's late async DataStore redirect to onboarding after startup/launch.
            if (not getattr(self, "_dismissing_onboarding", False)
                    and not (identifier or "").startswith("onboarding.")
                    and (self.nodes(tree, "onboarding.next", "Continue")
                         or self.nodes(tree, "onboarding.skip", "Skip for now"))):
                last_diag["onboarding_dismissed"] = True
                self.dismiss_onboarding_if_present()
                return None
            # Guard against Kira's async restoreVoiceDraft reopening an unsent VoiceDraftSheet.
            if (not getattr(self, "_dismissing_voice_draft", False)
                    and not (identifier or "").startswith("chat.voice.")
                    and (self.nodes(tree, "chat.voice.review.discard")
                         or self.nodes(tree, "chat.voice.discard"))):
                last_diag["voice_draft_dismissed"] = True
                self.dismiss_voice_draft_if_present()
                return None
            return None

        try:
            return self.until(read, f"Expected one visible app element for {identifier or label}",
                              timeout, on_error=on_error)
        except AssertionError as exc:
            if last_diag:
                self._attach_app_status_diag(last_diag)
                raise AssertionError(f"{exc} ({json.dumps(last_diag, sort_keys=True)})") from None
            raise
        finally:
            self._tree_budget = prev_budget

    @staticmethod
    def _is_retryable_text_error(error):
        return ((error.status == 409 and error.code in ("stale_snapshot", "ambiguous_selector"))
                or (error.status == 404 and error.code == "element_not_found")
                or (error.status == 422 and error.code == "element_not_actionable")
                or error.status in (503, 504))

    def _wait_bounds_stable(self, identifier=None, label=None, *, contains=False, enabled=None,
                            checks=2, interval=0.25, timeout=12):
        # Wait for UIKit navigation bar rebuilds, Liquid Glass UIMenu spring animations,
        # or modal page-sheet presentations to settle before dispatching coordinate/target actions.
        deadline = monotonic() + timeout
        previous = None
        stable = 0
        last = None
        while True:
            remaining = max(1.0, deadline - monotonic())
            tree, node = self.found(identifier, label, contains=contains, enabled=enabled, timeout=remaining)
            last = (tree, node)
            bounds = node.get("bounds")
            if bounds is not None and bounds == previous:
                stable += 1
                if stable >= checks:
                    return tree, node
            else:
                previous = bounds
                stable = 1
                if checks <= 1:
                    return tree, node
            if monotonic() >= deadline:
                return last
            sleep(interval)

    def tap(self, identifier=None, label=None, *, contains=False, hold_ms=0):
        if hold_ms:
            _, node = self.found(identifier, label, contains=contains, enabled=True)
            self.ui.screenshot()  # Initializes the adapter viewport for coordinate input.
            box = node["bounds"]
            if box["width"] <= 0 or box["height"] <= 0:
                raise AssertionError("Long-press target has no bounds")
            self.action("pointer.long_press", {
                "x": box["x"] + box["width"] // 2, "y": box["y"] + box["height"] // 2,
                "duration_ms": hold_ms, "settle": "off",
            })
            return
        need_stable = False
        for attempt in range(5):
            if need_stable:
                _, node = self._wait_bounds_stable(identifier, label, contains=contains, enabled=True, timeout=8)
            else:
                _, node = self.found(identifier, label, contains=contains, enabled=True)
            try:
                self._click_node(node, identifier, label, contains=contains, enabled=True)
                return
            except ClientError as error:
                if attempt == 4 or not self._is_retryable_click_error(error):
                    raise
                if error.status in (404, 409):
                    need_stable = True
                sleep(0.3)

    def text(self, identifier, label, value, *, append=False):
        _, field = self._wait_bounds_stable(identifier, label)
        before = str(field.get("value") or "")
        expected = before + value if append else value
        for attempt in range(4):
            try:
                if append:
                    self.tap(identifier, label)
                    # Unfocused Compose BasicTextField omits accessibilityValue in simax (privacy=2)
                    # until tapped/focused so CMPTextInputView mounts; read the focused pre-existing
                    # value before inserting so we verify preservation alongside delivery.
                    deadline = monotonic() + 3
                    while not before and monotonic() < deadline:
                        hits = self.nodes(self.tree(), identifier, label)
                        if len(hits) == 1:
                            val = str(hits[0].get("value") or "")
                            if val:
                                before = val
                                break
                        sleep(0.2)
                    # No raw x86sim invocation or accessibility-focus bypass.
                    self.action("text.insert", {"text": value, "method": "native", "settle": "off"})
                else:
                    # Pass an atomic selector so automation resolves a single live tree (no
                    # two-snapshot 409 stale_snapshot race) while ios_x86sim.replace_text still
                    # performs targeted tap-to-focus and native SIMAX first-responder confirmation.
                    sel = self._node_selector(field, identifier, label, enabled=False)
                    self.action("text.replace", {
                        "selector": sel,
                        "text": value, "method": "native", "settle": "off",
                    })
                break
            except ClientError as error:
                if attempt == 3 or not self._is_retryable_text_error(error):
                    raise
                sleep(0.5)
                _, field = self._wait_bounds_stable(identifier, label)

        def input_matches():
            nodes = self.nodes(self.tree(), identifier, value)
            if len(nodes) != 1:
                return False
            candidates = [str(f or "") for f in (nodes[0].get("value"), nodes[0].get("label"))]
            if append:
                return any(
                    value in actual
                    and (not before or (len(actual) >= len(before) + len(value) and actual != before))
                    for actual in candidates
                )
            return any(
                expected == actual or expected in [part.strip() for part in actual.split(",")]
                for actual in candidates
            )

        self.until(input_matches, f"Text did not reach {identifier}")

    def contains(self, text, *, timeout=18):
        last_diag = {}

        def on_error(error):
            err_info = {"status": getattr(error, "status", None)}
            code = getattr(error, "code", None)
            if isinstance(code, str) and code:
                err_info["code"] = code[:48]
            last_diag["last_error"] = err_info

        def check():
            tree = self.tree()
            if self.nodes(tree, label=text, contains=True):
                return True
            app_nodes = [
                n for n in tree.get("nodes", [])
                if n.get("owner_app") == self.bundle_id and n.get("visible")
            ]
            preserved_error = last_diag.get("last_error")
            last_diag.clear()
            last_diag.update({
                "fg": tree.get("foreground_app"),
                "trunc": bool(tree.get("truncated")),
                "app_nodes": len(app_nodes),
                "has_keys": self._has_visible_keys(tree),
                "ids": [str(n.get("accessibility_id"))[:40] for n in app_nodes if n.get("accessibility_id")][:12],
            })
            if preserved_error is not None:
                last_diag["last_error"] = preserved_error
            return False

        try:
            self.until(check, f"Expected app text {text}", timeout, on_error=on_error)
        except AssertionError as exc:
            if last_diag:
                self._attach_app_status_diag(last_diag)
                raise AssertionError(f"{exc} ({json.dumps(last_diag, sort_keys=True)})") from None
            raise

    def has_text(self, text):
        return bool(self.nodes(self.tree(), label=text, contains=True))

    def absent(self, identifier=None, label=None, *, contains=False, timeout=18):
        def absent_from_app():
            tree = self.tree()
            return tree.get("foreground_app") == self.bundle_id and not tree.get("truncated") and not self.nodes(
                tree, identifier, label, contains=contains,
            )

        self.until(absent_from_app, f"Expected {identifier or label} to disappear", timeout)

    @staticmethod
    def _find_notification_permission_allow(tree):
        sb_buttons = [
            node for node in tree.get("nodes", [])
            if node.get("owner_app") == "com.apple.springboard"
            and node.get("visible")
            and node.get("enabled", True)
            and node.get("role") == "button"
        ]
        allow_btn = None
        has_deny = False
        for node in sb_buttons:
            norm = str(node.get("label") or "").strip().replace("\u2019", "'").casefold()
            if norm == "allow":
                allow_btn = node
            elif norm in ("don't allow", "dont allow"):
                has_deny = True
        return allow_btn if (allow_btn is not None and has_deny) else None

    def dismiss_system_alert_if_present(self, *, timeout=0.0):
        deadline = monotonic() + max(0.0, timeout)
        while True:
            try:
                tree = self.tree()
            except ClientError as error:
                if error.status in (503, 504):
                    return False
                raise
            allow_btn = self._find_notification_permission_allow(tree)
            if allow_btn is not None:
                box = allow_btn.get("bounds") or {}
                if box.get("width", 0) > 0 and box.get("height", 0) > 0:
                    self.ui.screenshot()
                    self.action("pointer.click", {
                        "x": box["x"] + box["width"] // 2,
                        "y": box["y"] + box["height"] // 2,
                        "settle": "off",
                    })
                else:
                    reply_result(self.ui.click(id=allow_btn["id"], snapshot_id=tree["snapshot_id"],
                                               settle="off"), "element.click")
                dismiss_deadline = monotonic() + 5.0
                while monotonic() < dismiss_deadline:
                    try:
                        if self._find_notification_permission_allow(self.tree()) is None:
                            break
                    except ClientError as error:
                        if error.status in (503, 504):
                            break
                        raise
                    sleep(0.25)
                return True
            if timeout <= 0.0 or monotonic() >= deadline:
                return False
            sleep(0.3)

    def _wait_menu_settings_stable(self, *, checks=2, interval=0.25, timeout=10, anchor_bounds=None):
        deadline = monotonic() + timeout
        previous = None
        stable = 0
        last_diag = {}
        while True:
            try:
                tree = self.tree()
            except ClientError as error:
                if error.status not in (503, 504):
                    raise
                last_diag["last_error"] = {"status": error.status, "code": str(getattr(error, "code", "") or "")[:48]}
                if monotonic() >= deadline:
                    self._attach_app_status_diag(last_diag)
                    raise AssertionError(
                        f"Expected visible stable menu.new-chat and nav.settings rows ({json.dumps(last_diag, sort_keys=True)})"
                    ) from None
                sleep(interval)
                continue
            new_chat = self.nodes(tree, "menu.new-chat", "New chat")
            settings = self.nodes(tree, "nav.settings", "Settings")
            if (len(new_chat) == 1 and new_chat[0].get("enabled", True)
                    and len(settings) == 1 and settings[0].get("enabled", True)):
                node = settings[0]
                bounds = node.get("bounds")
                expanded = (
                    anchor_bounds is None
                    or (isinstance(bounds, dict)
                        and bounds.get("y", 0) >= anchor_bounds.get("y", 0) + anchor_bounds.get("height", 0))
                )
                if expanded and bounds == previous:
                    stable += 1
                elif expanded:
                    previous = bounds
                    stable = 1
                else:
                    previous = None
                    stable = 0
                if stable >= checks:
                    return tree, node
            else:
                previous = None
                stable = 0
            app_nodes = [n for n in tree.get("nodes", []) if n.get("owner_app") == self.bundle_id and n.get("visible")]
            sb_btns = sum(
                1 for n in tree.get("nodes", [])
                if n.get("owner_app") == "com.apple.springboard" and n.get("visible") and n.get("role") == "button"
            )
            perf = tree.get("performance") or {}
            last_diag.update({
                "fg": tree.get("foreground_app"),
                "trunc": bool(tree.get("truncated")),
                "app_nodes": len(app_nodes),
                "new_chat_hits": len(new_chat),
                "settings_hits": len(settings),
                "busy": int(perf.get("x86sim_busy_count") or 0),
                "sb_btns": sb_btns,
            })
            if anchor_bounds is not None:
                last_diag["anchor_bounds"] = anchor_bounds
            if monotonic() >= deadline:
                self._attach_app_status_diag(last_diag)
                raise AssertionError(
                    f"Expected visible stable menu.new-chat and nav.settings rows ({json.dumps(last_diag, sort_keys=True)})"
                )
            sleep(interval)

    def dismiss_chat_keyboard_if_up(self):
        try:
            tree = self.tree()
        except ClientError as error:
            if error.status in (503, 504):
                return False
            raise
        if not self._has_visible_keys(tree):
            return False
        if any(node.get("enabled", True) for node in self.nodes(tree, "shell.more", "More options")):
            return False
        composers = self.nodes(tree, "chat.composer.input", "Message Kira")
        actions = self.nodes(tree, "chat.actions", "Chat options")
        voice = self.nodes(tree, "chat.composer.voice", "Voice")
        if not (composers or actions or voice):
            return False
        if actions:
            try:
                self.tap("chat.actions", "Chat options")
                self.found("chat.actions.close", "Done", timeout=10)
                self.tap("chat.actions.close", "Done")
                self.absent("chat.actions.close", "Done", timeout=10)
                return True
            except (AssertionError, ClientError) as error:
                if isinstance(error, ClientError) and error.status not in (404, 409, 422, 503, 504):
                    raise
        if voice:
            try:
                self.tap("chat.composer.voice", "Voice")
                self.found("voice.close", "Back", timeout=10)
                self.tap("voice.close", "Back")
                self.found("chat.composer.input", "Message Kira", timeout=12)
                return True
            except (AssertionError, ClientError) as error:
                if isinstance(error, ClientError) and error.status not in (404, 409, 422, 503, 504):
                    raise
                try:
                    if self.nodes(self.tree(), "voice.close", "Back"):
                        self.tap("voice.close", "Back")
                        self.found("chat.composer.input", "Message Kira", timeout=10)
                        return True
                except Exception:
                    pass
        if composers:
            box = composers[0].get("bounds") or {}
            if box.get("width", 0) > 0 and box.get("height", 0) > 0:
                tap_x = max(12, int(box["x"] + box["height"] // 2))
                tap_y = max(120, int(box["y"] - max(24, box["height"] // 2)))
                try:
                    self._ensure_pointer_ready()
                    self.action("pointer.click", {"x": tap_x, "y": tap_y, "settle": "off"})
                    sleep(0.35)
                    after = self.tree()
                    if not self._has_visible_keys(after):
                        return True
                except ClientError as error:
                    if error.status not in (503, 504):
                        raise
        return False

    def reopen_menu(self):
        self.dismiss_chat_keyboard_if_up()
        for attempt in range(3):
            self.dismiss_system_alert_if_present()
            tree = self.tree()
            if self.nodes(tree, "menu.new-chat", "New chat") and self.nodes(tree, "nav.settings", "Settings"):
                return self._wait_menu_settings_stable(timeout=6)
            _, anchor = self._wait_bounds_stable("shell.more", "More options", enabled=True, timeout=12)
            for click_attempt in range(3):
                try:
                    self._click_node(anchor, "shell.more", "More options", enabled=True)
                    break
                except ClientError as error:
                    if click_attempt == 2 or not self._is_retryable_click_error(error):
                        raise
                    sleep(0.3)
                    _, anchor = self._wait_bounds_stable("shell.more", "More options", enabled=True, timeout=10)
            try:
                return self._wait_menu_settings_stable(timeout=10, anchor_bounds=anchor.get("bounds"))
            except AssertionError:
                self.dismiss_system_alert_if_present()
                if attempt == 2:
                    raise
                sleep(0.4)

    def tap_menu_item(self, identifier, label, *, verify=None):
        for attempt in range(3):
            try:
                menu_tree, _ = self.reopen_menu()
                hits = [
                    node for node in self.nodes(menu_tree, identifier, label)
                    if node.get("enabled", True)
                ]
                if len(hits) != 1:
                    raise AssertionError(f"Expected one visible menu item for {identifier or label}")
                self._tap_menu_node(hits[0])
                if verify is not None:
                    verify()
                return
            except (AssertionError, ClientError) as error:
                if isinstance(error, ClientError) and not self._is_retryable_click_error(error):
                    raise
                self.dismiss_system_alert_if_present()
                if attempt == 2:
                    raise
                sleep(0.4)

    def open_settings(self, *, target_id="settings.models", target_label="Model setup"):
        for attempt in range(3):
            try:
                if attempt >= 1:
                    # On heavy populated chats, switching to the lightweight Memory tab avoids
                    # message/composer churn while exercising the exact same shell.more -> Settings UIMenu.
                    current = self.tree()
                    memory_tabs = self.nodes(current, "nav.memory", "Memory")
                    if memory_tabs and not any(node.get("selected") is True for node in memory_tabs):
                        self.open_tab("nav.memory", "Memory")
                _, settings_node = self.reopen_menu()
                # Always tap ephemeral UIMenu rows by stabilized pointer coordinates; element.click
                # takes two extra AX snapshots on iOS and races menu dismissal without using accessibilityActivate.
                self._tap_menu_node(settings_node)
                self.found(target_id, target_label, timeout=12)
                return
            except (AssertionError, ClientError) as error:
                if isinstance(error, ClientError) and not self._is_retryable_click_error(error):
                    raise
                self.dismiss_system_alert_if_present()
                if attempt == 2:
                    raise
                sleep(0.4)

    def _tab_nodes(self, tree, identifier, label):
        hits = self.nodes(tree, identifier, label)
        if len(hits) <= 1:
            return hits
        interactive = [n for n in hits if n.get("role") in ("tab", "button")]
        if len(interactive) == 1:
            return interactive
        pool = interactive or hits
        selected = [n for n in pool if n.get("selected") is True]
        if len(selected) == 1:
            return selected
        positioned = [n for n in pool if isinstance(n.get("bounds"), dict) and n["bounds"].get("y", 0) >= 0]
        if positioned:
            return [max(positioned, key=lambda n: n["bounds"].get("y", 0))]
        return [pool[-1]]

    def open_tab(self, identifier, label):
        self.dismiss_chat_keyboard_if_up()
        for attempt in range(3):
            self.dismiss_system_alert_if_present()
            current = self.tree()
            # If a prior Settings screen remained pushed (UITabBar nav.* hidden while shell.back is shown),
            # pop back to the root shell before searching for the tab item.
            raw_hits = self.nodes(current, identifier, label)
            if not raw_hits and self.nodes(current, "shell.back", "Back"):
                self.tap("shell.back", "Back")
                current = self.tree()
                raw_hits = self.nodes(current, identifier, label)
            tab_hits = self._tab_nodes(current, identifier, label)
            if tab_hits and any(h.get("selected") is True for h in tab_hits):
                return
            if len(raw_hits) > 1 and tab_hits:
                # iOS 27 Liquid Glass UITabBar or matching top nav title can surface 2 nodes
                # for the same tab label/id; click the resolved bottom tab-bar button directly.
                node = tab_hits[0]
            else:
                _, node = self._wait_bounds_stable(identifier, label, enabled=True, timeout=10)
            if node.get("selected") is True:
                return
            try:
                self._click_node(node, identifier, label, enabled=True)
            except ClientError as error:
                if attempt == 2 or not self._is_retryable_click_error(error):
                    raise
                sleep(0.4)
                continue
            # Verify the UITabBar tab became selected before proceeding; iOS 26 floating tab bar
            # can drop an early tap during post-launch badge/item updates.
            try:
                def tab_selected():
                    current = self.tree()
                    hits = self._tab_nodes(current, identifier, label)
                    return bool(hits) and any(bool(h.get("selected")) for h in hits)

                self.until(tab_selected, f"Tab {identifier or label} did not become selected", timeout=4)
                return
            except AssertionError:
                if attempt == 2:
                    raise
                sleep(0.4)

    def chat_tab(self):
        if self.nodes(self.tree(), "chat.composer.input", "Message Kira"):
            return
        self.open_tab("nav.chat", "Chats")
        self.found("chat.composer.input", "Message Kira", timeout=35)

    def new_chat(self):
        self.dismiss_chat_keyboard_if_up()
        current = self.tree()
        if self.nodes(current, "chat.new"):
            self.tap("chat.new")
            self.absent("chat.new")
            self.found("chat.composer.input", "Message Kira", timeout=35)
            return
        self.tap_menu_item(
            "menu.new-chat", "New chat",
            verify=lambda: self.absent(label="Settings", timeout=6),
        )
        self.found("chat.composer.input", "Message Kira", timeout=35)

    def send(self, text):
        self.text("chat.composer.input", "Message Kira", text)
        self.tap("chat.composer.send", "Send")
        try:
            self.contains(text, timeout=6)
        except AssertionError:
            self.dismiss_chat_keyboard_if_up()
            self.contains(text, timeout=18)

    def fixture(self, endpoint="state", *, write=False, native=False):
        origin = self.opts.native_fixture_control if native else self.opts.fixture_control
        request = Request(origin.rstrip("/") + "/fixture/" + endpoint,
                          data=b"" if write else None,
                          headers={"Authorization": "Bearer " + os.environ["KIRA_FIXTURE_TOKEN"]})
        with urlopen(request, timeout=5) as response:
            return json.load(response)

    def count(self, marker, count, *, native=False, timeout=18):
        self.until(lambda: self.fixture(native=native).get(marker, 0) >= count,
                   f"Missing fixture event {marker}", timeout=timeout)

    def need_store(self):
        if not self.store_ready:
            raise Blocked("Keychain-backed store has not opened")

    def need_provider(self):
        self.need_store()
        if not self.provider_ready:
            raise Blocked("Local provider configuration has not passed")

    def launch(self):
        self._retry_backend("app.launch", {"id": self.bundle_id, "timeout_ms": 45000})
        # Mirror startup()'s cold-launch recovery: if a transient cold launch exits back to
        # SpringBoard before exposing shell.more, relaunch once instead of polling for 90s.
        try:
            self.found("shell.more", "More options", timeout=35)
        except AssertionError:
            status = self._retry_backend("app.status", {"id": self.bundle_id})
            if not status.get("running"):
                self._retry_backend("app.launch", {"id": self.bundle_id, "timeout_ms": 45000})
            self.found("shell.more", "More options", timeout=70)
        self.found("chat.composer.input", "Message Kira", timeout=35)
        # Allow controller.start() (encrypted SQLite open + refreshAll + SizeNativeBarActions)
        # to finish initial UINavigationBar setup before tapping shell.more. Once a provider is
        # configured, chat.setup disappears only after controller.start() completes.
        if self.provider_ready:
            try:
                self.absent("chat.setup", timeout=15)
            except AssertionError:
                pass
            sleep(0.5)
        else:
            sleep(2.0)
        self.dismiss_onboarding_if_present()
        self.dismiss_voice_draft_if_present()
        self.dismiss_system_alert_if_present(timeout=1.5)

    def dismiss_voice_draft_if_present(self):
        if getattr(self, "_dismissing_voice_draft", False):
            return False
        try:
            tree = self.tree()
        except ClientError as error:
            if error.status in (503, 504):
                return False
            raise
        if self.nodes(tree, "chat.voice.review.discard"):
            target = "chat.voice.review.discard"
        elif self.nodes(tree, "chat.voice.discard"):
            target = "chat.voice.discard"
        else:
            return False
        self._dismissing_voice_draft = True
        try:
            self.tap(target)
            try:
                self.absent(target, timeout=8)
            except AssertionError:
                pass
            return True
        finally:
            self._dismissing_voice_draft = False

    def stop(self):
        before = self._retry_backend("app.status", {"id": self.bundle_id})
        if not before["running"]:
            raise AssertionError("Expected a live process before kill")
        self._retry_backend("app.terminate", {"id": self.bundle_id})
        self.until(lambda: not self._retry_backend("app.status", {"id": self.bundle_id})["running"], "App did not exit")
        return set(before["process_ids"])

    def restart(self):
        previous = self.stop()
        self._pointer_ready = False
        self.launch()
        current = set(self._retry_backend("app.status", {"id": self.bundle_id})["process_ids"])
        if not previous or not current or previous.intersection(current):
            raise AssertionError("Relaunch did not expose a fresh PID")

    def dismiss_onboarding_if_present(self):
        if self._dismissing_onboarding:
            return False
        tree = self.tree()
        has_next = bool(self.nodes(tree, "onboarding.next", "Continue"))
        has_skip = bool(self.nodes(tree, "onboarding.skip", "Skip for now"))
        if not has_next and not has_skip:
            return False
        self._dismissing_onboarding = True
        try:
            if has_skip:
                # Page 1 already exposes onboarding.skip alongside onboarding.next; tapping it
                # directly completes onboarding in one action and avoids multi-step transition races.
                self.tap("onboarding.skip", "Skip for now")
                sleep(0.5)
                if not (self.nodes(self.tree(), "onboarding.next", "Continue")
                        or self.nodes(self.tree(), "onboarding.skip", "Skip for now")):
                    return True
            if self.nodes(self.tree(), "onboarding.next", "Continue"):
                self.tap("onboarding.next", "Continue")
                self.contains("Private by default")
                self.tap("onboarding.next", "Continue")
                self.contains("Bring your models")
                self.tap("onboarding.skip", "Skip for now")
                return True
            if self.nodes(self.tree(), "onboarding.skip", "Skip for now"):
                self.tap("onboarding.skip", "Skip for now")
                return True
            return False
        finally:
            self._dismissing_onboarding = False

    def startup(self):
        if not self.action("app.status", {"id": self.bundle_id})["running"]:
            self.action("app.launch", {"id": self.bundle_id, "timeout_ms": 45000})
        relaunch_attempted = False
        last_status_check = monotonic()
        last_tree = None
        deadline = monotonic() + 105
        while monotonic() < deadline:
            tree = self.tree()
            last_tree = tree
            if (self.nodes(tree, "onboarding.next", "Continue")
                    or self.nodes(tree, "onboarding.skip", "Skip for now")):
                self.dismiss_onboarding_if_present()
                sleep(0.5)
                continue
            if self.nodes(tree, "chat.composer.input", "Message Kira"):
                # Guard against Kira's async DataStore redirect to onboarding right after first shell paint.
                settle_deadline = monotonic() + 5.0
                redirected = False
                while monotonic() < settle_deadline:
                    if self.dismiss_onboarding_if_present():
                        redirected = True
                        sleep(0.5)
                        break
                    sleep(0.5)
                if redirected:
                    continue
                if self.nodes(self.tree(), "chat.composer.input", "Message Kira"):
                    return
            now = monotonic()
            if (tree.get("foreground_app") != self.bundle_id
                    and not relaunch_attempted
                    and now - last_status_check >= 12.0):
                last_status_check = now
                if not self.action("app.status", {"id": self.bundle_id}).get("running"):
                    self.action("app.launch", {"id": self.bundle_id, "timeout_ms": 45000})
                    relaunch_attempted = True
                    sleep(1.0)
                    continue
            sleep(1.0)
        try:
            self.found("chat.composer.input", "Message Kira", timeout=10)
        except AssertionError as error:
            status = self.action("app.status", {"id": self.bundle_id})
            perf = (last_tree or {}).get("performance") or {}
            diag = {
                "app_running": bool(status.get("running")),
                "relaunch_attempted": relaunch_attempted,
                "fg": (last_tree or {}).get("foreground_app"),
                "fg_incomplete": bool(perf.get("x86sim_foreground_incomplete")),
                "incomplete_reason": perf.get("x86sim_incomplete_reason"),
                "busy_count": perf.get("x86sim_busy_count"),
            }
            raise AssertionError(f"{error} startup_diag={json.dumps(diag, sort_keys=True)}") from error

    def keychain_store(self):
        snapshot = self.tree()
        if self.nodes(snapshot, label=LOCKED, contains=True):
            self.tap("chat.error.retry", "Retry")
            try:
                self.absent(label=LOCKED, contains=True)
            except AssertionError as error:
                raise AssertionError("Secure-storage Retry did not recover in the simulator") from error
            snapshot = self.tree()
        for issue in ("couldn't open your encrypted vault", "key for your encrypted vault",
                      "can't open your encrypted data", "unlock your encrypted"):
            if self.nodes(snapshot, label=issue, contains=True):
                raise AssertionError("Encrypted store reports an open or unlock error in the simulator")
        self.store_ready = True

    def theme_menu(self, phase, expected=None, previous_bounds=None, *, min_stable=2):
        evidence = self.menu_transitions.setdefault(phase, {})
        bounds = None
        row_state = {"action": None, "bounds": None, "stable": 0}

        def observe():
            tree = self.tree()
            evidence["guest_foreground"] = tree.get("foreground_app") == self.bundle_id
            perf = tree.get("performance") or {}
            evidence["busy"] = int(perf.get("x86sim_busy_count") or 0)
            evidence["sb_btns"] = sum(
                1 for n in tree.get("nodes", [])
                if n.get("owner_app") == "com.apple.springboard" and n.get("visible") and n.get("role") == "button"
            )
            if not evidence["guest_foreground"] or tree.get("truncated"):
                row_state.update(action=None, bounds=None, stable=0)
                if not evidence["guest_foreground"]:
                    try:
                        evidence["app_running"] = bool(
                            self.action("app.status", {"id": self.bundle_id}).get("running")
                        )
                    except Exception:
                        pass
                return None
            counts = {label: len(self.nodes(tree, label=label))
                      for label in ("New chat", "Settings", "Light mode", "Dark mode")}
            evidence["row_counts"] = counts
            actions = [label for label in ("Light mode", "Dark mode") if counts[label]]
            if (counts["New chat"] == counts["Settings"] == 1 and len(actions) == 1 and
                    counts[actions[0]] == 1 and expected in (None, actions[0])):
                hits = self.nodes(tree, label=actions[0])
                if hits[0].get("enabled"):
                    row_bounds = hits[0].get("bounds")
                    if row_bounds is not None and row_state["action"] == actions[0] and row_state["bounds"] == row_bounds:
                        row_state["stable"] += 1
                    else:
                        row_state.update(action=actions[0], bounds=row_bounds, stable=1)
                    if row_state["stable"] >= min_stable:
                        return actions[0], bounds, tree, hits[0]
                    return None
            row_state.update(action=None, bounds=None, stable=0)
            return None

        self.dismiss_chat_keyboard_if_up()
        for open_attempt in range(3):
            row_state.update(action=None, bounds=None, stable=0)
            # If the menu is already open with ordinary rows, wait for its theme row to settle
            # instead of clicking shell.more and toggling the open menu closed.
            current = self.tree()
            has_new_chat = bool(self.nodes(current, label="New chat"))
            has_settings_row = bool(self.nodes(current, label="Settings"))
            has_theme_row = bool(
                self.nodes(current, label="Light mode") or self.nodes(current, label="Dark mode")
            )
            already_open = has_new_chat and (has_settings_row or has_theme_row)
            # KiraRoute.Settings omits "Settings" from shell.more; if an earlier menu tap accidentally
            # opened Settings (either with its menu still up or showing shell.back), dismiss and pop back.
            if already_open and not has_settings_row:
                self._ensure_pointer_ready()
                self.action("pointer.click", {"x": 24, "y": 420, "settle": "off"})
                sleep(0.35)
                current = self.tree()
                if self.nodes(current, "shell.back", "Back"):
                    self.tap("shell.back", "Back")
                    sleep(0.35)
                    current = self.tree()
                already_open = False
            elif not already_open and self.nodes(current, "shell.back", "Back"):
                self.tap("shell.back", "Back")
                sleep(0.35)
                current = self.tree()
            if already_open:
                anchor_hits = self.nodes(current, "shell.more", "More options")
                bounds = anchor_hits[0]["bounds"] if anchor_hits else previous_bounds
                evidence["guest_foreground"] = current.get("foreground_app") == self.bundle_id
                if previous_bounds is not None and bounds is not None:
                    evidence["ax_anchor_bounds_stable"] = bounds == previous_bounds
            else:
                if open_attempt == 2:
                    # Mirror open_settings: switching to the lightweight Memory tab forces a clean
                    # UINavigationBar rebuild exposing the exact same shell.more UIMenu.
                    memory_tabs = self.nodes(current, "nav.memory", "Memory")
                    if memory_tabs and not any(node.get("selected") is True for node in memory_tabs):
                        self.open_tab("nav.memory", "Memory")
                        sleep(0.35)
                if phase in ("initial", "cold_readback"):
                    click_mode = "element" if open_attempt == 1 else "pointer"
                else:
                    click_mode = "pointer" if open_attempt >= 2 else "element"
                for attempt in range(3):
                    tree, anchor = self._wait_bounds_stable("shell.more", "More options", enabled=True, timeout=20)
                    evidence["guest_foreground"] = tree.get("foreground_app") == self.bundle_id
                    evidence["anchor_role"] = anchor.get("role")
                    evidence["anchor_click_mode"] = click_mode
                    bounds = anchor["bounds"]
                    if previous_bounds is not None:
                        evidence["ax_anchor_bounds_stable"] = bounds == previous_bounds
                    try:
                        if click_mode == "pointer":
                            self._tap_menu_node(anchor)
                        else:
                            self._click_node(anchor, "shell.more", "More options", enabled=True)
                        break
                    except ClientError as error:
                        if attempt == 2 or not self._is_retryable_click_error(error):
                            raise
                        sleep(0.3)
                evidence["anchor_click_dispatched"] = True
            try:
                return self.until(
                    observe,
                    "Expected ordinary menu rows and exactly one enabled theme action",
                    timeout=10 if open_attempt < 2 else 18,
                )
            except AssertionError:
                self.dismiss_system_alert_if_present()
                if open_attempt == 2:
                    raise
                sleep(0.4)

    def theme(self):
        _, composer = self.found("chat.composer.input", "Message Kira")
        box = composer["bounds"]
        action, bounds, _, _ = self.theme_menu("initial")
        # Dismiss the native UIMenu popup by tapping a non-interactive empty-canvas area strictly
        # above chat.composer.input (tapping chat.composer.input focuses the composer and raises the
        # iOS keyboard, which intentionally hides Kira's topBar/shell.more and bottom UITabBar).
        margin_y = max(24, box["height"] // 2)
        dismiss_x = max(12, box["x"] + box["height"] // 2)
        dismiss_y = max(bounds["y"] + bounds["height"] + margin_y, box["y"] - margin_y)
        self.ui.screenshot()
        self.action("pointer.click", {"x": dismiss_x, "y": dismiss_y, "settle": "off"})
        self.absent(label="New chat")
        action, bounds, _, row = self.theme_menu("dismiss_reopen", action, bounds)
        for index in range(2):
            expected = "Dark mode" if action == "Light mode" else "Light mode"
            phase = "dark_to_light" if action == "Light mode" else "light_to_dark"
            for attempt in range(3):
                try:
                    self._tap_menu_node(row)
                    self.menu_transitions[phase] = {"theme_click_dispatched": True}
                    self.absent(label="New chat", timeout=15 if attempt < 2 else 22)
                    if self.nodes(self.tree(), "shell.back", "Back"):
                        self.tap("shell.back", "Back")
                        raise AssertionError("Theme menu tap navigated to Settings instead of toggling theme")
                    break
                except (AssertionError, ClientError) as error:
                    if isinstance(error, ClientError) and not self._is_retryable_click_error(error):
                        raise
                    self.dismiss_system_alert_if_present()
                    if attempt == 2:
                        raise
                    sleep(0.3)
                    action, bounds, _, row = self.theme_menu(phase, action, bounds, min_stable=3)
            if self.store_ready:
                # Allow KiraBot's async theme persistence write to flush before cold termination,
                # mirroring upstream testing/ui-workflows/ios/theme.yaml cold-restart verification.
                sleep(1.5)
                self.menu_transitions[phase]["verified_via_cold_restart"] = True
                verify_phase = "cold_readback" if index == 0 else phase
                for persist_attempt in range(2):
                    self.restart()
                    self.menu_transitions.setdefault(verify_phase, {})["distinct_pid"] = True
                    self.keychain_store()
                    self.found("chat.composer.input", "Message Kira", timeout=20)
                    try:
                        action, bounds, _, row = self.theme_menu(verify_phase, expected, min_stable=3)
                        break
                    except AssertionError:
                        counts = self.menu_transitions.get(verify_phase, {}).get("row_counts") or {}
                        if persist_attempt == 1 or counts.get(action) != 1:
                            raise
                        # Menu opened cleanly on the fresh PID still showing the previous theme;
                        # click the open menu row via element.click fallback, wait for flush, and re-verify.
                        self.menu_transitions[phase]["cold_readback_retry"] = True
                        tree = self.tree()
                        old_rows = self.nodes(tree, label=action)
                        if not old_rows:
                            _, bounds, _, retry_row = self.theme_menu(verify_phase, action, min_stable=2)
                        else:
                            retry_row = old_rows[0]
                        try:
                            self._click_node(retry_row, None, action, enabled=True)
                        except ClientError:
                            self._tap_menu_node(retry_row)
                        self.absent(label="New chat", timeout=15)
                        sleep(1.5)
            else:
                action, bounds, _, row = self.theme_menu(phase, expected, bounds)
            self.theme_action = action
        self.open_settings(target_id="settings.dark", target_label="Dark mode")
        self.tap("shell.back", "Back")
        self.chat_tab()
        self.need_store()

    def select_model_provider(self, provider_key, provider_label):
        def row_selected(node):
            parts = [part.strip() for part in str(node.get("label") or "").casefold().split(",")]
            return provider_label.casefold() in parts

        _, row = self._wait_bounds_stable("model.provider", enabled=True, timeout=12)
        if row_selected(row):
            return
        candidates = (
            ("compatible", "model.provider.compatible", "OpenAI-compatible"),
            ("anthropic", "model.provider.anthropic", "Anthropic"),
            ("gemini", "model.provider.gemini", "Gemini"),
        )
        current_parts = [part.strip() for part in str(row.get("label") or "").casefold().split(",")]
        sentinel = next(
            (cid, clabel) for ckey, cid, clabel in candidates
            if ckey != provider_key and clabel.casefold() not in current_parts
        )
        target_id = "model.provider." + provider_key
        for attempt in range(3):
            try:
                if not self.nodes(self.tree(), target_id, provider_label):
                    self.tap("model.provider", contains=True)
                _, item = self._wait_bounds_stable(target_id, provider_label, enabled=True, timeout=10)
                self._tap_menu_node(item)
                self.absent(*sentinel, timeout=8)
                self.until(
                    lambda: any(row_selected(node) for node in self.nodes(self.tree(), "model.provider")),
                    f"Expected model.provider to reflect {provider_label}",
                    timeout=8,
                )
                return
            except (AssertionError, ClientError) as error:
                if isinstance(error, ClientError) and not self._is_retryable_click_error(error):
                    raise
                self.dismiss_system_alert_if_present()
                if attempt == 2:
                    raise
                sleep(0.4)

    def secure_field(self):
        # The OpenAI form requires both a model ID and a nonempty key to enable Save.
        self.restart()
        self.open_settings()
        self.tap("settings.models", "Model setup")
        self.select_model_provider("openai", "OpenAI")
        device = Device(self.ui)
        device.scroll("#model.id")
        self.text("model.id", "Chat model ID", "fixture-chat")
        device.scroll("#model.save")
        _, save = self.found("model.save", "Save provider")
        if save.get("enabled") is not False:
            raise AssertionError("Save was enabled before entering a key")
        self.enter_fixture_key(device)
        device.scroll("#model.save")
        self.found("model.save", "Save provider", enabled=True)
        self.tap("model.cancel", "Cancel")
        self.absent("model.save", "Save provider")
        self.tap("shell.back", "Back")
        self.chat_tab()

    def enter_fixture_key(self, device):
        # UITA masks the pinned key field's ID, label and value.
        self.ui.screenshot()  # Initialize pointer coordinate conversion.
        marker = "kiraprobe"
        diag = {}

        def keyboard_target(letter):
            tree = self.action("tree.snapshot", {"scope": "all", "force_refresh": True, "limit": 2500,
                                                 "include_hidden": False, "format": "full"})
            if marker in json.dumps(tree):
                raise AssertionError("Synthetic secure input exposed in accessibility tree")
            fg = tree.get("foreground_app")
            trunc = bool(tree.get("truncated"))
            if fg != self.bundle_id or trunc:
                diag.update(fg=fg, trunc=trunc, secure_focused=0, keys_total=0, keys_match=0)
                return None
            fields = [n for n in tree["nodes"] if n.get("owner_app") == self.bundle_id
                      and n.get("focused", n.get("properties", {}).get("focused"))
                      and n.get("password", n.get("properties", {}).get("password"))]
            all_keys = [n for n in tree["nodes"] if n.get("role") == "key" and n.get("visible") and n.get("enabled")]
            keys = [n for n in all_keys if n.get("label") == letter]
            diag.update(fg=fg, trunc=trunc, secure_focused=len(fields),
                        keys_total=len(all_keys), keys_match=len(keys))
            if len(fields) != 1 or fields[0].get("value") or fields[0].get("accessibility_id"):
                return None
            return keys[0]["bounds"] if len(keys) == 1 else None

        first_box = None
        for focus_attempt in range(3):
            device.scroll("Secure field")
            try:
                _, sec_node = self._wait_bounds_stable(label="Secure field", enabled=True, timeout=8)
                self._click_node(sec_node, label="Secure field", enabled=True)
                first_box = self.until(
                    lambda: keyboard_target(marker[0]),
                    "Expected a redacted focused field and native keyboard",
                    timeout=10,
                )
                break
            except (AssertionError, ClientError) as error:
                if isinstance(error, ClientError) and not self._is_retryable_click_error(error):
                    raise
                if focus_attempt == 2:
                    if isinstance(error, ClientError):
                        raise
                    raise AssertionError(
                        "Expected a redacted focused field and native keyboard "
                        f"(fg={diag.get('fg')}, trunc={diag.get('trunc')}, "
                        f"secure_focused={diag.get('secure_focused')}, "
                        f"keys_total={diag.get('keys_total')}, keys_match={diag.get('keys_match')})"
                    )
                sleep(0.5)
        self.action("pointer.click", {"x": first_box["x"] + first_box["width"] // 2,
                                      "y": first_box["y"] + first_box["height"] // 2, "settle": "off"})
        for letter in marker[1:]:
            box = self.until(lambda: keyboard_target(letter), "Expected a redacted focused field and native keyboard")
            self.action("pointer.click", {"x": box["x"] + box["width"] // 2,
                                          "y": box["y"] + box["height"] // 2, "settle": "off"})
        self.until(lambda: keyboard_target(marker[-1]), "Expected redaction after secure entry")

    def provider(self, *, keyed=False):
        self.need_store()
        self.open_settings()
        self.tap("settings.models", "Model setup")
        self.select_model_provider("compatible", "OpenAI-compatible")
        endpoint = self.opts.fixture_control.rstrip("/") + "/uita-key/v1" if keyed else self.opts.base_url
        self.text("model.endpoint", "Server base URL", endpoint)
        self.text("model.id", "Chat model ID", "fixture-chat")
        self.text("model.transcription", "Transcription model (optional)", "fixture-transcribe")
        if keyed:
            self.enter_fixture_key(Device(self.ui))
        self.tap("model.save", "Save provider")
        self.absent("model.save", "Save provider")
        self.tap("shell.back", "Back")
        self.chat_tab()
        self.provider_ready = True

    def stream(self):
        self.need_provider()
        self.new_chat()
        self.send("KIRA-QA-STREAM")
        try:
            self.count("KIRA-QA-STREAM.partial", 1)
            if self.fixture().get("KIRA-QA-STREAM.finished"):
                raise AssertionError("Fixture finalized before the partial assertion")
            self.contains("Fixture KIRA-QA-STREAM first")
        finally:
            self.fixture("release", write=True)
        self.contains("Fixture KIRA-QA-STREAM first and final")
        self.absent("chat.composer.stop", "Stop")

    def retry(self):
        self.need_provider()
        for case, event, control in (
            ("KIRA-QA-RETRY", ".unavailable", "reconnect-retry"),
            ("KIRA-QA-DROP", ".dropped", "reconnect-drop"),
        ):
            self.new_chat()
            if case == "KIRA-QA-DROP":
                self.fixture("hold-drop", write=True)
            self.send(case)
            if case == "KIRA-QA-DROP":
                try:
                    self.count(case + ".partial", 1)
                    self.contains("Fixture interrupted prefix")
                    if self.fixture().get(case + event):
                        raise AssertionError("Stream closed before the partial UI observation")
                finally:
                    self.fixture("break-drop", write=True)
            self.count(case + event, 1)
            self.found("chat.error.retry", "Retry", enabled=True)
            self.absent(label="Fixture complete " + case, contains=True)
            if self.fixture().get(case + ".completed"):
                raise AssertionError("Fixture completed before reconnection")
            arm = control.replace("reconnect-", "arm-")
            baseline = self.fixture(arm, write=True)["attempts_before_retry"]
            try:
                self.tap("chat.error.retry", "Retry")
                self.count(case, baseline + 1)
            finally:
                self.fixture(control, write=True)
            self.count(case + ".completed", 1)
            self.contains("Fixture complete " + case)
            self.absent("chat.error.retry", "Retry")

    def memory(self):
        self.need_provider()
        self.new_chat()
        self.send("Remember that I prefer paper notebooks. KIRA-QA-MEMORY")
        self.contains("Fixture received memory_save result")
        self.count("KIRA-QA-MEMORY.tool_result", 1)
        self.open_tab("nav.memory", "Memory")
        self.contains(MEMORY)
        self.found(label="Waiting for review", contains=True)
        self.tap(label="Save: " + MEMORY, contains=True)
        self.absent(label="Waiting for review", contains=True)
        self.tap("memory.filter.preferences", "Preferences", contains=True)
        self.contains(MEMORY)
        self.chat_tab()

    def agents(self):
        self.open_tab("nav.machines", "Agents")
        self.found("machines.add", "Pair machine")
        self.tap("machines.add", "Pair machine")
        self._wait_bounds_stable("machines.pair.address", timeout=12)
        device = Device(self.ui)
        for attempt in range(3):
            device.scroll("#machines.pair.cancel")
            self._wait_bounds_stable("machines.pair.cancel", "Cancel", enabled=True, timeout=8)
            self.tap("machines.pair.cancel", "Cancel")
            try:
                self.absent("machines.pair.address", timeout=6)
                break
            except AssertionError:
                if attempt == 2:
                    raise
        if self.opts.agent_thread:
            # Seed only an authorized, mock-projected thread before starting the suite.
            self.contains(self.opts.agent_thread)
            self.tap(label=self.opts.agent_thread, contains=True)
        self.chat_tab()
        self.need_provider()
        self.new_chat()
        self.send("Show my coding agent status. KIRA-QA-AGENT")
        self.count("KIRA-QA-AGENT.tool_result", 1, timeout=30)
        self.dismiss_chat_keyboard_if_up()
        self.contains("Fixture received t3_status result", timeout=30)
        self.restart()
        self.chat_tab()
        for attempt in range(3):
            if self.has_text("Fixture received t3_status result"):
                break
            try:
                self.tap(label="KIRA-QA-AGENT", contains=True)
            except AssertionError:
                if self.has_text("Fixture received t3_status result"):
                    break
                if attempt == 2:
                    raise
                sleep(0.5)
                continue
            try:
                self.contains("Fixture received t3_status result", timeout=10 if attempt < 2 else 18)
                break
            except AssertionError:
                if attempt == 2:
                    raise
                sleep(0.5)

    def agent_pairing_and_thread(self):
        self.need_store()
        self.open_tab("nav.machines", "Agents")
        self.tap("machines.add", "Pair machine")
        self.text("machines.pair.name", None, "Kira fixture machine")
        self.text("machines.pair.address", None, f"http://127.0.0.1:{self.opts.agent_port}")
        self.tap("machines.pair.mode.read_only")
        Device(self.ui).scroll("#machines.pair.start")
        self.tap("machines.pair.start")
        self.contains("Kira fixture machine", timeout=55)
        self.absent("machines.pair.address")
        self.tap(label="Refresh")
        self.found("machines.thread.raw.kira-local-thread")
        self.chat_tab()
        self.agent_thread_persistence()

    def agent_thread_persistence(self):
        self.need_store()
        for cold in (False, True):
            if cold:
                if self.opts.agent_port:
                    request = Request(f"http://127.0.0.1:{self.opts.agent_port}/fixture/offline",
                                      data=b"", headers={"Authorization": "Bearer " + os.environ["KIRA_FIXTURE_TOKEN"]})
                    with urlopen(request, timeout=5) as response:
                        if json.load(response).get("offline") is not True:
                            raise AssertionError("Agent fixture still online during cold readback")
                self.restart()
            self.open_tab("nav.machines", "Agents")
            if self.opts.agent_port:
                self.contains("Kira fixture machine")
            thread = self.opts.agent_thread_id
            self.found("machines.thread.raw." + thread)
            Device(self.ui).scroll("#machines.thread.raw." + thread)
            self.tap("machines.thread.raw." + thread)
            self.found("machines.raw.close", "Done")
            if self.opts.agent_port:
                self.contains("Kira fixture thread")
                self.contains("No source activity is cached for this thread.")
            else:
                self.found("machines.raw." + str(self.opts.agent_item_position))
            for close_attempt in range(3):
                try:
                    _, close_node = self._wait_bounds_stable("machines.raw.close", "Done", enabled=True, timeout=8)
                    if close_attempt == 0:
                        self.tap("machines.raw.close", "Done")
                    else:
                        self._tap_menu_node(close_node)
                    self.absent("machines.raw.close", "Done", timeout=6)
                    break
                except (AssertionError, ClientError) as error:
                    if isinstance(error, ClientError) and not self._is_retryable_click_error(error):
                        raise
                    if close_attempt == 2:
                        raise
                    sleep(0.35)
            self.chat_tab()

    def inbox(self):
        self.need_store()
        self.open_tab("nav.inbox", "Inbox")
        self.tap("inbox.reminder.add", "New reminder")
        self.text("inbox.reminder.title", "Reminder title", REMINDER)
        self.tap("inbox.reminder.tomorrow", "Tomorrow at 09:00")
        self.tap("inbox.reminder.save", "Schedule reminder")
        self.absent("inbox.reminder.save", "Schedule reminder")
        # Saving the first reminder triggers UNUserNotificationCenter.requestAuthorizationWithOptions
        # via LaunchedEffect(hasReminders); accept SpringBoard's modal alert before interacting with rows.
        dismissed = self.dismiss_system_alert_if_present(timeout=4.0)
        self.contains(REMINDER)
        if not dismissed:
            self.dismiss_system_alert_if_present(timeout=1.5)
        for attempt in range(3):
            hits = self.nodes(self.tree(), label="Snooze 15m")
            if (not hits or (hits[0].get("bounds") or {}).get("y", 0)
                    + (hits[0].get("bounds") or {}).get("height", 0) > 680):
                Device(self.ui).scroll("Snooze 15m")
            self._wait_bounds_stable(label="Snooze 15m", enabled=True, timeout=8)
            self.tap(label="Snooze 15m")
            try:
                self.contains("Snoozed", timeout=8)
                break
            except AssertionError:
                self.dismiss_system_alert_if_present(timeout=1.5)
                if attempt == 2:
                    raise
        for attempt in range(3):
            hits = self.nodes(self.tree(), label="Done")
            if (not hits or (hits[0].get("bounds") or {}).get("y", 0)
                    + (hits[0].get("bounds") or {}).get("height", 0) > 680):
                Device(self.ui).scroll("Done")
            self._wait_bounds_stable(label="Done", enabled=True, timeout=8)
            self.tap(label="Done")
            try:
                self.absent(label="Snooze 15m", timeout=8)
                break
            except AssertionError:
                self.dismiss_system_alert_if_present(timeout=1.5)
                if attempt == 2:
                    raise
        self.chat_tab()

    def recovery(self):
        self.need_provider()
        self.new_chat()
        self.send("KIRA-QA-KILL")
        try:
            self.count("KIRA-QA-KILL.partial", 1)
            self.contains("Fixture KIRA-QA-KILL first")
            sleep(0.35)  # Allow ConversationEngine's post-delta SQLite checkpoint commit to settle before SIGKILL.
            self.restart()
        finally:
            self.fixture("release-kill", write=True)
        if self.has_text(LOCKED):
            raise AssertionError("Keychain-backed store did not reopen after cold launch")
        for attempt in range(3):
            if self.has_text("Fixture KIRA-QA-KILL first"):
                break
            try:
                self.tap(label="KIRA-QA-KILL", contains=True)
            except AssertionError:
                if self.has_text("Fixture KIRA-QA-KILL first"):
                    break
                if attempt == 2:
                    raise
                sleep(0.5)
                continue
            try:
                self.contains("Fixture KIRA-QA-KILL first", timeout=10 if attempt < 2 else 18)
                break
            except AssertionError:
                if attempt == 2:
                    raise
                sleep(0.5)
        if not self.nodes(self.tree(), "chat.message.regenerate", "Retry"):
            self.tap(label="Fixture KIRA-QA-KILL first", contains=True, hold_ms=850)
        self.tap("chat.message.regenerate", "Retry")
        self.count("KIRA-QA-KILL", 2)
        self.contains("Fixture KIRA-QA-KILL first and final")
        if self.theme_action:
            for attempt in range(3):
                try:
                    if attempt >= 1:
                        # Mirror open_settings: on a heavy 31-node chat screen, switch to a lightweight
                        # screen (Memory tab if visible, else empty New chat) before opening shell.more -> Settings.
                        cur = self.tree()
                        memory_tabs = self.nodes(cur, "nav.memory", "Memory")
                        if memory_tabs and not any(node.get("selected") is True for node in memory_tabs):
                            self.open_tab("nav.memory", "Memory")
                        elif self.nodes(cur, "chat.new", "New chat"):
                            self.new_chat()
                    menu_tree, settings_node = self.reopen_menu()
                    if len(self.nodes(menu_tree, label=self.theme_action)) != 1:
                        raise AssertionError(f"Expected theme menu row {self.theme_action}")
                    self._tap_menu_node(settings_node)
                    self.found("shell.back", "Back", timeout=10)
                    break
                except (AssertionError, ClientError) as error:
                    if isinstance(error, ClientError) and not self._is_retryable_click_error(error):
                        raise
                    if attempt == 2:
                        raise
                    sleep(0.4)
            self.tap("shell.back", "Back")
        self.open_tab("nav.memory", "Memory")
        self.contains(MEMORY)
        self.open_tab("nav.inbox", "Inbox")
        self.contains(REMINDER)
        self.chat_tab()

    def chat_actions(self):
        self.need_provider()
        self.new_chat()
        self.send("KIRA-QA-CHAT-ACTIONS")
        self.contains("Fixture complete chat")
        if not self.nodes(self.tree(), "chat.actions", "Chat options"):
            self.dismiss_chat_keyboard_if_up()
        self.found("chat.actions", "Chat options", timeout=12)
        self.tap("chat.actions", "Chat options")
        self.text("chat.actions.title", "Chat name", " / Kira fixture renamed chat", append=True)
        self.tap("chat.actions.rename", "Rename")
        self.until(
            lambda: any(
                node.get("enabled") is False
                for node in self.nodes(self.tree(), "chat.actions.rename", "Rename")
            ),
            "Expected Rename button to disable after saving",
            timeout=10,
        )
        self.tap("chat.actions.pin", "Pin chat")
        self.found("chat.actions.pin", "Unpin chat", timeout=10)
        self.tap("chat.actions.close", "Done")
        self.absent("chat.actions.close", "Done")
        # On iPhone, KiraMobileScaffold displays the app name in the open-chat bar; renamed
        # chat titles render in visibleRecents on the empty new-chat home screen (pinned first).
        self.new_chat()
        self.contains("Kira fixture renamed chat")

    def configure_native_fixture(self, provider, *, live=False):
        if hasattr(self.ui, "action") and self.nodes(self.tree(), "chat.new", "New chat"):
            self.new_chat()
        self.open_settings()
        self.tap("settings.models", "Model setup")
        self.select_model_provider(provider.lower(), provider)
        device = Device(self.ui)
        device.scroll("#model.id")
        self.text("model.id", "Chat model ID", "fixture-chat")
        if live:
            device.scroll("#model.voice")
            self.text("model.voice", "Live voice model ID (optional)", "fixture-live")
        self.enter_fixture_key(device)
        device.scroll("#model.save")
        self.tap("model.save", "Save provider")
        self.absent("model.save", "Save provider")
        self.tap("shell.back", "Back")
        self.chat_tab()

    def native_dialect(self, dialect=None, *, native=False):
        self.need_store()
        dialect = dialect or self.opts.dialect_build
        marker = "dialect." + dialect
        baseline = self.fixture(native=native).get(marker, 0)
        self.new_chat()
        self.send("KIRA-QA-DIALECT")
        self.contains(f"Fixture {dialect} reply")
        self.count(marker, baseline + 1, native=native)

    def provider_native_dialects(self):
        self.need_store()
        for provider, dialect in (("Gemini", "Gemini"), ("Anthropic", "Messages"), ("OpenAI", "Responses")):
            self.configure_native_fixture(provider)
            self.native_dialect(dialect, native=True)

    def keychain_provider(self):
        self.need_store()
        if not self.opts.keyed_build:
            self.restart()
            self.provider(keyed=True)
        route = "/key/v1" if self.opts.keyed_build else "/uita-key/v1"
        origin = urlsplit(self.opts.fixture_control)
        transport = http.client.HTTPSConnection if origin.scheme == "https" else http.client.HTTPConnection
        before_rejections = self.fixture().get("auth.rejected", 0)
        for headers in ({}, {"Authorization": "Bearer wrong-fixture-key"}):
            client = transport(origin.hostname, origin.port, timeout=5)
            try:
                client.request("GET", route + "/models", headers=headers)
                response = client.getresponse()
                if response.status != 401 or json.load(response)["error"]["code"] != "invalid_api_key":
                    raise AssertionError("Keyed local models route accepted invalid authorization")
            finally:
                client.close()
        rejected = self.fixture().get("auth.rejected", 0)
        if rejected != before_rejections + 2:
            raise AssertionError("Fixture did not observe both negative auth controls")
        # Each chat must reach the keyed route, including the turn after process death.
        self.new_chat()
        baseline = self.fixture().get("auth.chat_stream", 0)
        self.send("KIRA-QA-CALC")
        self.contains("Fixture received calculator result")
        before = self.fixture().get("auth.chat_stream", 0)
        if before <= baseline:
            raise AssertionError("No authenticated fixture request reached /key/v1")
        self.restart()
        self.new_chat()
        self.send("KIRA-QA-CALC")
        self.contains("Fixture received calculator result")
        self.count("auth.chat_stream", before + 1)
        if self.fixture().get("auth.rejected") != rejected:
            raise AssertionError("The recovered provider sent missing or wrong authorization")

    def disk(self):
        self.need_store()
        if self.opts.store_dir:
            db = self.opts.store_dir / "kira.db"
        else:
            device = self.action("device.info")["device_id"]
            home = data_container(device, self.bundle_id) / "Library/Application Support"
            candidates = list(home.rglob("kira.db"))
            if len(candidates) != 1:
                raise Blocked("Could not identify one app-owned kira.db")
            db = candidates[0]
        self.stop()
        try:
            if not db.is_file() or db.stat().st_size == 0:
                raise AssertionError("No populated database at the supplied path")
            for file in (db, db.with_name("kira.db-wal"), db.with_name("kira.db-shm")):
                if not file.is_file():
                    continue
                data = file.read_bytes()
                if file == db and data.startswith(b"SQLite format 3\x00"):
                    raise AssertionError("Plain SQLite header in the database")
                for marker in (CANARY, b"kiraprobe", MEMORY.encode(), REMINDER.encode(), b"KIRA-QA-STREAM"):
                    if marker in data:
                        raise AssertionError("Plaintext fixture marker in on-disk storage")
        finally:
            self.launch()

    def disk_cipher(self):
        if self.results["disk"]["status"] != "passed":
            raise Blocked("The on-disk canary check did not pass")
        receipt = json.loads(self.opts.cipher_receipt.read_text())
        wanted = {"engine": "SQLite3MultipleCiphers", "cipher": "sqlcipher", "legacy": 4,
                  "correct_key_reads_canary": True, "wrong_key_denied": True, "no_key_denied": True}
        if self.opts.app_sha256:
            wanted.update(app_sha256=self.opts.app_sha256, fts5_match=True)
        if any(type(receipt.get(key)) is not type(value) or receipt[key] != value
               for key, value in wanted.items()):
            raise AssertionError("Native cipher receipt did not demonstrate keyed read and denied reads")

    def sqlite3mc_linkage(self):
        receipt = json.loads(self.opts.link_receipt.read_text())
        if (receipt.get("app_sha256") != self.opts.app_sha256 or not self.opts.app_sha256
                or receipt.get("archive_member") != "libsqlite3mc.a(sqlite3mc.o)"
                or receipt.get("defined_symbol") != "_sqlite3_open_v2"):
            raise AssertionError("SQLite3MC archive or symbol receipt mismatch")

    def voice_message(self):
        if self.opts.microphone_socket:
            self.with_injector(self.record_voice_message)
        else:
            self.record_voice_message()

    def with_injector(self, action):
        script = Path(__file__).resolve().parents[4] / "scripts/qualification/inject-synthetic-microphone.py"
        with subprocess.Popen([sys.executable, "-B", str(script), str(self.opts.microphone_socket)],
                              stdout=subprocess.PIPE, text=True) as injector:
            try:
                if not injector.stdout.readline().startswith("Synthetic microphone injection started"):
                    raise AssertionError("Microphone injection did not start")
                action()
            finally:
                injector.terminate()

    def _start_voice_recording(self):
        for attempt in range(3):
            self._wait_bounds_stable("chat.composer.record", "Record a voice message", enabled=True, timeout=12)
            self.tap("chat.composer.record", "Record a voice message")
            try:
                self.found("chat.voice.stop", timeout=10 if attempt < 2 else 20)
                return
            except AssertionError:
                self.dismiss_system_alert_if_present()
                if attempt == 2:
                    raise
                sleep(0.4)

    def record_voice_message(self):
        self.need_provider()
        self.new_chat()
        try:
            self._start_voice_recording()
            self.found("chat.voice.status")
            self.tap("chat.voice.discard")
            self.absent("chat.voice.stop")
            self._start_voice_recording()
            sleep(2)  # The hosted source feeds a fixed PCM signal while recording.
            self.fixture("voice-offline", write=True)
            try:
                self.tap("chat.voice.stop")
                self.count("transcription.offline", 1)
                self.found("chat.voice.failure")
                self.found("chat.voice.retry", enabled=True)
            finally:
                self.fixture("voice-online", write=True)
            for retry_attempt in range(3):
                self._wait_bounds_stable("chat.voice.retry", enabled=True, timeout=8)
                self.tap("chat.voice.retry")
                try:
                    self.absent("chat.voice.failure", timeout=6)
                    break
                except AssertionError:
                    if retry_attempt == 2:
                        raise
                    sleep(0.4)
            self.found("chat.voice.send")
            self.count("transcription.wav", 1)
            # Unfocused Compose BasicTextField omits accessibilityValue in simax (privacy=2)
            # until tapped/focused so CMPTextInputView mounts.
            if not self.has_text("Kira fixture audio transcript"):
                if self.nodes(self.tree(), "chat.voice.transcript"):
                    self.tap("chat.voice.transcript")
            self.contains("Kira fixture audio transcript")
            self.count("transcription.tone733", 1)
            before = self.fixture().get("voice.transcript_echo", 0)
            self._wait_bounds_stable("chat.voice.send", enabled=True, timeout=8)
            self.tap("chat.voice.send")
            self.count("voice.transcript_echo", before + 1)
            self.contains("Fixture received reviewed voice transcript")
            if not self.opts.microphone_socket:
                self.tap("chat.message.voice.play")
            self.found("chat.message.voice.play")
        except Exception:
            try:
                self.dismiss_voice_draft_if_present()
            except Exception:
                pass
            raise

    def voice_playback(self):
        if self.results["voice_message"]["status"] != "passed":
            raise Blocked("The voice message journey did not pass")
        if self.opts.microphone_socket:
            self.dismiss_chat_keyboard_if_up()
            for attempt in range(2):
                _, play_node = self._wait_bounds_stable("chat.message.voice.play", enabled=True, timeout=10)
                try:
                    trigger = (
                        (lambda: self.tap("chat.message.voice.play"))
                        if attempt == 0
                        else (lambda node=play_node: self._tap_menu_node(node))
                    )
                    capture_playback(self.opts.microphone_socket, trigger, timeout=14)
                    return
                except AssertionError:
                    if attempt == 1:
                        raise
                    sleep(0.5)
            return
        if json.loads(self.opts.playback_receipt.read_text()).get("voice_message_fixture_output_matches") is not True:
            raise AssertionError("Host playback did not match the synthetic input")

    def live_voice(self):
        self.need_store()
        self.configure_native_fixture("OpenAI", live=True)
        self.new_chat()
        self.live_voice_echo(native=True)

    def live_voice_echo(self, *, native=False):
        self.need_store()
        expected_events = (("minted", 1), ("connected", 2), ("disconnected", 1), ("echoed", 1))
        before = self.fixture(native=native)
        self.tap("chat.composer.voice", "Voice")
        self.found("voice.root", "Live voice")
        self._wait_bounds_stable("voice.start", "Start voice", enabled=True, timeout=10)

        def start_live_session():
            for attempt in range(3):
                self.tap("voice.start", "Start voice")
                deadline = monotonic() + 4
                while monotonic() < deadline:
                    tree = self.tree()
                    if (
                        self.nodes(tree, "voice.end")
                        or self.nodes(tree, "voice.setup")
                        or not self.nodes(tree, "voice.start", "Start voice")
                        or self.fixture(native=native).get("realtime.minted", 0) > before.get("realtime.minted", 0)
                    ):
                        return
                    sleep(0.25)
                if attempt < 2:
                    self._wait_bounds_stable("voice.start", "Start voice", enabled=True, timeout=6)

        try:
            self.with_injector(lambda: capture_playback(
                self.opts.microphone_socket, start_live_session, timeout=45))
        except AssertionError as error:
            after = self.fixture(native=native)
            deltas = {
                marker: after.get("realtime." + marker, 0) - before.get("realtime." + marker, 0)
                for marker, _ in expected_events
            }
            diag = {"realtime_deltas": deltas}
            try:
                tree = self.tree()
                diag["fg"] = tree.get("foreground_app")
                diag["voice_ids"] = sorted({
                    node.get("accessibility_id")
                    for node in tree.get("nodes", [])
                    if node.get("visible", True)
                    and str(node.get("accessibility_id") or "").startswith("voice.")
                })
            except Exception:
                diag["voice_ids"] = []
            if hasattr(self, "_attach_app_status_diag"):
                self._attach_app_status_diag(diag)
            raise AssertionError(
                f"{error}; realtime_deltas={deltas}; voice_ids={diag.get('voice_ids')}; "
                f"diag={json.dumps(diag, sort_keys=True)}"
            ) from None
        for marker, expected in expected_events:
            name = "realtime." + marker
            self.count(name, before.get(name, 0) + expected, native=native)
        self.contains("Fixture live echo")
        self.tap("voice.end")
        self.tap("voice.close", "Back")

    def live_voice_fixture(self):
        self.need_store()
        self.tap("chat.composer.voice", "Voice")
        self.found("voice.root", "Live voice")
        self.tap("voice.start", "Start voice")
        self.count("realtime.probe", 1)
        self.contains("Connection issue")
        self.tap("voice.close", "Back")
        self.chat_tab()

    def live_voice_setup(self):
        self.need_provider()
        self.tap("chat.composer.voice", "Voice")
        self.found("voice.root", "Live voice")
        if self.nodes(self.tree(), "voice.start", "Start voice"):
            self.tap("voice.start", "Start voice")
        self.found("voice.setup", "Settings")
        self.tap("voice.close", "Back")

    def reset_shell(self):
        for attempt in range(2):
            try:
                if self._retry_backend("app.status", {"id": self.bundle_id})["running"]:
                    self.stop()
                self.launch()
                return
            except Exception:
                if attempt == 1:
                    raise
                sleep(1.0)

    def run(self, name, method):
        non_ui = {"startup", "keychain_store", "disk_cipher", "sqlite3mc_linkage"}
        provider_gated = {
            "stream", "retry", "memory", "agents", "recovery", "chat_actions",
            "voice_message", "voice_playback", "live_voice_setup",
        }
        try:
            if name in provider_gated:
                self.need_provider()
            if name not in non_ui and self.needs_shell_reset:
                self.reset_shell()
                self.needs_shell_reset = False
            method()
        except Blocked as error:
            self.results[name] = {"status": "blocked", "detail": str(error)}
        except Exception as error:
            if name not in {"startup", "disk_cipher", "sqlite3mc_linkage"}:
                self.needs_shell_reset = True
            # Backend error strings and payloads can include UI values; keep only exception types,
            # suite line frames, and fixed-token HTTP/backend error codes.
            status = "failed" if isinstance(error, AssertionError) else "verification-error"
            detail = str(error) if isinstance(error, AssertionError) else type(error).__name__
            entry = {"status": status, "detail": detail}
            http_status = getattr(error, "status", None)
            if type(http_status) is int:
                entry["http_status"] = http_status
            error_code = getattr(error, "code", None)
            if isinstance(error_code, str) and error_code:
                entry["error_code"] = error_code[:64]
            payload = getattr(error, "payload", None)
            if isinstance(payload, dict):
                err_obj = payload.get("error") if isinstance(payload.get("error"), dict) else {}
                details = err_obj.get("details") if isinstance(err_obj.get("details"), dict) else {}
                for src, dst in (
                    ("operation", "backend_operation"),
                    ("stage", "backend_stage"),
                    ("backend_reason", "backend_reason"),
                    ("reason", "stale_reason"),
                ):
                    raw = details.get(src)
                    if isinstance(raw, str) and re.fullmatch(r"[A-Za-z0-9._:|=-]{1,64}", raw):
                        entry[dst] = raw
            suite_frames = [
                f"{frame.f_code.co_name}:{lineno}"
                for frame, lineno in walk_tb(error.__traceback__)
                if Path(frame.f_code.co_filename).name == Path(__file__).name
            ]
            if suite_frames:
                entry["suite_frames"] = suite_frames[-6:]
            self.results[name] = entry
        else:
            self.results[name] = {"status": "passed"}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--connection", type=Path)
    parser.add_argument("--token-file", type=Path)
    parser.add_argument("--bundle-id", choices=(APP, "dev.kira.app.uitest"), default=APP)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--base-url", required=True)
    parser.add_argument("--fixture-control", required=True)
    parser.add_argument("--native-fixture-control", choices=("http://127.0.0.1:8767",))
    lane = parser.add_mutually_exclusive_group()
    lane.add_argument("--dialect-build", choices=("Gemini", "Messages", "Responses"))
    lane.add_argument("--keyed-build", action="store_true")
    lane.add_argument("--live-echo-build", action="store_true")
    lane.add_argument("--live-fixture-build", action="store_true")
    parser.add_argument("--store-dir", type=Path)
    parser.add_argument("--cipher-receipt", type=Path)
    parser.add_argument("--microphone", choices=("unavailable", "synthetic-pcm"), default="unavailable")
    parser.add_argument("--playback-receipt", type=Path)
    parser.add_argument("--agent-thread")
    parser.add_argument("--agent-port", type=int)
    parser.add_argument("--agent-thread-id")
    parser.add_argument("--agent-item-position", type=int, default=0)
    parser.add_argument("--microphone-socket", type=Path)
    parser.add_argument("--link-receipt", type=Path)
    parser.add_argument("--app-sha256")
    parser.add_argument("--strict-all-gates", action="store_true")
    opts = parser.parse_args()
    ci_only()
    from ipaddress import ip_address
    for endpoint, suffix in ((opts.base_url, "/v1"), (opts.fixture_control, "")):
        try:
            parsed = urlsplit(endpoint)
            ip = ip_address(parsed.hostname)
            valid = ((ip.is_loopback or ip.is_private) and not (ip.is_unspecified or ip.is_multicast)
                     and parsed.scheme in ("http", "https") and not parsed.username and not parsed.password
                     and not parsed.query and not parsed.fragment and parsed.path.rstrip("/").endswith(suffix))
        except (TypeError, ValueError):
            valid = False
        if not valid:
            parser.error("Use explicit loopback or dedicated private-IP fixture URLs")
    opts.output.parent.mkdir(parents=True, exist_ok=True)
    if opts.keyed_build:
        lane, journeys = "keyed-provider", ("keychain_provider",)
    elif opts.dialect_build:
        lane, journeys = "local-" + opts.dialect_build.lower(), ("native_dialect",)
    elif opts.live_echo_build:
        if not opts.microphone_socket:
            parser.error("--live-echo-build requires --microphone-socket")
        lane, journeys = "live-voice-local-echo", ("live_voice_echo",)
    elif opts.live_fixture_build:
        lane, journeys = "live-voice-negative-probe", ("live_voice_fixture",)
    else:
        lane, journeys = "local-provider", DEFAULT_JOURNEYS
    gaps = {}
    if lane == "live-voice-negative-probe":
        gaps["live_voice"] = LIVE_VOICE_GAP
    if lane == "local-provider":
        agent_case = "agent_pairing_and_thread" if opts.agent_port else "agent_thread_persistence"
        # Upstream ToolSubsetter only advertises ToolScope.T3 (t3_status) when at least one T3
        # machine is paired; run pairing before `agents` so `agents` exercises real t3_status calls.
        if "agents" in journeys:
            idx = journeys.index("agents")
            journeys = journeys[:idx] + (agent_case,) + journeys[idx:]
        else:
            journeys += (agent_case,)
        journeys += ("sqlite3mc_linkage", "keychain_provider", "provider_native_dialects", "live_voice")
        if opts.agent_port:
            opts.agent_thread_id = "kira-local-thread"
        if not opts.agent_thread_id:
            gaps["agent_thread_persistence"] = "No controlled thread ID with a known raw item supplied."
        if not opts.link_receipt:
            gaps["sqlite3mc_linkage"] = "No archive member and executable symbol receipt supplied."
        if not opts.native_fixture_control:
            gaps["provider_native_dialects"] = "Pinned provider origins require a local endpoint-injected app handoff."
            gaps["live_voice"] = LIVE_VOICE_GAP
        elif not opts.microphone_socket:
            gaps["live_voice"] = "The runner supplied no deterministic microphone and playback tap."
        if not opts.agent_port:
            gaps["agent_pairing_and_thread"] = "The runner supplied no evidence of successful agent pairing and thread persistence."
        if not opts.cipher_receipt:
            gaps["disk_cipher"] = "The runner supplied no correct-key, wrong-key and no-key SQLite3MC receipt."
        if opts.microphone == "unavailable":
            gaps["voice_message"] = "The job supplied no deterministic guest microphone source and permission."
        if not opts.playback_receipt and not opts.microphone_socket:
            gaps["voice_playback"] = "The runner supplied no host PCM capture receipt."
    cases = {name: {"status": "simulator-prerequisite-missing", "detail": reason}
             for name, reason in gaps.items()}
    for name in ("startup", "keychain_store", *journeys):
        cases.setdefault(name, {"status": "blocked", "detail": "An upstream journey or session did not run."})

    suite = None

    def write_report():
        summary = gate_summary(cases, strict_all_gates=opts.strict_all_gates)
        report = {"bundle_id": opts.bundle_id, "lane": lane, "status": summary["status"], "cases": cases, "summary": summary}
        report["sqlite3mc_receipts"] = {
            "archive_and_symbol_present": bool(opts.link_receipt and opts.link_receipt.is_file()),
            "cipher_behavior_present": bool(opts.cipher_receipt and opts.cipher_receipt.is_file()),
        }
        report["menu_transitions"] = suite.menu_transitions if suite else {}
        dump(opts.output, report)
        return report

    write_report()
    try:
        with LiveUI.open(opts.connection, opts.token_file, timeout=80, retries=0) as ui:
            suite = Suite(ui, opts, cases)
            suite.run("startup", suite.startup)
            write_report()
            if cases["startup"]["status"] == "passed":
                suite.run("keychain_store", suite.keychain_store)
                write_report()
                for name in journeys:
                    if name not in gaps:
                        suite.run(name, getattr(suite, name))
                        write_report()
    except Exception as error:
        cases["session"] = {"status": "verification-error", "detail": type(error).__name__}
    report = write_report()
    print(json.dumps(report, indent=2))
    return int(report["status"] == "failed")


if __name__ == "__main__":
    sys.exit(main())
