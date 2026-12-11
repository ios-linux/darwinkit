"""Own the control files, credentials and lifetime of local UITA sessions."""

from contextlib import ExitStack, contextmanager
import hashlib
import json
import os
from pathlib import Path
import secrets
import signal
import subprocess
import sys
from tempfile import TemporaryDirectory
from threading import Event, Thread
from time import monotonic, sleep
from urllib.parse import urlsplit


@contextmanager
def server(upstream, control, log_path, state, *, settings=None, cancelled=lambda: False):
    control.mkdir(mode=0o700)
    token = secrets.token_hex(32)
    with os.fdopen(os.open(control / "token", os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "w") as file:
        file.write(token + "\n")
    env = {
        **os.environ,
        **(settings or {}),
        "UITA_STATE_DIR": str(state),
        "UI_TEST_TOKEN_SHA256": hashlib.sha256(token.encode()).hexdigest(),
        "UI_TEST_ORIGIN_PORT": "0",
    }
    stop_heartbeat = Event()

    def renew_hold():
        while not stop_heartbeat.is_set():
            (control / "hold-heartbeat").touch()
            for _ in range(20):
                if stop_heartbeat.wait(0.25):
                    return
                if cancelled():
                    (control / "stop").touch()
                    return

    with log_path.open("w", encoding="utf-8") as log:
        process = subprocess.Popen(
            [sys.executable, "-u", str(upstream / "session.py"), str(control)],
            env=env, stdout=log, stderr=subprocess.STDOUT, start_new_session=True,
        )
        heartbeat = Thread(target=renew_hold, daemon=True)
        heartbeat.start()
        try:
            connection = control / "connection.json"
            deadline = monotonic() + 135
            while not connection.is_file():
                if cancelled():
                    raise InterruptedError("Lease startup cancelled")
                if process.poll() is not None or monotonic() >= deadline:
                    raise RuntimeError("The owned automation server did not publish a connection")
                sleep(0.25)
            metadata = json.loads(connection.read_text())
            if metadata["transport"] != "local" or urlsplit(metadata["url"]).hostname != "127.0.0.1":
                raise RuntimeError("The hosted recovery fixture requires a loopback session")
            yield process, metadata
        finally:
            stop_heartbeat.set()
            heartbeat.join(timeout=5)
            (control / "stop").touch()
            try:
                process.wait(timeout=15)
            except subprocess.TimeoutExpired:
                os.killpg(process.pid, signal.SIGKILL)
                process.wait(timeout=5)
                raise


@contextmanager
def leased_session(upstream, root, state, settings, cancelled):
    """Keep the token, subprocess temporaries and connection in one owned directory."""
    with TemporaryDirectory(dir=root, prefix="lease-") as directory:
        work = Path(directory)
        control = work / "control"
        with server(upstream, control, work / "server.log", state,
                    settings={**settings, "TMPDIR": directory}, cancelled=cancelled) as (process, metadata):
            yield control, process, metadata


@contextmanager
def cancellation():
    """Defer interruption to checkpoints so signals cannot split spawn and registration."""
    interrupted = Event()

    def stop(signum, frame):
        interrupted.set()

    previous = {sig: signal.signal(sig, stop) for sig in (signal.SIGINT, signal.SIGTERM)}
    try:
        yield interrupted.is_set
        if interrupted.is_set():
            raise InterruptedError("Lease group cancelled")
    finally:
        for sig, handler in previous.items():
            signal.signal(sig, handler)


@contextmanager
def lease_group(upstream, root, state, settings, cancelled):
    """Acquire independent sessions and unwind earlier acquisitions if any startup fails."""
    with ExitStack() as stack:
        leases = []
        for env in settings:
            if cancelled():
                raise InterruptedError("Lease group cancelled")
            leases.append(stack.enter_context(leased_session(upstream, root, state, env, cancelled)))
        yield leases
