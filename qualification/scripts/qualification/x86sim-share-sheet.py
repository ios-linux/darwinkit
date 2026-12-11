"""Invoke the original Share extension and verify the guest's displayed result."""

import json
from pathlib import Path
import struct
import subprocess
import sys
import time

from share_sheet_ocr import read_share_sheet_text

device, directory = sys.argv[1:]
evidence = Path(directory)
command = ["x86sim", "--phone", device]


def observe_label(label, filename, *, native_only=False):
    deadline = time.monotonic() + 65
    path = evidence / f"{filename}.json"
    while time.monotonic() < deadline:
        flags = [] if native_only else ["--ocr"]
        payload = subprocess.check_output([*command, "snapshot", "--all", *flags, "--json"], timeout=25)
        path.write_bytes(payload)
        observation = json.loads(payload)
        elements = [element for element in observation["elements"]
                    if not element.get("offscreen") and not element.get("covered")]
        matches = [element for element in elements if element.get("label") == label]
        native = [element for element in matches if not element.get("ocr")]
        matches = native or matches
        if len(matches) == 1:
            return observation, matches[0]
        time.sleep(0.5)
    raise RuntimeError(f"The system sheet did not show {label!r}")


def screenshot(name):
    path = evidence / f"{name}.png"
    subprocess.run([*command, "screenshot", str(path)], check=True, timeout=20)
    with path.open("rb") as stream:
        return struct.unpack(">II", stream.read(24)[16:24])


def rendered_activity():
    deadline = time.monotonic() + 45
    while time.monotonic() < deadline:
        width, height = screenshot("share-sheet")
        labels = read_share_sheet_text(evidence / "share-sheet.png")
        (evidence / "share-sheet-tesseract.json").write_text(json.dumps(labels, indent=2) + "\n")
        matches = [item for item in labels if item["text"] == "Qualification"]
        if len(matches) == 1 and any(item["text"] == "Qualification share sample" for item in labels):
            target = matches[0]
            return round(target["x"] * width), round((target["y"] - 0.05) * height)
        time.sleep(1)
    raise RuntimeError("The Share sheet screenshot did not show the synthetic preview and activity")


try:
    observe_label("Qualification share sample", "share-sheet-native-preview", native_only=True)
    x_pixel, y_pixel = rendered_activity()
    (evidence / "share-tap.json").write_text(json.dumps({"x": x_pixel, "y": y_pixel}) + "\n")
    subprocess.run([*command, "tap", str(x_pixel), str(y_pixel)], check=True, timeout=25,
                   stdout=subprocess.DEVNULL)
    _, result = observe_label("Extension received synthetic text", "share-extension-result")
    screenshot("share-extension")
    (evidence / "share-invocation.json").write_text(json.dumps({
        "target": "Qualification", "target_source": "tesseract_ocr",
        "tap_pixels": [x_pixel, y_pixel], "result": result["label"],
        "result_source": "ocr" if result.get("ocr") else "native",
    }, indent=2) + "\n")
except Exception:
    try:
        screenshot("share-final")
    except (OSError, subprocess.SubprocessError):
        pass
    raise
screenshot("share-final")
