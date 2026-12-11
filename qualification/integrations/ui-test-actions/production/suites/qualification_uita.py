"""Shared UI Test Actions primitives for hosted acceptance."""
import json
import os
import re
import time
from pathlib import Path
import sys
import subprocess

class Blocked(RuntimeError):
    pass


def gate_summary(cases, *, strict_all_gates, physical_device=(), source_exclusions=()):
    """Summarize evidence. Exemptions must come from the suite or its pinned inventory."""
    result = {
        "passed_required_sim": [],
        "failed_required_sim": [],
        "physical_device_external": [],
        "source_inapplicable": [],
        "observed_regressions": [],
        "documented_gaps": [],
        "verification_errors": [],
        "blocked_checks": [],
    }
    for name, case in cases.items():
        status = case.get("status")
        if status in ("pass", "passed"):
            result["passed_required_sim"].append(name)
            continue
        if status == "physical-device-external" and name in physical_device:
            result["physical_device_external"].append(name)
            result["documented_gaps"].append(name)
            continue
        if status == "not-shipped-at-pinned-commit" and name in source_exclusions:
            result["source_inapplicable"].append(name)
            continue
        result["failed_required_sim"].append(name)
        if status == "simulator-prerequisite-missing":
            result["documented_gaps"].append(name)
        elif status in ("fail", "failed"):
            result["observed_regressions"].append(name)
        elif status == "blocked":
            result["blocked_checks"].append(name)
        else:
            result["verification_errors"].append(name)
    failed = (not result["passed_required_sim"] or result["observed_regressions"]
              or result["verification_errors"] or result["blocked_checks"]
              or (strict_all_gates and result["failed_required_sim"]))
    result["status"] = "failed" if failed else (
        "passed-with-documented-gaps" if result["documented_gaps"] else "passed"
    )
    result["strict_all_gates"] = strict_all_gates
    return result


def ci_only():
    if os.environ.get("GITHUB_ACTIONS") != "true":
        raise SystemExit("Execute this qualification draft in GitHub Actions.")


def dump(path, data):
    temporary = path.with_suffix(".tmp")
    temporary.write_text(json.dumps(data, indent=2, ensure_ascii=False) + "\n")
    temporary.replace(path)


def reply_result(reply, operation):
    if not reply["ok"]:
        # Avoid leaking live endpoints, failed text-entry values or private game data.
        raise RuntimeError(f"ui-test-actions command failed: {operation}")
    return reply["result"]


def selector(query):
    if isinstance(query, dict):
        return {"visible": True, **query}
    if query.startswith("~"):
        return {"label_contains": query[1:], "visible": True}
    if query.startswith("#"):
        return {"accessibility_id": query[1:], "visible": True}
    return {"label": query, "visible": True}


class Device:
    def __init__(self, ui):
        self.ui = ui
        self.commands = ui.capabilities()["commands"]

    def command(self, name, **params):
        if name not in self.commands:
            raise Blocked(f"Session lacks {name}")
        return reply_result(self.ui.action(name, params, timeout=80), name)

    def _retry_read(self, fn, *, deadline_s=12.0):
        deadline = time.monotonic() + deadline_s
        while True:
            try:
                return fn()
            except Exception as error:
                if getattr(error, "status", None) not in (503, 504) or time.monotonic() >= deadline:
                    raise
                time.sleep(0.4)

    def nodes(self, query, *, scope=None):
        return self._retry_read(lambda: reply_result(
            self.ui.find(selector(query), scope=scope, include_hidden=False),
            "element.find",
        ))["nodes"]

    def wait(self, query, *, seconds=30, absent=False, scope=None):
        deadline = time.monotonic() + seconds
        while True:
            nodes = self.nodes(query, scope=scope)
            if (absent and not nodes) or (not absent and len(nodes) == 1):
                return None if absent else nodes[0]
            if time.monotonic() >= deadline:
                raise RuntimeError("Expected semantic condition was not met")
            time.sleep(0.25)

    def click(self, query, *, scope=None):
        for attempt in range(4):
            observation = self._retry_read(lambda: reply_result(
                self.ui.find(selector(query), scope=scope, include_hidden=False), "element.find"))
            nodes = observation["nodes"]
            if len(nodes) != 1:
                raise RuntimeError("Expected a unique visible control")
            try:
                if scope:
                    node = nodes[0]
                    bounds = node.get("bounds") or {}
                    # Wait briefly for modal/alert/sheet button bounds to stop animating before tapping.
                    for _ in range(3):
                        time.sleep(0.1)
                        check = self._retry_read(lambda: reply_result(
                            self.ui.find(selector(query), scope=scope, include_hidden=False), "element.find"))
                        check_nodes = check["nodes"]
                        if len(check_nodes) != 1:
                            break
                        new_bounds = check_nodes[0].get("bounds") or {}
                        node = check_nodes[0]
                        if new_bounds == bounds:
                            break
                        bounds = new_bounds
                    if not node.get("enabled") or min(bounds.get("width", 0), bounds.get("height", 0)) <= 0:
                        raise Blocked("Scoped target has no visible, enabled touch bounds")
                    self.ui.screenshot()
                    reply = self.ui.action("pointer.click", {
                        "x": bounds["x"] + bounds["width"] // 2,
                        "y": bounds["y"] + bounds["height"] // 2,
                        "settle": "off",
                    })
                else:
                    reply = self.ui.click(selector(query), settle="off")
                reply_result(reply, "element.click")
                break
            except Exception as error:
                retryable = (
                    getattr(error, "status", None) in (503, 504)
                    or (getattr(error, "status", None) == 409 and getattr(error, "code", None) == "stale_snapshot")
                )
                if not retryable or attempt == 3:
                    raise
                time.sleep(0.4)
        # Wait for the outgoing Compose iOS AX elements to detach.
        time.sleep(0.58)

    def tap(self, query):
        self.wait(query)
        self.click(query)

    def _viewport(self):
        view = self.command("device.info")["viewport"]
        if not view.get("width") or not view.get("height"):
            self.ui.screenshot()  # Initializes the native viewport for coordinate fallback.
            view = self.command("device.info")["viewport"]
        return view

    def _safe_bounds(self, node, height, top_margin, bottom_margin):
        bounds = node.get("bounds") or {}
        top = bounds.get("y", 0)
        bottom = top + bounds.get("height", 0)
        return (bounds.get("width", 0) > 0 and bounds.get("height", 0) > 0
                and top >= top_margin and bottom <= height - bottom_margin)

    def scroll(self, query, *, top_margin=0, bottom_margin=100, swipe_start=76, swipe_end=28, max_swipes=14):
        nodes = self.nodes(query)
        view = self._viewport()
        width, height = view["width"], view["height"]
        x = width // 2

        if len(nodes) == 1 and self._safe_bounds(nodes[0], height, top_margin, bottom_margin):
            return

        if len(nodes) != 1:
            self.ui.screenshot()  # Ensures native coordinate scaling is initialized.
            view = self._viewport()
            width, height = view["width"], view["height"]
            center_x = width // 2
            # Cycle across center, outer right margin (width-10, clears full-width UIKitView
            # date/calendar cards inside 16dp-padded verticalScroll containers), and inner right
            # gutter (width-24, stays inside 16dp-padded LazyColumns).
            outer_gutter_x = max(center_x, width - 10)
            inner_gutter_x = max(center_x, width - 24)
            swipes = [(swipe_start, swipe_end)] * max_swipes + [(swipe_end, swipe_start)] * max_swipes
            for idx, (start, end) in enumerate(swipes):
                lane = idx % max_swipes
                if lane < 2:
                    swipe_x = center_x
                elif (lane - 2) % 2 == 0:
                    swipe_x = outer_gutter_x
                else:
                    swipe_x = inner_gutter_x
                self.command("pointer.swipe", x=swipe_x, y=height * start // 100, end_x=swipe_x,
                             end_y=height * end // 100, duration_ms=520, settle="off")
                time.sleep(0.55)
                nodes = self.nodes(query)
                if len(nodes) == 1:
                    break

        if len(nodes) == 1 and not self._safe_bounds(nodes[0], height, top_margin, bottom_margin):
            self.ui.screenshot()
            outer_gutter_x = max(x, width - 10)
            inner_gutter_x = max(x, width - 24)
            nudge_low = min(swipe_start, 62)
            nudge_high = max(swipe_end, 40)
            if nudge_low - nudge_high < 12:
                nudge_low, nudge_high = swipe_start, max(swipe_end, swipe_start - 18)
            nudge_x = outer_gutter_x
            prev_top = None
            for _ in range(4):
                bounds = nodes[0].get("bounds") or {}
                top = bounds.get("y", 0)
                bottom = top + bounds.get("height", 0)
                if top >= top_margin and bottom <= height - bottom_margin:
                    break
                if prev_top is not None and abs(top - prev_top) < 4:
                    nudge_x = inner_gutter_x if nudge_x == outer_gutter_x else outer_gutter_x
                prev_top = top
                start, end = (nudge_low, nudge_high) if bottom > height - bottom_margin else (nudge_high, nudge_low)
                self.command("pointer.swipe", x=nudge_x, y=height * start // 100, end_x=nudge_x,
                             end_y=height * end // 100, duration_ms=550, settle="off")
                time.sleep(0.55)
                nodes = self.nodes(query)
                if len(nodes) != 1:
                    break

        self.wait(query)

    def text(self, query, value, *, verify=False, method=None):
        params = {"text": value, "selector": selector(query)}
        if method:
            params["method"] = method
        if verify:
            params["verify_text"] = True
        last_error = None
        for attempt in range(4):
            try:
                self.wait(query)
                result = self.command("text.replace", **params)
                if verify and result.get("verified") is not True:
                    raise RuntimeError("Text replacement was not verified")
                return result
            except Exception as error:
                retryable = (
                    getattr(error, "status", None) in (422, 503, 504)
                    or (getattr(error, "status", None) == 409 and getattr(error, "code", None) == "stale_snapshot")
                    or (isinstance(error, RuntimeError) and str(error) == "Text replacement was not verified")
                )
                if not retryable or attempt == 3:
                    raise
                last_error = error
                time.sleep(0.8)
        if last_error is not None:
            raise last_error

    def capture(self, directory):
        directory.mkdir(parents=True, exist_ok=True)
        errors = []
        try:
            screenshot = self.ui.screenshot()
            if not screenshot:
                raise ValueError("Empty screenshot")
            (directory / "screen.png").write_bytes(screenshot)
        except Exception as error:
            errors.append(type(error).__name__ + " capturing screenshot")
        try:
            tree = self._retry_read(lambda: reply_result(
                self.ui.inspect(limit=650, scope="all", force_refresh=True),
                "tree.snapshot",
            ))
            if not tree.get("nodes"):
                raise ValueError("Empty accessibility tree")
            dump(directory / "tree.json", tree)
        except Exception as error:
            errors.append(type(error).__name__ + " capturing AX tree")
        return errors

    def steps(self, steps, *, app, checkpoint=None):
        self.last_step_index = None
        self.last_step_action = None
        for index, step in enumerate(steps):
            action, *args = step
            self.last_step_index = index
            self.last_step_action = str(action)[:32]
            if action == "tap":
                self.tap(*args)
            elif action == "visible":
                self.wait(*args)
            elif action == "gone":
                self.wait(*args, absent=True)
            elif action == "scroll":
                self.scroll(*args)
            elif action == "text":
                self.text(*args)
            elif action == "command":
                self.command(args[0], **args[1])
            elif action == "lifecycle":
                self.command(args[0], id=app)
            elif action == "scope-tap":
                self.click(args[0], scope="all")
            elif action == "scope-visible":
                self.wait(*args, scope="all")
            elif action == "scope-gone":
                self.wait(*args, absent=True, scope="all")
            elif action == "evidence" and checkpoint:
                if len(args) != 1 or not re.fullmatch(r"[a-zA-Z0-9_-]{1,64}", args[0]):
                    raise ValueError("Invalid evidence checkpoint name")
                checkpoint(*args)
            else:
                raise ValueError("Unknown qualification step")


# The workflow verifies an optional candidate against the reviewed repository variable.
UITA_PIN = os.environ.get("QUALIFICATION_UITA_EXPECTED_SHA") or "eb4aa1116513de6228b23a599782a7a2c2e16f41"


def data_container(device, app_id, *, timeout=25):
    """Read-only runner diagnostic. The returned guest path stays on the runner."""
    response = subprocess.run(
        ["x86sim", "--phone", device, "get_app_container", app_id, "data"],
        capture_output=True, text=True, timeout=timeout,
    )
    path = Path(response.stdout.strip())
    if response.returncode or not path.is_absolute() or not path.is_dir():
        raise Blocked("The app data container is unavailable for the read-only diagnostic")
    return path


SPRINGBOARD_DISMISS_LABELS = ("Don't Allow", "Don’t Allow", "Not Now", "OK", "Cancel", "Close")


def dismiss_system_alerts(ui, *, max_dismissals=3):
    """Clear leftover SpringBoard system permission alerts between app restarts.

    Scans SpringBoard buttons directly in `scope="all"` rather than gating on
    `foreground_app == "com.apple.springboard"`, because `_front_app` prefers
    allowlisted host apps even while a SpringBoard TCC alert overlays the screen.
    """
    dismissed = 0
    for _ in range(max_dismissals):
        try:
            tree = reply_result(ui.inspect(scope="all", force_refresh=True), "tree.snapshot")
        except Exception:
            break
        nodes = [
            node for node in tree.get("nodes", [])
            if node.get("owner_app") in ("com.apple.springboard", "com.apple.ContactsUI.LimitedAccessPromptView")
            and node.get("visible") is not False
            and node.get("enabled") is not False
            and node.get("role") == "button"
            and (node.get("label") or "").strip() in SPRINGBOARD_DISMISS_LABELS
        ]
        if not nodes:
            break
        # Prefer explicit refusal ("Don't Allow") over generic dismiss so leftover permission prompts stay denied.
        nodes.sort(key=lambda n: SPRINGBOARD_DISMISS_LABELS.index((n.get("label") or "").strip()))
        box = nodes[0].get("bounds") or {}
        if box.get("width", 0) <= 0 or box.get("height", 0) <= 0:
            break
        try:
            ui.screenshot()
            ui.action("pointer.click", {
                "x": box["x"] + box["width"] // 2,
                "y": box["y"] + box["height"] // 2,
                "settle": "off",
            })
        except Exception:
            break
        dismissed += 1
        time.sleep(0.45)
    return dismissed


def wait_app(ui, app_id, *, seconds=120):
    deadline = time.monotonic() + seconds
    while True:
        try:
            tree = reply_result(ui.inspect(scope="active", force_refresh=True), "tree.snapshot")
        except Exception as error:
            if getattr(error, "status", None) not in (503, 504) or time.monotonic() >= deadline:
                raise
            time.sleep(0.4)
            continue
        if tree.get("foreground_app") == app_id and any(
            node.get("owner_app") == app_id and node.get("visible") for node in tree["nodes"]
        ):
            return tree
        if dismiss_system_alerts(ui, max_dismissals=2):
            continue
        if time.monotonic() >= deadline:
            raise TimeoutError("App did not expose a visible native accessibility tree")
        time.sleep(0.35)


def _retry_503(fn, *, deadline_s=15.0):
    deadline = time.monotonic() + deadline_s
    while True:
        try:
            return fn()
        except Exception as error:
            if getattr(error, "status", None) not in (503, 504) or time.monotonic() >= deadline:
                raise
            time.sleep(0.5)


def restart_app(ui, app_id, *, wait_ready=True, timeout_ms=60000):
    dismiss_system_alerts(ui)
    before = _retry_503(lambda: reply_result(ui.action("app.status", {"id": app_id}), "app.status"))
    if before["running"]:
        _retry_503(lambda: reply_result(ui.action("app.terminate", {"id": app_id}, timeout=80), "app.terminate"))
        stopped = _retry_503(lambda: reply_result(ui.action("app.status", {"id": app_id}), "app.status"))
        if stopped["running"]:
            raise RuntimeError("App is still running after termination")
    # iOS 27 simulator preserves SpringBoard TCC alerts across app.terminate; clear again before launch.
    dismiss_system_alerts(ui)
    reply = _retry_503(lambda: ui.action("app.launch", {"id": app_id, "timeout_ms": timeout_ms}, timeout=80))
    reply_result(reply, "app.launch")
    if wait_ready:
        wait_app(ui, app_id)
    return reply


def run_showcase():
    automation = Path(sys.argv.pop(1)).resolve()
    sys.path.insert(0, str(automation))
    import functional
    from ui_sdk import LiveUI

    class ShowcaseUI(LiveUI):
        def action(self, command, params=None, **kwargs):
            params = params or {}
            if command == "app.restart":
                return restart_app(self, params["id"], wait_ready=params.get("wait_ready", True),
                                   timeout_ms=params.get("timeout_ms", 45000))
            if command == "text.insert" and params.get("replace"):
                command = "text.replace"
                params = {key: value for key, value in params.items() if key != "replace"}
            return super().action(command, params, **kwargs)

    functional.tour.load_client = lambda _: ShowcaseUI
    functional.main()


if __name__ == "__main__":
    run_showcase()
