"""Interrupt the actual slow XCTest after its started line reaches the host."""

import json
import os
from pathlib import Path
import re
import signal
import subprocess
import sys
from time import monotonic, sleep


evidence = Path(sys.argv[1])
command = sys.argv[2:]
log_path = evidence / "interrupted.log"
marker = re.compile(rb"Test Case .+testFixtureExceedsAllowance.+ started\.")
grace_seconds = int(os.environ.get("QUALIFICATION_XCTEST_INTERRUPT_GRACE_SECONDS", "45"))

report = {
    "selected_case": "testFixtureExceedsAllowance",
    "native_case_started": False,
    "signal_sent": None,
    "grace_seconds": grace_seconds,
    "exited_within_grace": False,
}

with log_path.open("wb") as log, log_path.open("rb") as observed:
    test = subprocess.Popen(command, stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
    pending = b""
    deadline = monotonic() + 540
    try:
        while monotonic() < deadline:
            if test.poll() is not None:
                raise RuntimeError(f"Test runner exited {test.returncode} before the cancellation signal")
            pending += observed.read()
            lines = pending.split(b"\n")
            pending = lines.pop()
            if any(marker.search(line) for line in lines):
                break
            sleep(0.15)
        else:
            raise TimeoutError("The selected slow XCTest did not report that it started")
        report["native_case_started"] = True
        sent_at = monotonic()
        os.killpg(test.pid, signal.SIGINT)
        report["signal_sent"] = "SIGINT"
        try:
            report["exit_code"] = test.wait(timeout=grace_seconds)
            report["exited_within_grace"] = True
        finally:
            report["seconds_after_signal"] = round(monotonic() - sent_at, 3)
    finally:
        if test.poll() is None:
            os.killpg(test.pid, signal.SIGKILL)
            report["cleanup_exit_code"] = test.wait()
        (evidence / "interruption.json").write_text(json.dumps(report, indent=2) + "\n")

if report["exit_code"] == 0 or b"** TEST SUCCEEDED **" in log_path.read_bytes():
    raise RuntimeError(f"The interrupted test was reported as success: {report}")
