"""Verify native delivery of a local notification and a simulator-injected push."""

import json
import os
from pathlib import Path
import subprocess
import sys
from time import monotonic, sleep


platform, device, bundle, output = sys.argv[1:]
request_first = platform == "macos" and os.environ.get("REFERENCE_NOTIFICATION_REQUEST_FIRST") == "true"
evidence = Path(output) / "notifications"
evidence.mkdir(parents=True, exist_ok=True)


def simulator(command, *arguments, timeout=45):
    if platform == "macos":
        argv = ["xcrun", "simctl", command, device, *arguments]
    else:
        argv = ["x86sim", "--phone", device, command, *arguments]
    with (evidence / "commands.log").open("a") as log:
        log.write(" ".join(argv) + "\n")
        try:
            result = subprocess.run(argv, text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                                    timeout=timeout)
        except subprocess.TimeoutExpired as error:
            if error.stdout:
                log.write(error.stdout.decode(errors="replace") if isinstance(error.stdout, bytes) else error.stdout)
            log.write(f"{command} timeout after {timeout} seconds\n")
            raise
        log.write(result.stdout)
    result.check_returncode()
    return result.stdout.strip()


def screenshot(name):
    path = str(evidence / f"{name}.png")
    if platform == "macos":
        simulator("io", "screenshot", path)
    else:
        simulator("screenshot", path)


def read_state(name, seconds=45):
    path = data / f"notification-{name}.json"
    deadline = monotonic() + seconds
    while monotonic() < deadline:
        if path.is_file():
            return json.loads(path.read_text())
        sleep(0.2)
    raise TimeoutError(f"The original app did not record the {name} notification stage")


data = None
try:
    data = Path(simulator("get_app_container", bundle, "data")) / "Documents"
    started = monotonic()
    simulator("launch", bundle, timeout=120 if platform == "macos" else 45)
    read_state("start")
    authorization_deadline = monotonic() + 90
    request = read_state("authorization-request", authorization_deadline - monotonic())
    assert request == {"prior_settings_observed": not request_first}, request
    callback = read_state("authorization-callback", authorization_deadline - monotonic())
    assert callback == {"granted": True, "error": ""}, callback
    authorization = read_state("authorization", authorization_deadline - monotonic())
    expected = {"after": 3, "granted": True, "error": ""}
    if not request_first:
        expected["before"] = 0
    assert authorization == expected, authorization
    assert read_state("local-schedule") == {"error": ""}
    local = read_state("local")
    local_delivery_seconds = monotonic() - started
    assert local == {"title": "Qualification local", "body": "Synthetic local notification", "remote": False,
                     "trigger": "none", "nonce": "qualification-local-001"}, local
    screenshot("local")
    assert not (data / "notification-push.json").exists()

    payload = evidence / "fixture-push.apns"
    title, body, nonce = "Qualification push", "Synthetic simulator push", "qualification-push-002"
    payload.write_text(json.dumps({"aps": {"alert": {"title": title, "body": body}}, "nonce": nonce}) + "\n")
    started = monotonic()
    simulator("push", bundle, str(payload))
    remote = read_state("push")
    push_delivery_seconds = monotonic() - started
    assert remote == {"title": title, "body": body, "remote": True, "trigger": "UNPushNotificationTrigger",
                      "nonce": nonce}, remote
    (evidence / "timings.json").write_text(json.dumps({
        "local_from_launch_seconds": round(local_delivery_seconds, 4),
        "push_from_injection_seconds": round(push_delivery_seconds, 4),
    }, indent=2) + "\n")
    screenshot("push")
except Exception:
    try:
        screenshot("failure")
    except (OSError, subprocess.SubprocessError):
        pass
    if platform == "macos":
        for command, args in (
            ("notification-daemons", ["launchctl", "list"]),
            ("notification-unified-log", ["log", "show", "--last", "3m", "--style", "compact", "--predicate",
                                         'process == "usernotificationsd" OR process == "Qualification"']),
        ):
            try:
                result = subprocess.run(["xcrun", "simctl", "spawn", device, *args], text=True,
                                        stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=20)
                lines = result.stdout.splitlines()
                if command == "notification-daemons":
                    lines = [line for line in lines if "notif" in line.lower() or "apsd" in line.lower()]
                (evidence / f"{command}.log").write_text("\n".join(lines[-200:]) + "\n")
            except (OSError, subprocess.SubprocessError) as error:
                (evidence / f"{command}.log").write_text(f"{type(error).__name__}\n")
    raise
finally:
    if data is not None:
        marker = data / "qualification.txt"
        if marker.is_file():
            (evidence / "app-marker.txt").write_bytes(marker.read_bytes())
        for path in data.glob("notification-*.json"):
            (evidence / path.name).write_bytes(path.read_bytes())
