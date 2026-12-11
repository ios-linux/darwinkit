"""Interrupt one hosted runtime transfer and verify x86Sim's normal resume path."""

import json
import os
from pathlib import Path
import plistlib
import re
import signal
import subprocess
import sys
from time import monotonic, sleep


def require(condition, detail):
    if not condition:
        raise RuntimeError(detail)


def stop_transfer(process):
    try:
        os.killpg(process.pid, signal.SIGTERM)
    except ProcessLookupError:
        return process.wait()
    try:
        return process.wait(timeout=10)
    except subprocess.TimeoutExpired:
        os.killpg(process.pid, signal.SIGKILL)
        process.wait()
        raise RuntimeError("The test transfer group did not stop on SIGTERM")


def main(evidence, build):
    require(build == "24B8117", f"Unexpected recovery fixture build {build}")
    runtime = Path(os.environ["X86SIM_DATA"]) / "runtimes" / f"ios-27.2-{build}-arm64"
    archive = runtime / "download" / "runtime.aar"
    root = runtime / "RuntimeRoot"
    require(not archive.exists() and not root.exists(), "Expected a clean runtime download")

    destination = evidence / "runtime-download-recovery.json"
    started = monotonic()
    with (evidence / "runtime-fetch-interrupted.txt").open("w") as log:
        process = subprocess.Popen(
            ["x86sim", "runtime", "fetch", build], stdout=log, stderr=subprocess.STDOUT,
            start_new_session=True,
        )
        threshold = 384 * 1024 * 1024
        try:
            while monotonic() - started < 100:
                require(process.poll() is None, "Initial runtime fetch exited before the fault was injected")
                if archive.is_file() and archive.stat().st_size >= threshold:
                    result = stop_transfer(process)
                    break
                sleep(0.10)
            else:
                raise RuntimeError("Did not observe the first 384 MiB of the iOS runtime")
        finally:
            if process.poll() is None:
                stop_transfer(process)

    partial_bytes = archive.stat().st_size
    require(result == -signal.SIGTERM and partial_bytes >= threshold and not root.exists(),
            "Expected SIGTERM during transfer and a partial archive without an installed runtime")
    verdict = {"build": build, "injected_signal": "SIGTERM", "initial_status": result,
               "partial_archive_bytes": partial_bytes,
               "seconds_until_interruption": round(monotonic() - started, 3)}
    destination.write_text(json.dumps(verdict, indent=2) + "\n")

    started = monotonic()
    subprocess.run(
        ["bash", "scripts/qualification/x86sim-fetch-runtime.sh", str(evidence), build], check=True
    )
    transfer_log = (evidence / "runtime-fetch.txt").read_text()
    offsets = [int(value) for value in re.findall(r"Resuming transfer from byte position (\d+)", transfer_log)]
    require(bool(offsets) and offsets[0] == partial_bytes,
            f"Resume offsets {offsets} do not start at the measured partial length {partial_bytes}")
    with (root / "System/Library/CoreServices/SystemVersion.plist").open("rb") as metadata:
        installed = plistlib.load(metadata)
    require(installed["ProductBuildVersion"] == build, "Recovered runtime has the wrong build")
    require(not archive.exists(), "Upstream left the completed runtime archive after extraction")
    verdict.update({"resume_offsets_bytes": offsets, "installed_build": installed["ProductBuildVersion"],
                    "resume_to_installed_seconds": round(monotonic() - started, 3), "archive_removed": True})
    destination.write_text(json.dumps(verdict, indent=2) + "\n")


if __name__ == "__main__":
    main(Path(sys.argv[1]), sys.argv[2])
