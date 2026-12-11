#!/usr/bin/env bash
set -euo pipefail
umask 077

if [[ $# -ne 3 || ! $1 =~ ^[[:alnum:]][[:alnum:]_-]*$ || $2 != dev.veyra.app ]]; then
  echo 'Usage: veyra-native-state.sh DEVICE dev.veyra.app OUTPUT_JSON' >&2
  exit 2
fi
if [[ ${GITHUB_ACTIONS:-} != true || ${RUNNER_OS:-} != Linux ]]; then
  echo 'Run this diagnostic only on the Ubuntu GitHub Actions runner.' >&2
  exit 2
fi

exec python3 - "$(dirname "$0")/../suites" "$@" <<'PY'
import json
import os
from pathlib import Path
import re
import signal
import sqlite3
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, sys.argv[1])
from veyra_deadlock_probe import collect_deadlock_probe
from veyra_observations import (ROOM_TABLES, SnapshotUnavailable, file_stamp, guest_pcm,
                               journal_events, room_path, room_snapshot)

device, bundle, output_name = sys.argv[2:]
output = Path(output_name).absolute()
sim = ["x86sim", "--phone", device]
lifecycle_states = {"foreground", "background", "suspended", "running", "busy"}


def normalize_lifecycle(state):
    if not isinstance(state, str):
        return None
    if state in lifecycle_states:
        return state
    if state.startswith("busy"):
        return "busy"
    if state.startswith("foreground"):
        return "foreground"
    return None


def query(*args):
    try:
        result = subprocess.run([*sim, *args], stdout=subprocess.PIPE,
                                stderr=subprocess.DEVNULL, timeout=15, check=True)
        return result.stdout.decode()
    except (subprocess.SubprocessError, OSError, UnicodeError):
        return None


_WCHAN_RE = re.compile(r"^[A-Za-z0-9_.-]{1,64}$")


def linux_proc_info(host_pid):
    state = "unknown"
    wchan = "unknown"
    task_states = {}
    main_ticks = None
    try:
        stat = Path(f"/proc/{host_pid}/stat").read_text(encoding="ascii", errors="ignore")
        fields = stat.rsplit(")", 1)[1].lstrip().split()
        code = fields[0]
        if code in ("R", "S", "D", "T", "t", "Z", "X"):
            state = code
        if len(fields) > 12:
            main_ticks = {"utime": int(fields[11]), "stime": int(fields[12])}
    except (OSError, IndexError, ValueError):
        pass
    try:
        raw_wchan = Path(f"/proc/{host_pid}/wchan").read_text(encoding="ascii", errors="ignore").strip()
        if raw_wchan and _WCHAN_RE.match(raw_wchan):
            wchan = raw_wchan
    except OSError:
        pass
    try:
        for entry in Path(f"/proc/{host_pid}/task").iterdir():
            try:
                tstat = (entry / "stat").read_text(encoding="ascii", errors="ignore")
                tcode = tstat.rsplit(")", 1)[1].lstrip().split(" ", 1)[0]
                key = tcode if tcode in ("R", "S", "D", "T", "t", "Z", "X") else "other"
                task_states[key] = task_states.get(key, 0) + 1
            except (OSError, IndexError, ValueError):
                continue
    except OSError:
        pass
    if main_ticks is not None:
        task_states["main_utime"] = main_ticks["utime"]
        task_states["main_stime"] = main_ticks["stime"]
    return state, wchan, task_states


def app_state(identity):
    raw = query("app-state", identity, "--json")
    if raw is None:
        return {"status": "command-unavailable"}
    try:
        envelope = json.loads(raw)
        app, = envelope["apps"]
        installed, running = app["installed"], app["running"]
        processes = app.get("processes", [])
        if (envelope["schema"] != 1 or envelope["phone"] != device
                or app["bundle_id"] != identity or type(installed) is not bool
                or type(running) is not bool or running != bool(processes)
                or any(type(proc[key]) is not int or proc[key] <= 0
                       for proc in processes for key in ("pid", "host_pid"))):
            raise ValueError
        out_procs = []
        for proc in processes:
            lstate, lwchan, ltasks = linux_proc_info(proc["host_pid"])
            out_procs.append({
                "pid": proc["pid"],
                "host_pid": proc["host_pid"],
                "state": normalize_lifecycle(proc["state"]),
                "linux_state": lstate,
                "linux_wchan": lwchan,
                "linux_task_states": ltasks,
            })
        return {"status": "observed", "installed": installed, "running": running, "processes": out_procs}
    except (ValueError, KeyError, TypeError):
        return {"status": "invalid-app-state"}


_cached_container = None


def storage():
    global _cached_container
    if not _cached_container or not Path(_cached_container).is_dir():
        raw = query("get_app_container", bundle, "data")
        if raw and Path(raw.strip()).is_absolute():
            _cached_container = raw.strip()
    if not _cached_container:
        unavailable = {"status": "data-container-unavailable"}
        return unavailable, unavailable
    try:
        database = room_path(Path(_cached_container))
    except (OSError, RuntimeError, SnapshotUnavailable):
        unavailable = {"status": "unexpected-database-path"}
        return unavailable, unavailable
    try:
        with room_snapshot(database, output.parent) as (db, db_bytes, wal_bytes):
            db.execute("BEGIN")
            # PRAGMA table_list returns (schema, name, type, ncol, wr, strict); table name is column 1.
            tables = {row[1] for row in db.execute("PRAGMA table_list") if row[2] == "table"}
            counts = {table: db.execute(f'SELECT count(*) FROM "{table}"').fetchone()[0]
                      for table in ROOM_TABLES if table in tables}
            offline = db.execute("SELECT offlineOnly FROM settings WHERE id = 0").fetchone() if "settings" in tables else None
            room = {"status": "observed",
                    "user_version": db.execute("PRAGMA user_version").fetchone()[0],
                    "schema_version": db.execute("PRAGMA schema_version").fetchone()[0],
                    "database_bytes": db_bytes, "wal_bytes": wal_bytes, "row_counts": counts,
                    "offline_only": bool(offline[0]) if offline in ((0,), (1,)) else None}
    except SnapshotUnavailable as error:
        room = {"status": str(error)}
    except (OSError, sqlite3.Error):
        room = {"status": "database-probe-unavailable"}
    try:
        events = journal_events(database.parent / "diagnostics")
        journal = {"status": "observed" if events else "no-capture-events", "events": events}
    except (OSError, RuntimeError, SnapshotUnavailable):
        journal = {"status": "journal-unavailable"}
    return room, journal


def audio(host_pid):
    data = os.environ.get("X86SIM_DATA")
    if not data:
        return {"status": "simulator-data-root-unavailable"}
    runtime = Path(data) / "var" / f"run-a64-{device}"
    tap = runtime / "simaudio-tap.sock"
    result = {"status": "device-tap-unavailable", "pcm_scope": "device",
              "service_socket_present": (runtime / "simaudio.sock").is_socket(),
              "device_output_tap_present": tap.is_socket()}
    if host_pid:
        try:
            result["app_output_stream_open"] = file_stamp(runtime / "simaudio-out" / str(host_pid)) is not None
        except (SnapshotUnavailable, OSError):
            result["app_output_stream_open"] = None
        if result["device_output_tap_present"]:
            # Use simaudio-streams.json (SO_PEERCRED stream->PID map) when available; fall back to device scope.
            result.update(guest_pcm(tap, streams_path=runtime / "simaudio-streams.json", target_host_pid=host_pid))
    return result


def native_audio_info(identity):
    raw = query("audio-state", "--bundle", identity)
    if not raw:
        return None
    try:
        data = json.loads(raw)
    except ValueError:
        return None
    return data if isinstance(data, dict) and data.get("ok") is True else None


def publish(state):
    fd, name = tempfile.mkstemp(prefix=f".{output.name}.", dir=output.parent)
    try:
        with os.fdopen(fd, "w") as stream:
            json.dump(state, stream, allow_nan=False)
            stream.write("\n")
        os.replace(name, output)
    finally:
        Path(name).unlink(missing_ok=True)


def stop(_signal, _frame):
    raise SystemExit(0)


signal.signal(signal.SIGTERM, stop)
_last_media_daemon = None
_poll_index = 0
_busy_streak_pid = None
_busy_streak_count = 0
_probed_host_pids = set()
_last_deadlock_probe = None
while True:
    sampled = time.monotonic_ns()
    process = app_state(bundle)
    processes = process.get("processes", [])
    primary = processes[0] if len(processes) == 1 else {}
    primary_host_pid = primary.get("host_pid")
    if primary.get("state") == "busy" and primary_host_pid:
        if primary_host_pid == _busy_streak_pid:
            _busy_streak_count += 1
        else:
            _busy_streak_pid = primary_host_pid
            _busy_streak_count = 1
        if _busy_streak_count >= 2 and primary_host_pid not in _probed_host_pids:
            _probed_host_pids.add(primary_host_pid)
            try:
                _last_deadlock_probe = collect_deadlock_probe(primary_host_pid, primary.get("pid"))
            except Exception:
                _last_deadlock_probe = {"status": "probe-error"}
    else:
        _busy_streak_pid = None
        _busy_streak_count = 0
        if primary_host_pid and primary_host_pid not in _probed_host_pids:
            _last_deadlock_probe = None
    room, journal = storage() if process.get("installed") else (
        {"status": "app-not-installed"}, {"status": "app-not-installed"})
    audio_state = audio(primary.get("host_pid"))
    # Avoid hammering CoreSimulatorBridge listapps every second for mediaremoted when audio is idle.
    if _last_media_daemon is None or audio_state.get("app_output_stream_open") is True or _poll_index % 10 == 0:
        md = app_state("com.apple.mediaremoted")
        _last_media_daemon = {"status": md["status"], "running": md.get("running")}
    media_daemon = dict(_last_media_daemon)
    _poll_index += 1
    now_playing = {"status": "metadata-unavailable", "daemon": media_daemon}
    if primary.get("pid"):
        info = native_audio_info(bundle)
        if info:
            av = info.get("audio_session")
            if isinstance(av, dict):
                for src_key, dst_key in (
                    ("category", "session_category"),
                    ("mode", "session_mode"),
                    ("sample_rate", "session_sample_rate"),
                    ("output_channels", "session_output_channels"),
                ):
                    if src_key in av:
                        audio_state[dst_key] = av[src_key]
            np = info.get("now_playing")
            if isinstance(np, dict) and np:
                now_playing = {"status": "observed", "daemon": media_daemon}
                if isinstance(np.get("title"), str):
                    now_playing["title"] = np["title"][:128]
                if isinstance(np.get("playback_state"), int):
                    now_playing["playback_state"] = np["playback_state"]
                for src_key, dst_key, scale in (
                    ("duration_s", "duration_ms", 1000),
                    ("elapsed_s", "elapsed_ms", 1000),
                    ("playback_rate", "rate", 1),
                ):
                    val = np.get(src_key)
                    if isinstance(val, (int, float)):
                        now_playing[dst_key] = round(val * scale, 3) if scale == 1 else int(round(val * scale))
    for proc in processes:
        proc.pop("host_pid")
    missing_telemetry = ["native-player-samples"]
    if audio_state.get("pcm_scope") != "app":
        missing_telemetry.append("app-pcm-attribution")
    publish({"schema": 1, "sample_seq": sampled,
             "pid": primary.get("pid"), "lifecycle": primary.get("state"),
             "linux_state": primary.get("linux_state"),
             "linux_wchan": primary.get("linux_wchan"),
             "linux_task_states": primary.get("linux_task_states"),
             "deadlock_probe": _last_deadlock_probe,
             "process": process, "room": room, "audio": audio_state, "journal": journal,
             "now_playing": now_playing,
             "playback_telemetry": {"status": "unavailable",
                                    "missing": missing_telemetry}})
    time.sleep(10 if process.get("status") == "command-unavailable" else 3)
PY
