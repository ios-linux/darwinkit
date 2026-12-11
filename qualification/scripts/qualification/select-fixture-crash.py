"""Retain only the original app frame needed to exercise the Linux symbolicator."""

import json
from pathlib import Path
import re
import subprocess
import sys
from time import monotonic, sleep


def await_report(pid, started, device, bundle):
    home = Path.home()
    locations = (
        home / "Library/Logs/DiagnosticReports",
        Path("/Library/Logs/DiagnosticReports"),
        home / f"Library/Developer/CoreSimulator/Devices/{device}/data/Library/Logs/CrashReporter",
    )
    until = monotonic() + 120
    while monotonic() < until:
        for location in locations:
            for path in location.glob("Qualification-*.ips"):
                try:
                    if path.stat().st_mtime < started:
                        continue
                    header, body = map(json.loads, path.read_text().split("\n", 1))
                    if (body.get("pid") == pid and body.get("procName") == "Qualification"
                            and (header.get("bundleID") == bundle
                                 or body.get("bundleInfo", {}).get("CFBundleIdentifier") == bundle)):
                        return body
                except (FileNotFoundError, ValueError):
                    continue
        sleep(2)
    raise TimeoutError("No fresh Apple .ips report matched the launched original fixture PID")


def main(pid, started, device, product, evidence, handoff):
    bundle = "org.ioslinuxqualification.reference"
    body = await_report(pid, started, device, bundle)
    image_uuid = re.search(r"UUID: ([0-9A-Fa-f-]{36})", (evidence / "uuid.txt").read_text())[1].lower()
    debug = product.with_name(product.name + ".dSYM") / "Contents/Resources/DWARF/Qualification"
    thread = body["threads"][body["faultingThread"]]
    exception = {key: body["exception"][key] for key in ("type", "signal")}
    if exception != {"type": "EXC_BREAKPOINT", "signal": "SIGTRAP"}:
        raise RuntimeError(f"Unexpected original fixture crash: {exception}")
    images = body["usedImages"]
    observed = {
        "matching_pid": pid,
        "exception": exception,
        "image_uuid_from_build": image_uuid,
        "fixture_images": [
            {key: image.get(key) for key in ("name", "uuid", "base")}
            for image in images if image.get("name") == "Qualification"
        ],
        "app_frames": [],
    }
    diagnostics = evidence / "fixture-crash-diagnostics.json"
    diagnostics.write_text(json.dumps(observed, indent=2) + "\n")
    for frame_number, frame in enumerate(thread["frames"]):
        index = frame.get("imageIndex")
        if type(index) is not int or not 0 <= index < len(images) or "imageOffset" not in frame:
            continue
        image = images[index]
        if image.get("uuid", "").replace("-", "").lower() != image_uuid.replace("-", ""):
            continue
        address = image["base"] + frame["imageOffset"]
        line = subprocess.check_output(
            ["xcrun", "atos", "-arch", "arm64", "-o", str(debug), "-l", hex(image["base"]), hex(address)],
            text=True, timeout=15,
        ).strip()
        observed["app_frames"].append({
            "faulting_thread_frame": frame_number,
            "image_offset": frame["imageOffset"],
            "reported_symbol": frame.get("symbol"),
            "atos": line,
        })
        diagnostics.write_text(json.dumps(observed, indent=2) + "\n")
        if ("qualificationIntentionalCrash" not in line
                or not re.search(r"QualificationApp\.swift:[1-9][0-9]*", line)):
            continue
        report = {
            "faultingThread": 0,
            "threads": [{"frames": [{"imageIndex": 0, "imageOffset": frame["imageOffset"]}]}],
            "usedImages": [{"name": "Qualification", "uuid": image_uuid}],
            "exception": exception,
        }
        header = {"app_name": "Qualification", "bundleID": bundle, "os_version": "iOS 27.2"}
        (handoff / "fixture.ips").write_text(json.dumps(header) + "\n" + json.dumps(report) + "\n")
        (evidence / "fixture-crash.json").write_text(json.dumps({
            "fixture_pid": pid,
            "image_uuid": image_uuid,
            "image_offset": frame["imageOffset"],
            "exception": exception,
            "source_lookup": line,
        }, indent=2) + "\n")
        return
    raise RuntimeError("No matching app frame in the Apple crash report resolved to the original crash function")


if __name__ == "__main__":
    pid, started, device, product, evidence, handoff = sys.argv[1:]
    main(int(pid), int(started), device, Path(product), Path(evidence), Path(handoff))
