"""Run an isolated same-host Multipeer Connectivity exchange in two iOS guests."""

import json
import os
from pathlib import Path
import secrets
import subprocess
import sys
from time import monotonic, sleep


backend, host, guest, bundle, output, *containers = sys.argv[1:]
assert backend in {"macos", "x86sim"} and host != guest
evidence = Path(output)
room = secrets.token_hex(16)
devices = {"host": host, "join": guest}


def simulator(device, *arguments, env=None, timeout=35):
    if backend == "macos":
        command = ["xcrun", "simctl", arguments[0], device, *arguments[1:]]
    else:
        command = ["x86sim", "--phone", device, *arguments]
    role = "host" if device == host else "join"
    with (evidence / f"multipeer-{role}-commands.log").open("a") as log:
        log.write(f"{arguments[0]}\n")
        log.flush()
        try:
            result = subprocess.run(command, text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                                    env=env, timeout=timeout)
        except subprocess.TimeoutExpired as error:
            partial = (error.stdout or b"").decode(errors="replace")
            log.write(f"{partial}\ntimeout_seconds={timeout}\n")
            raise
        log.write(f"{result.stdout}\nexit={result.returncode}\n")
        result.check_returncode()
    return result.stdout.strip()


def launch(role):
    device = devices[role]
    flags = []
    environment = {**os.environ}
    settings = {"QUALIFICATION_MULTIPEER_ROLE": role, "QUALIFICATION_MULTIPEER_ROOM": room}
    if backend == "macos":
        environment.update({f"SIMCTL_CHILD_{key}": value for key, value in settings.items()})
        environment["SIMCTL_CHILD_QUALIFICATION_MULTIPEER_WAIT_FOR_START"] = "1"
    else:
        for key, value in settings.items():
            flags.extend(("--env", f"{key}={value}"))
    if backend == "x86sim":
        simulator(device, "launch", "--terminate-running-process", *flags, bundle, env=environment, timeout=55)
        return

    # A slow LaunchServices request can finish after the CLI returns an error.
    for attempt in (1, 2):
        try:
            simulator(device, "launch", bundle, env=environment, timeout=100)
            return
        except (subprocess.CalledProcessError, subprocess.TimeoutExpired):
            for _ in range(12):
                if read(role):
                    return
                sleep(0.5)
            if attempt == 2:
                raise


def read(role):
    marker = paths[role]
    return json.loads(marker.read_text()) if marker.is_file() else None


def wait_for_first_event(role):
    deadline = monotonic() + 75
    while monotonic() < deadline:
        record = read(role)
        if record:
            return record["events"][0]["event"]
        sleep(0.5)
    raise RuntimeError(f"The {role} started without publishing an application observation")


def record_host_capacity(stage):
    with (evidence / f"macos-capacity-{stage}.txt").open("w") as log:
        for command in (["uptime"], ["sysctl", "hw.ncpu", "hw.memsize"], ["vm_stat"]):
            try:
                subprocess.run(command, stdout=log, stderr=subprocess.STDOUT, timeout=8)
            except subprocess.TimeoutExpired:
                log.write(f"{command[0]} timed out\n")


if not containers:
    containers = [simulator(device, "get_app_container", bundle, "data") for device in devices.values()]
paths = {role: Path(container) / "Documents" / "multipeer-result.json"
         for role, container in zip(devices, containers, strict=True)}
assert paths["host"] != paths["join"], "Guests share the same data container"
start_files = {role: path.with_name("multipeer-start.txt") for role, path in paths.items()}
for path in paths.values():
    path.unlink(missing_ok=True)
for path in start_files.values():
    path.unlink(missing_ok=True)

try:
    if backend == "macos":
        record_host_capacity("before-host")
    launch("host")
    first_event = wait_for_first_event("host")
    if backend == "macos":
        assert first_event == "ready-for-discovery", first_event
        (evidence / "macos-host-ready-before-peer.json").write_text(json.dumps(read("host"), indent=2) + "\n")
        record_host_capacity("before-peer")
        simulator(guest, "boot", timeout=150)
        simulator(guest, "bootstatus", "-b", timeout=360)
        record_host_capacity("after-peer-boot")
    launch("join")
    if backend == "macos":
        first_event = wait_for_first_event("join")
        assert first_event == "ready-for-discovery", first_event
        for path in start_files.values():
            path.write_text(room)
    deadline = monotonic() + 100
    while monotonic() < deadline:
        if all((read(role) or {}).get("terminal") for role in devices):
            break
        sleep(0.5)
finally:
    for role, device in devices.items():
        record = read(role)
        if record:
            (evidence / f"multipeer-{role}.json").write_text(json.dumps(record, indent=2) + "\n")
        try:
            screenshot = str(evidence / f"multipeer-{role}.png")
            arguments = ("io", "screenshot", screenshot) if backend == "macos" else ("screenshot", screenshot)
            simulator(device, *arguments, timeout=12)
        except (subprocess.CalledProcessError, subprocess.TimeoutExpired) as error:
            print(f"{role} screenshot unavailable: {error}")

expectations = {
    "host": ["advertising-requested", "invitation-accepted", "connected", "received:room-request:1",
             "sent:room-state:8", "received:room-ack:8", "sent:room-confirmed:8", "passed"],
    "join": ["browse-requested", "host-discovered", "invited-host", "connected", "sent:room-request:1",
             "received:room-state:8", "sent:room-ack:8", "received:room-confirmed:8", "passed"],
}
for role, expected in expectations.items():
    observed = read(role) or {}
    events = [event["event"] for event in observed.get("events", [])]
    print(f"{role}: {', '.join(events)}")
    payload_events = [event for event in events if event.startswith(("sent:", "received:"))]
    expected_payloads = [event for event in expected if event.startswith(("sent:", "received:"))]
    ordered = iter(events)
    if not (observed.get("terminal") is True and observed.get("role") == role
            and payload_events == expected_payloads and events[-1:] == ["passed"] and all(event in ordered for event in expected)):
        raise RuntimeError(f"The {role} did not complete the checked Multipeer exchange")
