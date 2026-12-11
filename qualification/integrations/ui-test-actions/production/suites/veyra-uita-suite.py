#!/usr/bin/env python3
"""Production acceptance draft. Run on Ubuntu GitHub Actions with a private ui-test-actions session."""

import argparse
from contextlib import closing
from hashlib import file_digest
from io import BytesIO
import json
import os
from pathlib import Path
import plistlib
import re
import sqlite3
import subprocess
import time
from traceback import walk_tb
from urllib.request import ProxyHandler, Request, build_opener

from PIL import Image
from ui_sdk import LiveUI
from qualification_uita import Blocked, data_container, dump, gate_summary, reply_result
from veyra_observations import SnapshotUnavailable, file_stamp, room_path, room_snapshot

APP = "dev.veyra.app"
COMMIT = "6d0e26f47befb14a035cfa8bd6e6020369c63808"
TITLE = "QA Offline Playlist"
EDIT = " Renamed"
SOURCE_EXCLUSIONS = ("video-visible-frame-progression",)
ORIGIN_CONNECTION = build_opener(ProxyHandler({}))
RESOURCE_ROOT = "compose-resources/composeResources/dev.veyra.generated.resources"
RESOURCE_FILES = tuple(
    f"font/ibm_plex_sans_arabic_{weight}.ttf" for weight in ("regular", "medium", "semibold")
) + ("files/licenses/font_manifest.json", "files/legal/index.json")


class MissingMediaRoute(Blocked):
    pass


class MissingPlaybackTelemetry(Blocked):
    pass


def require(condition, message):
    if not condition:
        raise AssertionError(message)


def until(probe, seconds=45, description="condition", interval=0.35):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        result = probe()
        if result:
            return result
        time.sleep(interval)
    raise AssertionError(f"Timed out waiting for {description}")


def read_json(path):
    return json.loads(path.read_text())


def digest(path):
    with path.open("rb") as source:
        return file_digest(source, "sha256").hexdigest()


def app_receipt(args):
    receipt = read_json(args.receipt)
    expected = {"commit": COMMIT, "bundle_id": APP,
                "product": "Veyra.app", "architecture": "arm64", "platform": "iOS Simulator"}
    require(all(receipt.get(k) == v for k, v in expected.items()), "Veyra provenance mismatch")
    ubuntu = args.build_source != "macos-reference"
    if ubuntu:
        require(receipt.get("host") == "original-swift"
                and receipt.get("source_plist") == "iosApp/iosApp/Info.plist",
                "Ubuntu lane requires the original Swift host")
    plist = plistlib.loads((args.app / "Info.plist").read_bytes())
    require(plist["CFBundleIdentifier"] == APP and plist["CFBundleExecutable"] == "Veyra",
            "Incorrect product or generated launcher")
    require("audio" in plist.get("UIBackgroundModes", []), "Missing original audio background mode")
    if ubuntu:
        require(digest(args.app / "Veyra") == receipt["executable_sha256"], "Executable digest mismatch")
        require(digest(args.app / "Info.plist") == receipt["plist_sha256"], "Plist digest mismatch")
        require(receipt["framework_bundle_id"] == "dev.veyra.app.shared",
                "Incorrect Kotlin framework identity in receipt")
    for name in RESOURCE_FILES:
        resource = args.app / RESOURCE_ROOT / name
        require(resource.is_file() and (not ubuntu or digest(resource) == receipt["resources"][name]),
                f"Missing or changed Compose resource {name}")
    return receipt


class Journey:
    def __init__(self, args, ui):
        self.args = args
        self.output = args.output
        self.output.mkdir(parents=True, exist_ok=True)
        self.ui = ui
        self.commands = self.ui.capabilities()["commands"]
        self.recipe = read_json(args.media_recipe) if args.media_recipe else {}
        self.db_path = None
        self.results = {}
        self.ready = False
        self.playlist_ready = False
        self.journal_ready = False

    def command(self, name, params=None, *, timeout=80):
        if name not in self.commands:
            raise Blocked(f"ui-test-actions backend lacks {name}")
        return reply_result(self.ui.action(name, params or {}, timeout=timeout), name)

    def tree(self):
        deadline = time.monotonic() + 18
        while True:
            try:
                return self.ui.inspect(scope="active", include_hidden=False, force_refresh=True,
                                       limit=500, ref_all=True)["result"]
            except Exception as error:
                if getattr(error, "status", None) not in (503, 504) or time.monotonic() >= deadline:
                    raise
                time.sleep(0.4)

    def nodes(self, *, owner=APP, label=None, identifier=None, role=None, prefix=None, exclude_identifier=None):
        tree = self.tree()
        require(not tree.get("truncated"), "AX snapshot is truncated")
        nodes = [node for node in tree["nodes"]
                 if node.get("owner_app") == owner and node.get("visible", True)
                 and (label is None or node.get("label") == label)
                 and (identifier is None or node.get("accessibility_id") == identifier)
                 and (exclude_identifier is None or node.get("accessibility_id") != exclude_identifier)
                 and (role is None or node.get("role") == role)
                 and (prefix is None or (node.get("label") or "").startswith(prefix))]
        return tree, nodes

    def unique(self, **selector):
        tree, nodes = self.nodes(**selector)
        if len(nodes) == 1:
            return tree, nodes[0]
        return None

    def tap(self, **selector):
        for attempt in range(4):
            tree, node = until(lambda: self.unique(**selector), description=str(selector))
            require(node.get("enabled", True), f"Disabled AX target {selector}")
            try:
                reply_result(self.ui.click(id=node["id"], snapshot_id=tree["snapshot_id"],
                                           settle="off"), "element.click")
                return
            except Exception as error:
                retryable = (
                    getattr(error, "status", None) in (503, 504)
                    or (getattr(error, "status", None) == 409 and getattr(error, "code", None) == "stale_snapshot")
                )
                if not retryable or attempt == 3:
                    raise
                time.sleep(0.4)

    def _wait_stable_unique(self, selector, *, checks=2, interval=0.25, seconds=6.0):
        # Wait for UIAlertController keyboard slide-up / sheet animations to settle before targeting.
        deadline = time.monotonic() + seconds
        previous = None
        stable = 0
        last = None
        while True:
            hit = self.unique(**selector)
            if hit is not None:
                tree, node = hit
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
            if time.monotonic() >= deadline:
                if last is not None:
                    return last
                return until(lambda: self.unique(**selector), description=f"unique AX target {selector}")
            time.sleep(interval)

    def replace_text(self, selector, desired):
        # Never pre-tap UIAlertController UITextFields via coordinate click: cold InputUI keyboard
        # slide-up shifts the alert upward so a cached coordinate tap can hit Cancel. Pass the
        # stabilized node id + snapshot_id directly to text.replace, where ios_x86sim skips tapping
        # already-focused fields and uses live @ref tapping otherwise.
        for attempt in range(4):
            try:
                tree, node = self._wait_stable_unique(selector)
                self.command("text.replace", {
                    "id": node["id"],
                    "snapshot_id": tree["snapshot_id"],
                    "text": desired,
                    "method": "native",
                    "verify_text": True,
                })
                return
            except Exception as error:
                retryable = (
                    getattr(error, "status", None) in (422, 503, 504)
                    or (getattr(error, "status", None) == 409 and getattr(error, "code", None) == "stale_snapshot")
                )
                if not retryable or attempt == 3:
                    raise
                time.sleep(0.6)

    def seen(self, *, seconds=80, interval=0.35, **selector):
        def probe():
            try:
                return self.nodes(**selector)[1]
            except Exception as error:
                if getattr(error, "status", None) in (503, 504):
                    return None
                raise

        until(probe, seconds=seconds, description=str(selector), interval=interval)

    def _wait_launch_target(self, *, seconds=150, interval=1.5, max_relaunches=1, **selector):
        # Cold-starting Veyra (~110 MiB un-AOT'd arm64 binary + Room v283 init) can take 66-85s,
        # hit transient >18s snapshot 503s, exit on first launch, or suspend behind SpringBoard.
        # Keep polling across the full budget and recover dead or suspended processes cleanly.
        start_t = time.monotonic()
        self._last_launch_probe = {"relaunches": 0, "fg_attempts": 0}
        state = {"relaunches": 0, "last_check": 0.0}

        def probe():
            last_fg = None
            last_incomplete = False
            try:
                tree, nodes = self.nodes(**selector)
                if nodes:
                    return nodes
                last_fg = tree.get("foreground_app")
                perf = tree.get("performance") if isinstance(tree.get("performance"), dict) else {}
                last_incomplete = (
                    bool(perf.get("x86sim_foreground_incomplete"))
                    or int(perf.get("x86sim_busy_count") or 0) > 0
                )
            except Exception as error:
                if getattr(error, "status", None) not in (503, 504):
                    raise
            now = time.monotonic()
            if now - state["last_check"] < 20.0 or (last_incomplete and now - start_t < 20.0):
                return None
            state["last_check"] = now
            try:
                st = self.status()
            except Exception as error:
                if getattr(error, "status", None) in (503, 504):
                    # Even if app.status/CoreSimulatorBridge is transiently unavailable, do not let
                    # a backgrounded or dead process starve for the whole launch budget.
                    if now - start_t >= 50.0 and last_fg != APP and not last_incomplete:
                        if state["relaunches"] < max_relaunches:
                            state["relaunches"] += 1
                            try:
                                self.command("app.launch", {"id": APP, "timeout_ms": 45000})
                            except Exception as launch_err:
                                if getattr(launch_err, "status", None) not in (409, 503, 504):
                                    raise
                        else:
                            try:
                                self.command("app.foreground", {"id": APP, "wait_ready": False, "timeout_ms": 30000})
                            except Exception as fg_err:
                                if getattr(fg_err, "status", None) not in (409, 503, 504):
                                    raise
                    return None
                raise
            if st.get("lifecycle") == "busy":
                # Genuinely booting main thread; do not pile duplicate launch/foreground RPCs.
                return None
            if not st.get("running"):
                if state["relaunches"] < max_relaunches:
                    state["relaunches"] += 1
                    try:
                        self.command("app.launch", {"id": APP, "timeout_ms": 45000})
                    except Exception as error:
                        if getattr(error, "status", None) not in (503, 504):
                            raise
                return None
            if st.get("lifecycle") in ("suspended", "background") or (
                last_fg is not None and last_fg != APP and not last_incomplete
            ):
                state["fg_attempts"] = state.get("fg_attempts", 0) + 1
                self._last_launch_probe = {
                    "relaunches": state["relaunches"],
                    "fg_attempts": state["fg_attempts"],
                }
                fg_failed = False
                try:
                    self.command("app.foreground", {"id": APP, "wait_ready": False, "timeout_ms": 30000})
                except Exception as error:
                    if getattr(error, "status", None) not in (409, 503, 504):
                        raise
                    fg_failed = True
                if (
                    st.get("lifecycle") in ("suspended", "background")
                    and state["relaunches"] < max_relaunches
                    and (
                        (fg_failed and state["fg_attempts"] >= 2)
                        or state["fg_attempts"] >= 3
                    )
                ):
                    state["relaunches"] += 1
                    self._last_launch_probe = {
                        "relaunches": state["relaunches"],
                        "fg_attempts": state["fg_attempts"],
                    }
                    try:
                        self.stop()
                    except Exception as stop_err:
                        if getattr(stop_err, "status", None) not in (404, 409, 503, 504):
                            raise
                    time.sleep(1.0)
                    try:
                        self.command("app.launch", {"id": APP, "timeout_ms": 45000})
                    except Exception as launch_err:
                        if getattr(launch_err, "status", None) not in (409, 503, 504):
                            raise
            return None

        until(probe, seconds=seconds, description=str(selector), interval=interval)

    def absent(self, **selector):
        until(lambda: not self.nodes(**selector)[1], description=f"absence of {selector}")

    def screen(self, name):
        data = self.ui.screenshot()
        (self.output / f"{name}.png").write_bytes(data)
        return Image.open(BytesIO(data)).convert("RGB")

    def status(self):
        return self.command("app.status", {"id": APP})

    def _launch_with_retry(self, params):
        for attempt in range(2):
            try:
                return self.command("app.launch", params)
            except Exception as err:
                if getattr(err, "status", None) not in (503, 504) or attempt == 1:
                    raise
                time.sleep(1.0)

    def launch(self):
        self._launch_with_retry({"id": APP})
        self.home()
        require(self.status()["running"], "App lacks a running process")

    def home(self):
        # Veyra's ~110 MiB un-AOT'd arm64 binary + Room v283 init takes ~66-85s on cold launch;
        # polling at 1.5s avoids starving its cold-starting main thread with 350ms simax RPCs.
        self._wait_launch_target(label="Home", role="button", seconds=150, interval=1.5)
        if not self.nodes(identifier="home-search")[1]:
            self.tap(label="Home", role="button")
        self.seen(identifier="home-search", seconds=90, interval=1.0)

    def stop(self):
        previous = self.status()
        if previous["running"]:
            self.command("app.terminate", {"id": APP})

        def terminated():
            try:
                return not self.status()["running"]
            except Exception as err:
                if getattr(err, "status", None) in (503, 504):
                    return False
                raise

        until(terminated, description="process termination")
        return set(previous["process_ids"])

    def assert_new_process(self, previous):
        current = set(self.status()["process_ids"])
        require(current and not previous.intersection(current), "Expected a fresh Veyra process")

    def restart(self):
        previous = self.stop()
        self.launch()
        self.assert_new_process(previous)

    def move(self, *, foreground, pids):
        verb = "foreground" if foreground else "background"
        # UITA contract.py enforces additionalProperties=False: app.background only accepts `id`.
        params = {"id": APP, **({"wait_ready": True, "timeout_ms": 30000} if foreground else {})}
        result = self.command("app." + verb, params)
        require(result["verified"] and set(result["process_ids"]) == pids
                and result["foreground"] is foreground
                and result["ready" if foreground else "backgrounded"],
                f"App lifecycle was not verified for {verb}")

    def playlist_lifecycle(self):
        if not self.ready:
            raise Blocked("Install/launch did not pass")
        self.restart()
        self.tap(identifier="home-new-playlist")
        self.submit_playlist_name(TITLE + " Lifecycle", "Create")
        self.seen(label=TITLE + " Lifecycle", role="heading")
        pids = set(self.status()["process_ids"])
        self.move(foreground=False, pids=pids)
        away = self.tree()
        require(away.get("foreground_app") == "com.apple.springboard" and not away.get("truncated")
                and not any(node.get("owner_app") == APP for node in away["nodes"]),
                "Expected SpringBoard without active Veyra nodes")
        self.move(foreground=True, pids=pids)
        self.seen(label=TITLE + " Lifecycle", role="heading")
        self.seen(label="This playlist is empty")

    def install(self):
        app_receipt(self.args)
        driver = self.ui.device_info()["result"]["driver"]["name"]
        require(driver == "ios_x86sim", "Acceptance requires the x86Sim UITA session")
        require(not self.status()["installed"], "Expected a fresh app slot")
        # Match run-acceptance.sh (230s) and ios_x86sim LONG_INSTALL (145s install + 70s status).
        self.command("app.install", {"id": APP}, timeout=230)
        route = "ui-test-actions app.install"
        require(self.status()["installed"] and not self.status()["running"], "Expected installed, stopped app")
        self.launch()
        self.screen("original-host-home")
        try:
            self.db_path = room_path(data_container(self.args.device, APP))
        except (Blocked, OSError, RuntimeError, SnapshotUnavailable):
            pass  # UI and policy checks can still run on this app.
        self.ready = True
        return {"evidence": {"install_route": route}}

    def room_read(self, sql, params=()):
        if self.db_path is None:
            raise Blocked("The verified disposable Veyra data container is required for Room evidence")
        def probe():
            try:
                with room_snapshot(self.db_path, self.output) as (conn, _, _):
                    return (conn.execute(sql, params).fetchall(),)
            except SnapshotUnavailable as error:
                if str(error) not in ("snapshot-changed", "database-not-created", "rollback-journal-present"):
                    raise
        return until(probe, seconds=15, description="stable Room snapshot")[0]

    def row(self, name):
        return self.room_read("SELECT id FROM playlists WHERE name = ?", (name,))

    def empty_playlist(self, identifier):
        return self.room_read(
            """SELECT (SELECT count(*) FROM playlist_entries WHERE playlistId = ?),
                      (SELECT count(*) FROM playlist_members WHERE playlistId = ?)""",
            (identifier, identifier)) == [(0, 0)]

    def submit_playlist_name(self, desired, action):
        selector = {"label": "Playlist name", "role": "textfield"}
        until(lambda: self.unique(**selector), description="native playlist name field")
        self.replace_text(selector, desired)
        until(lambda: (hit := self.unique(**selector)) and hit[1].get("value") == desired,
              description=f"exact native playlist field value for {action}")
        self.tap(label=action)

    def by_name(self, title):
        self.tap(label="Library", role="button")
        self.tap(prefix=f"{title},", role="button")
        self.seen(label=title, role="heading")

    def playlist(self):
        if not self.ready:
            raise Blocked("Install/launch did not pass")
        version = self.room_read("PRAGMA user_version")
        require(version == [(3,)], "Expected Room schema v3")
        require(not self.row(TITLE) and not self.row(TITLE + EDIT), "Expected unused playlist names")
        self.tap(identifier="home-new-playlist")
        self.submit_playlist_name(TITLE, "Create")
        self.seen(label=TITLE, role="heading")
        self.seen(label="This playlist is empty")
        [(identifier,)] = until(lambda: self.row(TITLE), description="committed playlist row")
        require(self.empty_playlist(identifier), "New empty playlist has persisted members")
        self.tap(label="Playlist options")
        self.tap(label="Rename playlist")
        self.submit_playlist_name(TITLE + EDIT, "Rename")
        self.seen(label=TITLE + EDIT, role="heading")
        until(lambda: self.row(TITLE + EDIT) == [(identifier,)] and not self.row(TITLE),
              description="in-place persisted rename")
        self.restart()
        self.by_name(TITLE + EDIT)
        require(self.row(TITLE + EDIT) == [(identifier,)] and self.empty_playlist(identifier),
                "Cold read changed playlist identity or membership")
        self.tap(label="Playlist options")
        self.tap(label="Delete playlist")
        self.tap(label="Delete")
        until(lambda: not self.row(TITLE + EDIT), description="committed playlist deletion")
        self.restart()
        self.tap(label="Library", role="button")
        self.absent(prefix=f"{TITLE + EDIT},", role="button")
        require(not self.row(TITLE + EDIT), "Deleted row survived a cold restart")
        self.playlist_ready = True
        return {"evidence": {"schema_version": 3, "identity_preserved_on_rename_and_reopen": True,
                             "absence_confirmed_after_cold_restart": True}}

    def settings_target(self, identifier, *, reuse_current=False):
        viewport = self.command("device.info")["viewport"]
        require(viewport["width"] > 0 and viewport["height"] > 0, "Settings viewport unavailable")
        x, height = viewport["width"] // 2, viewport["height"]
        # SettingsScreen's LazyColumn runs underneath both NativeTopBar (~100 pt) and the floating
        # native UITabBar (~96 pt). Keep the target center strictly inside the unobstructed middle
        # band and stationary (zero fling velocity) before tapping so HID taps fire onClick.
        top_margin = height * 0.22
        bottom_margin = height * 0.72
        already_on_settings = reuse_current and bool(self.nodes(label="Settings", role="heading")[1])
        if not already_on_settings:
            self.home()
            self.tap(label="Settings", role="button")
            # settings-list is on a non-leaf LazyColumn (omitted by SIMAX leaf walk); wait on the leaf heading instead.
            self.seen(label="Settings", role="heading")
        for attempt in range(20):
            found = self.unique(identifier=identifier)
            if found:
                _, node = found
                bounds = node.get("bounds")
                if not bounds or not bounds.get("height"):
                    time.sleep(0.35)
                    return node
                cy = bounds["y"] + bounds["height"] / 2.0
                if cy > bottom_margin:
                    if attempt < 19:
                        self.command("pointer.swipe", {"x": x, "y": height * 65 // 100, "end_x": x,
                                                       "end_y": height * 40 // 100, "duration_ms": 650, "settle": "off"})
                        time.sleep(0.5)
                        continue
                elif cy < top_margin:
                    if attempt < 19:
                        self.command("pointer.swipe", {"x": x, "y": height * 35 // 100, "end_x": x,
                                                       "end_y": height * 60 // 100, "duration_ms": 650, "settle": "off"})
                        time.sleep(0.5)
                        continue
                else:
                    # Wait for scroll inertia to reach zero velocity and verify the row remained clear of chrome.
                    time.sleep(0.4)
                    settled = self.unique(identifier=identifier)
                    if settled:
                        sbounds = settled[1].get("bounds")
                        if not sbounds or not sbounds.get("height"):
                            return settled[1]
                        scy = sbounds["y"] + sbounds["height"] / 2.0
                        if top_margin <= scy <= bottom_margin and abs(scy - cy) <= 1.5:
                            return settled[1]
                    continue
            if attempt < 19:
                self.command("pointer.swipe", {"x": x, "y": height * 7 // 10, "end_x": x,
                                               "end_y": height * 3 // 10, "duration_ms": 650, "settle": "off"})
                time.sleep(0.45)
        raise AssertionError(f"Settings control unavailable: {identifier}")

    def diagnostic_sample(self, name, accept, *, after):
        def read():
            if not self.args.native_state.is_file():
                return None
            state = read_json(self.args.native_state)
            if state["schema"] == 1 and state["sample_seq"] > after and accept(state):
                return state
        sample = until(read, seconds=45, description=name)
        (self.output / (name + ".json")).write_text(json.dumps(sample, indent=2) + "\n")
        return sample

    def journal_lifecycle(self):
        if not self.ready:
            raise Blocked("Install/launch did not pass")
        if not self.args.native_state:
            raise Blocked("The native-state collector is required for this diagnostic")
        self.restart()
        self.settings_target("settings-diagnostics-capture")
        pid, = self.status()["process_ids"]
        capture_after = time.monotonic_ns()
        self.tap(identifier="settings-diagnostics-capture")
        enabled = self.diagnostic_sample("journal-capture", lambda s: s["pid"] == pid and any(
            event["operation"] == "CAPTURE" and event.get("phase") == "ENABLED"
            for event in s["journal"].get("events", ())), after=capture_after)
        capture = max(event["sequence"] for event in enabled["journal"]["events"]
                      if event["operation"] == "CAPTURE" and event.get("phase") == "ENABLED")
        away_after = time.monotonic_ns()
        self.move(foreground=False, pids={pid})
        away = self.diagnostic_sample("journal-background", lambda s: s["pid"] == pid
            and s["lifecycle"] in ("background", "suspended"), after=away_after)
        return_after = time.monotonic_ns()
        self.move(foreground=True, pids={pid})

        def lifecycle_recorded(sample):
            if sample["pid"] != pid or sample["lifecycle"] != "foreground":
                return False
            events = sample["journal"].get("events", ())
            return any(capture < first.get("sequence", 0) < second.get("sequence", 0)
                       for first in events if first["operation"] == "BACKGROUND"
                       for second in events if second["operation"] == "FOREGROUND")

        self.diagnostic_sample("journal-foreground", lifecycle_recorded,
                               after=max(away["sample_seq"], return_after))
        self.journal_ready = True
        return {"evidence": {"journal_capture_and_lifecycle": True, "same_guest_pid": True}}

    def toggle_offline(self, setting, desired, description):
        budgets = (15, 15, 25)
        for attempt, wait_seconds in enumerate(budgets):
            if self.room_read(setting) == [(desired,)]:
                return
            node = self.settings_target("settings-offline", reuse_current=(attempt < 2))
            if attempt == 1 and isinstance(node, dict) and isinstance(node.get("bounds"), dict):
                bounds = node["bounds"]
                if bounds.get("width", 0) > 0 and bounds.get("height", 0) > 0:
                    # Tap Compose ToggleSetting's left text area, strictly clear of NativeSwitch overlay.
                    self.ui.screenshot()
                    self.command("pointer.click", {
                        "x": int(bounds["x"] + bounds["width"] * 0.25),
                        "y": int(bounds["y"] + bounds["height"] / 2.0),
                        "settle": "off",
                    })
                else:
                    self.tap(identifier="settings-offline")
            else:
                self.tap(identifier="settings-offline")
            try:
                until(lambda: self.room_read(setting) == [(desired,)],
                      seconds=wait_seconds, description=description)
                return
            except AssertionError:
                if attempt == len(budgets) - 1:
                    raise

    def offline_policy(self):
        if not self.playlist_ready:
            raise Blocked("Need a passing Room CRUD/cold-restart case")
        offline = "QA Local Library"
        self.restart()
        self.tap(identifier="home-new-playlist")
        self.submit_playlist_name(offline, "Create")
        self.seen(label=offline, role="heading")
        row = until(lambda: self.row(offline), description="local library seed")
        setting = "SELECT offlineOnly FROM settings WHERE id = 0"
        self.settings_target("settings-offline")
        require(self.room_read(setting) in ([], [(0,)]), "Expected initial online setting")
        self.toggle_offline(setting, 1, "committed offline setting")
        self.restart()
        require(self.room_read(setting) == [(1,)], "Offline setting disappeared on cold launch")
        self.by_name(offline)
        self.seen(label="This playlist is empty")
        require(self.row(offline) == row, "Offline library reopen changed the committed row")
        self.tap(label="Podcasts", role="button")
        # podcast-offline-notice is an unmerged Surface container (omitted by SIMAX leaf walk); match its leaf Text.
        self.seen(label="Online sources are unavailable. Your saved library and downloaded audio remain here.")
        _, add = until(lambda: self.unique(label="Add RSS feed", role="button"),
                       description="offline Add RSS feed control")
        require(add.get("enabled") is False, "Offline setting allowed feed admission in the UI")
        self.toggle_offline(setting, 0, "restored online setting")
        return {"evidence": {"offline_setting_and_local_library_cold_reopen": True,
                             "offline_feed_control_disabled": True}}

    def recovery(self):
        if not self.playlist_ready:
            raise Blocked("Need passing playlist flow and a dedicated disposable database")
        self.restart()
        self.tap(identifier="home-new-playlist")
        self.submit_playlist_name(TITLE, "Create")
        self.seen(label=TITLE, role="heading")
        [(identifier,)] = until(lambda: self.row(TITLE), description="committed recovery seed")
        previous = self.stop()
        db = self.db_path
        require(db.resolve() == db, "Unexpected disposable database path")
        backup = db.with_name("veyra.backup.db")
        product_backup = "absent"
        if file_stamp(backup):
            try:
                with room_snapshot(backup, self.output) as (existing, _, _):
                    if (existing.execute("PRAGMA quick_check").fetchall() == [("ok",)]
                            and existing.execute("PRAGMA foreign_key_check").fetchall() == []):
                        rows = existing.execute("SELECT id FROM playlists WHERE name = ?", (TITLE,)).fetchall()
                        product_backup = "integrity-ok-contains-seed" if rows == [(identifier,)] else "integrity-ok-older"
                    else:
                        product_backup = "integrity-check-failed"
            except (OSError, SnapshotUnavailable, sqlite3.Error):
                product_backup = "unavailable"
        preserved = db.with_name("qa-preserved")
        preserved.mkdir(exist_ok=False)
        seed = preserved / "backup-fixture.db"
        with room_snapshot(db, self.output) as (source, _, _), closing(sqlite3.connect(seed)) as target:
            source.backup(target, pages=128)
            require(target.execute("PRAGMA integrity_check").fetchall() == [("ok",)]
                    and target.execute("PRAGMA foreign_key_check").fetchall() == [],
                    "Invalid recovery seed")
            require(target.execute("SELECT id FROM playlists WHERE name = ?", (TITLE,)).fetchall() == [(identifier,)],
                    "Backup fixture lacks the committed seed")
        seed_digest = digest(seed)

        # A post-backup transaction must disappear. This distinguishes restoration
        # from reopening the prior live database or resetting to an empty library.
        self.launch()
        self.assert_new_process(previous)
        self.tap(identifier="home-new-playlist")
        sentinel = "QA After Backup"
        self.submit_playlist_name(sentinel, "Create")
        self.seen(label=sentinel, role="heading")
        until(lambda: self.row(sentinel), description="committed post-backup control")
        previous = self.stop()
        originals = tuple(path.with_name(path.name + suffix)
                          for path in (db, backup) for suffix in ("", "-wal", "-shm", "-journal"))
        existing = [item for item in originals if file_stamp(item)]
        require(db in existing and db.resolve() == db, "Unexpected live database before recovery")
        for item in existing:
            item.replace(preserved / item.name)
        seed.replace(backup)
        require(digest(backup) == seed_digest, "Backup changed before staging corruption")
        corrupt = b"Veyra synthetic corrupt database\n"
        with db.open("xb") as output:
            output.write(corrupt)
        quarantined = set(db.parent.glob("veyra.corrupt-*.db"))
        time.sleep(1.0)
        self._launch_with_retry({"id": APP, "timeout_ms": 45000})
        # NativeButton.ios.kt wraps UIButton without propagating testTag; match native label/role with
        # cold-launch budget and periodic non-blocking foreground activation if the process suspends.
        self._wait_launch_target(label="Restore last valid backup", role="button", seconds=180, interval=1.5)
        self.assert_new_process(previous)
        self.tap(label="Restore last valid backup", role="button")
        cancel_node = self.seen(label="Cancel", role="button")
        # If the underlying recovery button stays in the AX tree alongside the confirmation alert's
        # confirm button, pick the button closest vertically to Cancel inside the alert.
        _, restore_matches = self.nodes(label="Restore last valid backup", role="button")
        if len(restore_matches) > 1 and isinstance(cancel_node, dict) and cancel_node.get("bounds"):
            cancel_y = cancel_node["bounds"]["y"]
            alert_btn = min(
                restore_matches,
                key=lambda n: abs((n.get("bounds") or {}).get("y", 0) - cancel_y),
            )
            box = alert_btn["bounds"]
            self.command(
                "pointer.click",
                {"x": int(box["x"] + box["width"] / 2), "y": int(box["y"] + box["height"] / 2), "settle": "off"},
            )
        else:
            self.tap(label="Restore last valid backup", role="button")
        self.home()
        self.by_name(TITLE)
        require(self.row(TITLE) == [(identifier,)] and not self.row(sentinel),
                "Restore did not reopen the seeded backup generation")
        new_quarantines = set(db.parent.glob("veyra.corrupt-*.db")) - quarantined
        require(len(new_quarantines) == 1, "Expected one new quarantine artifact")
        [damaged] = new_quarantines
        stamp = file_stamp(damaged)
        require(stamp and stamp[2] == len(corrupt) and damaged.read_bytes() == corrupt,
                "App did not retain the synthetic damaged bytes")
        self.restart()
        self.by_name(TITLE)
        require(self.row(TITLE) == [(identifier,)] and not self.row(sentinel)
                and self.room_read("PRAGMA quick_check") == [("ok",)]
                and self.room_read("PRAGMA foreign_key_check") == [],
                "Recovered database did not remain intact through a cold reopen")
        return {"evidence": {"backup_source": "sqlite-snapshot-fixture",
                             "backup_sha256": seed_digest, "product_backup_before_injection": product_backup,
                             "damaged_bytes_quarantined": True,
                             "post_backup_control_absent_on_cold_reopen": True}}

    def steps(self, steps):
        for step in steps:
            if "tap" in step:
                self.tap(**step["tap"])
            else:
                self.command(step["command"], step.get("params"))

    def private_feed_rejection(self):
        if not self.ready:
            raise Blocked("Install/launch did not pass")
        config = self.media_config("private_feed_rejection")
        self.restart()
        self.steps(config["open"])
        field = config["url_field"]
        self.seen(**field)
        assets = ("admission.xml", "tone.mp3")
        state = self.fixture("status")
        require(not state["dropped"] and all(name in state["assets"] for name in assets),
                "Negative control requires a ready feed and enclosure")
        url = self.args.origin + "/feeds/admission.xml"
        with ORIGIN_CONNECTION.open(Request(url, method="HEAD"), timeout=5) as response:
            require(response.status == 200 and response.headers.get_content_type() == "application/rss+xml",
                    "Host could not read the synthetic RSS route")

        def head_complete():
            current = self.fixture("status")
            if any(event["event"] == "complete" and event["method"] == "HEAD"
                   and event["name"] == "admission.xml" and event["request_seq"] > state["seq"]
                   for event in current["events"]):
                return current
            return None

        baseline = until(head_complete, seconds=10, description="recorded host HEAD control")["seq"]
        self.replace_text(field, url)
        until(lambda: (hit := self.unique(role="textfield")) and hit[1].get("value") == url,
              description="exact feed URL in native field")
        submit_after = time.monotonic_ns()
        self.tap(label="Add feed", role="button")
        self.seen(prefix="This source is not supported.")
        if self.journal_ready:
            pid, = self.status()["process_ids"]
            self.diagnostic_sample("journal-feed-rejected", lambda sample:
                sample["pid"] == pid and any(
                    event["component"] == "NETWORK" and event["operation"] == "FEED"
                    and event["outcome"] == "FAILED" and event.get("failure_code") == "UNSUPPORTED_SOURCE"
                    for event in sample["journal"].get("events", ())), after=submit_after)
            self.observed.append("app-journal-unsupported-source")
        self.tap(label="Cancel", role="button")
        self.absent(**field)
        self.seen(label="Add RSS feed", role="button")
        state = self.fixture("status")
        require(not state["dropped"] and (not state["events"] or state["events"][0]["seq"] <= baseline + 1),
                "Missing contiguous origin observation")
        require(not any(event["seq"] > baseline and event.get("name") in assets
                        for event in state["events"]), "Rejected private RSS route reached the origin")
        return {"evidence": {"source_policy_branch": "https_url_required",
                             "origin_contacts": 0,
                             "fixture_sha256": {name: state["assets"][name]["sha256"]
                                                for name in assets}}}

    def media_config(self, key):
        if not self.ready:
            raise Blocked("Install/launch did not pass")
        if key not in self.recipe:
            raise MissingMediaRoute("no-pinned-admitted-audio-fixture" if key != "private_feed_rejection"
                                    else "negative-feed-recipe-unavailable")
        return self.recipe[key]

    def native(self, label, *, after=-1, accept=lambda sample: True, seconds=35):
        if not self.args.native_state:
            raise MissingPlaybackTelemetry("native-state-collector-unavailable")
        def read():
            if not self.args.native_state.is_file():
                return None
            state = read_json(self.args.native_state)
            if state.get("schema") != 1 or state.get("playback_telemetry", {}).get("status") != "observed":
                raise MissingPlaybackTelemetry("app-scoped-player-and-pcm-unavailable")
            if state.get("pid") not in self.status()["process_ids"]:
                return None
            if (type(state.get("sample_seq")) is not int
                    or not after < state["sample_seq"] <= time.monotonic_ns() or not accept(state)):
                return None
            return state
        state = until(read, seconds, f"fresh native evidence for {label}")
        (self.output / f"{label}.json").write_text(json.dumps(state, indent=2) + "\n")
        return state

    def playing(self, label, identity, *, after=-1, position=None, generation=None, seconds=45):
        return self.native(label, after=after, seconds=seconds, accept=lambda s:
            s.get("source_title") == identity and s.get("phase") == "PLAYING" and s.get("rate", 0) > 0
            and (position is None or position(s["position_ms"]))
            and type(s.get("generation")) is int and (generation is None or s["generation"] == generation))

    def advances(self, label, identity, first):
        advanced = self.playing(label, identity, after=first["sample_seq"], generation=first["generation"],
                                position=lambda ms: ms >= first["position_ms"] + 1500)
        require(advanced["pid"] == first["pid"], "Process changed during playback progression")
        return advanced

    def still(self, label, first, phase):
        time.sleep(2)
        return self.native(label, after=time.monotonic_ns(), accept=lambda s:
            s.get("source_title") == first["source_title"] and s.get("phase") == phase
            and s["pid"] == first["pid"]
            and s["generation"] == first["generation"]
            and abs(s["position_ms"] - first["position_ms"]) <= 400 and s["rate"] == 0)

    def open_media(self, key, config):
        self.restart()
        asset = config.get("fixture")
        if asset:
            baseline = self.fixture("status")["seq"]
        opened_after = time.monotonic_ns()
        self.steps(config["open"])
        self.seen(**config["visible"])
        self.observed.append("media-ui-visible")
        if asset:
            until(lambda: any(e["seq"] > baseline and e.get("name") == asset and
                              e["event"] == "request" and e["method"] == "GET" and e["code"] in (200, 206)
                              for e in self.fixture("status")["events"]), description="media fixture GET")
            self.observed.append("media-origin-get")
        return self.playing(key + "-playing", config["title"], after=opened_after)

    def audio(self):
        config = self.media_config("audio")
        title = config["title"]
        start = self.open_media("audio", config)
        next_sample = self.advances("audio-advanced", title, start)
        require(start["duration_ms"] >= 119000, "Wrong synthetic asset duration")
        require(next_sample["decoded_audio_frames"] > start["decoded_audio_frames"]
                and abs(next_sample["audio_peak_hz"] - 440) <= 10 and next_sample["audio_rms"] > 0.005,
                "Missing actual decoded 440 Hz audio")
        pause_after = time.monotonic_ns()
        self.steps(config["pause"])
        paused = self.native("audio-paused", after=pause_after, accept=lambda s:
                             s["phase"] == "PAUSED" and s["source_title"] == title and s["rate"] == 0
                             and s["pid"] == next_sample["pid"] and s["generation"] == next_sample["generation"])
        still = self.still("audio-paused-hold", paused, "PAUSED")
        seek_after = time.monotonic_ns()
        self.steps(config["seek"])
        seek = self.native("audio-seek", after=seek_after, accept=lambda s:
                           s["source_title"] == title and s["pid"] == paused["pid"]
                           and s["generation"] == paused["generation"]
                           and s["seek_sequence"] > still["seek_sequence"] and s["seek_finished"] is True
                           and s["rate"] == 0 and abs(s["position_ms"] - config["seek_ms"]) <= 2500)
        resume_after = time.monotonic_ns()
        self.steps(config["resume"])
        resumed = self.playing("audio-resumed", title, after=resume_after,
                               generation=seek["generation"],
                               position=lambda ms: abs(ms - seek["position_ms"]) <= 6000)
        require(resumed["pid"] == seek["pid"], "Process changed during pause/seek/resume")
        decoded = self.advances("audio-resume-advanced", title, resumed)
        require(decoded["decoded_audio_frames"] > resumed["decoded_audio_frames"]
                and abs(decoded["audio_peak_hz"] - 440) <= 10 and decoded["audio_rms"] > 0.005,
                "Missing actual decoded 440 Hz audio after resume")
        return {"evidence": {"seek_position_ms": seek["position_ms"],
                             "paused_hold_delta_ms": still["position_ms"] - paused["position_ms"],
                             "resumed_advanced_ms": decoded["position_ms"] - resumed["position_ms"],
                             "resumed_decoded_frames": decoded["decoded_audio_frames"] - resumed["decoded_audio_frames"]}}

    def video(self):
        return {"status": "not-shipped-at-pinned-commit", "reason": "ios-video-surface-absent",
                "evidence": {"source_commit": COMMIT}}

    def background(self):
        config = self.media_config("background")
        title = config["title"]
        first = self.open_media("background", config)
        pids = set(self.status()["process_ids"])
        self.move(foreground=False, pids=pids)
        away = self.native("background-entered", after=first["sample_seq"], accept=lambda s:
                           s["lifecycle"] == "background" and s["phase"] == "PLAYING" and s["source_title"] == title
                           and s["pid"] == first["pid"] and s["generation"] == first["generation"])
        advanced = self.native("background-advanced", after=away["sample_seq"], accept=lambda s:
            s["lifecycle"] == "background" and s["pid"] == away["pid"] and s["generation"] == away["generation"]
            and s["phase"] == "PLAYING" and s["source_title"] == title and s["rate"] > 0
            and s["position_ms"] >= away["position_ms"] + 2000)
        self.move(foreground=True, pids=pids)
        self.seen(**config["visible"])
        self.native("foreground-resumed", after=advanced["sample_seq"], accept=lambda s:
                    s["lifecycle"] == "foreground" and s["pid"] == first["pid"]
                    and s["source_title"] == title and s["phase"] == "PLAYING" and s["rate"] > 0
                    and s["generation"] == advanced["generation"]
                    and s["position_ms"] >= advanced["position_ms"])

    def now_playing(self):
        config = self.media_config("now_playing")
        title = config["title"]
        start = self.open_media("now-playing", config)
        metadata = self.native("native-media-session", after=start["sample_seq"], accept=lambda s:
            s.get("source_title") == title and s["pid"] == start["pid"] and s["generation"] == start["generation"]
            and s.get("session_category") == "AVAudioSessionCategoryPlayback"
            and s.get("session_active") is True and s.get("now_playing_title") == title
            and s.get("now_playing_rate", 0) > 0 and s.get("now_playing_duration_ms", 0) >= 119000
            and abs(s["position_ms"] - s["now_playing_elapsed_ms"]) < 5000)
        self.steps(config["open_os_surface"])
        self.seen(**config["os_title"])
        pause_after = time.monotonic_ns()
        self.steps(config["os_pause"])
        paused = self.native("os-command-paused", after=pause_after, accept=lambda s:
            s["phase"] == "PAUSED" and s["source_title"] == title and s["now_playing_rate"] == 0
            and s["pid"] == metadata["pid"] and s["generation"] == metadata["generation"]
            and s["remote_command_seq"] > metadata["remote_command_seq"])
        still = self.still("os-command-hold", paused, "PAUSED")
        play_after = time.monotonic_ns()
        self.steps(config["os_play"])
        resumed = self.playing("os-command-resumed", title, after=play_after, generation=paused["generation"])
        require(resumed["pid"] == paused["pid"] and resumed["remote_command_seq"] > still["remote_command_seq"],
                "No same-process OS play command observed")
        self.advances("os-command-advanced", title, resumed)
        self.steps(config["close_os_surface"])

    def interruption(self):
        config = self.media_config("interruption")
        title = config["title"]
        for may_resume in (True, False):
            name = "resume" if may_resume else "hold"
            first = self.open_media("interruption-" + name, config)
            begin_after = time.monotonic_ns()
            self.steps(config["begin_os_interruption"])
            began = self.native(f"interruption-{name}-began", after=begin_after, accept=lambda s:
                s["interruption_seq"] > first["interruption_seq"] and s["interruption"] == "began"
                and s["pid"] == first["pid"] and s["generation"] == first["generation"]
                and s["phase"] == "PAUSED" and s["source_title"] == title)
            settled = self.still(f"interruption-{name}-settled", began, "PAUSED")
            end_after = time.monotonic_ns()
            self.steps(config["end_os_interruption_resume" if may_resume else "end_os_interruption_hold"])
            ended = self.native(f"interruption-{name}-ended", after=end_after, accept=lambda s:
                s["interruption_seq"] > settled["interruption_seq"] and s["interruption"] == "ended"
                and s["pid"] == began["pid"] and s["generation"] == began["generation"]
                and s["interruption_should_resume"] is may_resume and s["source_title"] == title)
            if may_resume:
                resumed = self.playing("interruption-auto-resumed", title, after=ended["sample_seq"],
                                       generation=ended["generation"])
                require(resumed["pid"] == ended["pid"], "Process changed after interruption")
                self.advances("interruption-auto-advanced", title, resumed)
            else:
                self.still("interruption-no-auto-resume", ended, "PAUSED")

    def fixture(self, verb):
        if not self.args.origin or not os.environ.get("VEYRA_FIXTURE_TOKEN"):
            raise Blocked("Missing authenticated runner fixture origin")
        request = Request(f"{self.args.origin}/control/{verb}", method="GET" if verb == "status" else "POST",
                          headers={"Authorization": "Bearer " + os.environ["VEYRA_FIXTURE_TOKEN"]})
        with ORIGIN_CONNECTION.open(request, timeout=5) as response:
            return json.load(response)

    def outage(self):
        config = self.media_config("network")
        title, name = config["title"], config["fixture"]
        baseline = self.fixture("restore")["seq"]
        first = self.open_media("network", config)
        advancing = self.advances("network-before-drop", title, first)

        def origin_event(after, predicate):
            status = self.fixture("status")
            require(status["events"] and status["events"][0]["seq"] <= after + 1,
                    "Missing contiguous origin observation")
            return next((event for event in status["events"]
                         if event["seq"] > after and event.get("name") == name and predicate(event)), None)

        require(origin_event(baseline, lambda e: e["event"] == "request" and e["method"] == "GET"),
                "Guest playback did not fetch from the fixture origin")
        drop = self.fixture("drop")["seq"]
        try:
            # Force an unbuffered seek via the real UI. A cached-only run cannot pass this case.
            seek_after = time.monotonic_ns()
            self.steps(config["seek_unbuffered"])
            failed = self.native("network-stalled", after=seek_after, seconds=65, accept=lambda s:
                s["phase"] in ("BUFFERING", "ERROR") and s["source_title"] == title and s["rate"] == 0
                and s["pid"] == advancing["pid"])
            time.sleep(2)
            stalled = self.native("network-stalled-hold", after=time.monotonic_ns(), accept=lambda s:
                s["phase"] in ("BUFFERING", "ERROR") and s["source_title"] == title and s["rate"] == 0
                and s["pid"] == failed["pid"] and s["generation"] == failed["generation"]
                and abs(s["position_ms"] - failed["position_ms"]) <= 400)
            until(lambda: origin_event(drop, lambda e: e["method"] == "GET" and
                  (e["event"] == "refused" or e["event"] == "incomplete" and e["expected"] > e["sent"])),
                  description="a guest media request interrupted by the origin")
        finally:
            restore = self.fixture("restore")["seq"]
            restored_after = time.monotonic_ns()
        if stalled["phase"] == "ERROR":
            self.steps(config["retry"])
        recovered = self.playing("network-recovered", title, after=restored_after, seconds=65)
        require(recovered["pid"] == stalled["pid"]
                and abs(recovered["position_ms"] - config["expected_resume_ms"]) <= 6000,
                "Unexpected process or position after network recovery")
        self.advances("network-recovered-advanced", title, recovered)
        reply = until(lambda: origin_event(restore, lambda e: e["event"] == "complete"
                      and e["request_seq"] > restore and e["method"] == "GET" and e["code"] == 206
                      and e["start"] > 0 and e["sent"] == e["expected"] and e["sent"] > 0),
                      description="completed nonzero HTTP 206 after restore")
        (self.output / "network-origin-events.json").write_text(json.dumps(self.fixture("status"), indent=2) + "\n")
        return {"evidence": {"recovered_range_start": reply["start"], "recovered_range_bytes": reply["sent"]}}

    def download(self):
        config = self.media_config("download")
        title = config["title"]
        name = "offline-tone.m4a"
        self.restart()
        self.steps(config["open"])
        self.absent(**config["downloaded"])
        origin = self.fixture("restore")
        baseline = origin["seq"]
        asset = origin["assets"][name]

        def materialized():
            return self.room_read("""
                SELECT a.id FROM downloads AS d
                JOIN offline_assets AS a ON a.id = d.assetId
                JOIN materialization_receipts AS r ON r.id = a.id
                WHERE d.status = 'COMPLETE' AND d.subjectId = a.subjectId AND a.subjectId = r.subjectId
                  AND a.sizeBytes = ? AND a.sizeBytes = r.sizeBytes AND a.sha256 = ? AND a.sha256 = r.sha256
                  AND d.executionBindingId = a.executionBindingId AND a.executionBindingId = r.executionBindingId
                  AND a.ownershipGeneration = r.ownershipGeneration
                """, (asset["bytes"], asset["sha256"]))

        require(not materialized(), "Dedicated download fixture already materialized")
        self.steps(config["save"])

        def completed_transfer():
            state = self.fixture("status")
            require(not state["dropped"] and state["events"] and state["events"][0]["seq"] <= baseline + 1,
                    "Download requires a contiguous live origin observation")
            size = asset["bytes"]
            ranges = sorted(
                (event["start"], event["start"] + event["sent"])
                for event in state["events"]
                if event["event"] == "complete" and event["request_seq"] > baseline
                and event["name"] == name and event["method"] == "GET"
                and event["sent"] == event["expected"] and event["sent"] > 0
            )
            covered = 0
            for start, end in ranges:
                if start > covered:
                    break
                covered = max(covered, end)
            return covered == size

        until(completed_transfer, seconds=100, description="complete transfer of the dedicated download fixture")
        self.seen(**config["downloaded"])
        completed = until(materialized, seconds=30, description="saved bytes and Room materialization receipt")
        require(len(completed) == 1, "Expected a single matching materialization")
        self.observed.append("complete-download-and-saved-materialization")
        previous = self.stop()
        require(previous, "Download completed without a live Veyra process")
        drop = self.fixture("drop")["seq"]
        try:
            self.launch()
            self.assert_new_process(previous)
            self.steps(config["open_saved"])
            self.seen(**config["downloaded"])
            require(self.fixture("status")["dropped"], "Origin available during cold reopen")
            require(materialized() == completed, "Cold reopen changed the saved materialization")
            self.observed.append("saved-ui-in-fresh-process-with-origin-dropped")
            play_after = time.monotonic_ns()
            self.steps(config["play_saved"])
            start = self.playing("download-offline-playing", title, after=play_after)
            decoded = self.advances("download-offline-advanced", title, start)
            require(start.get("local_asset_sha256") == decoded.get("local_asset_sha256") == asset["sha256"],
                    "Native player did not open the saved fixture")
            require(decoded["decoded_audio_frames"] > start["decoded_audio_frames"]
                    and abs(decoded["audio_peak_hz"] - 440) <= 10 and decoded["audio_rms"] > 0.005,
                    "No decoded signal from the saved fixture after cold launch")
            state = self.fixture("status")
            require(state["dropped"] and state["events"] and state["events"][0]["seq"] <= drop
                    and not any(event["seq"] > drop and event["event"] == "restore" for event in state["events"]),
                    "Fixture origin was not continuously dropped during offline playback")
        finally:
            self.fixture("restore")
        return {"evidence": {"fixture_sha256": asset["sha256"], "bytes": asset["bytes"],
                             "cold_materialization_reopened": True}}

    def install_failure_evidence(self, error):
        evidence = {
            "suite_frames": [
                {"function": frame.f_code.co_name, "line": line}
                for frame, line in walk_tb(error.__traceback__)
                if frame.f_code.co_filename == __file__
            ],
        }
        try:
            state = self.status()
            if (not isinstance(state, dict)
                    or any(type(state.get(key)) is not bool for key in ("installed", "running"))):
                raise ValueError("Unexpected UITA app.status")
        except Exception as status_err:
            unavail = {"status": "unavailable", "type": type(status_err).__name__}
            if type(getattr(status_err, "status", None)) is int:
                unavail["http_status"] = status_err.status
            err_code = getattr(status_err, "code", None)
            if isinstance(err_code, str) and err_code:
                unavail["error_code"] = err_code[:64]
            payload = getattr(status_err, "payload", None)
            if isinstance(payload, dict):
                err_obj = payload.get("error") if isinstance(payload.get("error"), dict) else {}
                details = err_obj.get("details") if isinstance(err_obj.get("details"), dict) else {}
                if isinstance(details.get("operation"), str):
                    unavail["backend_operation"] = details["operation"][:48]
            evidence["app_state"] = unavail
            return evidence

        app_state = {"installed": state["installed"], "running": state["running"]}
        lifecycle = state.get("lifecycle")
        if lifecycle in ("busy", "foreground", "background", "suspended", "running", "other"):
            app_state["lifecycle"] = lifecycle
        process_count = state.get("process_count")
        if type(process_count) is int and process_count >= 0:
            app_state["process_count"] = process_count
        elif isinstance(state.get("process_ids"), list) and state["process_ids"]:
            app_state["process_count"] = len(state["process_ids"])
        exit_report = state.get("last_exit")
        if isinstance(exit_report, dict):
            how = str(exit_report.get("how", ""))
            category = str(exit_report.get("category", ""))
            allowed_cats = {
                "dyld-library-not-loaded", "dyld-symbol-not-found", "dyld",
                "translator", "abort-with-payload", "unclassified",
            }
            app_state["last_exit"] = {
                "how": how if re.fullmatch(r"SIG[A-Z0-9]+|exit\([0-9]{1,3}\)|other", how) else "other",
                "category": category if category in allowed_cats else "unclassified",
            }
        evidence["app_state"] = app_state
        probe_state = getattr(self, "_last_launch_probe", None)
        if isinstance(probe_state, dict):
            evidence["launch_probe"] = {
                "relaunches": int(probe_state.get("relaunches", 0)),
                "fg_attempts": int(probe_state.get("fg_attempts", 0)),
            }
        return evidence

    def run(self):
        journeys = (
            ("original-install-launch", self.install), ("playlist-crud-cold-restart", self.playlist),
            ("playlist-background-foreground", self.playlist_lifecycle),
            ("native-journal-lifecycle", self.journal_lifecycle),
            ("private-feed-rejection", self.private_feed_rejection), ("offline-policy-local-library", self.offline_policy),
            ("audio-seek-pause-resume", self.audio), ("video-visible-frame-progression", self.video),
            ("background-and-foreground", self.background), ("now-playing-and-remote-commands", self.now_playing),
            ("av-audio-session-interruption", self.interruption), ("network-interruption-recovery", self.outage),
            ("download-offline-cold-restart", self.download), ("room-recovery", self.recovery),
        )
        self.results = {name: {"status": "unrun"} for name, _ in journeys}
        for name, case in journeys:
            self.observed = []
            try:
                details = case() or {}
                self.results[name] = {"status": "pass", **details}
            except Exception as error:
                entry = {"status": "blocked" if isinstance(error, Blocked) else "fail",
                         "type": type(error).__name__, "detail": str(error)}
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
                    for k in ("operation", "stage", "backend_reason"):
                        if details.get(k):
                            key = k if k.startswith("backend_") else f"backend_{k}"
                            entry[key] = str(details[k])[:64]
                suite_frames = [
                    f"{frame.f_code.co_name}:{lineno}"
                    for frame, lineno in walk_tb(error.__traceback__)
                    if Path(frame.f_code.co_filename).name == Path(__file__).name
                ]
                if suite_frames:
                    entry["suite_frames"] = suite_frames[-6:]
                self.results[name] = entry
                if isinstance(error, (MissingMediaRoute, MissingPlaybackTelemetry)):
                    self.results[name]["reason"] = str(error)
                    continue
                self.results[name]["evidence"] = self.install_failure_evidence(error)
                try:
                    self.screen(name + "-failure")
                except Exception:
                    pass
                try:
                    tree = self.tree()
                    visible = [node for node in tree["nodes"]
                               if node.get("owner_app") == APP and node.get("visible", True)]
                    perf = tree.get("performance") if isinstance(tree.get("performance"), dict) else {}
                    fg_incomplete = (
                        perf.get("x86sim_foreground_incomplete")
                        if "x86sim_foreground_incomplete" in perf
                        else tree.get("x86sim_foreground_incomplete")
                    )
                    busy_raw = (
                        perf.get("x86sim_busy_count")
                        if "x86sim_busy_count" in perf
                        else tree.get("x86sim_busy_count")
                    )
                    ax_summary = {
                        "veyra_is_foreground": tree.get("foreground_app") == APP,
                        "truncated": tree.get("truncated") is True,
                        "x86sim_foreground_incomplete": fg_incomplete is True,
                        "x86sim_busy_count": int(busy_raw) if isinstance(busy_raw, int) else 0,
                        "visible_veyra_nodes": len(visible),
                        "home_button": any(node.get("label") == "Home" and node.get("role") == "button"
                                           for node in visible),
                        "home_search": any(node.get("accessibility_id") == "home-search" for node in visible),
                        "recovery_button": any(node.get("label") == "Restore last valid backup"
                                               and node.get("role") == "button" for node in visible),
                    }
                    incomplete_reason = (
                        perf.get("x86sim_incomplete_reason")
                        if "x86sim_incomplete_reason" in perf
                        else tree.get("x86sim_incomplete_reason")
                    )
                    if isinstance(incomplete_reason, str) and incomplete_reason:
                        ax_summary["x86sim_incomplete_reason"] = incomplete_reason[:48]
                    offline_nodes = [node for node in visible
                                     if node.get("accessibility_id") == "settings-offline"]
                    if len(offline_nodes) == 1:
                        onode = offline_nodes[0]
                        if isinstance(onode.get("bounds"), dict):
                            ob = onode["bounds"]
                            ax_summary["settings_offline_y"] = round(float(ob.get("y", 0.0)), 1)
                            ax_summary["settings_offline_h"] = round(float(ob.get("height", 0.0)), 1)
                        role = onode.get("role")
                        if isinstance(role, str) and role:
                            ax_summary["settings_offline_role"] = role[:32]
                        props = onode.get("properties") if isinstance(onode.get("properties"), dict) else {}
                        checked = props.get("checked")
                        if isinstance(checked, bool):
                            ax_summary["settings_offline_checked"] = checked
                        elif onode.get("value") in ("1", "On", "0", "Off"):
                            ax_summary["settings_offline_checked"] = onode.get("value") in ("1", "On")
                    self.results[name]["evidence"]["ax"] = ax_summary
                    (self.output / (name + "-AX.json")).write_text(json.dumps(tree, indent=2) + "\n")
                except Exception:
                    pass
            finally:
                if self.observed:
                    self.results[name]["observed"] = self.observed
                summary = gate_summary(self.results, strict_all_gates=self.args.strict_all_gates,
                                       source_exclusions=SOURCE_EXCLUSIONS)
                dump(self.output / "results.json",
                     {"status": summary["status"], "cases": self.results, "summary": summary})
        return int(summary["status"] == "failed")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for flag in ("connection", "token-file", "app", "receipt", "output"):
        parser.add_argument("--" + flag, type=Path, required=True)
    parser.add_argument("--media-recipe", type=Path)
    parser.add_argument("--native-state", type=Path)
    parser.add_argument("--device", required=True)
    parser.add_argument("--strict-all-gates", action="store_true")
    parser.add_argument("--origin")
    parser.add_argument("--build-source", choices=("ubuntu-option-a", "macos-reference"),
                        default="ubuntu-option-a")
    args = parser.parse_args()
    if os.environ.get("GITHUB_ACTIONS") != "true" or os.environ.get("RUNNER_OS") != "Linux":
        parser.error("run this acceptance suite only on the Ubuntu GitHub Actions runner")
    with LiveUI.open(args.connection, args.token_file, timeout=80, retries=0) as ui:
        raise SystemExit(Journey(args, ui).run())


if __name__ == "__main__":
    main()
