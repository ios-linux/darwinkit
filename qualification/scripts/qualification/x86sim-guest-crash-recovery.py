"""Interrupt the qualification guest's own launchd_sim and verify a supported restart."""

import hashlib
import json
import os
from pathlib import Path
from select import POLLIN, poll
import signal
import subprocess
import sys
from time import monotonic


def main(device, evidence):
    if os.environ.get("GITHUB_ACTIONS") != "true" or device != "qualification":
        raise RuntimeError("This workload requires the hosted synthetic qualification device")

    bundle = "org.ioslinuxqualification.reference"
    cli = ["x86sim", "--phone", device]
    evidence.mkdir(parents=True, exist_ok=True)
    data_root = Path(os.environ["X86SIM_DATA"])
    runtime = os.environ["QUALIFICATION_IOS_RUNTIME_DIR"]
    expected_launchd = data_root / "runtimes" / runtime / "RuntimeRoot/sbin/launchd_sim"
    boot_env = {**os.environ, "X86SIM_NO_AUTO_AOT": "1", "A64_BOOTWATCH": "0"}
    boot_env.pop("SIMFB_RING", None)
    boot_env.pop("SIMFB_RING_LINUX", None)

    def write(name, document):
        (evidence / name).write_text(json.dumps(document, indent=2) + "\n")

    def command(*args, timeout=35):
        return subprocess.check_output([*cli, *args], text=True, timeout=timeout)

    def launchd():
        current = json.loads(command("ps", "--json"))
        if current["schema"] != 1 or current["phone"] != device:
            raise RuntimeError("Unexpected process listing identity")
        process, = (p for p in current["processes"] if p["name"] == "launchd_sim")
        fields = {key: process[key] for key in ("name", "path", "pid", "host_pid")}
        if Path(fields["path"]) != expected_launchd or min(fields["pid"], fields["host_pid"]) <= 1:
            raise RuntimeError("The process does not match the selected iOS runtime")
        return fields

    def lifecycle(log_name, *args, timeout):
        started = monotonic()
        with (evidence / log_name).open("w") as log:
            subprocess.run(["x86sim", *args], env=boot_env, stdout=log,
                           stderr=subprocess.STDOUT, timeout=timeout, check=True)
        return round(monotonic() - started, 3)

    def native_counter(count, filename):
        label = f"Qualification count: {count}"
        command("wait-for", label, "--timeout", "45", timeout=55)
        observed = json.loads(command("snapshot", "--json"))
        write(filename, observed)
        if observed["front"][:1] != [bundle] or not any(
            node.get("app") == bundle and node.get("label") == label
            and node.get("id") == "qualification-count"
            and not any(node.get(flag) for flag in ("ocr", "covered", "offscreen"))
            for node in observed["elements"]
        ):
            raise RuntimeError("The synthetic app did not expose the expected native counter")

    identity = Path(command("device", "path", device).strip())
    if identity != data_root / "var" / f"device-a64-{device}":
        raise RuntimeError("Unexpected host path for the synthetic device")
    container = Path(command("get_app_container", bundle, "data").strip())
    state = container / "Documents/qualification-state.txt"
    if not container.resolve().is_relative_to(identity.resolve()) or state.read_bytes() != b"incremented\n":
        raise RuntimeError("The guest does not have the expected previously committed UIKit state")
    committed = state.read_bytes()
    native_counter(1, "before-native-tree.json")

    original = launchd()
    write("before-launchd.json", original)
    pid = original["host_pid"]
    handle = os.pidfd_open(pid)
    try:
        uid = next(line for line in Path(f"/proc/{pid}/status").read_text().splitlines() if line.startswith("Uid:"))
        if int(uid.split()[1]) != os.getuid() or launchd() != original:
            raise RuntimeError("The launchd process no longer matches the hosted user and guest")
        stopped = poll()
        stopped.register(handle, POLLIN)
        started = monotonic()
        signal.pidfd_send_signal(handle, signal.SIGKILL)
        if not stopped.poll(15_000):
            raise RuntimeError("The selected launchd process did not exit after SIGKILL")
        write("fault.json", {
            "signal": "SIGKILL", "old_host_pid": pid,
            "seconds_to_process_exit": round(monotonic() - started, 3),
        })
    finally:
        os.close(handle)

    stop_seconds = lifecycle("cleanup.log", "stop", device, timeout=120)
    boot_seconds = lifecycle("restart.log", "start", device, "--wait", "120", timeout=180)
    home = monotonic()
    command("wait", "home", "600", timeout=620)
    home_seconds = round(monotonic() - home, 3)
    recovered_at = monotonic()
    replacement = launchd()
    write("replacement-launchd.json", replacement)
    if replacement["host_pid"] == pid or Path(command("device", "path", device).strip()) != identity:
        raise RuntimeError("A new launchd did not start for the original device")
    command("launch", bundle, timeout=60)
    recovered_container = Path(command("get_app_container", bundle, "data").strip())
    if recovered_container != container or state.read_bytes() != committed:
        raise RuntimeError("The original app container or committed data changed")
    native_counter(0, "after-launch-native-tree.json")
    command("tap", "button:Increment")
    native_counter(1, "after-tap-native-tree.json")
    interaction_seconds = round(monotonic() - recovered_at, 3)
    command("screenshot", str(evidence / "recovered.png"))
    write("result.json", {
        "new_host_pid": replacement["host_pid"],
        "stop_cleanup_seconds": stop_seconds, "restart_command_seconds": boot_seconds,
        "home_wait_seconds": home_seconds, "launch_and_native_tap_seconds": interaction_seconds,
        "same_device_and_data_container": True,
        "preserved_state_sha256": hashlib.sha256(committed).hexdigest(),
        "native_count_after_relaunch_and_tap": [0, 1],
    })


if __name__ == "__main__":
    main(sys.argv[1], Path(sys.argv[2]))
