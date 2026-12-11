"""Release a verified orphan from an already stopped qualification guest."""

import os
from pathlib import Path
import signal
import sys

device = Path(sys.argv[1]).resolve()
matching = []
for process in Path("/proc").iterdir():
    if not process.name.isdecimal():
        continue
    try:
        environment = (process / "environ").read_bytes().split(b"\0")
        name = next(value.removeprefix(b"A64_DEVICE=") for value in environment if value.startswith(b"A64_DEVICE="))
        path = Path(os.fsdecode(name))
        if not path.is_absolute():
            path = (process / "cwd").resolve(strict=True) / path
        if path.resolve() == device:
            status = (process / "status").read_text().splitlines()
            summary = ", ".join(row for row in status if row.startswith(("Name:", "State:", "PPid:")))
            print(f"remaining_device_process pid={process.name}, {summary}")
            matching.append(process)
    except (OSError, StopIteration):
        continue

if len(matching) != 1:
    sys.exit(1)
process, = matching
try:
    handle = os.pidfd_open(int(process.name))
except ProcessLookupError:
    sys.exit(0)
try:
    status = dict(row.split(":", 1) for row in (process / "status").read_text().splitlines())
    if (status["Name"].strip() != "sleep" or status["PPid"].strip() != "1"
            or process.stat().st_uid != os.getuid()
            or f"A64_DEVICE={device}".encode() not in (process / "environ").read_bytes().split(b"\0")):
        sys.exit(1)
    signal.pidfd_send_signal(handle, signal.SIGTERM)
    print(f"released_orphan_sleep_pid={process.name}")
except (FileNotFoundError, ProcessLookupError):
    pass
finally:
    os.close(handle)
