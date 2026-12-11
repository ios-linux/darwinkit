#!/usr/bin/env python3
"""Interrupt x86Sim while it stages the original UIKit fixture, then retry."""

import hashlib
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import time


def digest(path):
    with path.open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


def app_state(sim, bundle):
    output = subprocess.check_output(
        [*sim, "app-state", bundle, "--json"], text=True, timeout=30
    )
    envelope = json.loads(output)
    state, = envelope["apps"]
    if envelope["schema"] != 1 or envelope["phone"] != sim[-1] or state["bundle_id"] != bundle:
        raise RuntimeError("Unexpected application identity")
    return {key: state[key] for key in ("installed", "running")}


def interrupted_copy(command, normal_env, app, stage, executable, log, observations):
    staged_app = stage / app.name
    marker = staged_app / ".qualification-copy-interrupted"
    with tempfile.TemporaryDirectory(prefix="qualification-install-") as folder:
        shim = Path(folder) / "cp"
        shim.write_text(
            """#!/usr/bin/env bash
set -euo pipefail
if [[ $# == 3 && "$1" == -a && "$2" == "$QUALIFICATION_INSTALL_SOURCE" &&
      "$(realpath -- "$3")" == "$QUALIFICATION_INSTALL_STAGE" ]]; then
  mkdir "$3/Qualification.app"
  "$QUALIFICATION_REAL_CP" -a "$2/Info.plist" "$3/Qualification.app/Info.plist"
  touch "$3/Qualification.app/.qualification-copy-interrupted"
  exec sleep 90
fi
exec "$QUALIFICATION_REAL_CP" "$@"
""",
            encoding="utf-8",
        )
        shim.chmod(0o700)
        env = {
            **normal_env,
            "PATH": folder + os.pathsep + normal_env["PATH"],
            "QUALIFICATION_INSTALL_SOURCE": str(app),
            "QUALIFICATION_INSTALL_STAGE": str(stage.resolve()),
            "QUALIFICATION_REAL_CP": shutil.which("cp"),
        }
        started = time.monotonic()
        process = subprocess.Popen(
            command, env=env, stdout=log, stderr=subprocess.STDOUT, start_new_session=True
        )
        try:
            while not marker.is_file():
                if process.poll() is not None or time.monotonic() - started > 45:
                    raise RuntimeError("The installer did not reach the staging checkpoint")
                time.sleep(0.05)
            if digest(staged_app / "Info.plist") != digest(app / "Info.plist"):
                raise RuntimeError("The staged plist differs from the original")
            if (staged_app / executable).exists() or process.poll() is not None:
                raise RuntimeError("The installer passed the staging checkpoint")
            observations["seconds_to_partial_copy"] = round(time.monotonic() - started, 3)
            os.killpg(process.pid, signal.SIGTERM)
            observations["interrupted_exit"] = process.wait(timeout=10)
        finally:
            if process.poll() is None:
                os.killpg(process.pid, signal.SIGKILL)
                process.wait(timeout=10)
        if observations["interrupted_exit"] != -signal.SIGTERM or not marker.is_file():
            raise RuntimeError("SIGTERM did not leave an interrupted copy")
    return marker


def main(device, app, bundle, output):
    app = Path(app).resolve(strict=True)
    output = Path(output)
    data = Path(os.environ["X86SIM_DATA"]) / f"var/device-a64-{device}/data"
    stage = data / "tmp/x86sim-install"
    guest_log = data / "var/log/x86sim-openurl.log"
    sim = ["x86sim", "--phone", device]
    command = [*sim, "install", str(app)]
    env = {**os.environ, "X86SIM_APP_AOT": "0"}
    executable = "Qualification"
    observations = {"bundle": bundle, "interruption_phase": "host-staging-before-install-request"}
    not_installed = {"installed": False, "running": False}
    try:
        with (output / "install-recovery.log").open("w", encoding="utf-8") as log:
            observations["before"] = app_state(sim, bundle)
            if observations["before"] != not_installed or (stage / app.name).exists():
                raise RuntimeError("Expected a fresh guest without a staged or installed fixture")
            offset = guest_log.stat().st_size if guest_log.exists() else 0
            marker = interrupted_copy(command, env, app, stage, executable, log, observations)
            if guest_log.exists():
                with guest_log.open("rb") as source:
                    source.seek(offset)
                    if app.name.encode() in source.read():
                        raise RuntimeError("The interrupted attempt reached the guest installer")
            observations["after_interruption"] = app_state(sim, bundle)
            if observations["after_interruption"] != not_installed:
                raise RuntimeError("A partial app appeared in the installed app list")

            started = time.monotonic()
            subprocess.run(
                command, env=env, stdout=log, stderr=subprocess.STDOUT, check=True, timeout=150
            )
            observations["retry_seconds"] = round(time.monotonic() - started, 3)
            observations["after_retry"] = app_state(sim, bundle)
            if observations["after_retry"] != {"installed": True, "running": False} or marker.exists():
                raise RuntimeError("The regular install did not replace the staged copy")
            installed = subprocess.check_output(
                [*sim, "get_app_container", bundle, "app"], text=True, timeout=30
            ).strip()
            observations["original_executable_sha256"] = digest(app / executable)
            observations["installed_executable_sha256"] = digest(Path(installed) / executable)
            if observations["installed_executable_sha256"] != observations["original_executable_sha256"]:
                raise RuntimeError("The installed executable differs from the original")
            observations["staging_recovery_verified"] = True
    finally:
        (output / "install-recovery.json").write_text(
            json.dumps(observations, indent=2) + "\n", encoding="utf-8"
        )


if __name__ == "__main__":
    main(*sys.argv[1:])
