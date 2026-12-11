"""Renew the pinned Actions hold lease while the owner and session remain live."""

import json
import os
from pathlib import Path
import sys
from time import monotonic, sleep


control = Path(sys.argv[1])
owner, server = map(int, sys.argv[2:4])
output = Path(sys.argv[4])
started = previous = monotonic()
with output.open("w") as trace:
    while not (control / "stop").exists():
        try:
            os.kill(owner, 0)
            os.kill(server, 0)
        except ProcessLookupError:
            break
        (control / "hold-heartbeat").touch()
        now = monotonic()
        trace.write(json.dumps({"elapsed_seconds": round(now - started, 3),
                                "interval_seconds": round(now - previous, 3)}) + "\n")
        trace.flush()
        previous = now
        sleep(3)
