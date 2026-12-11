"""Verify an intentional crash and relaunch of the original UIKit qualification app."""

import hashlib
import json
from pathlib import Path
import subprocess
import sys
from time import monotonic, sleep


def main(device, evidence):
    bundle = "org.ioslinuxqualification.reference"
    sim = ["x86sim", "--phone", device]
    evidence.mkdir(parents=True, exist_ok=True)

    def command(*args, timeout=35):
        return subprocess.check_output([*sim, *args], text=True, timeout=timeout)

    def write(name, document):
        (evidence / name).write_text(json.dumps(document, indent=2) + "\n")

    def app_state():
        response = json.loads(command("app-state", bundle, "--json"))
        state, = response["apps"]
        if response["schema"] != 1 or response["phone"] != device or state["bundle_id"] != bundle:
            raise RuntimeError("x86Sim returned an unexpected app or guest identity")
        return state

    before = app_state()
    write("before-crash.json", before)
    if not before["installed"] or not before["running"]:
        raise RuntimeError("The original UIKit app must be installed and running")
    original, = before["processes"]
    if original["pid"] <= 0:
        raise RuntimeError("The app has no valid guest PID")
    data = Path(command("get_app_container", bundle, "data").strip())
    document = data / "Documents/qualification-state.txt"
    marker = data / "Documents/qualification-crash.txt"
    contents = document.read_bytes()
    if contents != b"incremented\n" or marker.exists():
        raise RuntimeError("Expected the committed increment and a fresh crash fixture")
    command("wait-for", "Qualification count: 1", "--timeout", "20")

    started = monotonic()
    with (evidence / "trigger.log").open("w") as log:
        trigger = subprocess.run([*sim, "tap", "id:qualification-intentional-crash", "--after", "none"],
                                 stdout=log, stderr=subprocess.STDOUT, timeout=25, check=False)
    deadline = monotonic() + 60
    while monotonic() < deadline:
        stopped = app_state()
        write("last-crash-observation.json", stopped)
        report = stopped.get("last_exit") or {}
        if (not stopped["running"] and stopped["installed"] and report.get("how") == "SIGABRT"
                and report != before.get("last_exit") and marker.exists()):
            break
        sleep(0.5)
    else:
        raise RuntimeError("The hosted guest did not report a fresh SIGABRT")
    if marker.read_text() != f"{original['pid']}\n" or document.read_bytes() != contents:
        raise RuntimeError("The crashed app PID or the previously committed state differed")
    crash_seconds = monotonic() - started
    command("screenshot", str(evidence / "after-crash.png"))

    relaunched_at = monotonic()
    command("launch", bundle, timeout=60)
    command("wait-for", "Qualification count: 0", "--timeout", "45", timeout=55)
    after = app_state()
    write("after-relaunch.json", after)
    new_process, = after["processes"]
    if not after["running"] or new_process["pid"] == original["pid"]:
        raise RuntimeError("The original fixture did not start in a new guest process")
    if Path(command("get_app_container", bundle, "data").strip()) != data or document.read_bytes() != contents:
        raise RuntimeError("Relaunch changed the original data container or committed bytes")
    command("tap", "button:Increment")
    command("wait-for", "Qualification count: 1", "--timeout", "30")
    observed = json.loads(command("snapshot", "--json"))
    write("recovered-native-tree.json", observed)
    if observed["front"][:1] != [bundle] or not any(
        item.get("app") == bundle and item.get("id") == "qualification-count"
        and item.get("label") == "Qualification count: 1"
        and not any(item.get(flag) for flag in ("ocr", "covered", "offscreen"))
        for item in observed["elements"]
    ):
        raise RuntimeError("The recovered app did not emit the native counter")
    ready_seconds = monotonic() - relaunched_at
    command("screenshot", str(evidence / "recovered.png"))
    write("result.json", {
        "old_guest_pid": original["pid"],
        "new_guest_pid": new_process["pid"],
        "trigger_exit_code": trigger.returncode,
        "guest_exit": report["how"],
        "seconds_to_observed_crash": round(crash_seconds, 3),
        "seconds_from_relaunch_to_native_input": round(ready_seconds, 3),
        "same_data_container": True,
        "preserved_state_sha256": hashlib.sha256(contents).hexdigest(),
        "native_count_after_relaunch_and_tap": [0, 1],
    })


if __name__ == "__main__":
    main(sys.argv[1], Path(sys.argv[2]))
