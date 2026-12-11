"""Resource checkpoints in the x86Sim backend of the private ui-test-actions session."""

import json
import os
from pathlib import Path
from threading import Lock
from time import monotonic_ns

BUNDLE = "org.ioslinuxqualification.reference"
GROUPS = ("x86sim", "guest", "mtlvk")
HZ = os.sysconf("SC_CLK_TCK")


def load_processes():
    """Read kernel stat slots for PID identity, RSS pages and own CPU ticks."""
    rows = {}
    page_size = os.sysconf("SC_PAGE_SIZE")
    for entry in Path("/proc").iterdir():
        if not entry.name.isdecimal():
            continue
        try:
            stat = (entry / "stat").read_text(errors="replace")
            comm, tail = stat[stat.index("(") + 1:].rsplit(")", 1)
            fields = tail.split()
            if fields[0] == "Z":
                continue
            rows[int(entry.name)] = {
                "comm": comm,
                "parent": int(fields[1]),
                "start": int(fields[19]),
                "rss_bytes": int(fields[21]) * page_size,
                "cpu_ticks": int(fields[11]) + int(fields[12]),
            }
        except (FileNotFoundError, ProcessLookupError, PermissionError):
            continue
    return rows


def measure():
    started = monotonic_ns()
    rows = load_processes()

    # The runtime job boots exactly one qualification device and runs headless.
    boot, = (pid for pid, row in rows.items() if row["comm"] == "x86sim-boot")
    launchd, = (pid for pid, row in rows.items() if row["comm"] == "launchd_sim")
    renderer, = (pid for pid, row in rows.items() if row["comm"] == "mtlvk")
    children = {}
    for pid, row in rows.items():
        children.setdefault(row["parent"], []).append(pid)
    guest = [launchd]
    for pid in guest:
        guest.extend(children.get(pid, []))
    assignments = {"x86sim": [boot], "guest": guest, "mtlvk": [renderer]}
    assert sum(map(len, assignments.values())) == len(set([boot, renderer, *guest]))
    components = {
        key: {
            "rss_bytes": sum(rows[pid]["rss_bytes"] for pid in pids),
            "processes": {f"{pid}:{rows[pid]['start']}": rows[pid]["cpu_ticks"] for pid in pids},
        }
        for key, pids in assignments.items()
    }
    cgroup = Path("/sys/fs/cgroup")
    relative = (Path("/proc") / str(launchd) / "cgroup").read_text().partition("0::")[2].strip().lstrip("/")
    device_scope = cgroup / relative
    assert relative and relative.endswith(".scope"), "Missing x86Sim guest cgroup v2 scope"
    cpu = dict(line.split() for line in (device_scope / "cpu.stat").read_text().splitlines())
    memory_events = dict(line.split() for line in (device_scope / "memory.events").read_text().splitlines())
    return {
        "host_monotonic_ns": started,
        "sample_duration_ns": monotonic_ns() - started,
        "guest_scope_cpu_usec": int(cpu["usage_usec"]),
        "guest_scope_memory_bytes": int((device_scope / "memory.current").read_text()),
        "guest_scope_oom_kills": int(memory_events["oom_kill"]),
        "guest_launchd": f"{launchd}:{rows[launchd]['start']}",
        "components": components,
    }


def instrument(driver_class):
    output = Path(os.environ["UI_TEST_ENDURANCE_SAMPLES"])
    original_tree = driver_class._tree
    planned = [(size, index) for size in (100, 1000) for index in range(0, size + 1, 50)]
    lock = Lock()

    def sampled_tree(driver, params):
        tree = original_tree(driver, params)
        with lock:
            if not planned:
                return tree
            size, index = planned[0]
            label = f"Qualification count: {index}"
            if tree["foreground_app"] == BUNDLE and any(
                node["owner_app"] == BUNDLE and node["visible"] and node["label"] == label
                for node in tree["nodes"]
            ):
                record = {"series": size, "action": index}
                try:
                    record.update(measure())
                except Exception as error:
                    record.update(error_type=type(error).__name__)
                with output.open("a") as stream:
                    stream.write(json.dumps(record) + "\n")
                planned.pop(0)
        return tree

    driver_class._tree = sampled_tree


def summarize(evidence):
    raw = [json.loads(row) for row in (evidence / "host-samples.jsonl").read_text().splitlines()]
    report = {}
    for size in (100, 1000):
        samples = [row for row in raw if row["series"] == size]
        assert [row["action"] for row in samples] == list(range(0, size + 1, 50))
        assert all("error_type" not in row for row in samples)
        first, last = samples[0], samples[-1]
        assert len({row["guest_launchd"] for row in samples}) == 1, "Guest restarted"
        assert last["guest_scope_oom_kills"] == first["guest_scope_oom_kills"], "Guest scope OOM kill"
        elapsed = (last["host_monotonic_ns"] - first["host_monotonic_ns"]) / 1e9
        usage = (last["guest_scope_cpu_usec"] - first["guest_scope_cpu_usec"]) / 1e6
        assert elapsed > 0 and usage >= 0
        result = {
            "elapsed_seconds": elapsed,
            "guest_scope_cpu_seconds": usage,
            "guest_scope_mean_cpu_cores": usage / elapsed,
            "guest_scope_memory_bytes_delta": last["guest_scope_memory_bytes"] - first["guest_scope_memory_bytes"],
            "components": {},
        }
        for group in GROUPS:
            parts = [row["components"][group] for row in samples]
            if group != "guest":
                assert all(row["processes"].keys() == parts[0]["processes"].keys() for row in parts)
            ticks = 0
            for prior, current in zip(parts, parts[1:]):
                old, new = prior["processes"], current["processes"]
                ticks += sum(value - old.get(pid, 0) for pid, value in new.items())
            rss = [part["rss_bytes"] for part in parts]
            result["components"][group] = {
                "rss_baseline_bytes": rss[0],
                "rss_final_bytes": rss[-1],
                "rss_max_bytes": max(rss),
                "rss_growth_bytes": rss[-1] - rss[0],
                "observed_cpu_seconds": ticks / HZ,
            }
        report[str(size)] = result
    (evidence / "host-resources.json").write_text(json.dumps(report, indent=2) + "\n")


if __name__ == "__main__":
    import sys
    summarize(Path(sys.argv[1]))
