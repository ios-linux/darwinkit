#!/usr/bin/env bash
# GitHub Actions entry points:
#   install EVIDENCE CI_HELPER          Select and install the AppImage.
#   run EVIDENCE FIXTURE DEVICES SECONDS
# FIXTURE is the downloaded synthetic-compose-simulator-fixture directory.
set -euo pipefail

[[ "${GITHUB_ACTIONS:-}" == true ]] || { echo 'Run this entry point in GitHub Actions.' >&2; exit 2; }
mode=${1:?install or run required}
evidence=${2:?evidence directory required}
mkdir -p "$evidence"
export X86SIM_OCR=0 X86SIM_NO_AUTO_AOT=1 A64_BOOTWATCH=0
export X86SIM_SOURCE=${X86SIM_SOURCE:-v0.11.0}
unset SIMFB_RING SIMFB_RING_LINUX
release_sha=fad3d771930c05f526d7c92d43740f1eb3d3cb24

if [[ "$mode" == install ]]; then
  helper=${3:?x86sim CI installer path required}
  work=$(mktemp -d "$RUNNER_TEMP/compose-appimage.XXXXXX")
  trap 'rm -rf -- "$work"' EXIT
  case "$X86SIM_SOURCE" in
    v0.11.0)
      appimage="$work/x86sim-0.11.0-x86_64.AppImage"
      curl -fsSL --retry 3 --max-time 300 \
        "https://github.com/x86sim/x86sim/releases/download/v0.11.0/${appimage##*/}" -o "$appimage"
      (cd "$work" && sha256sum -c "$GITHUB_WORKSPACE/manifests/x86sim-0.11.0.sha256")
      sha=$release_sha
      ;;
    ios-linux-ci-ghcr)
      ref=${X86SIM_GHCR_REF:-ghcr.io/ios-linux/qualification-x86sim-ci:main}
      [[ "$ref" =~ ^ghcr[.]io/ios-linux/(qualification-)?x86sim-ci ]] || { echo "Unsupported GHCR ref: $ref" >&2; exit 2; }
      if [[ -n "${GH_TOKEN:-}" && -n "${GITHUB_ACTOR:-}" ]]; then
        printf '%s' "$GH_TOKEN" | oras login ghcr.io -u "$GITHUB_ACTOR" --password-stdin
      fi
      oras pull "$ref" --output "$work"
      oras logout ghcr.io >/dev/null 2>&1 || true
      mapfile -d '' -t images < <(find "$work" -type f -name '*x86_64.AppImage' -print0)
      [[ ${#images[@]} == 1 && -s "${images[0]}" ]]
      appimage=${images[0]}
      if [[ -f "$work/SHA256SUMS" ]]; then
        (cd "$work" && awk -v file="${appimage##*/}" '$2 == file {print; c++} END {if (c != 1) exit 1}' SHA256SUMS | sha256sum -c -)
      fi
      sha=$ref
      ;;
    ios-linux-ci)
      [[ "${X86SIM_CI_RUN:-}" =~ ^[0-9]+$ ]] || { echo 'Provide x86sim_ci_run.' >&2; exit 2; }
      gh api "repos/ios-linux/x86sim/actions/runs/$X86SIM_CI_RUN" > "$evidence/x86sim-ci-run.json"
      sha=$(jq -er 'select(.path == ".github/workflows/ci.yml" and .conclusion == "success") | .head_sha' \
        "$evidence/x86sim-ci-run.json")
      gh run download "$X86SIM_CI_RUN" --repo ios-linux/x86sim --name x86sim-appimage --dir "$work"
      mapfile -d '' -t images < <(find "$work" -type f -name '*x86_64.AppImage' -print0)
      [[ ${#images[@]} == 1 && -s "${images[0]}" ]]
      appimage=${images[0]}
      if [[ -f "$work/SHA256SUMS" ]]; then
        (cd "$work" && awk -v file="${appimage##*/}" '$2 == file {print; c++} END {if (c != 1) exit 1}' SHA256SUMS | sha256sum -c -)
      fi
      ;;
    *) echo "Unsupported x86sim_source: $X86SIM_SOURCE" >&2; exit 2 ;;
  esac
  digest=$(sha256sum "$appimage")
  jq -n --arg source "$X86SIM_SOURCE" --arg sha "$sha" --arg run "${X86SIM_CI_RUN:-}" \
    --arg appimage_sha256 "${digest%% *}" \
    '{source:$source, commit:$sha, ci_run:($run | select(length > 0) // null), appimage_sha256:$appimage_sha256}' \
    > "$evidence/x86sim-build.json"
  bash "$helper" install "$appimage"
  exit
fi

[[ "$mode" == run && $# == 5 ]] || { echo 'Expected run EVIDENCE FIXTURE DEVICES SECONDS.' >&2; exit 2; }
fixture=$(realpath "$3")
count=$4
seconds=$5
case "$count:${LP_NUM_THREADS:-}" in
  1:|1:1|1:2|3:1|3:2|6:1) ;;
  *) echo 'Unsupported device and LP_NUM_THREADS combination.' >&2; exit 2 ;;
esac
[[ "$seconds" =~ ^[1-9][0-9]{1,3}$ ]] && (( seconds >= 30 && seconds <= 1800 )) ||
  { echo 'SECONDS must be an integer from 30 through 1800.' >&2; exit 2; }
if [[ -z "${LP_NUM_THREADS:-}" ]]; then
  unset LP_NUM_THREADS
fi
export X86SIM_MAX_DEVICES=$count
if (( count > 1 )); then
  export X86SIM_TOTAL_MEM_MAX=13G X86SIM_MIN_FREE_MEM=5G X86SIM_MAX_LOAD=4x
fi

base=compose-base
primary=compose-1
devices=("$primary")
for ((i=2; i<=count; i++)); do
  devices+=("compose-$i")
done
cleanup() {
  local rc=$? device launcher
  if [[ ${MESA_PAIR_CAPTURE:-0} == 1 ]]; then
    local pid captured=0
    while read -r pid; do
      sudo -n /usr/local/bin/mesa-capture --modules "$pid" >> "$evidence/modules.txt" || true
      if (( rc != 0 )); then
        sudo -n /usr/local/bin/mesa-capture --stall "$pid" >> "$evidence/startup.stack" || true
      fi
      captured=1
    done < <(pgrep -x mtlvk || true)
    if (( rc != 0 && ! captured )); then
      echo 'No live renderer at cleanup' >> "$evidence/startup.stack"
    fi
    find "$X86SIM_CACHE" "$X86SIM_DATA" -name '*.workdir' -prune -o -newer "$MESA_PAIR_MARKER" -name 'mtlvk*.log' \
      -exec grep -hEx 'mtlvk progress: commits=[0-9]+ completions=[0-9]+ last_retired=[0-9]+' {} + \
      > "$evidence/queue.txt" || true
  fi
  for device in "${devices[@]}"; do
    launcher="$X86SIM_CACHE/launcher-boot-device-a64-$device.log"
    if [[ -s "$launcher" ]]; then
      tail -n 250 "$launcher" > "$evidence/$device-launcher.log" || true
    fi
    timeout 40 x86sim stop "$device" > "$evidence/$device-stop.log" 2>&1 || true
  done
  if (( count > 1 )); then
    timeout 60 x86sim saved delete "$base" > "$evidence/saved-delete.log" 2>&1 || true
  fi
  if [[ ! -s "$evidence/summary.json" ]]; then
    jq -n --argjson devices "$count" --argjson seconds "$seconds" --argjson exit_code "$rc" \
      '{status:"failed", stage:"device preparation", devices:$devices, seconds:$seconds, exit_code:$exit_code}' \
      > "$evidence/summary.json"
    if [[ -n "${GITHUB_STEP_SUMMARY:-}" ]]; then
      printf '| Devices | Active target | Result |\n| ---: | ---: | --- |\n| %s | %s s | Device preparation failed |\n' \
        "$count" "$seconds" >> "$GITHUB_STEP_SUMMARY"
    fi
  fi
  return "$rc"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

boot() {
  local device=$1
  timeout 300 x86sim start "$device" --wait 120 > "$evidence/$device-boot.log" 2>&1 &&
    timeout 620 x86sim --phone "$device" wait home 600 > "$evidence/$device-home.log" 2>&1
}

(cd "$fixture" && sha256sum -c app.sha256 && tar -xf ComposeQualification.tar)
cp "$fixture/app.sha256" "$evidence/compose-fixture.sha256"
if [[ -s "$fixture/graphics-build-provenance.txt" ]]; then
  cp "$fixture/graphics-build-provenance.txt" "$evidence/"
fi
test -x "$fixture/Qualification.app/Qualification"
{
  date -u +%FT%TZ
  uname -sm
  lscpu
  free -m
  df -h / /mnt
  dpkg-query -W mesa-vulkan-drivers || echo "mesa-vulkan-drivers: not installed (using x86sim bundled Mesa)"
  vulkaninfo --summary || echo "vulkaninfo: unavailable without system ICD"
} > "$evidence/runner.txt" 2>&1

timeout 180 x86sim device create --model 'iPhone 17 Pro' "$primary" > "$evidence/create.txt" 2>&1
x86sim fidelity "$primary" fast
boot "$primary"
X86SIM_APP_AOT=0 timeout 180 x86sim --phone "$primary" install "$fixture/Qualification.app" \
  > "$evidence/install.log" 2>&1

if (( count > 1 )); then
  timeout 120 x86sim stop "$primary" > "$evidence/template-stop.log" 2>&1
  # wait for the stopped guest to release the saved-device lock
  for attempt in {1..9}; do
    if output=$(timeout 180 x86sim saved save "$primary" "$base" 2>&1); then
      printf '%s\n' "$output" >> "$evidence/saved-template.log"
      break
    fi
    printf '%s\n' "$output" >> "$evidence/saved-template.log"
    case "$output" in
      *"is running: stop it first"*) ;;
      *"is running, starting or stopping"*)
        device_path=$(x86sim device path "$primary")
        /usr/bin/python3 scripts/qualification/release-x86sim-orphan-sleeper.py "$device_path" \
          >> "$evidence/saved-template.log" 2>&1 || true
        ;;
      *) exit 1 ;;
    esac
    (( attempt < 9 )) || exit 1
    sleep 5
  done
  x86sim saved list --json | jq -e --arg base "$base" \
    'any(.saved[]; .id == $base and .home_reached == true)' > "$evidence/template-home.json"
  for device in "${devices[@]:1}"; do
    timeout 180 x86sim saved restore "$base" "$device" > "$evidence/$device-restore.log" 2>&1
    x86sim fidelity "$device" fast
  done
  # Stage home-ready guests before launching the apps together.
  for device in "${devices[@]}"; do boot "$device"; done
fi
timeout 30 x86sim limits --json > "$evidence/limits-before.json"
jq -e --args '.usage.running | sort == ($ARGS.positional | sort)' "${devices[@]}" \
  < "$evidence/limits-before.json" > /dev/null

PYTHONPATH="$GITHUB_WORKSPACE/scripts/qualification" /usr/bin/python3 - "$evidence" "$seconds" "${devices[@]}" <<'PY'
from collections import Counter, defaultdict
from concurrent.futures import ThreadPoolExecutor
import csv
import json
import math
import os
from pathlib import Path
import re
import shutil
import statistics
import struct
import subprocess
import sys
import threading
import time

from PIL import Image, ImageStat
from graphics_metrics import read_series, sample_ring, summary as cadence_summary

root = Path(sys.argv[1])
seconds = int(sys.argv[2])
devices = sys.argv[3:]
bundle = "org.ioslinuxqualification.compose"
capture_grace = 180 if len(devices) == 1 else 260  # warm-up and final checkpoint while all fixtures still run
fixture_seconds = seconds + capture_grace
services = ("homed", "rapportd", "mtlvk", "metalhostd", "darlingserver", "SpringBoard", "Compose")
csv_names = ("graphics-display-link.csv", "graphics-compose-clock.csv", "graphics-compose-animations.csv")
markers = ("graphics-display-link-complete.txt", "graphics-compose-complete.txt")
proc = Path("/proc")
runtime = Path(os.environ.get("XDG_RUNTIME_DIR", f"/run/user/{os.getuid()}"))
cgroups = Path("/sys/fs/cgroup")
ticks_per_second = os.sysconf("SC_CLK_TCK")
page_kib = os.sysconf("SC_PAGE_SIZE") // 1024
renderer_fault = re.compile(
    r"segfault|out of memory|oom.kill|killed process|general protection|vk_error_device_lost|"
    r"(?:mtlvk|metalhostd|llvmpipe|lavapipe|vulkan|gpu|drm).{0,100}"
    r"(?:fault|hang|reset|timed out|device lost|trap|error|failed)", re.I)
summary = {"seconds": seconds, "fixture_seconds": fixture_seconds, "lp_num_threads": os.getenv("LP_NUM_THREADS"),
           "ocr": False, "devices": {}, "host": {}, "errors": []}
errors = summary["errors"]
documents = {}
folders = {d: root / d for d in devices}
for folder in folders.values():
    folder.mkdir(exist_ok=True)


def write_json(path, value):
    path.write_text(json.dumps(value, indent=2, allow_nan=False) + "\n")


def run(args, timeout=30, log=None):
    if log is not None:
        with log.open("w") as out, log.with_suffix(log.suffix + ".stderr").open("w") as err:
            subprocess.run(args, check=True, timeout=timeout, stdout=out, stderr=err, text=True)
        return log.read_text()
    return subprocess.check_output(args, timeout=timeout, text=True).strip()


def sim(device, *args, **kwargs):
    return run(["x86sim", "--phone", device, *args], **kwargs)


def read(path, binary=False):
    try:
        return path.read_bytes() if binary else path.read_text(errors="replace")
    except OSError:
        return b"" if binary else ""


def app_launch(device):
    sim(device, "launch", "--terminate-running-process", "--env", "QUALIFICATION_GRAPHICS_MODE=compose",
        "--env", f"QUALIFICATION_GRAPHICS_SECONDS={fixture_seconds}", bundle, timeout=85,
        log=folders[device] / "launch.log")


def process_snapshot(device_paths, scopes):
    """Use Linux PID/start ticks for interval CPU and cgroups for guest attribution."""
    groups = defaultdict(list)
    parents = {}
    guest_roots = {}
    for folder in proc.iterdir():
        if not folder.name.isdecimal():
            continue
        head, split, tail = read(folder / "stat").rpartition(")")
        if not split:
            continue
        comm = head.partition("(")[2]
        fields = tail.split()
        pid = int(folder.name)
        try:
            parents[pid] = int(fields[1])
        except (IndexError, ValueError):
            continue
        if comm == "launchd_sim":
            command = read(folder / "cmdline", binary=True)
            for d, path in device_paths.items():
                if os.fsencode(path.rstrip("/") + "/data/var/run/launchd_bootstrap.plist") in command:
                    guest_roots[pid] = d
                    break
        if comm in ("mtlvk", "darlingserver") or comm not in services:
            argv = read(folder / "cmdline", binary=True).decode(errors="replace").split("\0")
            names = {Path(arg).name for arg in argv[:2] if arg.startswith("/")}
        else:
            argv, names = [], set()
        names.add(comm)
        service = next((s for s in services if ("Qualification" if s == "Compose" else s) in names), None)
        if service is None:
            continue
        try:
            ticks = int(fields[11]) + int(fields[12])
            start_ticks = int(fields[19])
            rss = int(fields[21]) * page_kib
        except (IndexError, ValueError):
            continue
        cgroup = read(folder / "cgroup").partition("0::")[2].strip()
        device = next((d for d, scope in scopes.items() if cgroup == scope or cgroup.startswith(scope + "/")), None)
        env = {}
        if device is None or service in ("darlingserver", "mtlvk"):
            for kv in read(folder / "environ", binary=True).decode(errors="replace").split("\0"):
                key, sep, value = kv.partition("=")
                if sep and key in ("A64_DEVICE", "X86SIM_MTLVK_SOCKET", "LP_NUM_THREADS"):
                    env[key] = value
            if device is None:
                device = next((d for d, path in device_paths.items() if env.get("A64_DEVICE") == path), None)
        socket = env.get("X86SIM_MTLVK_SOCKET")
        if service == "mtlvk" and len(argv) >= 2 and argv[1].endswith(".sock"):
            socket = argv[1]
            if not Path(socket).is_absolute():
                try:
                    socket = str((folder / "cwd").resolve(strict=True) / socket)
                except OSError:
                    socket = None
        if socket:
            socket = str(Path(socket).resolve())
        groups[service].append({"pid": pid, "start_ticks": start_ticks, "ticks": ticks,
                                "rss_kib": rss, "device": device, "socket": socket,
                                "lp_num_threads": env.get("LP_NUM_THREADS")})
    for entries in groups.values():
        for p in entries:
            ancestor = p["pid"]
            while p["device"] is None and ancestor > 1:
                p["device"] = guest_roots.get(ancestor)
                ancestor = parents.get(ancestor, 0)
    clients = defaultdict(set)
    for p in groups["darlingserver"]:
        if p["device"] and p["socket"]:
            clients[p["socket"]].add(p["device"])
    for p in groups["mtlvk"]:
        p["devices_served"] = sorted(clients.get(p["socket"], ()))
        if len(p["devices_served"]) > 1:
            p["device"] = "host-shared"
        elif len(p["devices_served"]) == 1:
            p["device"] = p["devices_served"][0]
    return groups


def numeric(path):
    value = read(path).strip()
    return int(value) if value.isdigit() else None


def counters(path):
    return {name: int(value) for name, value in (line.split() for line in read(path).splitlines())}


def sample_host(stop, zero, sampler_errors, device_paths, scopes):
    try:
        with (root / "process-samples.csv").open("w") as procs, (root / "host-samples.jsonl").open("w") as host:
            rows = csv.writer(procs)
            rows.writerow(("elapsed_s", "service", "device", "pid", "start_ticks", "interval_cpu_pct", "rss_kib",
                           "devices_served"))
            previous = {}
            prior = None
            prior_host = None
            tick = 0
            while not stop.is_set():
                if stop.wait(max(0, zero + tick - time.monotonic())):
                    break
                now = time.monotonic()
                current = {}
                proc_groups = process_snapshot(device_paths, scopes)
                for service in services:
                    for p in proc_groups[service]:
                        identity = p["pid"], p["start_ticks"]
                        current[identity] = p["ticks"]
                        cpu = None
                        if prior is not None:
                            before = previous.get(identity)
                            # For a new process, its full CPU time is attributable only if it started in this interval.
                            if before is None and p["start_ticks"] / ticks_per_second >= prior:
                                before = 0
                            if before is not None:
                                cpu = round(100 * (p["ticks"] - before) / ticks_per_second / (now - prior), 2)
                        rows.writerow((round(now - zero, 3), service, p["device"] or "unattributed",
                                       *identity, cpu, p["rss_kib"], ",".join(p.get("devices_served", []))))
                cpu_totals = [int(x) for x in read(proc / "stat").splitlines()[0].split()[1:9]]
                busy = None
                if prior_host is not None:
                    total = sum(cpu_totals) - sum(prior_host)
                    idle = sum(cpu_totals[3:5]) - sum(prior_host[3:5])
                    if total > 0:
                        busy = round(100 * (1 - idle / total), 2)
                slices = {d: cgroups / scope.lstrip("/") for d, scope in scopes.items()}
                uid = os.getuid()
                guest_slice = cgroups / f"user.slice/user-{uid}.slice/user@{uid}.service/x86sim.slice"
                if guest_slice.is_dir():
                    slices["x86sim.slice"] = guest_slice
                host.write(json.dumps({
                    "elapsed_s": round(now - zero, 3), "host_cpu_busy_pct": busy,
                    "load": os.getloadavg(), "available_memory_kib": int(re.search(
                        r"^MemAvailable:\s+(\d+)", read(proc / "meminfo"), re.M)[1]),
                    "pressure": {name: read(proc / "pressure" / name) for name in ("cpu", "memory", "io")},
                    "service_process_counts": {s: len(proc_groups[s]) for s in services},
                    "cgroups": {d: {"memory_bytes": numeric(group / "memory.current"),
                                    "peak_bytes": numeric(group / "memory.peak"),
                                    "swap_bytes": numeric(group / "memory.swap.current"),
                                    "memory_events": counters(group / "memory.events"),
                                    "cpu_usec": counters(group / "cpu.stat").get("usage_usec")}
                                for d, group in slices.items()},
                }) + "\n")
                host.flush()
                procs.flush()
                previous, prior, prior_host = current, now, cpu_totals
                tick = (int(max(tick, now - zero)) // 15 + 1) * 15
                if tick > seconds:
                    break
    except Exception as exc:
        sampler_errors.append(f"host sampler: {exc}")


def kernel_faults(folder, baseline):
    lines = run(["sudo", "-n", "dmesg"]).splitlines()
    filtered = [line for line in lines if renderer_fault.search(line)]
    previous = Counter(baseline)
    new = []
    for line in filtered:
        if previous[line]:
            previous[line] -= 1
        else:
            new.append(line)
    (folder / ("dmesg-faults.txt" if folder != root else "dmesg-pre-launch-baseline.txt")).write_text(
        "".join(line + "\n" for line in new))
    return filtered, len(new)


def capture_device(device, target, zero, documents):
    folder = folders[device] / f"t{target:04d}s"
    folder.mkdir()
    status = {"target_s": target, "started_s": round(time.monotonic() - zero, 3), "errors": []}

    def check(label, action):
        started = time.monotonic() - zero
        try:
            status[label] = action()
        except Exception as exc:
            status["errors"].append(f"{label}: {exc}")
        status[f"{label}_started_s"] = round(started, 3)

    def screenshot():
        png = folder / "screenshot.png"
        sim(device, "screenshot", str(png), timeout=25, log=folder / "screenshot.log")
        with Image.open(png) as image:
            # Exclude the outer edges and status bar from the uniform-frame check.
            w, h = image.size
            content = image.convert("RGB").crop((w // 20, h // 10, w * 19 // 20, h * 9 // 10))
            rgb = ImageStat.Stat(content.resize((96, 160))).stddev
            if max(rgb) < 3:
                raise ValueError(f"nearly uniform content, RGB standard deviations {rgb}")
            return {"width": w, "height": h, "rgb_stddev": rgb}

    def snapshot():
        value = json.loads(sim(device, "snapshot", "--json", timeout=30, log=folder / "snapshot.json"))
        elements = value["elements"]
        if any(e.get("ocr") for e in elements):
            raise ValueError("snapshot contains OCR elements")
        visible = sum(e.get("app") == bundle and not e.get("offscreen") and not e.get("covered") for e in elements)
        if not visible:
            raise ValueError("no visible Compose accessibility element")
        return {"visible_compose_elements": visible}

    def app_state():
        value = json.loads(sim(device, "app-state", bundle, "--json", timeout=20, log=folder / "app-state.json"))
        app = value["apps"][0]
        if not app["running"] or not app.get("processes"):
            raise ValueError("Compose is no longer running")
        if any(p.get("state") in ("suspended", "background") for p in app["processes"]):
            raise ValueError("Compose is suspended or backgrounded")
        return [{k: p[k] for k in ("host_pid", "state", "memory_mb", "cpu_percent", "uptime_seconds") if k in p}
                for p in app["processes"]]

    status["timing_bytes"] = {name: (documents / f"{name}.partial").stat().st_size
                              if (documents / f"{name}.partial").exists() else 0 for name in csv_names}
    check("screenshot", screenshot)
    check("snapshot", snapshot)
    check("app", app_state)
    if any((documents / name).exists() for name in markers):
        status["errors"].append("fixture completed before the active checkpoint finished")
    status["finished_s"] = round(time.monotonic() - zero, 3)
    write_json(folder / "checkpoint.json", status)
    return status


def renderer_state(folder, device_paths, scopes):
    processes = process_snapshot(device_paths, scopes)["mtlvk"]
    saved = []
    # Stable mtlvk writes <socket>.state. Keep every distinct state, including shared renderers.
    for p in processes:
        if p["socket"]:
            state = Path(p["socket"] + ".state")
            if state.is_file() and state.stat().st_size:
                name = "mtlvk.state" if len(processes) == 1 else f"mtlvk-{p['pid']}.state"
                shutil.copyfile(state, folder / name)
                saved.append(name)
            maps = read(proc / str(p["pid"]) / "maps")
            (folder / f"mtlvk-{p['pid']}-vulkan-maps.txt").write_text(
                "".join(line + "\n" for line in maps.splitlines() if re.search("vulkan|lvp|mesa|llvm", line, re.I)))
            p["llvmpipe_threads"] = sum(read(t / "comm").startswith("llvmpipe")
                                       for t in (proc / str(p["pid"]) / "task").glob("*"))
    if not saved:
        # Also cover builds that publish a standalone state file.
        paths = (Path(os.environ["X86SIM_DATA"]) / "var", Path(os.environ["X86SIM_CACHE"]), runtime)
        for path in paths:
            for pattern in ("mtlvk*.state", "*/mtlvk*.state", "*/*/mtlvk*.state"):
                for state in path.glob(pattern):
                    if state.is_file() and state.stat().st_size:
                        name = "mtlvk.state" if not saved else f"mtlvk-extra-{len(saved)}.state"
                        shutil.copyfile(state, folder / name)
                        saved.append(name)
    write_json(folder / "mtlvk-processes.json", {"processes": processes, "state_files": saved})
    return processes, saved


def observe_ring(device, stop, sampler_errors):
    try:
        ring = runtime / f"x86sim-a64-{device}-simfb.ring"
        with ring.open("rb") as handle:
            magic, version, slots = struct.unpack("<4sII", handle.read(12))
        if magic != b"SFBR" or version != 3 or not 1 <= slots <= 4:
            raise ValueError(f"unsupported SIMFB header: {magic!r}, {version}, {slots}")
        sample_ring(ring, folders[device] / "compositor-ring.csv", stop)
    except Exception as exc:
        sampler_errors.append(f"{device} compositor sampler: {exc}")


def window_stats(samples, start, end):
    events = [(t, seq) for t, seq in samples if start <= t < end]
    pairs = list(zip(events, events[1:]))
    gaps = sorted((b - a) * 1000 for (a, n), (b, m) in pairs if b > a and m == n + 1)
    if not gaps:
        return None
    return {"fps": len(events) / (end - start), "observed_publications": len(events),
            "unobserved_sequences": sum(max(0, m - n - 1) for (_, n), (_, m) in pairs),
            "sequence_regressions": sum(m <= n for (_, n), (_, m) in pairs),
            "longest_observed_gap_ms": max((b - a) * 1000 for (a, _), (b, _) in pairs),
            **{f"p{p}_ms": gaps[math.ceil(p / 100 * len(gaps)) - 1] for p in (50, 95, 99)}}


def summarize_resources():
    def distribution(values):
        return {"median": statistics.median(values), "peak": max(values)} if values else None

    host = [json.loads(line) for line in (root / "host-samples.jsonl").read_text().splitlines()]
    summary["host"].update({
        "samples": len(host),
        "host_cpu_busy_pct": distribution([s["host_cpu_busy_pct"] for s in host if s["host_cpu_busy_pct"] is not None]),
        "minimum_available_memory_kib": min(s["available_memory_kib"] for s in host),
    })
    if len(host) < seconds // 15:
        errors.append("host sampler missed expected 15-second samples")
    for name, first in host[0]["cgroups"].items():
        last = host[-1]["cgroups"][name]
        before, after = first["memory_events"], last["memory_events"]
        oom = {key: after[key] - before[key] for key in ("oom", "oom_kill") if key in first["memory_events"] and key in after}
        memory = [s["cgroups"][name]["memory_bytes"] for s in host if s["cgroups"][name]["memory_bytes"] is not None]
        swap = [s["cgroups"][name]["swap_bytes"] for s in host if s["cgroups"][name]["swap_bytes"] is not None]
        summary["host"].setdefault("cgroups", {})[name] = {
            "sampled_memory_bytes": distribution(memory), "sampled_swap_bytes": distribution(swap),
            "reported_peak_memory_bytes": last["peak_bytes"], "memory_event_delta": oom,
            "cpu_usage_usec_delta": last["cpu_usec"] - first["cpu_usec"]
            if first["cpu_usec"] is not None and last["cpu_usec"] is not None else None,
        }
        if any(value > 0 for value in oom.values()):
            errors.append(f"{name}: cgroup OOM counters increased")
    aggregate = defaultdict(lambda: defaultdict(lambda: defaultdict(lambda: [0, []])))
    with (root / "process-samples.csv").open() as handle:
        for row in csv.DictReader(handle):
            owners = ("cell-total", row["device"])
            for owner in owners:
                totals = aggregate[owner][row["service"]][row["elapsed_s"]]
                totals[0] += int(row["rss_kib"])
                if row["interval_cpu_pct"]:
                    totals[1].append(float(row["interval_cpu_pct"]))
    for owner, groups in aggregate.items():
        summary["host"].setdefault("services", {})[owner] = {
            service: {"observations": len(samples), "rss_kib_sum": distribution([r for r, _ in samples.values()]),
                      "cpu_pct_one_core_sum": distribution([sum(c) for _, c in samples.values() if c])}
            for service, samples in groups.items()
        }
    summary["host"]["unobserved_services"] = [s for s in services if not aggregate["cell-total"].get(s)]


def qualify():
    device_paths = {d: run(["x86sim", "device", "path", d]) for d in devices}
    scopes = {}
    for device in devices:
        boot = re.search(r"^booting \(pid (\d+)\)$", read(root / f"{device}-boot.log"), re.M)
        if boot:
            unit = f"x86sim-{boot[1]}.scope"
            scope = read(proc / boot[1] / "cgroup").partition("0::")[2].strip()
            if not scope:
                try:
                    scope = run(["systemctl", "--user", "show", unit, "-p", "ControlGroup", "--value"])
                except (subprocess.SubprocessError, OSError):
                    scope = ""
            if scope.endswith(f"/x86sim.slice/{unit}"):
                scopes[device] = scope
        container = Path(sim(device, "get_app_container", bundle, "data"))
        if not container.is_absolute() or not container.is_dir():
            raise ValueError(f"{device}: invalid app container {container}")
        data = documents[device] = container.resolve() / "Documents"
        data.mkdir(exist_ok=True)
        for name in csv_names + markers + tuple(f"{name}.partial" for name in csv_names):
            (data / name).unlink(missing_ok=True)
    if len(set(documents.values())) != len(devices):
        raise ValueError("saved-device clones resolved to overlapping app containers")
    write_json(root / "device-scopes.json", scopes)
    baseline, _ = kernel_faults(root, ())
    stop = threading.Event()
    sampler_errors = []
    threads = [threading.Thread(target=observe_ring, args=(d, stop, sampler_errors)) for d in devices]
    for thread in threads:
        thread.start()
    checkpoints = (0, seconds // 2, seconds)
    windows = ((0, 300), (600, 900), (1500, 1800)) if seconds == 1800 else (
        (0, seconds // 3), (seconds // 3, 2 * seconds // 3), (2 * seconds // 3, seconds))
    try:
        with ThreadPoolExecutor(max_workers=len(devices) + 1) as pool:
            single_warmup_s = 180 if os.environ.get("MESA_PAIR_CAPTURE") == "1" else 90
            warmup_deadline = time.monotonic() + (single_warmup_s if len(devices) == 1 else 180)
            launches = {d: pool.submit(app_launch, d) for d in devices}
            launch_errors = []
            for device, task in launches.items():
                try:
                    task.result()
                except Exception as exc:
                    launch_errors.append(f"{device}: {exc}")
            if launch_errors:
                raise RuntimeError("; ".join(launch_errors))
            ax_ready = set()
            while True:
                csv_ready = [d for d, data in documents.items() if all(
                    len(read(data / f"{name}.partial").splitlines()) > 1 for name in csv_names)]
                for d in devices:
                    if d in ax_ready:
                        continue
                    try:
                        snap = json.loads(sim(d, "snapshot", "--json", timeout=20))
                        if any(
                            e.get("app") == bundle and not e.get("offscreen") and not e.get("covered")
                            for e in snap.get("elements", [])
                        ):
                            ax_ready.add(d)
                    except Exception:
                        pass
                if len(csv_ready) == len(devices) and len(ax_ready) == len(devices):
                    break
                if time.monotonic() >= warmup_deadline:
                    missing_csv = sorted(set(devices) - set(csv_ready))
                    missing_ax = sorted(set(devices) - ax_ready)
                    if os.environ.get("MESA_PAIR_CAPTURE") == "1":
                        # The shell EXIT trap snapshots live threads before stopping the device.
                        raise RuntimeError(f"warmup incomplete (csv missing={missing_csv}, ax missing={missing_ax})")
                    with (root / "warmup.stack").open("w") as out:
                        for pid in subprocess.run(["pgrep", "-x", "mtlvk"], capture_output=True, text=True).stdout.split():
                            subprocess.run(["sudo", "timeout", "30", "gdb", "-nx", "-batch", "-iex", "set auto-load off", "-p", pid,
                                            "-ex", "set print frame-arguments none", "-ex", "info sharedlibrary", "-ex", "thread apply all bt 24"],
                                           stdout=out, stderr=subprocess.STDOUT)
                    raise RuntimeError(f"warmup incomplete (csv missing={missing_csv}, ax missing={missing_ax})")
                time.sleep(2)
            zero = time.monotonic()
            zero_wall_ns = time.time_ns()
            summary["active_start_unix_ns"] = zero_wall_ns
            resources = threading.Thread(target=sample_host, args=(stop, zero, sampler_errors, device_paths, scopes))
            threads.append(resources)
            resources.start()
            for d in devices:
                summary["devices"][d] = {"checkpoints": [], "windows": {}}
            for target in checkpoints:
                time.sleep(max(0, zero + target - time.monotonic()))
                folder = root / f"t{target:04d}s"
                folder.mkdir()
                captures = {d: pool.submit(capture_device, d, target, zero, documents[d]) for d in devices}
                try:
                    _, new_faults = kernel_faults(folder, baseline)
                    pids, states = renderer_state(folder, device_paths, scopes)
                    summary["host"].setdefault("checkpoints", {})[str(target)] = {
                        "dmesg_faults_since_launch": new_faults, "mtlvk_pids": [p["pid"] for p in pids],
                        "mtlvk_state_files": states,
                    }
                    if not states:
                        errors.append(f"+{target}s: mtlvk state unavailable")
                except Exception as exc:
                    errors.append(f"+{target}s host checkpoint: {exc}")
                for d, task in captures.items():
                    try:
                        checkpoint = task.result()
                        summary["devices"][d]["checkpoints"].append(checkpoint)
                        errors.extend(f"{d} +{target}s {e}" for e in checkpoint["errors"])
                    except Exception as exc:
                        errors.append(f"{d} +{target}s checkpoint: {exc}")
            _, faults = kernel_faults(root / f"t{seconds:04d}s", baseline)
            if faults:
                errors.append(f"{faults} new kernel fault lines during the active run")
            if all(str(t) in summary["host"].get("checkpoints", {}) for t in checkpoints):
                observed = [summary["host"]["checkpoints"][str(t)]["mtlvk_pids"] for t in checkpoints]
                if any(set(pids) != set(observed[0]) for pids in observed[1:]):
                    errors.append("mtlvk PID set changed across active checkpoints")
    finally:
        stop.set()
        for thread in threads:
            thread.join()
        errors.extend(sampler_errors)
    deadline = time.monotonic() + capture_grace + 30
    while time.monotonic() < deadline:
        if all(read(data / name).strip() == str(fixture_seconds) for data in documents.values() for name in markers):
            break
        time.sleep(2)
    summarize_resources()
    for d, data in documents.items():
        report = summary["devices"][d]
        report["completed"] = all(read(data / name).strip() == str(fixture_seconds) for name in markers)
        if not report["completed"]:
            errors.append(f"{d}: fixture completion markers missing or invalid")
        app_cadence = report["fixture_clock_cadence"] = {}
        for name, field, scale in ((csv_names[0], "callback_uptime_s", 1),
                                   (csv_names[1], "frame_clock_ns", 1e9)):
            source = data / name
            if source.is_file():
                try:
                    app_cadence[field] = cadence_summary(read_series(source, field, scale))
                except ValueError as exc:
                    errors.append(f"{d}: {field}: {exc}")
        checkpoints_d = report["checkpoints"]
        if len(checkpoints_d) == 3:
            for name in csv_names:
                sizes = [c["timing_bytes"][name] for c in checkpoints_d]
                if sizes != sorted(set(sizes)):
                    errors.append(f"{d}: {name} did not grow at every active checkpoint")
            pids = [{p["host_pid"] for p in c.get("app", [])} for c in checkpoints_d]
            if pids[0] and any(p != pids[0] for p in pids[1:]):
                errors.append(f"{d}: Compose PID set changed across active checkpoints")
        path = folders[d] / "compositor-ring.csv"
        if not path.is_file():
            continue
        with path.open() as handle:
            samples = [((int(r["publish_realtime_ns"]) - zero_wall_ns) / 1e9, int(r["sequence"]))
                       for r in csv.DictReader(handle) if int(r["publish_realtime_ns"]) > 0]
        baseline_stats = None
        for lo, hi in windows:
            stats = window_stats(samples, lo, hi)
            label = f"{lo // 60}–{hi // 60}m" if lo % 60 == hi % 60 == 0 else f"{lo}–{hi}s"
            report["windows"][label] = stats
            if stats is None:
                errors.append(f"{d} {label}: insufficient SIMFB publication intervals")
                continue
            if stats["sequence_regressions"]:
                errors.append(f"{d} {label}: SIMFB sequence regressed")
            if (lo, hi) == windows[0]:
                baseline_stats = stats
            if baseline_stats:
                stats["delta_from_first"] = {k: stats[k] - baseline_stats[k]
                                             for k in ("fps", "p50_ms", "p95_ms", "p99_ms")}


try:
    summary["x86sim"] = json.loads((root / "x86sim-build.json").read_text())
    qualify()
except Exception as exc:
    errors.append(f"{type(exc).__name__}: {exc}")
finally:
    for d, data in documents.items():
        for name in csv_names + markers:
            source = data / name
            if not source.exists():
                source = data / f"{name}.partial"
            if source.is_file():
                try:
                    shutil.copyfile(source, folders[d] / source.name)
                except OSError as exc:
                    errors.append(f"{d}: could not preserve {source.name}: {exc}")
summary["status"] = "passed" if not errors else "failed"
write_json(root / "summary.json", summary)

lines = [f"### Compose qualification · {len(devices)} device(s) · LP_NUM_THREADS={os.getenv('LP_NUM_THREADS', 'unset')}",
         "", f"Result **{summary['status']}** · {seconds}s active target",
         "", "| Device | Window | Observed FPS (Δ) | p50 ms (Δ) | p95 ms (Δ) | p99 ms (Δ) |",
         "| --- | --- | ---: | ---: | ---: | ---: |"]


def metric(stats, key):
    if not stats:
        return "—"
    delta = stats.get("delta_from_first", {}).get(key)
    return f"{stats[key]:.2f}" + (f" ({delta:+.2f})" if delta is not None else "")


for d in devices:
    windows_d = summary["devices"].get(d, {}).get("windows", {}) or {"—": None}
    for label, stats in windows_d.items():
        values = " | ".join(metric(stats, k) for k in ("fps", "p50_ms", "p95_ms", "p99_ms"))
        lines.append(f"| {d} | {label} | {values} |")
lines.extend(["", "FPS counts observed SIMFB publications per second. Percentiles use consecutive publications.",
              "", "| Service (cell total) | Median / peak CPU % of one core | Median / peak RSS MiB |",
              "| --- | ---: | ---: |"])


def fmt(distribution, scale=1):
    if not distribution:
        return "—"
    return f"{distribution['median'] / scale:.1f} / {distribution['peak'] / scale:.1f}"


for service in services:
    service_stats = summary["host"].get("services", {}).get("cell-total", {}).get(service, {})
    cpu = fmt(service_stats.get("cpu_pct_one_core_sum"))
    rss = fmt(service_stats.get("rss_kib_sum"), 1024)
    lines.append(f"| {service} | {cpu} | {rss} |")
for fault in errors:
    lines.append(f"\n- {fault}")
markdown = "\n".join(lines) + "\n"
(root / "summary.md").write_text(markdown)
if os.getenv("GITHUB_STEP_SUMMARY"):
    with open(os.environ["GITHUB_STEP_SUMMARY"], "a") as handle:
        handle.write(markdown)
print(markdown)
sys.exit(bool(errors))
PY
