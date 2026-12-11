"""Check fresh Core Location callbacks and permission denial on a booted simulator."""

import json
from pathlib import Path
import subprocess
import sys
from time import monotonic, sleep

platform, device, bundle, output = sys.argv[1:]
evidence = Path(output) / "location"
evidence.mkdir(parents=True, exist_ok=True)
log = evidence / "commands.log"


def simulator(command, *arguments):
    if platform == "macos":
        argv = ["xcrun", "simctl", command, device, *arguments]
    else:
        argv = ["x86sim", "--phone", device, command, *arguments]
    result = subprocess.run(argv, text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=50)
    with log.open("a") as stream:
        stream.write(" ".join(argv) + "\n" + result.stdout)
    result.check_returncode()
    return result.stdout.strip()


def screenshot(name):
    path = str(evidence / f"{name}.png")
    if platform == "macos":
        simulator("io", "screenshot", path)
    else:
        simulator("screenshot", path)


def wait_for_json(path, condition):
    deadline = monotonic() + 35
    while monotonic() < deadline:
        if path.is_file():
            observed = json.loads(path.read_text())
            if condition(observed):
                return observed
        sleep(0.2)
    raise RuntimeError(f"{path.name} did not reach the expected app-reported state")


simulator("privacy", "revoke", "location", bundle)
simulator("location", "set", "37.4200,-122.0800")
simulator("launch", bundle)
data = Path(simulator("get_app_container", bundle, "data")) / "Documents"
authorization = data / "qualification-location-authorization.json"
location = data / "qualification-location.json"
error = data / "qualification-location-error.json"
try:
    denied = wait_for_json(authorization, lambda value: value["status"] == 2)
    sleep(3)
    if location.exists():
        raise RuntimeError("Core Location returned coordinates to the app with permission denied")
    (evidence / "denied.json").write_text(json.dumps(denied, indent=2) + "\n")
    screenshot("denied")

    simulator("terminate", bundle)
    simulator("privacy", "grant", "location", bundle)
    for path in (authorization, location, error):
        path.unlink(missing_ok=True)
    simulator("launch", bundle)
    allowed = wait_for_json(authorization, lambda value: value["status"] in (3, 4))
    (evidence / "authorized.json").write_text(json.dumps(allowed, indent=2) + "\n")
    observations = []
    for latitude, longitude in ((37.4200, -122.0800), (37.4300, -122.0700)):
        started = monotonic()
        simulator("location", "set", f"{latitude:.4f},{longitude:.4f}")
        coordinate = wait_for_json(location, lambda value:
            abs(value["latitude"] - latitude) < 0.00001 and abs(value["longitude"] - longitude) < 0.00001)
        observations.append({"requested": [latitude, longitude], "observed": coordinate,
                             "observed_after_seconds": round(monotonic() - started, 4)})
        (evidence / "coordinates.json").write_text(json.dumps(observations, indent=2) + "\n")
        screenshot(f"location-{len(observations)}")
finally:
    for path in (authorization, location, error):
        if path.is_file():
            (evidence / path.name).write_bytes(path.read_bytes())
    try:
        simulator("location", "clear")
    except (OSError, subprocess.SubprocessError):
        pass
