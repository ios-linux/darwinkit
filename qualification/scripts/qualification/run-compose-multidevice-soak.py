#!/usr/bin/env python3
"""Measure concurrent Compose graphics on a standard GitHub-hosted Ubuntu runner."""

import argparse
from collections import Counter, defaultdict, deque
from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
import math
import mmap
import os
from pathlib import Path
import re
import shutil
import signal
import struct
import subprocess
import threading
import time

from endurance_metrics import admission_failures, device_counts, distribution, growth, measured


BUNDLE = "org.ioslinuxqualification.compose"
RUNTIME_BUILD = "24B8117"
INTERVAL = 15
CLOCK = "graphics-compose-clock.csv.partial"
RUNTIME = Path(os.environ.get("XDG_RUNTIME_DIR", f"/run/user/{os.getuid()}"))
PROC = Path("/proc")
KERNEL_FAULT = re.compile(
    r"segfault|out of memory|oom.kill|killed process|general protection|vk_error_device_lost|"
    r"(?:mtlvk|metalhostd|llvmpipe|lavapipe|vulkan|gpu|drm).{0,100}"
    r"(?:fault|hang|reset|timed out|device lost|trap|error|failed)", re.I,
)
RENDERER_FAULT = re.compile(
    r"panicked at|VK_ERROR_DEVICE_LOST|DEVICE LOST|vulkan driver fault|mtlvk hang: .*?FAILED|"
    r"mtlvk: no Vulkan device|segmentation fault|llvmpipe.{0,100}(?:fault|crash|hang)", re.I,
)
OOM_LOG = re.compile(r"out of memory|oom.kill|VK_ERROR_OUT_OF_(?:HOST|DEVICE)_MEMORY", re.I)
FIXTURE_LABEL = re.compile(
    r"^(?:Compose · (?:Detail|Feed|Filter options|Notification)|Navigate \d|Article \d|"
    r"Topic \d|Apply filters$|Continue browsing articles$|Filters$|Dialog$)"
)
HZ = os.sysconf("SC_CLK_TCK")
PAGE_KIB = os.sysconf("SC_PAGE_SIZE") // 1024


def command(*argv, timeout=30, log=None, cwd=None, capture=None):
    try:
        result = subprocess.run(argv, cwd=cwd, capture_output=True, text=True, errors="replace", timeout=timeout)
    except subprocess.TimeoutExpired as exc:
        if capture is not None:
            # subprocess carries partial timeout output as bytes even with text=True.
            capture.update(stdout=exc.stdout.decode("utf-8", errors="replace") if exc.stdout else None,
                           stderr=exc.stderr.decode("utf-8", errors="replace") if exc.stderr else None)
        raise
    if capture is not None:
        capture.update(returncode=result.returncode, stdout=result.stdout, stderr=result.stderr)
    if log:
        log.write_text(result.stdout + result.stderr)
    if result.returncode:
        detail = result.stderr.strip() or result.stdout.strip()
        raise RuntimeError(f"{' '.join(map(str, argv[:5]))} exited {result.returncode}: {detail[-350:]}")
    return result.stdout.strip()


def command_timeout(maximum, deadline):
    if deadline is None:
        return maximum
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        raise TimeoutError("AX confirmation exceeded its checkpoint deadline")
    return min(maximum, remaining)


def read(path):
    try:
        return path.read_text(errors="replace")
    except OSError:
        return ""


def proc_stat(pid):
    head, delimiter, tail = read(PROC / str(pid) / "stat").rpartition(")")
    fields = tail.split()
    if not delimiter or len(fields) < 22 or fields[0] in ("Z", "X"):
        return None
    return {"pid": int(pid), "name": head.partition("(")[2], "ppid": int(fields[1]),
            "start_ticks": int(fields[19]), "cpu_ticks": int(fields[11]) + int(fields[12]),
            "rss_kib": int(fields[21]) * PAGE_KIB}


def process_identity(process):
    return process["pid"], process["start_ticks"]


class Device:
    def __init__(self, name, evidence):
        self.name = name
        self.evidence = evidence / name
        self.evidence.mkdir()
        self.path = None
        self.container = None
        self.scope = ""
        self.startup = {}
        self.ring = RUNTIME / f"x86sim-a64-{name}-simfb.ring"

    def phone(self, *argv, **kwargs):
        return command("x86sim", "--phone", self.name, *argv, **kwargs)

    def prepare(self, fixture, *, feature_preset="default", fidelity="fast"):
        command("x86sim", "device", "create", "--model", "iPhone 17 Pro", "--ios", RUNTIME_BUILD,
                self.name, timeout=180, log=self.evidence / "create.log")
        self.path = Path(command("x86sim", "device", "path", self.name)).resolve(strict=True)
        command("x86sim", "fidelity", self.name, fidelity, log=self.evidence / "fidelity.log")
        if feature_preset in ("lean", "lean-no-wallet"):
            command("x86sim", "aot", "features", "preset", "lean", "--device", str(self.path),
                    log=self.evidence / "features-preset.log")
        if feature_preset == "lean-no-wallet":
            command("x86sim", "aot", "features", "set", "wallet", "off", "--device", str(self.path),
                    log=self.evidence / "features-wallet.log")
        self.boot("cold")
        self.phone("install", str(fixture), timeout=180, log=self.evidence / "install.log")
        container = Path(self.phone("get_app_container", BUNDLE, "data"))
        self.container = container.resolve(strict=True)
        if not container.is_absolute() or not self.container.is_dir() or not self.container.is_relative_to(self.path):
            raise ValueError(f"{self.name} app data container escaped its device")

    def boot(self, mode):
        self.scope = ""
        started = time.monotonic()
        record = self.startup[f"{mode}_boot"] = {"started_monotonic_s": started}
        try:
            high_concurrency = int(os.environ.get("X86SIM_MAX_DEVICES", "1")) >= 3
            wait_s = "300" if high_concurrency else "120"
            boot_timeout = 480 if high_concurrency else 300
            boot = command("x86sim", "start", self.name, "--wait", wait_s, timeout=boot_timeout,
                           log=self.evidence / f"{mode}-boot.log")
            match = re.search(r"^booting \(pid (\d+)\)$", boot, re.M)
            if match:
                group = read(PROC / match[1] / "cgroup").partition("0::")[2].strip()
                if group.endswith(f"/x86sim.slice/x86sim-{match[1]}.scope"):
                    self.scope = group
            self.phone("wait", "home", "600", timeout=620, log=self.evidence / f"{mode}-home.log")
            record["boot_to_home_ms"] = (time.monotonic() - started) * 1000
        except (OSError, RuntimeError, subprocess.SubprocessError) as exc:
            record["error"] = str(exc)
            raise

    def stop_for_warm(self):
        stop = self.startup["warm_stop"] = {}
        started = time.monotonic()
        try:
            command("x86sim", "stop", self.name, timeout=120, log=self.evidence / "warm-stop.log")
            stop["elapsed_ms"] = (time.monotonic() - started) * 1000
        except (OSError, RuntimeError, subprocess.SubprocessError) as exc:
            stop["error"] = str(exc)
            raise

    def warm_boot_up(self):
        self.boot("warm")
        container = Path(self.phone("get_app_container", BUNDLE, "data")).resolve(strict=True)
        same_container = container == self.container
        self.startup["warm_boot"]["same_app_container"] = same_container
        if not same_container:
            raise ValueError(f"{self.name} app container changed after warm restart")

    def warm_restart(self):
        self.stop_for_warm()
        self.warm_boot_up()

    def launch(self, seconds, label, extra_headroom=0):
        self.phone("launch", "--terminate-running-process", "--env", "QUALIFICATION_GRAPHICS_MODE=compose",
                   "--env", f"QUALIFICATION_GRAPHICS_SECONDS={seconds + 260 + extra_headroom}", BUNDLE,
                   timeout=85, log=self.evidence / f"{label}.log")

    def activate_foreground(self, timeout=30):
        self.phone("app", BUNDLE, timeout=timeout)

    def clock_tail(self):
        filename = self.container / "Documents" / CLOCK
        with filename.open("rb") as handle:
            file = os.fstat(handle.fileno())
            handle.seek(max(0, file.st_size - 4096))
            tail = handle.read(4096).split(b"\n")[:-1]
        if len(tail) < 2 or not tail[-1].isdigit():
            raise ValueError("Compose clock has no complete frame-clock batch")
        return {"inode": file.st_ino, "bytes": file.st_size, "frame_clock_ns": int(tail[-1])}

    def probe(self, *, startup_record=None, deadline=None, expected_identity=None,
              snapshot_timeout=10, app_state_timeout=None):
        start = time.monotonic()
        result = {"started_monotonic_s": start}
        state_timeout = snapshot_timeout if app_state_timeout is None else app_state_timeout
        try:
            app, = json.loads(self.phone("app-state", BUNDLE, "--json",
                                        timeout=command_timeout(state_timeout, deadline)))["apps"]
            if startup_record is not None:
                startup_record["last_app_state"] = app
            result["app_running"] = bool(app.get("running"))
            entries = app.get("processes", [])
            if not app["running"] or any(e.get("state") in ("suspended", "background") for e in entries):
                if app["running"] and any(e.get("state") in ("suspended", "background") for e in entries):
                    result["app_suspended"] = True
                    pids = {int(entry["host_pid"]) for entry in entries if entry.get("host_pid")}
                    if len(pids) == 1:
                        proc = proc_stat(next(iter(pids)))
                        if proc is not None:
                            result["suspended_identity"] = process_identity(proc)
                raise ValueError("Compose app is not running in the foreground")
            pid, = {int(entry["host_pid"]) for entry in entries if entry.get("host_pid")}
            process = proc_stat(pid)
            if process is None:
                raise ValueError("Compose host process is missing")
            identity = process_identity(process)
            result.update(app_identity=identity, app_ready_monotonic_s=time.monotonic())
            if expected_identity is not None and identity != expected_identity:
                raise ValueError("Compose PID/start-time changed during AX confirmation")
            # During initial cold bring-up, avoid contending with Skiko's main thread via immediate
            # snapshot --json RPCs while app-state still reports running/busy and no clock batch exists yet.
            if (
                startup_record is not None
                and (time.monotonic() - startup_record["started_monotonic_s"]) < 15.0
                and any(str(e.get("state") or "").startswith(("running", "busy")) for e in entries)
            ):
                try:
                    self.clock_tail()
                except (OSError, ValueError):
                    raise ValueError("Compose app is still initializing") from None
            labels = self.snapshot_labels(app, result, deadline, snapshot_timeout=snapshot_timeout)
            result.update(labels=labels, ax_ready_monotonic_s=time.monotonic())
            result["clock"] = self.clock_tail()
        except (OSError, ValueError, RuntimeError, KeyError, TypeError, subprocess.SubprocessError) as exc:
            result["error"] = str(exc)
        finish = time.monotonic()
        result.update(finished_monotonic_s=finish, latency_ms=(finish - start) * 1000)
        return result

    def snapshot_labels(self, app, probe, deadline, *, snapshot_timeout=10):
        started = time.monotonic_ns()
        capture = {"stdout": None, "stderr": None, "returncode": None}
        try:
            capture["timeout_s"] = command_timeout(snapshot_timeout, deadline)
            tree = json.loads(self.phone("snapshot", "--json", timeout=capture["timeout_s"], capture=capture))
            elements = tree["elements"]
            if not isinstance(elements, list) or any(not isinstance(e, dict) for e in elements):
                raise ValueError("AX snapshot elements must be an array of objects")
            visible = [e.get("label") or "" for e in elements
                       if e.get("app") == BUNDLE and not (e.get("offscreen") or e.get("covered") or e.get("ocr"))]
            labels = sorted({label for label in visible if FIXTURE_LABEL.match(label)})
            if not labels:
                probe["ax_label_missing"] = True
                raise ValueError("No visible native AX label from the Compose graphics workload")
            return labels
        except (OSError, ValueError, RuntimeError, KeyError, TypeError, subprocess.SubprocessError) as exc:
            capture.update(argv=["x86sim", "--phone", self.name, "snapshot", "--json"],
                           started_monotonic_ns=started, finished_monotonic_ns=time.monotonic_ns(),
                           app_state=app, app_identity=probe["app_identity"],
                           error=str(exc), error_type=type(exc).__name__)
            path = self.evidence / f"ax-miss-{started}.json"
            try:
                path.write_text(json.dumps(capture, indent=2) + "\n", encoding="utf-8")
            except OSError as write_error:
                raise RuntimeError(f"{exc}. Could not retain AX snapshot {path.name}: {write_error}") from write_error
            probe["ax_snapshot_evidence"] = str(path.relative_to(self.evidence.parent))
            raise

    def checkpoint_probe(self, deadline, delay_s=0.0):
        if delay_s > 0.0:
            # Stagger multi-device checkpoint probes across the 15s window so N devices
            # do not fire simultaneous snapshot --json RPCs at the exact same instant.
            remaining = deadline - time.monotonic() - 4.0
            if remaining > 0.0:
                time.sleep(min(delay_s, remaining))
        first = self.probe()
        first["ax_retry_count"] = 0
        if not first.get("ax_label_missing") or "ax_snapshot_evidence" not in first:
            return first
        if time.monotonic() >= deadline:
            first["ax_confirmation_skipped"] = "Checkpoint deadline elapsed"
            return first
        # Recheck foreground state and identity before requiring a fresh native AX label and clock.
        confirmed = self.probe(deadline=deadline, expected_identity=first["app_identity"])
        if "error" not in confirmed and confirmed["finished_monotonic_s"] > deadline:
            confirmed["error"] = "AX confirmation exceeded its checkpoint deadline"
        confirmed.update(ax_retry_count=1, ax_initial_miss=first,
                         checkpoint_latency_ms=(confirmed["finished_monotonic_s"]
                                                - first["started_monotonic_s"]) * 1000)
        return confirmed

    def start_app(self, seconds, label, record, extra_headroom=0):
        record["started_monotonic_s"] = time.monotonic()
        record["started_unix_ns"] = time.time_ns()
        self._last_launch_args = (seconds, label, extra_headroom)
        try:
            self.launch(seconds, label, extra_headroom=extra_headroom)
        except (OSError, RuntimeError, subprocess.SubprocessError) as exc:
            record["error"] = str(exc)
            record["finished_unix_ns"] = time.time_ns()
            record["finished_monotonic_s"] = time.monotonic()
            raise

    def await_app_ready(self, stop, record, prior=None):
        started = record["started_monotonic_s"]
        try:
            deadline = time.monotonic() + (120 if prior else 180)
            problem = "No probe completed"
            foreground_attempts = 0
            last_activate = 0.0
            relaunch_attempts = 0
            while not stop.is_set() and time.monotonic() < deadline:
                probe = self.probe(startup_record=record, snapshot_timeout=25)
                if "ax_snapshot_evidence" in probe:
                    record["last_ax_snapshot_miss"] = probe
                identity = probe.get("app_identity")
                if prior and identity == prior["app_identity"]:
                    problem = "Previous app process is still present"
                else:
                    if identity is not None:
                        # If the process changed during polling, only score the current launch.
                        if record.get("app_identity") != identity:
                            record.pop("app_ready_ms", None)
                            record.pop("app_ax_ready_ms", None)
                            record["app_identity"] = identity
                        record.setdefault("app_ready_ms", (probe["app_ready_monotonic_s"] - started) * 1000)
                        if "ax_ready_monotonic_s" in probe:
                            record.setdefault("app_ax_ready_ms", (probe["ax_ready_monotonic_s"] - started) * 1000)
                    problem = probe.get("error")
                    if not problem:
                        if not prior or probe["clock"]["inode"] != prior["clock"]["inode"]:
                            record["workload_ready_ms"] = (probe["finished_monotonic_s"] - started) * 1000
                            record["probe"] = probe
                            return probe
                        problem = "Previous app's Compose clock is still present"
                    elif problem == "Compose app is not running in the foreground":
                        last_state = record.get("last_app_state") or {}
                        running = bool(probe.get("app_running", last_state.get("running")))
                        now = time.monotonic()
                        if running:
                            if foreground_attempts < 4 and (last_activate == 0.0 or now - last_activate >= 10.0):
                                foreground_attempts += 1
                                last_activate = now
                                record["foreground_activations"] = foreground_attempts
                                try:
                                    self.activate_foreground()
                                except (OSError, RuntimeError, subprocess.SubprocessError) as exc:
                                    record["last_activate_error"] = str(exc)
                            elif (
                                foreground_attempts >= 4
                                and probe.get("app_suspended")
                                and not prior
                                and relaunch_attempts < 1
                                and now - last_activate >= 10.0
                            ):
                                launch_args = getattr(self, "_last_launch_args", None)
                                if launch_args is not None:
                                    relaunch_attempts += 1
                                    last_activate = now
                                    record["cold_launch_relaunches"] = relaunch_attempts
                                    try:
                                        seconds, label, extra_headroom = launch_args
                                        try:
                                            self.phone("terminate", BUNDLE, timeout=20,
                                                       log=self.evidence / f"{label}-terminate-{relaunch_attempts}.log")
                                        except (OSError, RuntimeError, subprocess.SubprocessError):
                                            pass
                                        self.launch(seconds, f"{label}-retry-{relaunch_attempts}",
                                                    extra_headroom=extra_headroom)
                                    except (OSError, RuntimeError, subprocess.SubprocessError) as exc:
                                        record["last_relaunch_error"] = str(exc)
                            elif foreground_attempts < 8 and now - last_activate >= 10.0:
                                foreground_attempts += 1
                                last_activate = now
                                record["foreground_activations"] = foreground_attempts
                                try:
                                    self.activate_foreground()
                                except (OSError, RuntimeError, subprocess.SubprocessError) as exc:
                                    record["last_activate_error"] = str(exc)
                        elif not prior and relaunch_attempts < 1:
                            launch_args = getattr(self, "_last_launch_args", None)
                            if launch_args is not None:
                                relaunch_attempts += 1
                                record["cold_launch_relaunches"] = relaunch_attempts
                                try:
                                    seconds, label, extra_headroom = launch_args
                                    self.launch(seconds, f"{label}-retry-{relaunch_attempts}",
                                                extra_headroom=extra_headroom)
                                except (OSError, RuntimeError, subprocess.SubprocessError) as exc:
                                    record["last_relaunch_error"] = str(exc)
                stop.wait(1.5)
            phase = "relaunch" if prior else "launch"
            try:
                self.phone("logs", BUNDLE, "--lines", "200", timeout=10,
                           log=self.evidence / f"{phase}-app.log")
            except (OSError, RuntimeError, subprocess.SubprocessError) as exc:
                record["app_log_error"] = str(exc)
            openurl_src = (self.path / "data/var/log/x86sim-openurl.log") if self.path is not None else None
            if openurl_src is not None and openurl_src.is_file():
                try:
                    shutil.copyfile(openurl_src, self.evidence / f"{phase}-openurl.log")
                except OSError:
                    pass
            raise TimeoutError(f"{self.name} never produced native AX and a Compose clock batch: {problem}")
        except (OSError, RuntimeError, ValueError, subprocess.SubprocessError) as exc:
            record["error"] = str(exc)
            raise
        finally:
            record["finished_unix_ns"] = time.time_ns()
            record["finished_monotonic_s"] = time.monotonic()


class RingObserver:
    """Read the SIMFB v3 frame ring using the paired A/B observer's header and slot protocol."""

    def __init__(self, device):
        self.path = device.ring
        self.file = self.path.open("r+b")
        try:
            self.ring = mmap.mmap(self.file.fileno(), 0)
            magic, version, self.slots, self.slot_bytes = struct.unpack_from("<4sIII", self.ring)
            if (magic != b"SFBR" or version != 3 or not 1 <= self.slots <= 4
                    or not self.slot_bytes or len(self.ring) < 4096 + self.slots * self.slot_bytes):
                raise ValueError(f"Invalid SIMFB v3 ring at {self.path}")
        except Exception:
            self.close()
            raise
        self.inode = os.fstat(self.file.fileno()).st_ino
        self.sequence = struct.unpack_from("<Q", self.ring, 32)[0]
        self.next_keepalive = 0
        self.rows = deque()
        self.last_wall_ns = 0
        self._sample_geom = None
        self._sample_offsets = ()

    def close(self):
        if hasattr(self, "ring"):
            self.ring.close()
        self.file.close()

    def capture(self, now):
        if now >= self.next_keepalive:
            if self.path.stat().st_ino != self.inode:
                raise ValueError(f"Publisher replaced {self.path.name}")
            struct.pack_into("<Q", self.ring, 48, time.time_ns() + 3_000_000_000)
            self.next_keepalive = now + 1
        newest = struct.unpack_from("<Q", self.ring, 32)[0]
        if newest < self.sequence:
            raise ValueError(f"SIMFB sequence regressed in {self.path.name}")
        if newest == self.sequence:
            return
        slots = sorted((struct.unpack_from("<QQIIII", self.ring, 64 + slot * 32), slot)
                       for slot in range(self.slots))
        with memoryview(self.ring) as ring_view:
            for record, slot in slots:
                seq, wall_ns, width, height, stride, age_us = record
                if not self.sequence < seq <= newest:
                    continue
                fingerprint = None
                fault = None
                if width < 160 or height < 160 or stride < width * 4 or stride * height > self.slot_bytes or not wall_ns:
                    fault = "invalid_frame"
                else:
                    geom = (width, height, stride)
                    if self._sample_geom != geom:
                        x_offsets = tuple(4 * (width * x // 40) for x in range(2, 39))
                        y_rows = tuple(height * y // 20 * stride for y in range(2, 18))
                        self._sample_offsets = tuple(row + x for row in y_rows for x in x_offsets)
                        self._sample_geom = geom
                    base = 4096 + slot * self.slot_bytes
                    # Sample the viewport interior to avoid status-bar-only changes.
                    pixels = b"".join(ring_view[base + off:base + off + 3] for off in self._sample_offsets)
                    if all(max(c) - min(c) < 8 for c in (pixels[k::3] for k in range(3))):
                        fault = "blank_or_uniform"
                    else:
                        fingerprint = hashlib.blake2b(pixels, digest_size=12).hexdigest()
                if record != struct.unpack_from("<QQIIII", self.ring, 64 + slot * 32):
                    continue  # The slot was overwritten while its pixels were being read.
                if not wall_ns or wall_ns < self.last_wall_ns:
                    raise ValueError(f"Invalid SIMFB publication timestamp in {self.path.name}")
                self.last_wall_ns = wall_ns
                self.rows.append((wall_ns / 1e9, seq, wall_ns, age_us, fingerprint, fault))
                self.sequence = seq

    def window(self, start, end):
        rows = []
        while self.rows and self.rows[0][2] <= end:
            row = self.rows.popleft()
            if row[2] > start:
                rows.append(row)
        return rows


def capture_rings(rings, stop, failures):
    poll_s = .010 if len(rings) >= 4 else .005
    while not stop.is_set():
        now = time.monotonic()
        for name, ring in rings.items():
            if name not in failures:
                try:
                    ring.capture(now)
                except (OSError, ValueError, struct.error) as exc:
                    failures[name] = str(exc)
        stop.wait(poll_s)


def frame_metrics(rows, previous, previous_change_ns, start, end):
    series = ([previous] if previous else []) + rows
    pairs = list(zip(series, series[1:]))
    cadence = [(b[2] - a[2]) / 1e6 for a, b in pairs if b[1] == a[1] + 1 and b[2] > a[2]]
    age = [r[3] / 1000 for r in rows if not r[5] and r[3] > 0]
    fingerprints = {r[4] for r in rows if r[4]}
    # Observed screen-content transitions are a sampled lower bound.
    transitions = [b[2] for a, b in pairs if a[4] and b[4] and a[4] != b[4] and b[2] > a[2]]
    transition_times = ([previous_change_ns] if previous_change_ns is not None else []) + transitions
    visible_intervals = [(b - a) / 1e6 for a, b in zip(transition_times, transition_times[1:])]
    changes = len(transitions)
    gaps = [b[0] - a[0] for a, b in pairs]
    gaps.extend([rows[0][0] - start, end - rows[-1][0]] if rows else [end - start])
    metrics = {
        "observed_publications": len(rows),
        "observed_publication_fps": len(rows) / (end - start),
        "unobserved_sequences": sum(max(0, b[1] - a[1] - 1) for a, b in pairs),
        "nonmonotonic_publisher_timestamps": sum(b[2] < a[2] for a, b in pairs if a[2] and b[2]),
        "sampled_pixel_signatures": len(fingerprints),
        "sampled_pixel_changes": changes,
        "sampled_pixel_changes_per_second": changes / (end - start),
        "frame_faults": dict(Counter(r[5] for r in rows if r[5])),
        "publication_interval_ms": distribution(cadence),
        "visible_frame_interval_ms": distribution(visible_intervals),
        "renderer_frame_age_ms": distribution(age),
        "max_observed_publication_gap_s": max(gaps),
    }
    return metrics, cadence, age, visible_intervals, transition_times[-1] if transition_times else None


def resources(devices, app_owners, previous):
    now = time.monotonic()
    stats = [proc_stat(path.name) for path in PROC.iterdir() if path.name.isdecimal()]
    stats = {p["pid"]: p for p in stats if p is not None}
    owners = {}
    paths = {str(d.path): d.name for d in devices if d.path is not None}
    scopes = {d.scope: d.name for d in devices if d.scope}
    renderer_clients = defaultdict(set)
    renderers = {}
    for pid, process in stats.items():
        folder = PROC / str(pid)
        cgroup = read(folder / "cgroup").partition("0::")[2].strip()
        owner = app_owners.get(process_identity(process))
        if owner is None:
            owner = next((d for scope, d in scopes.items()
                          if cgroup == scope or cgroup.startswith(scope + "/")), None)
        if owner is None or process["name"] in ("mtlvk", "darlingserver"):
            env = dict(item.split("=", 1) for item in read(folder / "environ").split("\0") if "=" in item)
            owner = owner or paths.get(env.get("A64_DEVICE"))
            socket = env.get("X86SIM_MTLVK_SOCKET")
            if socket and process["name"] == "darlingserver" and owner:
                renderer_clients[str(Path(socket).resolve())].add(owner)
        if process["name"] in ("launchd_sim", "mtlvk"):
            argv = read(folder / "cmdline").split("\0")
            if process["name"] == "launchd_sim" and owner is None:
                owner = next((d for path, d in paths.items()
                              if any(f"{path}/data/var/run/launchd_bootstrap.plist" in arg for arg in argv)), None)
            if process["name"] == "mtlvk":
                if len(argv) > 1 and argv[1].endswith(".sock"):
                    try:
                        socket = (folder / "cwd").resolve(strict=True) / argv[1]
                    except OSError:
                        pass
                renderers[pid] = str(Path(socket).resolve()) if socket else None
                process["lp_num_threads"] = env.get("LP_NUM_THREADS")
                process["llvmpipe_threads"] = sum(
                    read(task / "comm").startswith("llvmpipe") for task in (folder / "task").glob("*")
                )
        if owner:
            owners[pid] = owner
    tracked = []
    for pid, process in stats.items():
        owner = None
        parent = pid
        while parent in stats and parent > 1:
            if parent in owners:
                owner = owners[parent]
                break
            next_parent = stats[parent]["ppid"]
            if next_parent == parent:
                break
            parent = next_parent
        if pid in renderers:
            clients = sorted(renderer_clients[renderers[pid]])
            process["devices_served"] = clients
            owner = clients[0] if len(clients) == 1 else "host-shared" if clients else owner or "unattributed-renderer"
        if owner:
            process["device"] = owner
            tracked.append(process)
    cpu = list(map(int, read(PROC / "stat").splitlines()[0].split()[1:9]))
    total, idle = sum(cpu), sum(cpu[3:5])
    host = {**host_capacity(), "sample_monotonic_s": now, "cpu_busy_pct": None,
            "tracked_process_rss_kib_sum": sum(p["rss_kib"] for p in tracked),
            "oom_kill_count": host_oom_kills(), "load_average": os.getloadavg()}
    identities = {process_identity(p): (p["device"], p["cpu_ticks"]) for p in tracked}
    state = now, total, idle, identities, host["oom_kill_count"]
    if previous and total > previous[1]:
        host["cpu_busy_pct"] = 100 * (1 - (idle - previous[2]) / (total - previous[1]))
        host["oom_kills_since_previous_sample"] = host["oom_kill_count"] - previous[4]
    for process in tracked:
        identity = process_identity(process)
        before = previous[3].get(identity) if previous else None
        process["cpu_pct_one_core"] = (
            100 * (process["cpu_ticks"] - before[1]) / HZ / (now - previous[0])
            if before and process["device"] == before[0] and process["cpu_ticks"] >= before[1] else None
        )
    return host, tracked, state


def host_hardware():
    cpuinfo = read(PROC / "cpuinfo")
    models, physical_ids, core_pairs = set(), set(), set()
    for stanza in cpuinfo.split("\n\n"):
        if m := re.search(r"^model name\s*:\s*(.+)$", stanza, re.M):
            models.add(m.group(1).strip())
        pid = re.search(r"^physical id\s*:\s*(\d+)$", stanza, re.M)
        cid = re.search(r"^core id\s*:\s*(\d+)$", stanza, re.M)
        if pid:
            physical_ids.add(pid.group(1))
        if pid and cid:
            core_pairs.add((pid.group(1), cid.group(1)))
    memory = {key: int(value) for key, value in re.findall(
        r"^(MemTotal|SwapTotal):\s+(\d+)", read(PROC / "meminfo"), re.M
    )}
    return {
        "cpu_model": sorted(models)[0] if models else "unknown",
        "logical_cpus": len(os.sched_getaffinity(0)),
        "physical_sockets": len(physical_ids) if physical_ids else None,
        "physical_cores": len(core_pairs) if core_pairs else None,
        "mem_total_kib": memory.get("MemTotal"),
        "swap_total_kib": memory.get("SwapTotal"),
        "runner_image_os": os.getenv("ImageOS"),
        "runner_image_version": os.getenv("ImageVersion"),
    }


def host_capacity():
    memory = {key: int(value) for key, value in re.findall(
        r"^(MemTotal|MemAvailable|SwapTotal|SwapFree):\s+(\d+)", read(PROC / "meminfo"), re.M
    )}
    disk = shutil.disk_usage(os.environ["X86SIM_DATA"])
    return {"logical_cpus": len(os.sched_getaffinity(0)), "disk_free_kib": disk.free // 1024,
            "memory_available_kib": memory["MemAvailable"], "memory_total_kib": memory["MemTotal"],
            "memory_used_kib": memory["MemTotal"] - memory["MemAvailable"],
            "swap_free_kib": memory["SwapFree"], "swap_used_kib": memory["SwapTotal"] - memory["SwapFree"]}


def host_oom_kills():
    vmstat = dict(line.split() for line in read(PROC / "vmstat").splitlines())
    return int(vmstat["oom_kill"])


def check_admission(args, report, expected, stage, *, initial=False):
    admission = report["admission"]
    attempt = {"stage": stage, "expected": list(expected), "passed": False}
    admission["checks"].append(attempt)
    try:
        attempt["resources"] = host_capacity()
        limits = json.loads(command("x86sim", "limits", "--json"))
        running = attempt["running"] = limits["usage"]["running"]
        attempt["errors"] = admission_failures(expected, running, attempt["resources"],
                                               feasibility=args.devices > 6, initial=initial)
    except (OSError, RuntimeError, ValueError, KeyError, subprocess.SubprocessError) as exc:
        attempt["errors"] = [str(exc)]
    attempt["passed"] = not attempt["errors"]
    if not attempt["passed"]:
        admission["status"] = "rejected"
        raise ValueError(f"{stage} admission: {'; '.join(attempt['errors'])}")
    return limits


def guest_resources(devices, processes):
    groups = defaultdict(list)
    for process in processes:
        groups[process["device"]].append(process)
    results = {}
    for device in devices:
        group = groups[device.name]
        cpu = [p["cpu_pct_one_core"] for p in group if p["cpu_pct_one_core"] is not None]
        results[device.name] = {"rss_kib": sum(p["rss_kib"] for p in group) if group else None,
                                "cpu_pct_one_core": sum(cpu) if cpu else None,
                                "processes": len(group), "processes_with_cpu_delta": len(cpu)}
    return results


class Diagnostics:
    def __init__(self):
        self.kernel = Counter()
        self.log_offsets = {}
        self.crash_paths = set()
        self.totals = Counter()
        self.by_owner = defaultdict(Counter)
        self.renderer_logs = {}
        self.scope_oom = {}
        self.oom_scopes = defaultdict(set)

    def sample(self, devices, processes):
        kernel = Counter(hashlib.sha256(line.encode()).digest() for line in command("sudo", "-n", "dmesg", timeout=5).splitlines()
                         if KERNEL_FAULT.search(line))
        faults = {"kernel": sum((kernel - self.kernel).values()), "renderer": 0,
                  "oversized_renderer_lines": 0, "guest_crashes": 0, "oom_log_lines": 0}
        self.kernel = kernel
        cache = Path(os.environ["X86SIM_CACHE"])
        logs = defaultdict(set)
        for d in devices:
            logs[cache / f"launcher-boot-device-a64-{d.name}.log"].add(d.name)
        for p in processes:
            if p["name"] != "mtlvk":
                continue
            try:
                log = (PROC / str(p["pid"]) / "fd/2").resolve(strict=True)
                if log.is_file():
                    logs[log].add(p["device"])
            except OSError:
                pass
        self.renderer_logs.update(logs)
        seen_logs = set()
        for path, owners in sorted(self.renderer_logs.items()):
            if not path.is_file():
                continue
            with path.open("rb") as handle:
                info = os.fstat(handle.fileno())
                identity = info.st_dev, info.st_ino
                if identity in seen_logs:
                    continue
                seen_logs.add(identity)
                owner = next(iter(owners)) if len(owners) == 1 else "unattributed"
                offset, partial, oversized = self.log_offsets.get(identity, (0, b"", False))
                if offset > info.st_size:
                    offset, partial, oversized = 0, b"", False
                handle.seek(offset)
                # Read up to the snapshot size. Count and skip oversized lines once.
                while handle.tell() < info.st_size:
                    piece = handle.readline(min(8192, info.st_size - handle.tell()))
                    if not piece:
                        break
                    if not oversized:
                        if len(partial) + len(piece) > 65536:
                            faults["oversized_renderer_lines"] += 1
                            oversized = True
                            partial = b""
                        else:
                            partial += piece
                    if piece.endswith(b"\n"):
                        if not oversized:
                            line = partial.decode(errors="replace")
                            if RENDERER_FAULT.search(line):
                                faults["renderer"] += 1
                                self.by_owner[owner]["renderer_log_fault_lines"] += 1
                            if OOM_LOG.search(line):
                                faults["oom_log_lines"] += 1
                                self.by_owner[owner]["oom_log_lines"] += 1
                        partial, oversized = b"", False
                self.log_offsets[identity] = handle.tell(), partial, oversized
        for d in devices:
            self.sample_scope_oom(d)
            if d.path is None:
                continue
            for prefix in ("data/Library/Logs", "data/var/mobile/Library/Logs"):
                for location in ("CrashReporter", "DiagnosticReports"):
                    for path in (d.path / prefix / location).rglob("*"):
                        if path.suffix not in (".ips", ".crash") or path in self.crash_paths:
                            continue
                        self.crash_paths.add(path)
                        faults["guest_crashes"] += 1
                        self.by_owner[d.name]["guest_crashes"] += 1
        self.totals.update(faults)
        return faults

    def sample_scope_oom(self, device):
        if not device.scope:
            return
        scope = Path("/sys/fs/cgroup") / device.scope.lstrip("/") / "memory.events"
        try:
            identity = device.scope, scope.stat().st_ino
            value = dict(line.split() for line in scope.read_text().splitlines()).get("oom_kill")
        except OSError:
            return
        if value is not None:
            kills = int(value)
            self.by_owner[device.name]["cgroup_oom_kills"] += max(0, kills - self.scope_oom.get(identity, 0))
            self.scope_oom[identity] = kills
            self.oom_scopes[device.name].add(identity)

    def sample_lifecycle(self, devices, probes):
        owners = {probe["app_identity"]: name for name, probe in probes.items()}
        _, processes, _ = resources(devices, owners, None)
        return self.sample(devices, processes)

    def guest_faults(self, name):
        counts = self.by_owner[name]
        return {"renderer_log_fault_lines": counts["renderer_log_fault_lines"],
                "guest_crashes": counts["guest_crashes"],
                "oom_log_lines": counts["oom_log_lines"],
                "cgroup_oom_kills": counts["cgroup_oom_kills"] if self.oom_scopes[name] else None,
                "cgroup_scopes_observed": len(self.oom_scopes[name])}


def renderer_timings(processes, baselines):
    """Read one process-wide mtlvk metrics dump per renderer when SIGUSR1 is supported."""
    output = []
    requests = []
    for process in processes:
        if process["name"] != "mtlvk":
            continue
        pid, start_ticks = process_identity(process)
        row = {"pid": pid, "start_ticks": start_ticks, "device": process["device"],
               "devices_served": process["devices_served"], "mean_vk_submit_call_ms": None}
        output.append(row)
        folder = PROC / str(pid)
        try:
            caught = re.search(r"^SigCgt:\s+([a-f\d]+)$", read(folder / "status"), re.M | re.I)
            if not caught or not int(caught[1], 16) & (1 << (signal.SIGUSR1 - 1)):
                row["status"] = "metrics_signal_unavailable"
                continue
            log = (folder / "fd/2").resolve(strict=True)
            if not log.is_file() or not log.match("*mtlvk*.log"):
                row["status"] = "metrics_log_unavailable"
                continue
            offset = log.stat().st_size
            fd = os.pidfd_open(pid)
            try:
                current = proc_stat(pid)
                if not current or process_identity(current) != (pid, start_ticks):
                    raise ProcessLookupError(pid)
                signal.pidfd_send_signal(fd, signal.SIGUSR1)
            finally:
                os.close(fd)
            requests.append((row, log, offset))
        except OSError as exc:
            row.update(status="metrics_request_failed", detail=str(exc))
    deadline = time.monotonic() + 2
    for row, log, offset in requests:
        try:
            with log.open("rb") as handle:
                handle.seek(offset)
                while True:
                    raw = handle.readline()
                    if raw.endswith(b"\n") and b"mtlvk metrics:" in raw:
                        fields = {k.decode(): int(v) for k, v in re.findall(
                            rb"\b(submissions|submit_call_nanos)\s*:\s*(\d+)", raw
                        )}
                        if len(fields) == 2:
                            identity = row["pid"], row["start_ticks"]
                            now = time.monotonic()
                            previous = baselines.get(identity)
                            baselines[identity] = now, fields
                            row.update(status="baseline", counters=fields)
                            if previous:
                                diff = {k: v - previous[1][k] for k, v in fields.items()}
                                row.update(status="no_valid_interval", interval_seconds=now - previous[0])
                                if diff["submissions"] > 0 and diff["submit_call_nanos"] >= 0:
                                    row.update(status="measured", submissions=diff["submissions"],
                                               mean_vk_submit_call_ms=diff["submit_call_nanos"] / diff["submissions"] / 1e6)
                            break
                    if time.monotonic() >= deadline:
                        row["status"] = "metrics_dump_missing"
                        break
                    if not raw.endswith(b"\n"):
                        handle.seek(-len(raw), os.SEEK_CUR)
                        time.sleep(.025)
        except OSError as exc:
            row.update(status="metrics_read_failed", detail=str(exc))
    return output


def restart_device(device, active_seconds, baseline, stop, record):
    try:
        device.start_app(active_seconds, "restart", record)
        device.await_app_ready(stop, record, prior=baseline)
    except (OSError, RuntimeError, ValueError, subprocess.SubprocessError):
        # The attempt already records the failure. Keep observing the other guests.
        return


def clock_progressed(prior, new):
    return (new["inode"] == prior["inode"] and new["bytes"] > prior["bytes"]
            and new["frame_clock_ns"] > prior["frame_clock_ns"])


def verify_still_ready(device, expected_identity, stop, timeout=60):
    deadline = time.monotonic() + timeout
    last_error = "No verification probe completed"
    reactivated = False
    while not stop.is_set() and time.monotonic() < deadline:
        probe = device.probe(deadline=deadline, expected_identity=expected_identity, snapshot_timeout=25)
        if "error" not in probe:
            return probe
        last_error = probe["error"]
        if (not reactivated and probe.get("app_suspended")
                and probe.get("suspended_identity") == expected_identity):
            reactivated = True
            try:
                device.activate_foreground()
            except (OSError, RuntimeError, subprocess.SubprocessError):
                pass
            stop.wait(1.0)
            continue
        if not probe.get("ax_label_missing"):
            break
        stop.wait(.5)
    raise RuntimeError(
        f"{device.name} did not remain foreground/ready while peer guests launched: {last_error}"
    )


def active_run(args, devices, report, diagnostics, output, stop, *, staged_launch=False):
    errors = report["errors"]
    target = devices[0]
    restart = report["restart"] = {"device": target.name, "peer_overlap": [], "status": "not_attempted"}
    target.startup["app_relaunch"] = restart
    restart_at = max(INTERVAL, (args.seconds // 2 // INTERVAL) * INTERVAL)
    restart_job = None
    rings = {}
    thread = None
    failures = {}
    previous_frame = {}
    previous_change = {}
    frame_intervals, frame_ages, visible_intervals = defaultdict(list), defaultdict(list), defaultdict(list)
    renderer_baselines = {}
    suspended_probes = 0
    recovery_pixels = False
    peer_restart_pixels = defaultdict(set)
    samples = []
    ticks = list(range(INTERVAL, args.seconds, INTERVAL)) + [args.seconds]
    if ticks[-1] - ticks[-2] < 12:
        del ticks[-2]  # Merge the tail so it spans a full fixture flush.
    report["checkpoints_expected"] = len(ticks)
    try:
        for d in devices:
            rings[d.name] = RingObserver(d)
        thread = threading.Thread(target=capture_rings, args=(rings, stop, failures))
        thread.start()
        with ThreadPoolExecutor(max_workers=len(devices) + 2) as pool:
            if staged_launch:
                # Stage initial Compose cold starts on multi-device runs so 6 simultaneous
                # Skiko/Lavapipe launches on 4 vCPUs do not exceed SpringBoard's startup watchdog,
                # then verify all guests simultaneously remain foreground/ready before starting the window.
                extra_headroom = 45 * len(devices)
                staged_probes = {}
                for d in devices:
                    record = d.startup.setdefault("initial_launch", {})
                    d.start_app(args.seconds, "launch", record, extra_headroom=extra_headroom)
                    staged_probes[d.name] = d.await_app_ready(stop, record)
                verify_jobs = {
                    d.name: pool.submit(verify_still_ready, d, staged_probes[d.name]["app_identity"], stop)
                    for d in devices
                }
                baseline_probes = {name: job.result() for name, job in verify_jobs.items()}
            else:
                boot_probes = {d.name: pool.submit(d.await_app_ready, stop, d.startup["initial_launch"]) for d in devices}
                baseline_probes = {name: job.result() for name, job in boot_probes.items()}
            report["baseline_probes"] = baseline_probes
            previous_probe = baseline_probes.copy()
            limits = check_admission(args, report, previous_probe, "workload_ready")
            (args.evidence / "limits-before.json").write_text(json.dumps(limits, indent=2) + "\n")
            report["admission"]["status"] = "admitted"
            owners = {p["app_identity"]: name for name, p in baseline_probes.items()}
            host, procs, prior_resources = resources(devices, owners, None)
            baseline_renderers = {process_identity(p) for p in procs if p["name"] == "mtlvk"}
            if not baseline_renderers:
                raise ValueError("No mtlvk process while the Compose graphics workloads are active")
            boot_faults = diagnostics.sample(devices, procs)
            report["pre_window_faults"] = boot_faults
            report["baseline_renderer_timings"] = renderer_timings(procs, renderer_baselines)
            zero = time.monotonic()
            report["active_started_unix_ns"] = time.time_ns()
            lo = zero
            wall_lo = report["active_started_unix_ns"]
            try:
                for tick in ticks:
                    wall_hi = report["active_started_unix_ns"] + tick * 1_000_000_000
                    hi = zero + tick
                    time.sleep(max(0, hi - time.monotonic()))
                    lag = time.monotonic() - hi
                    tick_errors = []
                    if lag >= INTERVAL:
                        tick_errors.append(f"15-second collection started {lag:.1f}s late")
                    if tick == restart_at:
                        restart["status"] = "failed"
                        restart_job = pool.submit(restart_device, target, args.seconds,
                                                  baseline_probes[target.name], stop, restart)
                    pending = restart_job is not None and not restart_job.done()
                    probe_devices = [d for d in devices if d != target or not pending]
                    stagger_step = 1.5 if len(probe_devices) > 1 else 0.0
                    jobs = {d.name: pool.submit(d.checkpoint_probe, hi + INTERVAL, idx * stagger_step)
                            for idx, d in enumerate(probe_devices)}
                    last_owners = {p["app_identity"]: name for name, p in previous_probe.items()}
                    host, procs, prior_resources = resources(devices, last_owners, prior_resources)
                    timing = pool.submit(renderer_timings, procs, renderer_baselines)
                    faults = diagnostics.sample(devices, procs)
                    if any(faults.values()) or host.get("oom_kills_since_previous_sample", 0):
                        tick_errors.append("Kernel, guest crash, renderer or OOM evidence")
                    capacity_errors = admission_failures([], [], host, feasibility=args.devices > 6)
                    tick_errors.extend(capacity_errors)
                    if {process_identity(p) for p in procs if p["name"] == "mtlvk"} != baseline_renderers:
                        tick_errors.append("Renderer PID/start-time set changed")
                    row = {"kind": "interval", "start_s": lo - zero, "end_s": tick, "schedule_lag_s": lag,
                           "host": host, "processes": procs, "faults": faults, "devices": {},
                           "errors": tick_errors}
                    resource_rows = guest_resources(devices, procs)
                    for d in devices:
                        name = d.name
                        old = previous_probe[name]
                        probe = jobs[name].result() if name in jobs else {"status": "planned_restart"}
                        issues = []
                        ready = restart.get("probe")
                        if d == target and ready and probe.get("app_identity") == ready["app_identity"]:
                            if old["app_identity"] != ready["app_identity"]:
                                old = ready
                        if name not in jobs:
                            suspended_probes += 1
                        elif "error" in probe:
                            issues.append(f"AX/app probe failed: {probe['error']}")
                        else:
                            expected = ready if d == target and ready else baseline_probes[name]
                            if probe["app_identity"] != expected["app_identity"]:
                                issues.append("Unexpected Compose PID/start-time change")
                            if old is previous_probe[name] and not clock_progressed(old["clock"], probe["clock"]):
                                issues.append("Compose clock did not advance monotonically")
                            elif old is not previous_probe[name] and probe["clock"] != old["clock"]:
                                if not clock_progressed(old["clock"], probe["clock"]):
                                    issues.append("Compose clock reset after relaunch readiness")
                            previous_probe[name] = probe
                        began = restart.get("started_unix_ns")
                        ended = restart.get("finished_unix_ns", math.inf)
                        planned_window = d == target and began is not None and began < wall_hi and ended > wall_lo
                        rows = rings[name].window(wall_lo, wall_hi)
                        frames, cadence, ages, intervals, change = frame_metrics(
                            rows, previous_frame.get(name), previous_change.get(name), wall_lo / 1e9, wall_hi / 1e9
                        )
                        if rows:
                            previous_frame[name] = rows[-1]
                        failure = failures.get(name)
                        if failure:
                            issues.append(f"SIMFB reader failed: {failure}")
                        if frames["frame_faults"].get("invalid_frame") or frames["nonmonotonic_publisher_timestamps"]:
                            issues.append("Invalid SIMFB metadata or publication timestamp")
                        if d != target and began is not None:
                            peer_restart_pixels[name].update(
                                frame[4] for frame in rows if began <= frame[2] <= ended and frame[4]
                            )
                        if d == target and ready and ended < wall_hi:
                            recovered = [frame for frame in rows if frame[2] > ended and frame[4]]
                            recovery_pixels |= len({frame[4] for frame in recovered}) >= 2
                        visible_ok = (not failure and not frames["frame_faults"]
                                      and not frames["nonmonotonic_publisher_timestamps"]
                                      and bool(intervals) and frames["max_observed_publication_gap_s"] < INTERVAL)
                        previous_change[name] = change if visible_ok and not planned_window else None
                        if not planned_window:
                            if visible_ok:
                                visible_intervals[name].extend(intervals)
                            else:
                                issues.append("Missing valid independently observed visible frame intervals")
                            frame_intervals[name].extend(cadence)
                            frame_ages[name].extend(ages)
                            if frames["frame_faults"].get("blank_or_uniform"):
                                issues.append("Blank or uniform SIMFB content")
                            if frames["sampled_pixel_signatures"] < 2 or not cadence or not ages:
                                issues.append("Insufficient changing pixels, publication intervals or renderer frame-age samples")
                            if frames["max_observed_publication_gap_s"] >= INTERVAL:
                                issues.append("SIMFB publication gap reached 15 seconds")
                        else:
                            # Sequence/metadata checks above still apply to the target during relaunch.
                            for frame in rows:
                                if not (began is not None and began <= frame[2] <= ended) and frame[5]:
                                    issues.append("Bad SIMFB content outside the deliberate restart")
                                    break
                        resource = resource_rows[name]
                        if resource["rss_kib"] is None or resource["cpu_pct_one_core"] is None:
                            issues.append("Missing attributed guest CPU or RSS")
                        row["devices"][name] = {"probe": probe, "frames": frames, "resources": resource,
                                                "visible_frame_window_passed": visible_ok and not planned_window,
                                                "planned_restart_window": planned_window, "errors": issues}
                        tick_errors.extend(f"{name}: {issue}" for issue in issues)
                    row["renderer_timings"] = timing.result()
                    samples.append(row)
                    output.write(json.dumps(row, allow_nan=False) + "\n")
                    output.flush()
                    errors.extend(f"+{tick}s {issue}" for issue in tick_errors)
                    lo = hi
                    wall_lo = wall_hi
                if restart_job is None or not restart_job.done():
                    errors.append("Target app did not recover within the timed run")
            finally:
                stop.set()
    finally:
        stop.set()
        if thread is not None:
            thread.join()
        for ring in rings.values():
            ring.close()
        report["samples_collected"] = len(samples)
        report["planned_restart_probe_skips"] = suspended_probes
        clock_recovered = restart.get("probe")
        if clock_recovered and restart.get("finished_monotonic_s", math.inf) <= zero + args.seconds:
            restart["changing_pixels_after_recovery"] = recovery_pixels
            if not recovery_pixels:
                errors.append("No changing target pixels after restart recovery")
            for d in devices[1:]:
                overlaps = [s["end_s"] for s in samples if successful_overlap(s["devices"][d.name], restart)]
                restart["peer_overlap"].append({"device": d.name, "checkpoint_seconds": overlaps,
                                                "distinct_pixel_signatures": len(peer_restart_pixels[d.name])})
            peers_continued = all(p["checkpoint_seconds"] and p["distinct_pixel_signatures"] >= 2
                                  for p in restart["peer_overlap"])
            if not peers_continued:
                errors.append("Peer AX/app/renderer continuity was not witnessed during the target restart")
            if recovery_pixels and peers_continued:
                restart["status"] = "passed"
        elif restart_job is not None:
            errors.append(restart.get("error", "Restart had no verified Compose recovery inside the active window"))
        if samples:
            if samples[-1]["devices"][target.name]["probe"].get("status") == "planned_restart":
                errors.append("Final target AX/app probe was skipped during restart")
        write_metrics(report, devices, samples, frame_intervals, frame_ages, visible_intervals)
        if len(samples) != len(ticks):
            errors.append("Active window did not collect every scheduled checkpoint")


def successful_overlap(device_sample, restart):
    probe = device_sample["probe"]
    return (not device_sample["errors"] and "app_identity" in probe
            and probe["started_monotonic_s"] < restart["finished_monotonic_s"]
            and probe["finished_monotonic_s"] > restart["started_monotonic_s"])


def write_metrics(report, devices, samples, frame_intervals, frame_ages, visible_intervals):
    host_fields = ("cpu_busy_pct", "memory_used_kib", "memory_available_kib", "swap_used_kib",
                   "disk_free_kib", "tracked_process_rss_kib_sum")
    report["host_metrics"] = {key: distribution(s["host"][key] for s in samples) for key in host_fields}
    report["host_metrics"]["tracked_process_rss_kib_last_minus_first"] = (
        samples[-1]["host"]["tracked_process_rss_kib_sum"] - samples[0]["host"]["tracked_process_rss_kib_sum"]
        if samples else None
    )
    report["host_metrics"]["mtlvk_mean_vk_submit_call_ms"] = distribution(
        r["mean_vk_submit_call_ms"] for s in samples for r in s["renderer_timings"]
    )
    groups = defaultdict(list)
    for sample in samples:
        for p in sample["processes"]:
            groups[(p["device"], p["name"], p["pid"], p["start_ticks"])].append(p)
    report["process_metrics"] = [
        {"device": ident[0], "name": ident[1], "pid": ident[2], "start_ticks": ident[3],
         "devices_served": sorted({d for p in group for d in p.get("devices_served", [])}),
         "rss_kib": distribution(p["rss_kib"] for p in group),
         "rss_kib_last_minus_first": group[-1]["rss_kib"] - group[0]["rss_kib"],
         "cpu_pct_one_core": distribution(p["cpu_pct_one_core"] for p in group)}
        for ident, group in sorted(groups.items())
    ]
    for device in devices:
        name = device.name
        all_windows = [s["devices"][name] for s in samples]
        probes = [w["probe"] for w in all_windows if w["probe"].get("status") != "planned_restart"]
        active_windows = [w for w in all_windows if not w["planned_restart_window"]]
        windows = [w["frames"] for w in active_windows]
        failed = sum("error" in p for p in probes)
        visible_failures = sum(not w["visible_frame_window_passed"] for w in active_windows)
        resource = {}
        for key, unit in (("rss_kib", "rss_kib"), ("cpu_pct_one_core", "cpu_percentage_points")):
            points = [(s["host"]["sample_monotonic_s"], s["devices"][name]["resources"][key])
                      for s in samples]
            resource[key] = measured(value for _, value in points)
            resource[f"{unit}_growth_per_min"] = growth(points)
            resource[f"{key}_growth_sample_count"] = resource[key]["n"]
        report["devices"][name].update(
            probe_attempts=len(probes), probe_failures=failed, probe_failure_rate=failed / len(probes) if probes else None,
            ax_first_attempt_label_misses=sum(p.get("ax_initial_miss", p).get("ax_label_missing", False)
                                              for p in probes),
            ax_confirmation_attempts=sum(p.get("ax_retry_count", 0) for p in probes),
            ax_confirmation_successes=sum(p.get("ax_retry_count", 0) and "error" not in p for p in probes),
            failed_checkpoints=sum(bool(w["errors"]) for w in all_windows),
            total_checkpoints=len(all_windows),
            ax_app_probe_ms=measured(p.get("checkpoint_latency_ms", p["latency_ms"])
                                     if "error" not in p else None for p in probes),
            resources=resource,
            visible_frame_interval_ms={
                **distribution(visible_intervals.get(name, [])), "window_attempts": len(active_windows),
                "window_failures": visible_failures,
                "window_failure_rate": visible_failures / len(active_windows) if active_windows else None,
            },
            observed_publication_fps=distribution(w["observed_publication_fps"] for w in windows),
            sampled_pixel_changes_per_second=distribution(w["sampled_pixel_changes_per_second"] for w in windows),
            unobserved_sequences=sum(w["unobserved_sequences"] for w in windows),
            publication_interval_ms=distribution(frame_intervals.get(name, [])),
            renderer_frame_age_ms=distribution(frame_ages.get(name, [])),
            max_observed_publication_gap_s=max((w["max_observed_publication_gap_s"] for w in windows), default=None),
        )


STARTUP_METRICS = {
    "cold_boot": ("boot_to_home_ms",),
    "warm_boot": ("boot_to_home_ms",),
    "initial_launch": ("app_ready_ms", "app_ax_ready_ms", "workload_ready_ms"),
    "app_relaunch": ("app_ready_ms", "app_ax_ready_ms", "workload_ready_ms"),
}


def startup_metrics(devices):
    return {
        phase: {
            field: measured(d.startup[phase].get(field) for d in devices
                            if "started_monotonic_s" in d.startup.get(phase, {}))
            for field in fields
        }
        for phase, fields in STARTUP_METRICS.items()
    }


def render(report, evidence):
    def metric(entry, *stats):
        return " / ".join(f"{entry[s]:.2f}" if entry.get(s) is not None else "—" for s in stats)

    report["status"] = "failed" if report["errors"] else "passed"
    (evidence / "summary.json").write_text(json.dumps(report, indent=2, allow_nan=False) + "\n")
    hw = report.get("runner_hardware") or {}
    lines = [
        f"### Compose endurance · {report['device_count']} devices",
        "",
        f"**{report['status']}** · {report['duration_seconds']}s target · "
        f"LP_NUM_THREADS={report['lp_num_threads'] or 'unset'} · "
        f"{report['admission']['mode']} admission **{report['admission']['status']}** · "
        f"CPU `{hw.get('cpu_model', 'unknown')}` ({hw.get('logical_cpus', '?')} vCPU)",
        "",
        "| Startup phase | Successful / attempted | p50 / p95 / p99 / max (ms) |",
        "| --- | ---: | ---: |",
    ]
    for phase, fields in report["startup_metrics"].items():
        for field, stats in fields.items():
            lines.append(f"| {phase} · {field} | {stats['n']} / {stats['attempts']} | "
                         f"{metric(stats, 'p50', 'p95', 'p99', 'max')} |")
    lines.extend([
        "",
        "| Guest | Visible interval ms p50 / p95 / p99 / max | Failed visible windows | "
        "CPU p95 (% of one core) | RSS p95 (KiB) | RSS growth (KiB/min) | Renderer fault lines | Scope OOM kills |",
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
    ])
    for name, d in report["devices"].items():
        visible = d["visible_frame_interval_ms"]
        resource = d["resources"]
        faults = d["faults"]
        lines.append(f"| {name} | {metric(visible, 'p50', 'p95', 'p99', 'max')} | "
                     f"{visible['window_failures']} / {visible['window_attempts']} | "
                     f"{metric(resource['cpu_pct_one_core'], 'p95')} | {metric(resource['rss_kib'], 'p95')} | "
                     f"{metric(resource, 'rss_kib_growth_per_min')} | {faults['renderer_log_fault_lines']} | "
                     f"{faults['cgroup_oom_kills'] if faults['cgroup_oom_kills'] is not None else '—'} |")
    host = report["host_metrics"]

    def fault(key):
        return host[key] if host.get(key) is not None else "—"

    lines.extend(["", f"App relaunch **{report.get('restart', {}).get('status', 'not_attempted')}**. "
                  f"Host CPU p95 **{metric(host.get('cpu_busy_pct', {}), 'p95')}%**. "
                  f"Renderer fault lines **{fault('renderer_log_fault_lines')}**. "
                  f"Kernel fault lines **{fault('kernel_fault_lines')}**. OOM kills **{fault('oom_kills')}**.",
                  "", "Visible frame intervals use changes in the sampled viewport pixels.", ""])
    for name, d in report["devices"].items():
        lines.append(f"- {name} AX first-attempt label misses **{d['ax_first_attempt_label_misses']}**. "
                     f"Successful confirmations **{d['ax_confirmation_successes']} / {d['ax_confirmation_attempts']}**.")
    lines.extend(f"- {error.replace(chr(10), ' ')}" for error in report["errors"][:30])
    if len(report["errors"]) > 30:
        lines.append(f"- {len(report['errors']) - 30} additional errors in summary.json.")
    markdown = "\n".join(lines) + "\n"
    (evidence / "summary.md").write_text(markdown)
    if step_summary := os.getenv("GITHUB_STEP_SUMMARY"):
        with open(step_summary, "a") as handle:
            handle.write(markdown)


def cleanup(devices, errors):
    for d in reversed(devices):
        try:
            command("x86sim", "stop", d.name, timeout=60, log=d.evidence / "stop.log")
        except (OSError, RuntimeError, subprocess.SubprocessError) as exc:
            errors.append(f"{d.name} stop: {exc}")
    for d in reversed(devices):
        try:
            command("x86sim", "device", "delete", d.name, "--stop", "--json", timeout=90,
                    log=d.evidence / "delete.log")
        except (OSError, RuntimeError, subprocess.SubprocessError) as exc:
            if d.path is None or d.path.exists() or d.ring.exists():
                errors.append(f"{d.name} delete: {exc}")
        if (d.path and d.path.exists()) or d.ring.exists():
            errors.append(f"{d.name} state or ring survived cleanup")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--evidence", required=True, type=Path)
    parser.add_argument("--fixture", required=True, type=Path)
    parser.add_argument("--devices", required=True, type=int)
    parser.add_argument("--allow-feasibility", action="store_true")
    parser.add_argument("--seconds", default=600, type=int)
    parser.add_argument("--feature-preset", default="default", choices=("default", "lean", "lean-no-wallet"))
    parser.add_argument("--fidelity", default="fast", choices=("1x", "fast", "high"))
    args = parser.parse_args()
    try:
        device_counts([args.devices], allow_feasibility=args.allow_feasibility, allow_single=True)
    except ValueError as exc:
        parser.error(str(exc))
    if not 30 <= args.seconds <= 1800:
        parser.error("--seconds must be between 30 and 1800")
    if (os.getenv("GITHUB_ACTIONS"), os.getenv("RUNNER_OS"), os.getenv("RUNNER_ARCH"),
            os.getenv("RUNNER_ENVIRONMENT")) != ("true", "Linux", "X64", "github-hosted"):
        parser.error("Use a standard GitHub-hosted Ubuntu Actions runner")
    os.environ["X86SIM_MAX_DEVICES"] = str(args.devices)
    if args.devices > 1:
        os.environ.update(
            X86SIM_TOTAL_MEM_MAX="13G",
            X86SIM_MIN_FREE_MEM="2G" if args.devices >= 4 else ("3G" if args.devices >= 3 else "5G"),
            X86SIM_MAX_LOAD="6x" if args.devices >= 4 else ("5x" if args.devices >= 3 else "4x"),
        )
        if args.devices >= 3:
            os.environ.setdefault("MTLVK_TEXTURE_POOL_MB", "256" if args.devices >= 4 else "192")
    args.evidence.mkdir(parents=True, exist_ok=True)
    devices = [Device(f"dev-{i}", args.evidence) for i in range(1, args.devices + 1)]
    report = {"schema_version": 3, "device_count": args.devices, "duration_seconds": args.seconds,
              "interval_seconds": INTERVAL, "runtime_build": RUNTIME_BUILD, "lp_num_threads": os.getenv("LP_NUM_THREADS"),
              "mtlvk_texture_pool_mb": os.getenv("MTLVK_TEXTURE_POOL_MB"),
              "x86sim_os_log": os.getenv("X86SIM_OS_LOG", "default"),
              "feature_preset": args.feature_preset,
              "fidelity": args.fidelity,
              "a64_jobs": os.getenv("A64_JOBS", "std"),
              "a64_bootwatch": os.getenv("A64_BOOTWATCH", "0"),
              "runner_hardware": host_hardware(),
              "admission": {"mode": "feasibility" if args.devices > 6 else "qualification",
                            "status": "not_run", "checks": []},
              "devices": {d.name: {"startup": d.startup} for d in devices},
              "samples_collected": 0, "errors": []}
    attempted = []
    stop = threading.Event()
    diagnostics = Diagnostics()
    with (args.evidence / "samples.jsonl").open("w") as output:
        try:
            report["x86sim"] = json.loads((args.evidence / "x86sim-build.json").read_text())
            command("sha256sum", "--check", "app.sha256", cwd=args.fixture,
                    log=args.evidence / "fixture-check.log")
            command("tar", "-xf", "ComposeQualification.tar", cwd=args.fixture, timeout=60)
            for name in ("app.sha256", "graphics-build-provenance.txt"):
                shutil.copyfile(args.fixture / name, args.evidence / name)
            fixture = args.fixture.resolve() / "Qualification.app"
            if not os.access(fixture / "Qualification", os.X_OK):
                raise ValueError("Compose fixture executable is missing")
            # Keep startup diagnostics distinct from fault messages that predate the benchmark.
            report["kernel_faults_before_boot"] = diagnostics.sample([], [])["kernel"]
            diagnostics.totals.clear()
            report["oom_kill_count_before_boot"] = host_oom_kills()
            report["admission"]["status"] = "incomplete"
            check_admission(args, report, [], "preflight", initial=True)
            running = []
            staged_cold = len(devices) > 1
            for d in devices:
                if d.ring.exists():
                    raise ValueError(f"Unexpected pre-existing ring for {d.name}")
                attempted.append(d)
                d.prepare(fixture, feature_preset=args.feature_preset, fidelity=args.fidelity)
                report["devices"][d.name]["container_path_sha256"] = hashlib.sha256(os.fsencode(d.container)).hexdigest()
                if staged_cold:
                    check_admission(args, report, [d.name], f"{d.name}:cold")
                    diagnostics.sample_lifecycle(attempted, {})
                    d.stop_for_warm()
                else:
                    running.append(d.name)
                    check_admission(args, report, running, f"{d.name}:cold")
                    diagnostics.sample_lifecycle(attempted, {})
            if len({d.container for d in devices}) != len(devices):
                raise ValueError("App data containers are not distinct")
            for d in devices:
                if staged_cold:
                    d.warm_boot_up()
                    running.append(d.name)
                else:
                    d.warm_restart()
                check_admission(args, report, running, f"{d.name}:warm")
                diagnostics.sample_lifecycle(attempted, {})
            if not staged_cold:
                with ThreadPoolExecutor(max_workers=len(devices)) as pool:
                    jobs = [pool.submit(d.start_app, args.seconds, "launch", d.startup.setdefault("initial_launch", {}))
                            for d in devices]
                    for job in jobs:
                        job.result()
            active_run(args, devices, report, diagnostics, output, stop, staged_launch=staged_cold)
            check_admission(args, report, running, "active_end")
        except (Exception, KeyboardInterrupt) as exc:
            report["errors"].append(f"{type(exc).__name__}: {exc}")
        finally:
            stop.set()
            if "host_metrics" not in report:
                write_metrics(report, devices, [], {}, {}, {})
            host = report["host_metrics"]
            if "oom_kill_count_before_boot" in report:
                try:
                    # The last scan also covers failed preparations and faults after the last resource sample.
                    report["end_probe_faults"] = diagnostics.sample_lifecycle(
                        attempted, report.get("baseline_probes", {})
                    )
                except (OSError, RuntimeError, ValueError, KeyError, subprocess.SubprocessError) as exc:
                    report["errors"].append(f"Final diagnostics failed: {exc}")
                host.update(kernel_fault_lines=diagnostics.totals["kernel"],
                            renderer_log_fault_lines=diagnostics.totals["renderer"],
                            guest_crashes=diagnostics.totals["guest_crashes"],
                            oom_log_lines=diagnostics.totals["oom_log_lines"],
                            oversized_renderer_lines=diagnostics.totals["oversized_renderer_lines"])
                try:
                    host["oom_kills"] = host_oom_kills() - report["oom_kill_count_before_boot"]
                except (OSError, KeyError, ValueError) as exc:
                    report["errors"].append(f"Final host OOM count unavailable: {exc}")
                if any(diagnostics.totals.values()) or host.get("oom_kills"):
                    report["errors"].append("Kernel, renderer, guest crash or OOM evidence during the cell")
            for d in devices:
                faults = diagnostics.guest_faults(d.name)
                report["devices"][d.name]["faults"] = faults
                if faults["cgroup_oom_kills"]:
                    report["errors"].append(f"{d.name}: cgroup recorded {faults['cgroup_oom_kills']} OOM kills")
                report["devices"][d.name]["startup_metrics"] = startup_metrics([d])
            guest_names = {d.name for d in devices}
            for field in ("renderer_log_fault_lines", "oom_log_lines"):
                report[f"host_shared_{field}"] = diagnostics.by_owner["host-shared"][field]
                report[f"unattributed_{field}"] = sum(counts[field] for owner, counts in diagnostics.by_owner.items()
                                                      if owner not in guest_names and owner != "host-shared")
            report["startup_metrics"] = startup_metrics(devices)
            cleanup(attempted, report["errors"])
            render(report, args.evidence)
    return bool(report["errors"])


def interrupted(_signum, _frame):
    raise KeyboardInterrupt("Actions interrupted the benchmark")


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, interrupted)
    raise SystemExit(main())
