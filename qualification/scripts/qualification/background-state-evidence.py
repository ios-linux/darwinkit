"""Verify one iOS process completes an asserted file commit while backgrounded."""

import json
import os
from pathlib import Path
import secrets
import subprocess
import sys
from time import monotonic, sleep


platform, device, bundle, output = sys.argv[1:]
evidence = Path(output) / "background"
evidence.mkdir(parents=True, exist_ok=True)
nonce = secrets.token_hex(12)
environment = {**os.environ, "SIMCTL_CHILD_QUALIFICATION_BACKGROUND_NONCE": nonce}
platform_command = {
    "macos": lambda command, *arguments: ["xcrun", "simctl", command, device, *arguments],
    "x86sim": lambda command, *arguments: ["x86sim", "--phone", device, command, *arguments],
}[platform]


def simulator(command, *arguments, env=None, timeout=60):
    argv = platform_command(command, *arguments)
    with (evidence / "commands.log").open("a") as log:
        log.write(f"{' '.join(argv)}\n")
        log.flush()
        result = subprocess.run(argv, text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                                timeout=timeout, env=env)
        log.write(result.stdout)
        result.check_returncode()
    return result.stdout.strip()


def screenshot(name):
    path = str(evidence / f"{name}.png")
    if platform == "macos":
        simulator("io", "screenshot", path, timeout=25)
    else:
        simulator("screenshot", path, timeout=25)


def wait_for_event(names, timeout):
    deadline = monotonic() + timeout
    while monotonic() < deadline:
        if observations.is_file():
            current = json.loads(observations.read_text())
            (evidence / observations.name).write_bytes(observations.read_bytes())
            actual = [event["event"] for event in current["events"]]
            if current["nonce"] != nonce or actual != names[:len(actual)]:
                raise RuntimeError(f"Unexpected native lifecycle trace: {current}")
            if actual == names:
                return current
        sleep(0.25)
    raise TimeoutError(f"Missing expected native event {names[-1]}")


data = Path(simulator("get_app_container", bundle, "data")) / "Documents"
observations = data / "background-observations.json"
payload = data / "background-payload.txt"
for path in (observations, payload):
    path.unlink(missing_ok=True)

try:
    if platform == "macos":
        simulator("launch", bundle, env=environment)
    else:
        simulator("launch", "--env", f"QUALIFICATION_BACKGROUND_NONCE={nonce}", bundle)
    started = wait_for_event(["assertion-acquired"], 60)
    if started["events"][0]["application_state"] != 0 or started["pid"] <= 0:
        raise RuntimeError(f"The app was not active when it acquired the assertion: {started}")
    simulator("launch", "com.apple.Preferences")
    stages = ["assertion-acquired", "entered-background", "payload-committed"]
    while_backgrounded = wait_for_event(stages, 90 if platform == "macos" else 40)
    _, background, saved = while_backgrounded["events"]
    delay = saved["uptime_seconds"] - background["uptime_seconds"]
    expected = f"background-payload:{nonce}"
    if (while_backgrounded["pid"] != started["pid"] or saved["application_state"] != 2
            or delay < 7 or payload.read_text() != expected):
        raise RuntimeError(f"Did not verify the same-process background file commit: {while_backgrounded}")
    screenshot("backgrounded")
    simulator("launch", bundle)
    resumed = wait_for_event([*stages, "active-after-background"], 45)
    if (resumed["pid"] != started["pid"] or resumed["events"][-1]["application_state"] != 0
            or payload.read_text() != expected):
        raise RuntimeError(f"Did not verify same-process foreground resume: {resumed}")
    if platform == "x86sim":
        simulator("wait-for", "Background work resumed", "--timeout", "30", timeout=40)
        foreground = json.loads(simulator("snapshot", "--json", timeout=25))
        (evidence / "foreground-tree.json").write_text(json.dumps(foreground, indent=2) + "\n")
        native = any(element.get("app") == bundle and element.get("label") == "Background work resumed"
                     and not any(element.get(key) for key in ("offscreen", "covered", "ocr"))
                     for element in foreground["elements"])
        if not native or foreground["front"][0] != bundle:
            raise RuntimeError("The resumed app label was absent from the native foreground tree")
    screenshot("resumed")
    (evidence / "result.json").write_text(json.dumps({
        "foreground_pid": resumed["pid"],
        "assertion_acquired_while_active": True,
        "commit_delay_seconds": round(delay, 3),
        "commit_while_in_background": True,
        "unchanged_pid_and_exact_payload_after_resume": True,
        "x86sim_native_foreground_verified": platform == "x86sim",
    }, indent=2) + "\n")
except Exception:
    try:
        screenshot("failure")
    except (OSError, subprocess.SubprocessError):
        pass
    raise
finally:
    for path in (observations, payload):
        if path.is_file():
            (evidence / path.name).write_bytes(path.read_bytes())
