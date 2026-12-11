"""Read-only probes for the dedicated Veyra acceptance phone."""

from array import array
from contextlib import closing, contextmanager
import json
import math
import os
from pathlib import Path
import socket
import sqlite3
import stat
import struct
import sys
import tempfile
import time


ROOM_PATH = Path("Library/Application Support/Veyra/veyra.db")
ROOM_TABLES = ("playlists", "playlist_entries", "playlist_members", "media", "settings",
               "first_result_receipts", "execution_bindings", "occurrence_checkpoints",
               "downloads", "offline_assets", "materialization_receipts", "room_master_table")
MAX_ROOM_BYTES = 64 * 1024 * 1024
MAX_SEGMENT_BYTES = 1_048_576


class SnapshotUnavailable(Exception):
    pass


def room_path(container):
    container = container.resolve(strict=True)
    path = container / ROOM_PATH
    if path.resolve() != path:
        raise SnapshotUnavailable("unexpected-database-path")
    return path


def fingerprint(info):
    if not stat.S_ISREG(info.st_mode):
        raise SnapshotUnavailable("unexpected-file-type")
    return (info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns)


def file_stamp(path):
    try:
        return fingerprint(path.lstat())
    except FileNotFoundError:
        return None


@contextmanager
def open_regular(path):
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, "rb") as stream:
        stamp = fingerprint(os.fstat(stream.fileno()))
        yield stream, stamp


@contextmanager
def room_snapshot(path, scratch):
    """SQLite can coordinate WAL readers through SHM. Open only a private DB/WAL copy."""
    if path.resolve() != path:
        raise SnapshotUnavailable("unexpected-database-path")
    files = (path, Path(str(path) + "-wal"))
    journal = Path(str(path) + "-journal")
    stamps = [file_stamp(item) for item in files]
    if stamps[0] is None:
        raise SnapshotUnavailable("database-not-created")
    if file_stamp(journal):
        raise SnapshotUnavailable("rollback-journal-present")
    if sum(stamp[2] for stamp in stamps if stamp) > MAX_ROOM_BYTES:
        raise SnapshotUnavailable("snapshot-size-limit")
    with tempfile.TemporaryDirectory(prefix=".veyra-room.", dir=scratch) as stage:
        for item, stamp in zip(files, stamps):
            if stamp is None:
                continue
            with open_regular(item) as (source, opened), (Path(stage) / item.name).open("xb") as target:
                if opened != stamp:
                    raise SnapshotUnavailable("snapshot-changed")
                remaining = stamp[2]
                while remaining:
                    block = source.read(min(remaining, 1024 * 1024))
                    if not block:
                        raise SnapshotUnavailable("snapshot-changed")
                    target.write(block)
                    remaining -= len(block)
        if stamps != [file_stamp(item) for item in files] or file_stamp(journal):
            raise SnapshotUnavailable("snapshot-changed")
        copy = Path(stage) / path.name
        with closing(sqlite3.connect(copy.as_uri() + "?mode=ro", uri=True, timeout=0.5)) as db:
            deadline = time.monotonic() + 5
            db.set_progress_handler(lambda: int(time.monotonic() > deadline), 1000)
            db.execute("PRAGMA query_only=ON")
            db.execute("PRAGMA trusted_schema=OFF")
            yield db, stamps[0][2], stamps[1][2] if stamps[1] else 0


# Export only pairs and phase values with known semantics at the Veyra pin.
JOURNAL_OPERATIONS = {
    "APP": {"CAPTURE", "PROCESS", "INITIALIZE", "FOREGROUND", "BACKGROUND", "INACTIVE", "TERMINATE"},
    "PLAYBACK": {"STARTUP", "SEEK", "MEDIA_SOURCE"},
    "NATIVE_AUDIO": {"PLAYER_STATE", "INTERRUPTION", "ROUTE", "REMOTE", "DECODER"},
    "NETWORK": {"FEED"},
    "DOWNLOAD": {"NATIVE_TRANSFER"},
}
JOURNAL_PHASES = {
    "ENABLED", "DISABLED", "SELECTION", "SOURCE_READY", "ENGINE_READY", "PLAYING",
    "SUPERSEDED", "OS_MEDIA_COMMAND", "TRANSIENT_BEGAN", "TRANSIENT_ENDED",
    "OUTPUT_REMOVED", "MEDIA_SERVICES_RESET", "PERMANENT", "BUILT_IN", "BLUETOOTH",
    "WIRED", "OTHER", "OPEN", "FORMAT", "LENGTH", "CLIENT_FORMAT", "DISPOSE",
    "FIRST_SAMPLE_SEEK", "FIRST_SAMPLE_READ", "LAST_SAMPLE_SEEK", "LAST_SAMPLE_READ",
}
JOURNAL_OUTCOMES = {"STARTED", "SUCCEEDED", "FAILED", "CANCELLED", "REJECTED",
                    "OBSERVED", "RETRYING", "DROPPED"}


def journal_events(directory):
    """Read committed lines from two bounded segments. Strip all opaque identifiers."""
    if directory.resolve() != directory:
        raise SnapshotUnavailable("unexpected-journal-path")
    events = []
    for name in ("previous.jsonl", "current.jsonl"):
        try:
            with open_regular(directory / name) as (stream, _):
                data = stream.read(MAX_SEGMENT_BYTES + 1)
        except FileNotFoundError:
            continue
        if len(data) > MAX_SEGMENT_BYTES:
            raise SnapshotUnavailable("journal-size-limit")
        for line in data.split(b"\n")[:-1]:
            try:
                raw = json.loads(line)
                component, operation, outcome = (raw[field] for field in ("component", "operation", "outcome"))
                if (raw["schema"] != 1 or operation not in JOURNAL_OPERATIONS.get(component, ())
                        or outcome not in JOURNAL_OUTCOMES):
                    continue
                event = dict(component=component, operation=operation, outcome=outcome)
                phase = raw.get("phase")
                if phase in JOURNAL_PHASES:
                    event["phase"] = phase
                for field in ("sequence", "epoch_ms", "monotonic_ms", "duration_ms", "generation"):
                    value = raw.get(field)
                    if type(value) is int and 0 <= value < 2**63:
                        event[field] = value
                failure = raw.get("failure_code")
                if failure in ("UNSUPPORTED_SOURCE", "OFFLINE_POLICY"):
                    event["failure_code"] = failure
                if operation == "INTERRUPTION" and type(raw.get("value")) is int and raw["value"] in (0, 1):
                    event["may_resume"] = bool(raw["value"])
                events.append(event)
            except (ValueError, KeyError, TypeError):
                continue
    return events[-32:]


def read_stream_pids(streams_path):
    """Read simaudio-streams.json (schema 1) mapping tap stream ID -> host_pid, or None if unavailable."""
    if streams_path is None:
        return None
    try:
        with open_regular(streams_path) as (stream, _):
            raw = json.loads(stream.read(262_144))
    except (FileNotFoundError, OSError, ValueError, SnapshotUnavailable):
        return None
    if not isinstance(raw, dict) or raw.get("schema") != 1 or not isinstance(raw.get("streams"), dict):
        return None
    result = {}
    for sid_str, info in raw["streams"].items():
        if not isinstance(sid_str, str) or not sid_str.isdigit() or not isinstance(info, dict):
            continue
        pid = info.get("host_pid")
        if type(pid) is int and pid > 0:
            result[int(sid_str)] = pid
    return result


def guest_pcm(tap, *, streams_path=None, target_host_pid=None):
    """Bounded receive-only snapshot of the pinned x86Sim device output tap."""
    ports, pending, stream_owners = {}, {}, {}
    frames = tone_frames = device_frames = 0
    connected = False
    strongest = None
    initial_map = read_stream_pids(streams_path) if (streams_path and target_host_pid) else None
    app_scoped = initial_map is not None
    deadline = time.monotonic() + 0.8

    def receive(conn, size):
        data = bytearray()
        while len(data) < size:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError
            conn.settimeout(remaining)
            part = conn.recv(size - len(data))
            if not part:
                raise EOFError
            data.extend(part)
        return data

    try:
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as conn:
            conn.settimeout(0.2)
            conn.connect(str(tap))
            connected = True
            for _ in range(512):
                op, sid, size = struct.unpack("<BII", receive(conn, 9))
                if size > 65536 + 8:
                    raise ValueError
                payload = receive(conn, size)
                if op == 1:
                    rate, channels = struct.unpack("<II", payload)
                    if rate not in (44100, 48000) or channels not in (1, 2) or len(ports) >= 32:
                        raise ValueError
                    ports[sid] = (rate, channels)
                    pending[sid] = array("f")
                    if app_scoped:
                        current_map = read_stream_pids(streams_path)
                        if current_map is not None:
                            stream_owners[sid] = current_map.get(sid)
                        else:
                            stream_owners[sid] = initial_map.get(sid)
                elif op == 3 and not size:
                    ports.pop(sid, None)
                    pending.pop(sid, None)
                    stream_owners.pop(sid, None)
                elif op == 2 and sid in ports:
                    rate, channels = ports[sid]
                    if size % (4 * channels):
                        raise ValueError
                    samples = array("f")
                    samples.frombytes(payload)
                    if sys.byteorder != "little":
                        samples.byteswap()
                    n_frames = len(samples) // channels
                    device_frames += n_frames
                    if app_scoped and stream_owners.get(sid) != target_host_pid:
                        continue
                    frames += n_frames
                    mono = pending[sid]
                    mono.extend(samples[::channels])
                    window = rate // 10
                    while len(mono) >= window:
                        values = mono[:window]
                        del mono[:window]
                        result = tone_window(values, rate)
                        if result:
                            tone_frames += window
                            if strongest is None or result["rms"] > strongest["rms"]:
                                strongest = result
                else:
                    raise ValueError
    except TimeoutError:
        if not connected:
            return {"status": "tap-unavailable"}
    except (OSError, EOFError, ValueError, struct.error):
        return {"status": "tap-unavailable"}
    if app_scoped:
        return {"status": "app-pcm" if frames else "no-app-output-frames",
                "pcm_scope": "app",
                "output_frames": frames,
                "device_output_frames": device_frames,
                "tone_window_frames": tone_frames,
                "tone_440_hz": strongest}
    return {"status": "device-pcm" if frames else "no-output-frames",
            "pcm_scope": "device",
            "output_frames": frames, "tone_window_frames": tone_frames,
            "tone_440_hz": strongest}


def tone_window(samples, rate):
    power = math.fsum(x * x for x in samples if math.isfinite(x)) / len(samples)
    if power < 0.005**2 or any(not math.isfinite(x) or abs(x) > 4 for x in samples):
        return None
    # 100 ms gives 10 Hz bins. Require 440 Hz to carry most of the signal power,
    # with neighboring/off-tone bins weaker. A nonzero socket alone proves nothing.
    def bin_power(hz):
        coeff = 2 * math.cos(2 * math.pi * hz / rate)
        previous = older = 0.0
        for value in samples:
            previous, older = value + coeff * previous - older, previous
        return 2 * (previous**2 + older**2 - coeff * previous * older) / len(samples)**2

    tone = bin_power(440)
    if tone >= 0.6 * power and tone > 4 * max(bin_power(hz) for hz in (400, 430, 450, 480)):
        return {"bin_hz": 440, "rms": round(math.sqrt(power), 6),
                "power_fraction": round(min(tone / power, 1), 4)}
    return None
