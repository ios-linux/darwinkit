"""Exercise LocalAuthentication with simulated Face ID on a disposable guest."""

import json
from pathlib import Path
import subprocess
import sys
from time import monotonic, sleep


platform, device, bundle, output = sys.argv[1:]
evidence = Path(output) / "biometric"
evidence.mkdir(parents=True, exist_ok=True)


def simulator(command, *arguments):
    if platform == "macos":
        argv = ["xcrun", "simctl", command, device, *arguments]
    else:
        argv = ["x86sim", "--phone", device, command, *arguments]
    result = subprocess.run(argv, text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=40)
    with (evidence / "commands.log").open("a") as log:
        log.write(" ".join(argv) + "\n" + result.stdout)
    result.check_returncode()
    return result.stdout.strip()


def simulate_face_id(action):
    if platform == "x86sim":
        simulator("biometric", action, "face")
    elif action == "match":
        simulator("spawn", "notifyutil", "-p", "com.apple.BiometricKit_Sim.pearl.match")
    else:
        notification = "com.apple.BiometricKit.enrollmentChanged"
        simulator("spawn", "notifyutil", "-s", notification, "1" if action == "enroll" else "0",
                  "-p", notification)
        simulator("spawn", "notifyutil", "-g", notification)


def screenshot(name):
    path = str(evidence / f"{name}.png")
    if platform == "macos":
        simulator("io", "screenshot", path)
    else:
        simulator("screenshot", path)


def read_state(name, seconds=25):
    path = data / f"biometric-{name}.json"
    deadline = monotonic() + seconds
    while monotonic() < deadline:
        if path.is_file():
            return json.loads(path.read_text())
        sleep(0.2)
    raise TimeoutError(f"The app did not report the Face ID {name} observation")


controls = {"unavailable": "unobserved", "reject": "not-exercised", "match": "unobserved"}
data = None
try:
    simulate_face_id("unenroll")
    simulator("launch", bundle)
    data = Path(simulator("get_app_container", bundle, "data")) / "Documents"
    unenrolled = read_state("available")
    (evidence / "unenrolled.json").write_text(json.dumps(unenrolled, indent=2) + "\n")
    assert not unenrolled["available"] and unenrolled["error_code"] == -7, unenrolled
    assert not (data / "biometric-requested.json").is_file()
    controls["unavailable"] = "pass"
    screenshot("unenrolled")
    simulate_face_id("enroll")

    for attempt in range(1, 4):
        simulator("terminate", bundle)
        for path in data.glob("biometric-*.json"):
            path.unlink()
        simulator("launch", bundle)
        enrolled = read_state("available")
        (evidence / "enrolled.json").write_text(json.dumps(enrolled, indent=2) + "\n")
        assert enrolled["available"] and enrolled["biometry_type"] == 2, enrolled
        read_state("requested")
        started = monotonic()
        screenshot(f"pending-{attempt}")
        for _ in range(3):
            simulate_face_id("match")
            try:
                result = read_state("result", 3)
            except TimeoutError:
                continue
            break
        else:
            raise TimeoutError("The simulated match did not produce an authentication callback")
        (evidence / f"match-{attempt}.json").write_text(json.dumps({
            **result, "seconds_from_request_observed": round(monotonic() - started, 4),
        }, indent=2) + "\n")
        if result["matched"]:
            controls["match"] = "pass"
            screenshot("matched")
            break
        if result["error_code"] not in (-4, -1000):
            raise RuntimeError(f"Face ID callback failed with {result}")
    else:
        raise RuntimeError("The simulator could not activate biometric UI in three attempts")
except Exception:
    try:
        screenshot("failure")
    except (OSError, subprocess.SubprocessError):
        pass
    raise
finally:
    (evidence / "disposition.json").write_text(json.dumps({
        "scope": "simulator-probe", "bundle": bundle, "controls": controls,
        "hardware_secure_enclave": "physical-device-external",
    }, indent=2) + "\n")
    if data is not None:
        for path in data.glob("biometric-*.json"):
            (evidence / path.name).write_bytes(path.read_bytes())
    simulate_face_id("unenroll")
