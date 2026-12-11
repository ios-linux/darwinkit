"""Verify a Compose Material 3 sheet through native iOS sessions."""

from hashlib import sha256
from io import BytesIO
import json
from time import monotonic, sleep

from agent import ClientError
from PIL import Image


BUNDLE = "org.ioslinuxqualification.compose"
TITLE = "Compose sheet choices"
PANEL_RGB = (111, 215, 189)
BASE_RGB = (243, 235, 255)


def observe(ui, path, expected, *, sheet_open):
    deadline = monotonic() + 55
    while monotonic() < deadline:
        try:
            tree = ui.action("tree.snapshot", {"scope": "active"})["result"]
        except ClientError as error:
            if error.status not in (503, 504):
                raise
        else:
            path.write_text(json.dumps(tree, indent=2) + "\n")
            visible = {node.get("label") for node in tree["nodes"]
                       if node.get("owner_app") == BUNDLE and node.get("visible")}
            if expected <= visible and (TITLE in visible) == sheet_open:
                return
        sleep(0.5)
    raise RuntimeError(f"The native tree did not reach the requested sheet state for {path.stem}")


def color_fraction(pixels, expected):
    matching = sum(
        max(abs(component - target) for component, target in zip(pixel, expected)) <= 16
        for pixel in pixels
    )
    return matching / len(pixels)


def capture(ui, path, *, sheet_open):
    for _ in range(8):
        png = ui.screenshot()
        path.write_bytes(png)
        with Image.open(BytesIO(png)) as frame:
            if frame.format != "PNG" or frame.width < 300 or frame.height < 600:
                raise RuntimeError(f"Unexpected simulator frame format or dimensions: {frame.format} {frame.size}")
            lower = frame.convert("RGB").resize((100, 100)).crop((5, 55, 95, 92))
            pixels = lower.get_flattened_data()
            panel_fraction = color_fraction(pixels, PANEL_RGB)
            base_fraction = color_fraction(pixels, BASE_RGB)
            size = frame.size
        expected_frame = panel_fraction >= 0.12 if sheet_open else panel_fraction < 0.01 and base_fraction >= 0.50
        if expected_frame:
            return {"size": size, "lower_panel_color_fraction": round(panel_fraction, 4),
                    "lower_background_color_fraction": round(base_fraction, 4),
                    "sha256": sha256(png).hexdigest()}
        sleep(0.5)
    raise RuntimeError(f"Panel fraction {panel_fraction:.4f} and background fraction {base_fraction:.4f} did not match {path.stem}")


def verify_compose_sheet(ui, evidence):
    samples = []

    def assert_state(stage, started, *labels, sheet_open=False):
        observe(ui, evidence / f"sheet-{stage}-tree.json", set(labels), sheet_open=sheet_open)
        observed_ms = round((monotonic() - started) * 1000, 3)
        frame = capture(ui, evidence / f"sheet-{stage}.png", sheet_open=sheet_open)
        samples.append({"stage": stage, "labels": labels, "action_to_native_state_ms": observed_ms, "frame": frame})
        (evidence / "compose-sheet-results.json").write_text(json.dumps(samples, indent=2) + "\n")

    open_button = "Open Compose sheet"
    apply_button = "Apply sample"
    assert_state("initial", monotonic(), open_button, "Sheet choices applied 0, dismissed 0")
    started = monotonic()
    ui.click(selector={"label": open_button, "role": "button"}, settle="off")
    assert_state("open", started, TITLE, apply_button, sheet_open=True)

    started = monotonic()
    ui.click(selector={"label": apply_button, "role": "button"}, settle="off")
    assert_state("apply", started, open_button, "Sheet choices applied 1, dismissed 0")

    started = monotonic()
    ui.click(selector={"label": open_button, "role": "button"}, settle="off")
    assert_state("reopen", started, TITLE, apply_button, sheet_open=True)
    viewport = ui.device_info()["result"]["viewport"]
    started = monotonic()
    ui.action("pointer.click", {"x": viewport["width"] * 3 // 4, "y": viewport["height"] // 4, "settle": "off"})
    assert_state("dismiss", started, open_button, "Sheet choices applied 1, dismissed 1")
