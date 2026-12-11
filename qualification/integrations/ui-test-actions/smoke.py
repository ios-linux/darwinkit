"""Check native iOS observations and interaction through the ui-test-actions client."""

import json
import os
from pathlib import Path
import subprocess
import sys
import time
from urllib.error import HTTPError
from urllib.parse import urlsplit
from urllib.request import urlopen

from agent import ClientError
from ui_sdk import LiveUI

from observation_benchmark import (benchmark_idle_state, benchmark_loaded_label, benchmark_observations,
                                   benchmark_screenshots, benchmark_taps, benchmark_warm_launches, label_present,
                                   require_app_owned_label, verify_compose_counter, wait_for_concurrent_session,
                                   wait_for_stable_native_state)
from share_sheet_ocr import read_share_sheet_text

control, evidence = map(Path, sys.argv[1:])
connection = control / "connection.json"
metadata = json.loads(connection.read_text())
address = urlsplit(metadata["url"])
if metadata["transport"] != "local" or address.hostname != "127.0.0.1":
    raise RuntimeError("The session must use runner-local loopback")

try:
    with urlopen(metadata["url"] + "/v1/session", timeout=10):
        raise RuntimeError("The session accepted an unauthenticated request")
except HTTPError as error:
    unauthenticated_status = error.code
    if unauthenticated_status not in (401, 403):
        raise

def wait_for_label(ui, expected, *, present=True, timeout_seconds=35):
    deadline = time.monotonic() + timeout_seconds
    while time.monotonic() < deadline:
        try:
            observation = ui.inspect(force_refresh=True)
        except ClientError as error:
            if error.status != 504 or error.code != "driver_timeout":
                raise
            time.sleep(0.5)
            continue
        if observation.get("result") and label_present(observation["result"], expected) == present:
            return observation
        time.sleep(0.25)
    state = "absent" if present else "still visible"
    raise RuntimeError(f"The native label {expected!r} was {state}")


def seed_compose_pasteboard(ui, sample):
    ui.action("clipboard.set", {"text": sample})
    if ui.action("clipboard.get", {}).get("result", {}).get("text") != sample:
        raise RuntimeError("The simulator pasteboard did not return the original UTF-8 text")
    (evidence / "keyboard-pasteboard.txt").write_text(sample + "\n")


def press_paste_shortcut(ui, sample):
    seed_compose_pasteboard(ui, sample)
    response = ui.action("keyboard.press", {"keys": ["cmd", "v"], "settle": "off"})
    (evidence / "keyboard-paste-shortcut.json").write_text(json.dumps(response, indent=2) + "\n")


def choose_paste_item(ui):
    screenshot = evidence / "keyboard-paste-menu.png"
    viewport = ui.device_info()["result"]["viewport"]
    deadline = time.monotonic() + 25
    while time.monotonic() < deadline:
        try:
            tree = ui.inspect(force_refresh=True).get("result", {})
        except ClientError as error:
            if error.status != 504 or error.code != "driver_timeout":
                raise
            tree = {}
        buttons = [node for node in tree.get("nodes", []) if node.get("role") == "button" and
                   node.get("label") == "Paste" and node.get("visible")]
        if len(buttons) == 1:
            (evidence / "keyboard-paste-menu.json").write_text(json.dumps(tree, indent=2) + "\n")
            ui.click(selector={"label": "Paste", "role": "button"}, settle="off")
            return

        screenshot.write_bytes(ui.screenshot())
        labels = read_share_sheet_text(screenshot, scale=3)
        (evidence / "keyboard-paste-menu-ocr.json").write_text(json.dumps(labels, indent=2) + "\n")
        options = [label for label in labels if label["text"] == "Paste" and label["y"] < 0.4]
        if len(options) == 1 and any(label["text"] == "Compose keyboard probe" for label in labels):
            item = options[0]
            point = {"x": round(item["x"] * viewport["width"]), "y": round(item["y"] * viewport["height"])}
            (evidence / "keyboard-paste-menu-target.json").write_text(json.dumps(point, indent=2) + "\n")
            ui.action("pointer.click", {**point, "settle": "off"})
            return
        time.sleep(0.25)
    raise RuntimeError("The simulator paste confirmation did not expose a selectable Paste item")


def exercise_compose_keyboard(ui):
    sample = "Café Ω 中文" if os.environ.get("UI_TEST_KEYBOARD_UNICODE") == "true" else "Synthetic sample"
    method = os.environ.get("UI_TEST_KEYBOARD_METHOD", "native")
    wait_for_label(ui, "Compose keyboard probe")
    try:
        ui.click(selector={"label": "Compose input"}, settle="off")
        focused = wait_for_label(ui, "Compose input")["result"]
        keyboard_hint = "Speed up your typing by sliding your finger across the letters to compose a word."
        if label_present(focused, keyboard_hint):
            (evidence / "keyboard-onboarding-tree.json").write_text(json.dumps(focused, indent=2) + "\n")
            (evidence / "keyboard-onboarding.png").write_bytes(ui.screenshot())
            ui.click(selector={"label": "Continue", "role": "button"}, settle="off")
            wait_for_label(ui, keyboard_hint, present=False)
            ui.click(selector={"label": "Compose input"}, settle="off")
            focused = wait_for_label(ui, "Compose input")["result"]
            if label_present(focused, keyboard_hint):
                raise RuntimeError("The simulator keyboard onboarding still overlays the Compose fixture")
        (evidence / "keyboard-focus-tree.json").write_text(json.dumps(focused, indent=2) + "\n")
        (evidence / "keyboard-focus.png").write_bytes(ui.screenshot())
        try:
            if method in ("paste-menu", "paste-shortcut"):
                press_paste_shortcut(ui, sample)
                if method == "paste-menu":
                    choose_paste_item(ui)
                actual_method = method
            else:
                actual_method = ui.action("text.insert", {"text": sample, "method": method, "settle": "off"},
                                          timeout=45)["result"]["method"]
        except ClientError as error:
            (evidence / "keyboard-input-error.json").write_text(
                json.dumps({"method": method, "status": error.status, "code": error.code}) + "\n")
            raise
        if actual_method != method:
            raise RuntimeError(f"The requested {method!r} input method did not run")
        (evidence / "keyboard-input-method.json").write_text(json.dumps({"method": method}) + "\n")
        wait_for_label(ui, f"Typed: {sample}")
        (evidence / "keyboard-typed.txt").write_text(sample + "\n")
        ui.click(selector={"label": "Compose input"}, settle="off")
        ui.action("keyboard.press", {"keys": ["return"], "settle": "off"})
        wait_for_label(ui, f"Submitted: {sample}")
    except Exception:
        try:
            (evidence / "keyboard-final.png").write_bytes(ui.screenshot())
        except ClientError as error:
            (evidence / "keyboard-screenshot-error.json").write_text(
                json.dumps({"status": error.status, "code": error.code}) + "\n")
        raise
    (evidence / "keyboard-final.png").write_bytes(ui.screenshot())
    (evidence / "keyboard-results.json").write_text(json.dumps({
        "driver": "ios_axe",
        "method": method,
        "typed": f"Typed: {sample}",
        "submitted": f"Submitted: {sample}",
    }, indent=2) + "\n")


def exercise_share_extension(ui):
    wait_for_label(ui, "Share fixture ready")

    def observe_label(label, filename, anchor=None):
        screenshot = evidence / f"{filename}.png"
        ocr = evidence / f"{filename}-ocr.json"
        deadline = time.monotonic() + 60
        while time.monotonic() < deadline:
            screenshot.write_bytes(ui.screenshot())
            labels = read_share_sheet_text(screenshot, scale=3)
            ocr.write_text(json.dumps(labels, indent=2) + "\n")
            matches = [item for item in labels if item["text"] == label]
            anchored = anchor is None or any(item["text"] == anchor for item in labels)
            if len(matches) == 1 and anchored:
                return {**matches[0], "source": "tesseract_ocr"}
            if anchored and label == "Qualification":
                left = [item for item in labels if item["text"] == "Reminders"]
                right = [item for item in labels if item["text"] == "More"]
                if len(left) == len(right) == 1:
                    first, last = left[0], right[0]
                    if (0.30 < last["x"] - first["x"] < 0.60
                            and abs(last["y"] - first["y"]) < 0.02):
                        return {"x": (first["x"] + last["x"]) / 2,
                                "y": (first["y"] + last["y"]) / 2,
                                "source": "tesseract_ocr_neighboring_labels"}
            time.sleep(0.5)
        raise RuntimeError(f"The system sheet screenshot did not show {label!r}")

    try:
        ui.click(selector={"label": "Share synthetic sample"}, settle="off")
        # AXe's app tree omits the remote sheet. Select the containing app by its rendered name.
        target = observe_label("Qualification", "share-sheet", anchor="Qualification share sample")
        viewport = ui.device_info()["result"]["viewport"]
        point = {"x": round(target["x"] * viewport["width"]),
                 "y": round((target["y"] - 0.05) * viewport["height"])}
        (evidence / "share-target.json").write_text(json.dumps({"source": target["source"], **point}) + "\n")
        ui.action("pointer.click", {**point, "settle": "off"})
        observe_label("Extension received synthetic text", "share-extension")
    finally:
        try:
            (evidence / "share-final-tree.json").write_text(
                json.dumps(ui.inspect(force_refresh=True), indent=2) + "\n")
        except ClientError as error:
            (evidence / "share-final-tree-error.json").write_text(
                json.dumps({"status": error.status, "code": error.code}) + "\n")


with LiveUI.open(connection, control / "token", timeout=25, retries=0) as ui:
    driver = ui.device_info()["result"]["driver"]["name"]
    if driver != "ios_axe":
        raise RuntimeError("The device did not report the configured native AXe backend")
    if os.environ.get("UI_TEST_FIXTURE") == "background":
        observed = wait_for_label(ui, "Background work resumed")
        (evidence / "background" / "foreground-tree.json").write_text(json.dumps(observed, indent=2) + "\n")
        if not any(node.get("owner_app") == "org.ioslinuxqualification.reference" and node.get("visible")
                   and node.get("label") == "Background work resumed" for node in observed["result"]["nodes"]):
            raise RuntimeError("The native resumed label was not owned by the UIKit fixture")
        ui.close_session()
        sys.exit(0)
    if os.environ.get("UI_TEST_FIXTURE") == "compose-counter":
        verify_compose_counter(ui, "org.ioslinuxqualification.compose", evidence)
        ui.close_session()
        sys.exit(0)
    if os.environ.get("UI_TEST_FIXTURE") == "compose-uikit-interop":
        from compose_uikit_interop import verify_uikit_interop

        verify_uikit_interop(ui, evidence, touch_command="pointer.click")
        ui.close_session()
        sys.exit(0)
    if os.environ.get("UI_TEST_FIXTURE") == "compose-sheet":
        from compose_sheet import verify_compose_sheet

        verify_compose_sheet(ui, evidence)
        ui.close_session()
        sys.exit(0)
    if os.environ.get("UI_TEST_FIXTURE") == "compose-keyboard":
        exercise_compose_keyboard(ui)
        ui.close_session()
        sys.exit(0)
    if os.environ.get("UI_TEST_FIXTURE") == "share-extension":
        exercise_share_extension(ui)
        ui.close_session()
        sys.exit(0)
    if os.environ.get("UI_TEST_FIXTURE") == "interface-builder":
        wait_for_label(ui, "Storyboard decoded")
        observed = wait_for_label(ui, "XIB decoded")
        if not label_present(observed, "Storyboard decoded"):
            raise RuntimeError("The two decoded resources were not visible together")
        (evidence / "interface-builder-tree.json").write_text(json.dumps(observed, indent=2) + "\n")
        (evidence / "interface-builder.png").write_bytes(ui.screenshot())
        ui.close_session()
        sys.exit(0)
    uikit = os.environ.get("UI_TEST_FIXTURE") == "uikit"
    initial, changed = ("Qualification count: 0", "Qualification count: 1") if uikit else ("Count: 0", "Count: 1")
    reference = "Increment" if uikit else "SwiftUI reference"
    concurrent_root = os.environ.get("UI_TEST_CONCURRENT_DIR")
    concurrency = {}
    if concurrent_root:
        if not uikit:
            raise RuntimeError("The concurrent trial requires the UIKit counter fixture")
        shared = Path(concurrent_root)
        index = int(os.environ["UI_TEST_CONCURRENT_INDEX"])
        if index not in (1, 2):
            raise RuntimeError("Expected one of the two native session indices")
        bundle = "org.ioslinuxqualification.reference"
        before = wait_for_label(ui, initial, timeout_seconds=120)
        require_app_owned_label(before, bundle, initial)
        (evidence / "concurrent-before.json").write_text(json.dumps(before, indent=2) + "\n")
        (shared / f"ready-{index}").touch()
        wait_for_concurrent_session(shared, f"ready-{3 - index}")
        if index == 2:
            wait_for_concurrent_session(shared, "first-tap-finished")
            peer_state = ui.inspect(force_refresh=True)
            require_app_owned_label(peer_state, bundle, initial)
            (evidence / "concurrent-isolated-counter.json").write_text(json.dumps(peer_state, indent=2) + "\n")
    else:
        before = ui.inspect(force_refresh=True)
    if not label_present(before, reference) or not label_present(before, initial):
        raise RuntimeError("The expected native labels were absent before interaction")
    start = time.monotonic()
    click_options = {"settle": "off"} if uikit else {}
    ui.click(selector={"label": "Increment"}, **click_options)
    tap_response_seconds = round(time.monotonic() - start, 4)
    after_tap = wait_for_label(ui, changed)
    transition_seconds = round(time.monotonic() - start, 3)
    if concurrent_root:
        require_app_owned_label(after_tap, bundle, changed)
        (evidence / "concurrent-after.json").write_text(json.dumps(after_tap, indent=2) + "\n")
        if index == 1:
            (shared / "first-tap-finished").touch()
        (shared / f"observe-{index}").touch()
        wait_for_concurrent_session(shared, f"observe-{3 - index}")
        concurrency["concurrent_batch_started_monotonic_ns"] = time.monotonic_ns()
    observations = benchmark_observations(ui, changed)
    if concurrent_root:
        concurrency["concurrent_batch_finished_monotonic_ns"] = time.monotonic_ns()
    start = time.monotonic()
    screenshot = ui.screenshot()
    screenshot_seconds = round(time.monotonic() - start, 4)
    (evidence / "ui-test-actions.png").write_bytes(screenshot)
    if uikit and os.environ.get("UI_TEST_MEASURE_SCREENSHOTS") == "true":
        benchmark_screenshots(ui, evidence)
        wait_for_label(ui, changed)
    if uikit and os.environ.get("UI_TEST_VERIFY_SOAK") == "true":
        bundle = "org.ioslinuxqualification.reference"
        def observe_soak_state():
            return ui.inspect(force_refresh=True)
        if os.environ.get("UI_TEST_SOAK_STABILIZE") == "true":
            wait_for_stable_native_state(bundle, evidence, observe_soak_state)
        benchmark_idle_state(ui, bundle, 1800, evidence, observe_soak_state, complete_series=True)
    if uikit and os.environ.get("UI_TEST_MEASURE_TAPS") == "true":
        (evidence / "ui-test-actions-tap-targets.json").write_text(json.dumps(before, indent=2) + "\n")
        benchmark_taps(ui, before, lambda client, count: wait_for_label(client, f"Qualification count: {count}"),
                       evidence / "ui-test-actions-repeated-taps.json")
    if uikit and os.environ.get("UI_TEST_MEASURE_LAUNCHES") == "true":
        benchmark_warm_launches(ui, {"id": "org.ioslinuxqualification.reference"},
                                lambda client, count: wait_for_label(client, f"Qualification count: {count}"),
                                evidence / "ui-test-actions-warm-launches.json")

report = {
    "transport": "local",
    "unauthenticated_status": unauthenticated_status,
    "native_ax_backend": driver,
    "before": initial,
    "after": changed,
    "tap_response_seconds": tap_response_seconds,
    "tap_settle_disabled": uikit,
    "action_to_observation_seconds": transition_seconds,
    "screenshot_seconds": screenshot_seconds,
    **benchmark_loaded_label(before, "Increment"),
    **observations,
    **concurrency,
}
(evidence / "ui-test-actions.json").write_text(json.dumps(report, indent=2) + "\n")
