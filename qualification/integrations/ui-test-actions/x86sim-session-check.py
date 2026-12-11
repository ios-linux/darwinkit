"""Exercise the patched session over its authenticated client API."""

from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from io import BytesIO
import json
import os
from datetime import datetime, timezone
from pathlib import Path
import socketserver
import sys
import time
from urllib.error import HTTPError
from urllib.parse import urlsplit
from urllib.request import urlopen

from agent import ClientError
from ui_sdk import LiveUI

from observation_benchmark import (benchmark_idle_state, benchmark_loaded_label, benchmark_observations,
                                   benchmark_screenshots, benchmark_taps, benchmark_warm_launches, label_present,
                                   require_app_owned_label, verify_compose_counter, wait_for_concurrent_session)

control, evidence = map(Path, sys.argv[1:3])
mode = sys.argv[3]
expected_engine = "x86sim_ax_inspect" if os.environ.get("UI_TEST_IOS_X86SIM_NATIVE_DETAILS") == "1" else "x86sim_ax"
connection = control / "connection.json"
metadata = json.loads(connection.read_text())
assert metadata["transport"] == "local" and urlsplit(metadata["url"]).hostname == "127.0.0.1"

try:
    with urlopen(metadata["url"] + "/v1/session", timeout=10):
        raise AssertionError("Unauthenticated request was accepted")
except HTTPError as error:
    assert error.code == 401

def wait_for_count(ui, count):
    deadline = time.monotonic() + 35
    observation = None
    while time.monotonic() < deadline:
        observation = ui.inspect(force_refresh=True)
        text = json.dumps(observation)
        if label_present(observation, f"Qualification count: {count}"):
            assert "fixture-secret-value" not in text
            return observation
        time.sleep(0.25)
    prefix = "uita-fanout" if os.environ.get("UI_TEST_FOREGROUND_READY") == "true" else "uita"
    (evidence / f"{prefix}-missing-count-{count}.json").write_text(json.dumps(observation, indent=2) + "\n")
    raise AssertionError(f"The native tree never reported count {count}")

def wait_for_fixture_node(ui, bundle, identifier, label=None, *, focused=False):
    deadline = time.monotonic() + 35
    while time.monotonic() < deadline:
        tree = ui.action("tree.snapshot", {"scope": "active"})["result"]
        for node in tree["nodes"]:
            if (node["owner_app"] == bundle and node["accessibility_id"] == identifier
                    and (label is None or node["label"] == label) and node["visible"]
                    and (not focused or node.get("focused"))):
                return node
        time.sleep(0.25)
    raise AssertionError(f"The native node {identifier!r} never reached the requested state {label!r}")


def checked_action(ui, command, params, timeout_seconds, diagnostics):
    started = time.monotonic()
    try:
        return ui.action(command, params, timeout=timeout_seconds)
    except ClientError as error:
        details = error.details if isinstance(error.details, dict) else {}
        diagnostics.write_text(json.dumps({
            "command": command, "status": error.status, "code": error.code,
            "failure": details.get("failure"),
            "backend_reason": details.get("backend_reason"),
            "elapsed_seconds": round(time.monotonic() - started, 3),
        }, indent=2) + "\n")
        raise


def recover_foreground_before_start(ui, app, start_unix, diagnostics, max_attempts):
    recovery_path = evidence / "uita-fanout-recovery.json"
    attempts = []
    current_attempt = None
    next_retry = 0
    check_until = start_unix - 6
    while True:
        try:
            observed = ui.action("tree.snapshot", {"scope": "active"}, timeout=15)["result"]
            assert observed["performance"]["engine"] == expected_engine
        except ClientError as error:
            if (error.status, error.code) not in {(503, "backend_failed"), (504, "driver_timeout")}:
                raise
            reason = f"native_snapshot_http_{error.status}"
        else:
            if any(node["owner_app"] == app["id"] and node["visible"] and node["label"] == "Qualification count: 0"
                   for node in observed["nodes"]):
                if current_attempt:
                    current_attempt.update(ready_utc=datetime.now(timezone.utc).isoformat(), recovered_count=0)
                    recovery_path.write_text(json.dumps(attempts, indent=2) + "\n")
                    current_attempt = None
                if time.time() >= check_until:
                    return observed
                time.sleep(2)
                continue
            reason = "fixture_absent_from_native_snapshot"
            (evidence / "uita-fanout-before-recovery.json").write_text(json.dumps(observed, indent=2) + "\n")

        if time.time() >= check_until:
            raise AssertionError(f"The original native counter was unavailable before release ({reason})")
        remaining = check_until - time.time()
        if len(attempts) < max_attempts and time.monotonic() >= next_retry and remaining >= 25:
            launch_timeout = min(35 if max_attempts > 1 else 20, int(remaining) - 5)
            current_attempt = {"start_utc": datetime.now(timezone.utc).isoformat(), "reason": reason}
            attempts.append(current_attempt)
            recovery_path.write_text(json.dumps(attempts, indent=2) + "\n")
            try:
                checked_action(ui, "app.launch", {**app, "timeout_ms": launch_timeout * 1000}, launch_timeout + 3,
                               diagnostics)
            except ClientError as error:
                if (error.status, error.code) not in {(503, "backend_failed"), (504, "driver_timeout")}:
                    raise
                current_attempt["launch_status"] = error.status
                recovery_path.write_text(json.dumps(attempts, indent=2) + "\n")
            # A timed-out launcher can leave a live process. Check its native state before issuing another launch.
            next_retry = time.monotonic() + 20
        time.sleep(2)


def focus_keyboard_field(ui, bundle, evidence_file):
    bounds = wait_for_fixture_node(ui, bundle, "keyboard-input")["bounds"]
    ui.action("pointer.click", {"x": bounds["x"] + bounds["width"] // 2,
                                "y": bounds["y"] + bounds["height"] // 2, "settle": "off"})
    try:
        focused = wait_for_fixture_node(ui, bundle, "keyboard-input", focused=True)
    except AssertionError:
        tree = ui.action("tree.snapshot", {"scope": "active"})["result"]
        evidence_file.with_name(evidence_file.stem + "-missing-tree.json").write_text(
            json.dumps(tree, indent=2) + "\n")
        raise
    evidence_file.write_text(json.dumps({
        name: focused[name] for name in ("accessibility_id", "owner_app", "role", "focused")
    }, indent=2) + "\n")


def exercise_keyboard(ui, bundle):
    sample = "Café Ω 中文" if os.environ.get("UI_TEST_KEYBOARD_UNICODE") == "true" else "Synthetic sample"
    entry = {"text": sample, "method": "native", "settle": "off"}
    try:
        ui.action("text.insert", entry)
    except ClientError as error:
        assert str(error) == "HTTP 422 (element_not_actionable)"
    else:
        raise AssertionError("The x86Sim driver accepted text without text-field focus")
    focus_keyboard_field(ui, bundle, evidence / "keyboard-focus.json")
    checked_action(ui, "text.insert", entry, 40, evidence / "keyboard-error.json")
    typed = wait_for_fixture_node(ui, bundle, "keyboard-status", f"Typed: {sample}")
    (evidence / "keyboard-typed.json").write_text(json.dumps({"label": typed["label"]}) + "\n")
    (evidence / "keyboard-typed.png").write_bytes(ui.screenshot())
    focus_keyboard_field(ui, bundle, evidence / "keyboard-refocus.json")
    checked_action(ui, "keyboard.press", {"keys": ["return"], "settle": "off"},
                   40, evidence / "keyboard-error.json")
    submitted = wait_for_fixture_node(ui, bundle, "keyboard-status", f"Submitted: {sample}")
    (evidence / "keyboard-results.json").write_text(json.dumps({
        "typed": typed["label"], "return_pressed": submitted["label"], "no_focus_rejected": True,
    }, indent=2) + "\n")
    (evidence / "keyboard-final.png").write_bytes(ui.screenshot())


@contextmanager
def fixture_native_focus(bundle, pid):
    endpoint = Path(os.environ["XDG_RUNTIME_DIR"]) / f"x86sim-ax-00000000-0000-0000-0000-000000000001-{pid}.sock"

    class FocusHandler(socketserver.StreamRequestHandler):
        def handle(self):
            identity = json.loads(self.rfile.readline())
            assert identity == {"op": "info"}
            self.wfile.write(json.dumps({"pid": pid, "bundle": bundle}).encode() + b"\n")
            focus_request = json.loads(self.rfile.readline())
            assert focus_request.get("op") == "focus" and isinstance(focus_request.get("expected_oid"), str) and focus_request["expected_oid"]
            selected = (control / "fake-keyboard-focus").read_text()
            secure = selected == "e10"
            assert secure or selected == "e7"
            result = {"focused": True, "text_input": True, "kind": "securefield" if secure else "textfield",
                      "oid": "aa" if secure else "77"}
            text = control / "fake-text-value"
            if not secure and text.exists() and text.stat().st_size:
                result["value"] = text.read_text()
            self.wfile.write(json.dumps(result).encode() + b"\n")

    with socketserver.UnixStreamServer(str(endpoint), FocusHandler) as server, ThreadPoolExecutor(1) as pool:
        worker = pool.submit(server.serve_forever, poll_interval=0.05)
        try:
            yield
        finally:
            server.shutdown()
            worker.result()


def exercise_x86sim_upgrade(ui, app):
    canaries = ("fixture-secret-value", "fixture-replacement-canary")

    def no_canaries(value):
        rendered = json.dumps(value)
        assert all(canary not in rendered for canary in canaries), "Secure canary appeared in an API artifact."

    def denied(command, params, status, code, *, request_id=None):
        try:
            ui.action(command, params, request_id=request_id)
        except ClientError as error:
            no_canaries(error.payload)
            assert (error.status, error.code) == (status, code), (error.status, error.code)
        else:
            raise AssertionError(f"{command} unexpectedly succeeded")

    capabilities = {"app.install", "app.background", "app.foreground", "text.replace"}
    assert capabilities <= set(ui.capabilities()["commands"])
    assert capabilities <= set(ui.device_info()["result"]["capabilities"])
    denied("app.install", {"id": "org.example.outside"}, 403, "app_not_allowed")
    denied("app.install", {"id": "org.example.unconfigured"}, 403, "app_not_allowed")
    denied("app.install", {"id": "org.example.mismatch"}, 422, "invalid_install_artifact")
    denied("app.install", {**app, "path": "/tmp/unconfigured.app"}, 400, "invalid_arguments")
    assert not (control / "fake-installed").exists()

    before = ui.action("app.status", app)["result"]
    sent_home = ui.action("app.background", app)["result"]
    assert sent_home["backgrounded"] and sent_home["process_ids"] == before["process_ids"]
    home = ui.inspect(scope="active", force_refresh=True)["result"]
    assert home["foreground_app"] == "com.apple.springboard"
    assert all(node.get("owner_app") != app["id"] for node in home["nodes"])
    assert ui.action("app.background", app)["result"]["verified"]
    foreground = ui.action("app.foreground", {**app, "wait_ready": True})["result"]
    assert foreground["foreground"] and foreground["ready"] and foreground["process_ids"] == before["process_ids"]
    assert ui.action("app.foreground", app)["result"]["verified"]
    wait_for_fixture_node(ui, app["id"], "gesture-surface", "Gesture long pressed")

    # Exercise a targeted replacement from no focus with seeded text, then clear it.
    (control / "fake-text-value").write_text("previous value")
    params = {"selector": {"accessibility_id": "keyboard-input"}, "verify_focus": True,
              "verify_text": True, "method": "native", "settle": "off"}
    entry = "Café Ω 中文"
    result = ui.action("text.replace", {**params, "text": entry})["result"]
    assert result == {"ok": True, "verified": True, "method": "native"}
    assert wait_for_fixture_node(ui, app["id"], "keyboard-input", focused=True)["value"] == entry
    assert ui.action("text.replace", {"text": "", "settle": "off"})["result"]["verified"]
    assert wait_for_fixture_node(ui, app["id"], "keyboard-input", focused=True)["value"] == ""

    denied("text.replace", {**params, "text": "Force mismatch"}, 422, "text_mismatch")
    denied("text.replace", {**params, "text": "Force backend failure"}, 503, "backend_failed")
    denied("text.replace", {**params, "text": "Force focus change"}, 422, "element_not_actionable")

    assert ui.action("trace.start", {"capture_text": True})["result"]["recording"]
    watched = control / "fake-type-calls"
    calls_before = watched.read_text().count("\n")
    for index, ref, x, y in ((1, "e3", 100, 118), (2, "e4", 100, 158), (3, "e10", 100, 482)):
        ui.action("pointer.click", {"x": x, "y": y, "settle": "off"})
        tree = ui.inspect(scope="active", force_refresh=True)["result"]
        no_canaries(tree)
        node = next(node for node in tree["nodes"] if node["id"] == ref)
        assert node["password"] and node["value"] == "" and node["accessibility_id"] == ""
        for scope in ({"id": ref, "snapshot_id": tree["snapshot_id"]}, {}):
            rid = f"replacement-secure-{index}-{'scoped' if scope else 'focused'}"
            denied("text.replace", {**scope, "text": canaries[1]}, 422, "element_not_actionable", request_id=rid)
            no_canaries(ui.action_status(rid))
    assert watched.read_text().count("\n") == calls_before
    no_canaries(ui.action("trace.stop")["result"])
    no_canaries((control / "server.log").read_text())

    ui.action("app.background", app)
    (control / "fake-change-pid").touch()
    denied("app.foreground", app, 409, "app_process_changed")
    (control / "fake-change-pid").unlink()

    ui.action("app.terminate", app)
    denied("app.foreground", app, 409, "app_not_running")
    (control / "fake-missing-install").touch()
    assert ui.action("app.status", app)["result"]["installed"] is False
    installed = ui.action("app.install", app)["result"]
    assert installed["installed"] and (control / "fake-installed").exists()
    assert ui.action("app.status", app)["result"]["installed"] is True
    ui.action("app.launch", app)

    (evidence / "x86sim-adapter-upgrade.json").write_text(json.dumps({
        "install_allowlist": "verified", "pid_preserving_round_trip": "verified",
        "verified_replace_and_clear": True, "secure_canary_checks": "passed",
    }, indent=2) + "\n")


def start_recording(ui, bundle):
    tree = ui.action("tree.snapshot", {"scope": "active"})["result"]
    bounds = next(node["bounds"] for node in tree["nodes"]
                  if node["owner_app"] == bundle and node["label"] == "Qualification count: 0")
    still = ui.screenshot()
    ui.action("recording.start", {"duration_seconds": 26})
    time.sleep(4)
    return bounds, still


def verify_recording(ui, bounds, before_png, after_png):
    from PIL import Image, ImageChops, ImageStat

    time.sleep(4)
    info = ui.action("recording.stop", {})["result"]
    path = info["download"]
    assert path == "/v2/recording" and info["frames"] >= 3 and not info["partial"]
    try:
        with urlopen(metadata["url"] + path, timeout=10):
            raise AssertionError("Unauthenticated recording download was accepted")
    except HTTPError as error:
        assert error.code == 401

    gif = ui.client.fetch(path, retries=0)
    assert len(gif) == info["bytes"]
    (evidence / "uita-ios-interaction.gif").write_bytes(gif)
    with Image.open(BytesIO(gif)) as video, Image.open(BytesIO(before_png)) as before, Image.open(BytesIO(after_png)) as after:
        assert video.format == "GIF" and video.n_frames >= 2
        sx, sy = video.width / before.width, video.height / before.height
        bounds_box = tuple(round(value * scale) for value, scale in (
            (bounds["x"], sx), (bounds["y"], sy),
            (bounds["x"] + bounds["width"], sx), (bounds["y"] + bounds["height"], sy),
        ))
        reference_before = before.convert("RGB").resize(video.size).crop(bounds_box)
        reference_after = after.convert("RGB").resize(video.size).crop(bounds_box)
        first = video.convert("RGB").crop(bounds_box)
        video.seek(video.n_frames - 1)
        last = video.convert("RGB").crop(bounds_box)

        def distance(a, b):
            return sum(ImageStat.Stat(ImageChops.difference(a, b)).sum)

        assert distance(first, reference_before) < distance(first, reference_after)
        assert distance(last, reference_after) < distance(last, reference_before)
        info["encoded_distinct_frames"] = video.n_frames
    info["unauthenticated_download_denied"] = True
    info["before_and_after_counter_frames_verified"] = True
    (evidence / "uita-ios-recording.json").write_text(json.dumps(info, indent=2) + "\n")



def verify_idle_state(ui, bundle):
    def observe():
        return checked_action(ui, "tree.snapshot", {"scope": "active"}, 40,
                              evidence / "uita-idle-diagnostics.json")

    start = os.environ.get("UI_TEST_SOAK_START_UNIX")
    cgroup = os.environ.get("UI_TEST_SOAK_SLICE")
    benchmark_idle_state(ui, bundle, int(os.environ["UI_TEST_SOAK_SECONDS"]), evidence, observe,
                         complete_series=start is not None, start_unix=int(start) if start else None,
                         cgroup=Path(cgroup) if cgroup else None)


def verify_takeover_pause(ui):
    hold = ui.action("takeover.start", {"reason": "Synthetic operator pause", "ttl_ms": 60000})["result"]
    try:
        try:
            ui.click(selector={"label": "Increment"}, settle="off")
        except ClientError as error:
            assert error.status == 423 and error.code == "human_takeover_active"
        else:
            raise AssertionError("A native mutation ran while takeover was active")
        wait_for_count(ui, 0)
    finally:
        ui.action("takeover.release", {"hold_id": hold["hold_id"]})

def verify_timeout_and_cancellation(ui):
    absent = {"selector": {"label": "Qualification deliberately missing"}, "state": "present"}
    started = time.monotonic()
    try:
        ui.action("element.wait", {**absent, "timeout_ms": 1200}, timeout=20)
    except ClientError as error:
        assert error.status == 404 and error.code == "element_not_found"
        timeout_result = {"http": error.status, "code": error.code,
                          "wall_seconds": round(time.monotonic() - started, 3)}
    else:
        raise AssertionError("The missing native element unexpectedly became visible")

    request_id = "qualification-cancel-wait"

    def pending_wait():
        with LiveUI.open(connection, control / "token", timeout=25, retries=0) as client:
            try:
                client.action("element.wait", {**absent, "timeout_ms": 30000}, request_id=request_id, timeout=25)
            except ClientError as error:
                return {"http": error.status, "code": error.code}
            raise AssertionError("The cancelled wait unexpectedly succeeded")

    with ThreadPoolExecutor(max_workers=1) as pool:
        pending = pool.submit(pending_wait)
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            try:
                entry = ui.action_status(request_id)
            except ClientError as error:
                if error.status != 404 or error.code != "action_not_found":
                    raise
            else:
                if entry["state"] == "running":
                    break
            time.sleep(0.1)
        else:
            raise AssertionError("The native wait never reached the running state")
        cancelled_at = time.monotonic()
        (control / "stop").touch()
        cancellation = pending.result(timeout=20)
    cancellation["seconds_after_stop"] = round(time.monotonic() - cancelled_at, 3)
    (evidence / "lifecycle-timeout-cancellation.json").write_text(json.dumps({
        "missing_element": timeout_result, "cancelled_wait": cancellation, "ledger_state_at_cancel": "running",
    }, indent=2) + "\n")
    assert cancellation["http"] == 410 and cancellation["code"] == "session_ended"


with LiveUI.open(connection, control / "token", timeout=40, retries=0) as ui:
    device = ui.device_info()["result"]
    assert device["driver"]["name"] == "ios_x86sim"
    assert device["device_id"] == os.environ["UI_TEST_DEVICE"]
    app = {"id": "org.ioslinuxqualification.reference"}
    diagnostics = evidence / "uita-lifecycle-error.json"
    foreground_ready = os.environ.get("UI_TEST_FOREGROUND_READY") == "true"
    recovering = foreground_ready and os.environ.get("UI_TEST_FANOUT_RECOVER") == "true"
    if recovering:
        target_unix = int(os.environ["UI_TEST_FANOUT_START_UNIX"])
        attempts = int(os.environ.get("UI_TEST_FANOUT_RECOVERY_ATTEMPTS", "1"))
        assert attempts in (1, 2)
        tree = recover_foreground_before_start(ui, app, target_unix, diagnostics, attempts)
    else:
        tree = ui.action("tree.snapshot", {"scope": "active"})["result"]
    assert tree["performance"]["engine"] == expected_engine
    if mode == "cli-fixture":
        assert tree["performance"]["excluded_ocr_nodes"] == 1
        assert all(node["label"] != "Pixel-only counter" for node in tree["nodes"])
    try:
        ui.action("app.launch", {"id": "org.example.outside"})
    except ClientError as error:
        assert str(error) == "HTTP 403 (app_not_allowed)"
    else:
        raise AssertionError("App allowlist was not enforced")
    if mode == "compose-counter":
        verify_compose_counter(ui, "org.ioslinuxqualification.compose", evidence)
        ui.close_session()
        sys.exit(0)
    if mode == "compose-uikit-interop":
        from compose_uikit_interop import verify_uikit_interop

        action = os.environ.get("UI_TEST_COMPOSE_SWITCH_ACTION", "pointer.long_press")
        verify_uikit_interop(ui, evidence, touch_command=action)
        ui.close_session()
        sys.exit(0)
    if mode == "compose-sheet":
        from compose_sheet import verify_compose_sheet

        verify_compose_sheet(ui, evidence)
        ui.close_session()
        sys.exit(0)
    if mode == "compose-keyboard":
        (evidence / "keyboard-initial-tree.json").write_text(json.dumps(tree, indent=2) + "\n")
        exercise_keyboard(ui, "org.ioslinuxqualification.compose")
        ui.close_session()
        sys.exit(0)
    verify_lifecycle = os.environ.get("UI_TEST_VERIFY_LIFECYCLE_API") == "true"
    if foreground_ready:
        (evidence / "uita-fanout-preflight-tree.json").write_text(json.dumps(tree, indent=2) + "\n")
        target_unix = int(os.environ["UI_TEST_FANOUT_START_UNIX"])
        time.sleep(max(0, target_unix - time.time()))
    elif os.environ.get("UI_TEST_FRESH_INSTALL") == "true":
        checked_action(ui, "app.launch", {**app, "timeout_ms": 50000}, 60, diagnostics)
    else:
        if verify_lifecycle:
            initial_status = checked_action(ui, "app.status", app, 25, diagnostics)["result"]
        checked_action(ui, "app.terminate", app, 65, diagnostics)
        if verify_lifecycle:
            stopped_status = checked_action(ui, "app.status", app, 25, diagnostics)["result"]
        checked_action(ui, "app.launch", app, 40, diagnostics)
        if verify_lifecycle:
            restarted_status = checked_action(ui, "app.status", app, 25, diagnostics)["result"]
            (evidence / "lifecycle-app-status.json").write_text(json.dumps({
                "initial": initial_status, "stopped": stopped_status, "restarted": restarted_status,
            }, indent=2) + "\n")
            assert all(state["installed"] for state in (initial_status, stopped_status, restarted_status))
            assert initial_status["running"] and not stopped_status["running"] and restarted_status["running"]
            assert set(initial_status["process_ids"]).isdisjoint(restarted_status["process_ids"])
    before = wait_for_count(ui, 0)
    concurrent_root = os.environ.get("UI_TEST_CONCURRENT_DIR")
    if concurrent_root:
        shared = Path(concurrent_root)
        index = int(os.environ["UI_TEST_CONCURRENT_INDEX"])
        assert mode == "real-ios-guest" and index in (1, 2)
        require_app_owned_label(before, app["id"], "Qualification count: 0")
        (shared / f"ready-{index}").touch()
        wait_for_concurrent_session(shared, f"ready-{3 - index}")
        if index == 2:
            wait_for_concurrent_session(shared, "first-tap-finished")
            witness = ui.inspect(force_refresh=True)
            require_app_owned_label(witness, app["id"], "Qualification count: 0")
            (evidence / "concurrent-isolated-counter.json").write_text(json.dumps(witness, indent=2) + "\n")
    record = os.environ.get("UI_TEST_VERIFY_RECORDING") == "true"
    verify_session_control = os.environ.get("UI_TEST_VERIFY_SESSION_CONTROL") == "true"
    if record:
        recording_bounds, before_png = start_recording(ui, app["id"])
    if verify_session_control:
        verify_takeover_pause(ui)
        before = wait_for_count(ui, 0)
    (evidence / "uita-ios-before.json").write_text(json.dumps(before, indent=2) + "\n")
    interaction_started = datetime.now(timezone.utc)
    start = time.monotonic()
    if verify_session_control:
        feedback = ui.action("element.click", {
            "selector": {"label": "Increment"},
            "settle": "normal", "settle_timeout_ms": 15000,
            "return_diff": True, "return_snapshot": "full",
        })["result"]
        previous = before["result"]
        (evidence / "session-control-results.json").write_text(json.dumps({
            "mutation_during_takeover": 423, "native_count_during_takeover": 0,
            "pre_release_foreground_app": previous.get("foreground_app"),
            "post_release_action": feedback,
        }, indent=2) + "\n")
        assert feedback["settle"]["settled"] is True and feedback["diff"]["mode"] == "diff"
        assert previous["foreground_app"] == feedback["snapshot"]["foreground_app"] == app["id"]
        assert label_present(feedback["snapshot"], "Qualification count: 1")
        assert any(node["changes"].get("label") == {
            "before": "Qualification count: 0", "after": "Qualification count: 1",
        } for node in feedback["diff"]["modified"])
    else:
        feedback = ui.action("element.click", {
            "selector": {"label": "Increment"}, "settle": "off",
        })["result"]
    source = feedback.get("source", "logical-point")
    if mode == "cli-fixture" or os.environ.get("UI_TEST_VERIFY_NATIVE_TAP") == "true":
        assert source == "x86sim-native-element", feedback
    (evidence / "uita-ios-tap.json").write_text(json.dumps({
        "source": source,
        "ok": feedback["ok"],
        "dispatch_ms": feedback.get("dispatch_ms"),
    }, indent=2) + "\n")
    tap_response_seconds = round(time.monotonic() - start, 4)
    after = wait_for_count(ui, 1)
    transition_seconds = round(time.monotonic() - start, 3)
    observations = None
    if mode == "real-ios-guest" and os.environ.get("UI_TEST_MEASURE_OBSERVATIONS") == "true":
        if concurrent_root:
            require_app_owned_label(after, app["id"], "Qualification count: 1")
            if index == 1:
                (shared / "first-tap-finished").touch()
            (shared / f"observe-{index}").touch()
            wait_for_concurrent_session(shared, f"observe-{3 - index}")
            batch_start = time.monotonic_ns()
        observations = benchmark_observations(ui, "Qualification count: 1")
        if concurrent_root:
            observations.update(
                concurrent_batch_started_monotonic_ns=batch_start,
                concurrent_batch_finished_monotonic_ns=time.monotonic_ns(),
                before="Qualification count: 0", after="Qualification count: 1",
            )
        observations.update(benchmark_loaded_label(before, "Increment"))
        observations["tap_response_seconds"] = tap_response_seconds
        observations["tap_settle_disabled"] = not verify_session_control
    (evidence / "uita-ios-after.json").write_text(json.dumps(after, indent=2) + "\n")
    start = time.monotonic()
    screenshot = ui.screenshot()
    screenshot_seconds = round(time.monotonic() - start, 4)
    (evidence / "uita-ios-after.png").write_bytes(screenshot)
    if mode == "real-ios-guest" and os.environ.get("UI_TEST_MEASURE_SCREENSHOTS") == "true":
        benchmark_screenshots(ui, evidence)
        wait_for_count(ui, 1)
    if record:
        verify_recording(ui, recording_bounds, before_png, screenshot)
    if foreground_ready:
        (evidence / "uita-fanout-interval.json").write_text(json.dumps({
            "earliest_start_utc": datetime.fromtimestamp(target_unix, timezone.utc).isoformat(),
            "started_utc": interaction_started.isoformat(),
            "finished_utc": datetime.now(timezone.utc).isoformat(),
            "tap_seconds": transition_seconds,
            "screenshot_seconds": screenshot_seconds,
        }, indent=2) + "\n")
    if mode == "cli-fixture" or os.environ.get("UI_TEST_VERIFY_GESTURES") == "true":
        ready = wait_for_fixture_node(ui, app["id"], "gesture-surface", "Gesture ready")
        bounds = ready["bounds"]
        x, y = bounds["x"], bounds["y"] + bounds["height"] // 2
        width = bounds["width"]
        ui.action("pointer.swipe", {"x": x + width // 4, "y": y, "end_x": x + (3 * width) // 4,
                                    "end_y": y, "duration_ms": 350, "settle": "off"})
        swiped = wait_for_fixture_node(ui, app["id"], "gesture-surface", "Gesture swiped")
        ui.action("pointer.long_press", {"x": x + width // 2, "y": y, "duration_ms": 800, "settle": "off"})
        pressed = wait_for_fixture_node(ui, app["id"], "gesture-surface", "Gesture long pressed")
        (evidence / "gesture-results.json").write_text(json.dumps({
            "swipe": swiped["label"], "long_press": pressed["label"], "source": "native accessibility",
        }, indent=2) + "\n")
        (evidence / "gesture-final.png").write_bytes(ui.screenshot())
    if mode == "cli-fixture" and os.environ.get("UI_TEST_VERIFY_X86SIM_UPGRADE") == "true":
        pid, = ui.action("app.status", app)["result"]["process_ids"]
        with fixture_native_focus(app["id"], pid):
            exercise_keyboard(ui, app["id"])
            exercise_x86sim_upgrade(ui, app)
    elif mode == "cli-fixture" or os.environ.get("UI_TEST_VERIFY_KEYBOARD") == "true":
        exercise_keyboard(ui, app["id"])
    if os.environ.get("UI_TEST_VERIFY_DRAG") == "true":
        drag = wait_for_fixture_node(ui, app["id"], "drag-surface", "Drag ready")
        bounds = drag["bounds"]
        x, y = bounds["x"], bounds["y"] + bounds["height"] // 2
        ui.action("pointer.drag", {
            "x": x + bounds["width"] // 5, "y": y,
            "end_x": x + bounds["width"] * 4 // 5, "end_y": y,
            "duration_ms": 650, "hold_ms": 180, "settle": "off",
        })
        changed_drag = wait_for_fixture_node(ui, app["id"], "drag-surface", "Drag completed")
        (evidence / "drag-results.json").write_text(json.dumps({
            "before": drag["label"], "after": changed_drag["label"], "source": "native accessibility",
        }, indent=2) + "\n")
        (evidence / "drag-final.png").write_bytes(ui.screenshot())
    if os.environ.get("UI_TEST_VERIFY_MULTITOUCH") == "true":
        surface = wait_for_fixture_node(ui, app["id"], "touch-surface", "Touch ready")
        bounds = surface["bounds"]
        center = bounds["x"] + bounds["width"] // 2
        y = bounds["y"] + bounds["height"] // 2
        ui.action("pointer.click", {"x": center, "y": y, "settle": "off"})
        time.sleep(0.4)
        wait_for_fixture_node(ui, app["id"], "touch-surface", "Touch ready")
        ui.action("pointer.double_tap", {"x": center, "y": y, "settle": "off"})
        double_tap = wait_for_fixture_node(ui, app["id"], "touch-surface", "Double tap recognized")
        result_path = evidence / "multitouch-results.json"
        results = {"single_tap_did_not_trigger_double_tap": True, "double_tap": double_tap["label"]}
        result_path.write_text(json.dumps(results, indent=2) + "\n")
        ui.action("pointer.pinch", {
            "x": center + bounds["width"] // 8, "y": y,
            "end_x": center + bounds["width"] // 3, "end_y": y,
            "duration_ms": 600, "settle": "off",
        })
        pinch = wait_for_fixture_node(ui, app["id"], "touch-surface", "Pinch spread recognized")
        results["pinch"] = pinch["label"]
        result_path.write_text(json.dumps(results, indent=2) + "\n")
        (evidence / "multitouch-final.png").write_bytes(ui.screenshot())
    if os.environ.get("UI_TEST_VERIFY_SOAK") == "true":
        verify_idle_state(ui, app["id"])
    if mode == "real-ios-guest" and os.environ.get("UI_TEST_MEASURE_TAPS") == "true":
        benchmark_taps(ui, before, wait_for_count, evidence / "ui-test-actions-repeated-taps.json")
    if mode == "real-ios-guest" and os.environ.get("UI_TEST_MEASURE_LAUNCHES") == "true":
        benchmark_warm_launches(ui, app, wait_for_count, evidence / "ui-test-actions-warm-launches.json")
    if verify_lifecycle:
        verify_timeout_and_cancellation(ui)
    else:
        ui.close_session()

if observations:
    (evidence / "ui-test-actions-timing.json").write_text(json.dumps({
        "device": device["device_id"],
        "native_ax_backend": "ios_x86sim",
        "action_to_observation_seconds": transition_seconds,
        "screenshot_seconds": screenshot_seconds,
        **observations,
    }, indent=2) + "\n")

(evidence / "uita-x86sim-verification.json").write_text(json.dumps({
    "execution": mode, "loopback_auth": "verified", "outside_bundle": "denied",
    "driver": "ios_x86sim", "device": device["device_id"],
    "interaction": "Qualification count: 0 -> 1",
    "excluded_ocr_nodes_in_initial_tree": tree["performance"]["excluded_ocr_nodes"],
}, indent=2) + "\n")
