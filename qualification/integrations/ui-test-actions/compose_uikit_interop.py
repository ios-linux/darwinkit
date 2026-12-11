"""Verify UIKit-to-Compose changes through the authenticated native automation client."""

from hashlib import sha256
from io import BytesIO
import json
from time import monotonic, sleep

from agent import ClientError
from PIL import Image


def verify_uikit_interop(ui, evidence, *, touch_command):
    bundle = "org.ioslinuxqualification.compose"
    switch_id = "embedded-uikit-switch"
    hold_ms = 110

    def observe(label, stage):
        deadline = monotonic() + 45
        while monotonic() < deadline:
            try:
                tree = ui.action("tree.snapshot", {"scope": "active"})["result"]
            except ClientError as error:
                if error.status not in (503, 504):
                    raise
            else:
                (evidence / f"interop-{stage}-tree.json").write_text(json.dumps(tree, indent=2) + "\n")
                visible = [node for node in tree["nodes"] if node["owner_app"] == bundle and node["visible"]]
                controls = [node for node in visible if node.get("accessibility_id") == switch_id]
                if len(controls) == 1 and any(node["label"] == label for node in visible):
                    return controls[0]
            sleep(0.5)
        try:
            (evidence / f"interop-{stage}-unconfirmed.png").write_bytes(ui.screenshot())
        except ClientError:
            pass
        raise RuntimeError(f"The native tree did not expose {switch_id!r} and {label!r}")

    def capture(stage, expected_rgb):
        for _ in range(8):
            png = ui.screenshot()
            (evidence / f"interop-{stage}.png").write_bytes(png)
            with Image.open(BytesIO(png)) as picture:
                picture.load()
                width, height = picture.size
                rgb = picture.convert("RGB").getpixel((width // 2, height // 2))
                if picture.format != "PNG" or width < 300 or height < 600:
                    raise RuntimeError(f"Unexpected framebuffer dimensions or format: {picture.size}, {picture.format}")
            if max(abs(observed - expected) for observed, expected in zip(rgb, expected_rgb)) <= 16:
                return {"size": [width, height], "center_rgb": rgb, "sha256": sha256(png).hexdigest()}
            sleep(0.5)
        raise RuntimeError(f"The Compose framebuffer did not show {stage}: center RGB {rgb}")

    samples = []
    previous_control = None
    for event, phase in enumerate(("off", "on", "off")):
        stage = f"{event}-{phase}"
        started = monotonic()
        action_source = None
        if previous_control is not None and touch_command in ("element.click", "element.toggle"):
            arguments = {"selector": {"accessibility_id": switch_id, "role": "switch", "owner_app": bundle},
                         "settle": "off"}
            if touch_command == "element.toggle":
                arguments["target_state"] = phase == "on"
            result = ui.action(touch_command, arguments)["result"]
            (evidence / f"interop-{stage}-action.json").write_text(
                json.dumps({"command": touch_command, "arguments": arguments, "result": result}, indent=2) + "\n")
            action_source = result.get("source")
            if touch_command == "element.toggle":
                if (action_source != "x86sim-switch-drag" or result.get("changed") is not True
                        or result.get("before") is not (phase == "off") or result.get("after") is not (phase == "on")):
                    raise RuntimeError(f"The authenticated toggle did not verify the native state change: {result}")
                if event == 1:
                    repeated = ui.action(touch_command, arguments)["result"]
                    (evidence / "interop-1-on-idempotent.json").write_text(json.dumps(repeated, indent=2) + "\n")
                    if repeated.get("toggled") is not False or repeated.get("after") is not True:
                        raise RuntimeError(f"Setting the existing switch state was not a no-op: {repeated}")
            elif not result.get("ok") or action_source != "x86sim-native-element":
                raise RuntimeError(f"The switch action missed the native element route: {result}")
        elif previous_control is not None:
            bounds = previous_control["bounds"]
            if bounds["width"] <= 0 or bounds["height"] <= 0:
                raise RuntimeError(f"The native switch did not have actionable bounds: {bounds}")
            x = bounds["x"] + bounds["width"] // 2
            y = bounds["y"] + bounds["height"] // 2
            if touch_command == "pointer.drag":
                left = bounds["x"] + bounds["width"] // 5
                right = bounds["x"] + 4 * bounds["width"] // 5
                start_x, end_x = (left, right) if phase == "on" else (right, left)
                touch = {"x": start_x, "y": y, "end_x": end_x, "end_y": y, "hold_ms": hold_ms,
                         "duration_ms": 450, "settle": "off"}
            else:
                duration_parameter = "duration_ms" if touch_command == "pointer.long_press" else "hold_ms"
                touch = {"x": x, "y": y, "settle": "off", duration_parameter: hold_ms}
            ui.action(touch_command, touch)
            (evidence / f"interop-{stage}-gesture.json").write_text(
                json.dumps({"command": touch_command, "arguments": touch}, indent=2) + "\n")
        label = f"Compose switch state {phase}, UIKit events {event}"
        previous_control = observe(label, stage)
        if previous_control.get("value") != str(int(phase == "on")):
            raise RuntimeError(f"The native switch value disagreed with Compose in state {stage}")
        observation_ms = round((monotonic() - started) * 1000, 3)
        screenshot = capture(stage, (197, 235, 201) if phase == "on" else (223, 231, 250))
        samples.append({"label": label, "native_control": previous_control,
                        "action_to_native_state_ms": observation_ms, "screenshot": screenshot,
                        "pointer_action": touch_command if event and touch_command.startswith("pointer.") else None,
                        "pointer_hold_ms": hold_ms if event and touch_command.startswith("pointer.") else None,
                        "action_source": action_source})
        (evidence / "interop-results.json").write_text(json.dumps(samples, indent=2) + "\n")
