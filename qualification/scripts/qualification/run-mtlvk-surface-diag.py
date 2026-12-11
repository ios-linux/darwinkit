#!/usr/bin/env python3
"""Collect one active Compose surface-diagnostics window on an Ubuntu Actions runner."""

from contextlib import ExitStack
import json
import os
from pathlib import Path
import re
import select
import signal
import subprocess
import time

BUNDLE = "org.ioslinuxqualification.compose"
SECONDS = 30
NS = 1_000_000_000
CAPABILITIES = "mtlvk_surface_capabilities"
COUNTERS = {"mtlvk_surface_over", "mtlvk_surface_bridge"}
# The zero-copy bridge reports its own totals next to the runtime's counters.
ZERO_COPY = "mtlvk_surface_zero_copy"
EVENTS = COUNTERS | {CAPABILITIES, ZERO_COPY}
TOKEN = re.compile(r"[A-Za-z0-9_]{1,80}")


def wait_for(read, seconds, description):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if result := read():
            return result
        time.sleep(0.1)
    raise RuntimeError(f"Timed out waiting for {description}")


def safe_json(value):
    # The renderer's strings are enum names and labels. Reject paths and free-form text.
    if isinstance(value, dict):
        return all(TOKEN.fullmatch(key) and safe_json(item) for key, item in value.items())
    if isinstance(value, list):
        return all(safe_json(item) for item in value)
    if isinstance(value, str):
        return TOKEN.fullmatch(value) is not None
    return value is None or type(value) in (int, bool)


def records(log, pid, offset=0, end=None):
    with log.open("rb") as handle:
        handle.seek(offset)
        data = handle.read() if end is None else handle.read(end - offset)
    result = []
    for line in data.split(b"\n")[:-1]:
        if not line.startswith(b'{"event":"mtlvk_surface_'):
            continue
        try:
            record = json.loads(line)
        except (ValueError, UnicodeError):
            continue
        if record.get("event") in EVENTS and record.get("pid") == pid and safe_json(record):
            result.append(record)
    return result


def write_jsonl(folder, phase, items):
    (folder / f"{phase}.jsonl").write_text("".join(json.dumps(item) + "\n" for item in items))


def complete_dump(items, final):
    return COUNTERS <= {item["event"] for item in items if item.get("final") is final}


def frame_stamps(clock):
    # Ignore a partial final row while the app is appending its current batch.
    lines = clock.read_text().split("\n")[:-1] if clock.is_file() else []
    return [int(line) for line in lines[1:] if line.isdecimal()]


def main():
    if os.environ.get("GITHUB_ACTIONS") != "true" or os.environ.get("GITHUB_REF") != "refs/heads/main":
        raise RuntimeError("Run this collector on main in GitHub Actions")
    data = Path(os.environ["X86SIM_DATA"])
    private = Path(os.environ["RUNNER_TEMP"]) / "surface-diag-private"
    evidence = Path(os.environ["EVIDENCE"])
    device = os.environ["DEVICE"]
    device_dir = data / "var" / f"device-a64-{device}"
    renderer_base = data / "var" / f"run-a64-{device}" / "mtlvk-cpu"
    sim_path = Path(os.environ["X86SIM_CI_DIR"]) / "bin/x86sim"

    def sim(*args, seconds=60, keep_renderer=False):
        env = dict(os.environ)
        if keep_renderer:
            env.update(A64_DEVICE=str(device_dir), A64_KEEP_MTLVK="1")
        with (private / "commands.log").open("a") as log:
            try:
                return subprocess.run(
                    [sim_path, *args], env=env, stdout=subprocess.PIPE, stderr=log,
                    text=True, check=True, timeout=seconds,
                ).stdout.strip()
            except (OSError, subprocess.SubprocessError):
                command = args[2] if args[0] == "--phone" else args[0]
                raise RuntimeError(f"x86Sim command failed ({command})") from None

    def phone(*args, **kwargs):
        return sim("--phone", device, *args, **kwargs)

    def app_pid():
        app, = json.loads(phone("app-state", BUNDLE, "--json"))["apps"]
        processes = app["processes"]
        if not app["running"] or not processes or any(
            item.get("state") in {"background", "suspended"} for item in processes
        ):
            raise RuntimeError("Compose was outside the foreground")
        pid, = {int(item["host_pid"]) for item in processes if item.get("host_pid")}
        return pid

    sim("device", "create", "--model", "iPhone 17 Pro", "--ios", "24B8117", device, seconds=180)
    sim("fidelity", device, "fast")
    phone("gpu", "set", "cpu")
    sim("start", device, "--wait", "120", seconds=300)
    phone("wait", "home", "600", seconds=620)
    phone("install", str(private / "fixture/Qualification.app"), seconds=180)
    phone("launch", "--terminate-running-process", "--env", "QUALIFICATION_GRAPHICS_MODE=compose",
          "--env", "QUALIFICATION_GRAPHICS_SECONDS=210", BUNDLE, seconds=85)

    documents = Path(phone("get_app_container", BUNDLE, "data")).resolve() / "Documents"
    if not documents.is_relative_to(device_dir.resolve()):
        raise RuntimeError("Compose container escaped the device directory")
    clock = documents / "graphics-compose-clock.csv.partial"
    wait_for(lambda: frame_stamps(clock), 90, "Compose frame-clock samples")

    pid = int(renderer_base.with_suffix(".pid").read_text())
    proc = Path("/proc") / str(pid)
    log = renderer_base.with_suffix(".log")
    with ExitStack() as stack:
        renderer = os.pidfd_open(pid)
        stack.callback(os.close, renderer)
        compose = app_pid()
        app = os.pidfd_open(compose)
        stack.callback(os.close, app)
        if (proc / "comm").read_text().strip() != "mtlvk" or not (proc / "fd/2").samefile(log):
            raise RuntimeError("mtlvk stderr did not resolve to the selected device log")
        # Check the environment first: without MTLVK_SURFACE_DIAG=1 no build logs capabilities.
        renderer_env = set((proc / "environ").read_bytes().split(b"\0"))
        if not {
            b"MTLVK_SURFACE_DIAG=1", b"MESA_SHADER_CACHE_DISABLE=true",
            os.fsencode(f"VK_DRIVER_FILES={os.environ['SYSTEM_LVP_ICD']}"),
        } <= renderer_env:
            raise RuntimeError("mtlvk did not inherit the measurement environment")
        seen = records(log, pid)
        capabilities = [item for item in seen if item["event"] == CAPABILITIES]
        if not capabilities:
            # Event names come from the fixed EVENTS set. A renderer that reports only its own
            # counters was built without metal2vulkan-runtime's surface-diag feature.
            observed = ",".join(sorted({item["event"] for item in seen})) or "none"
            raise RuntimeError(
                "Missing capabilities from the feature-enabled renderer "
                f"(observed surface events: {observed}); build mtlvk with surface-diag "
                "forwarded to a metal2vulkan-runtime revision that has surface-diag"
            )
        write_jsonl(evidence, "capabilities", capabilities)
        maps = (proc / "maps").read_text().splitlines()
        library = os.environ["SYSTEM_LVP_LIBRARY"]
        if not any(line.rsplit(maxsplit=1)[-1] == library for line in maps) or not re.search(
            r"^mtlvk: Vulkan driver llvmpipe .*\bMesa 25[.]2[.]8(?=[- +~]|$)",
            log.read_text(errors="replace"), re.MULTILINE,
        ):
            raise RuntimeError("mtlvk did not load Ubuntu system Mesa 25.2.8 lavapipe")

        def read_dump(offset):
            items = records(log, pid, offset)
            return items if complete_dump(items, final=False) else None

        def boundary():
            offset = log.stat().st_size
            stamp = time.clock_gettime_ns(time.CLOCK_BOOTTIME)
            signal.pidfd_send_signal(renderer, signal.SIGUSR1)
            return offset, stamp

        start_offset, start = boundary()
        first = wait_for(lambda: read_dump(start_offset), 15, "start surface counters")
        write_jsonl(evidence, "start", first)
        deadline = start + SECONDS * NS
        time.sleep(max(0, (deadline - time.clock_gettime_ns(time.CLOCK_BOOTTIME)) / NS))
        end_offset, end = boundary()
        write_jsonl(evidence, "start", records(log, pid, start_offset, end_offset))
        last = wait_for(lambda: read_dump(end_offset), 15, "end surface counters")
        write_jsonl(evidence, "end", last)

        def covered_clock():
            stamps = frame_stamps(clock)
            return stamps if stamps and stamps[-1] >= end else None

        stamps = wait_for(covered_clock, 35, "Compose frame-clock coverage through the end signal")
        active = [stamp for stamp in stamps if start <= stamp < min(end, deadline)]
        bins = {(stamp - start) // (10 * NS) for stamp in active}
        if stamps[0] > start or len(bins) != 3 or any(b < a for a, b in zip(stamps, stamps[1:])):
            raise RuntimeError("Compose frame activity did not cover the measurement window")
        if select.select([renderer, app], [], [], 0)[0] or app_pid() != compose:
            raise RuntimeError("Compose or mtlvk restarted during collection")
        (evidence / "window.json").write_text(json.dumps({
            "renderer_pid": pid,
            "clock": "CLOCK_BOOTTIME",
            "seconds": SECONDS,
            "start_signal_ns": start,
            "end_signal_ns": end,
            "compose_frames": len(active),
        }, indent=2) + "\n")

        # The top-level stop command kills mtlvk. The boot subcommand can keep it
        # alive until its last clients disconnect and the idle timer emits the final report.
        stop_offset = log.stat().st_size
        write_jsonl(evidence, "end", records(log, pid, end_offset, stop_offset))
        sim("ctl", "boot", "--stop", keep_renderer=True)
        if not select.select([renderer], [], [], 50)[0]:
            raise RuntimeError("mtlvk did not exit after the phone stopped")
        finals = records(log, pid, stop_offset)
        write_jsonl(evidence, "teardown", finals)
        with log.open("rb") as handle:
            handle.seek(stop_offset)
            idle = b"exiting (MTLVK_IDLE_EXIT)" in handle.read()
        if not idle or not complete_dump(finals, final=True):
            raise RuntimeError("Missing mtlvk idle-exit marker or final surface counters")


if __name__ == "__main__":
    try:
        main()
    except RuntimeError as error:
        raise SystemExit(f"::error::{error}") from None
