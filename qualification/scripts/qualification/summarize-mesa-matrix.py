#!/usr/bin/env python3
"""Aggregate per-cell Mesa thread-count benchmark artifacts into a comparison report."""

from __future__ import annotations

import json
import sys
from pathlib import Path


def load_json(path: Path) -> dict | None:
    if not path.is_file():
        return None
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return None


def fmt(val, digits=2, suffix=""):
    if val is None:
        return "N/A"
    return f"{val:.{digits}f}{suffix}"


def main() -> int:
    if len(sys.argv) != 3:
        print(f"Usage: {sys.argv[0]} <artifacts_dir> <output_dir>", file=sys.stderr)
        return 2
    artifacts_dir = Path(sys.argv[1])
    out_dir = Path(sys.argv[2])
    out_dir.mkdir(parents=True, exist_ok=True)

    order = ["1", "2", "3", "4", "6", "8", "default"]
    cells = []
    for cell_dir in sorted(artifacts_dir.iterdir()):
        if not cell_dir.is_dir():
            continue
        meta = load_json(cell_dir / "cell-meta.json") or {}
        summary = load_json(cell_dir / "graphics" / "compose-baseline" / "summary.json") or {}
        dl = summary.get("display_link_callback_cadence") or {}
        cc = summary.get("compose_frame_clock") or {}
        simfb = summary.get("compositor_ring_publications") or {}
        deltas = summary.get("compositor_count_deltas") or {}
        anims = summary.get("compose_animations") or {}
        a700 = anims.get("700") or {}
        a1400 = anims.get("1400") or {}
        res = summary.get("host_process_samples") or {}
        cpu = res.get("host_cpu_busy_pct") or {}
        mem = res.get("x86sim_slice_memory_kib") or {}

        dmesg_text = ""
        dmesg_path = cell_dir / "dmesg-faults.txt"
        if dmesg_path.is_file():
            dmesg_text = dmesg_path.read_text(encoding="utf-8", errors="replace").strip()

        mtlvk_timing = []
        mtlvk_log = cell_dir / "mtlvk-summary.txt"
        if mtlvk_log.is_file():
            mtlvk_timing = [line.strip() for line in mtlvk_log.read_text(encoding="utf-8", errors="replace").splitlines() if line.strip()]

        cells.append({
            "threads": str(meta.get("lp_num_threads", cell_dir.name)),
            "x86sim_source": meta.get("x86sim_source"),
            "x86sim_sha": meta.get("x86sim_sha"),
            "mtlvk_vram_targets": meta.get("mtlvk_vram_targets"),
            "renderer": meta.get("renderer"),
            "llvmpipe_threads_observed": meta.get("llvmpipe_threads_observed"),
            "app_survived": meta.get("app_survived"),
            "passed": bool(summary) and not summary.get("missing_app_exports"),
            "display_link_avg_hz": dl.get("average_events_per_second"),
            "display_link_p50_ms": dl.get("p50_ms"),
            "display_link_p95_ms": dl.get("p95_ms"),
            "display_link_p99_ms": dl.get("p99_ms"),
            "display_link_jank_gt25ms_pct": dl.get("interval_over_25_ms_pct"),
            "compose_clock_avg_hz": cc.get("average_events_per_second"),
            "compose_clock_median_hz": cc.get("median_one_second_rate"),
            "compose_clock_min_hz": cc.get("min_one_second_rate"),
            "compose_clock_max_hz": cc.get("max_one_second_rate"),
            "compose_clock_p50_ms": cc.get("p50_ms"),
            "compose_clock_p95_ms": cc.get("p95_ms"),
            "compose_clock_p99_ms": cc.get("p99_ms"),
            "compose_clock_jank_gt25ms_pct": cc.get("interval_over_25_ms_pct"),
            "simfb_avg_hz": simfb.get("average_events_per_second"),
            "simfb_p95_ms": simfb.get("p95_ms"),
            "simfb_submits": deltas.get("submits"),
            "simfb_superseded": deltas.get("superseded"),
            "simfb_watchdog_copies": deltas.get("watchdog_copies"),
            "tween_700_median_ms": a700.get("median_ms"),
            "tween_700_max_ms": a700.get("max_ms"),
            "tween_1400_median_ms": a1400.get("median_ms"),
            "host_cpu_median_pct": cpu.get("median"),
            "host_cpu_max_pct": cpu.get("max"),
            "slice_mem_median_gib": (mem["median"] / (1024 * 1024)) if mem.get("median") is not None else None,
            "slice_mem_max_gib": (mem["max"] / (1024 * 1024)) if mem.get("max") is not None else None,
            "renderer_fault_lines": len(dmesg_text.splitlines()) if dmesg_text else 0,
            "mtlvk_timing_tail": mtlvk_timing[-8:],
            "mtlvk_buffer_state": meta.get("mtlvk_buffer_state"),
        })

    cells.sort(key=lambda c: order.index(c["threads"]) if c["threads"] in order else 999)
    (out_dir / "mesa-matrix-summary.json").write_text(json.dumps({"cells": cells}, indent=2) + "\n", encoding="utf-8")

    lines = [
        "# Mesa Thread-Count Controlled Compose Benchmark Summary (Unrecorded)",
        "",
        "| LP_NUM_THREADS | Observed llvmpipe TIDs | Compose Clock Avg (Med / Min-Max) Hz | Compose p50 / p95 / p99 ms | >25ms Jank | SIMFB Pub Hz (Superseded / WD) | 700ms Tween Med (Max) | Host CPU Med (Max) | Slice Mem Med (Max) GiB | Faults | Survived |",
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|",
    ]
    for c in cells:
        cc_str = (
            f"{fmt(c['compose_clock_avg_hz'], 2)} "
            f"({fmt(c['compose_clock_median_hz'], 1)} / {c['compose_clock_min_hz']}-{c['compose_clock_max_hz']})"
            if c["compose_clock_avg_hz"] is not None
            else "FAILED"
        )
        p_str = f"{fmt(c['compose_clock_p50_ms'], 1)} / {fmt(c['compose_clock_p95_ms'], 1)} / {fmt(c['compose_clock_p99_ms'], 1)}"
        simfb_str = f"{fmt(c['simfb_avg_hz'], 2)} ({c['simfb_superseded']}/{c['simfb_watchdog_copies']})"
        t700_str = f"{fmt(c['tween_700_median_ms'], 1)} ({fmt(c['tween_700_max_ms'], 1)})"
        cpu_str = f"{fmt(c['host_cpu_median_pct'], 1)}% ({fmt(c['host_cpu_max_pct'], 1)}%)"
        mem_str = f"{fmt(c['slice_mem_median_gib'], 2)} ({fmt(c['slice_mem_max_gib'], 2)})"
        lines.append(
            f"| `{c['threads']}` | {c['llvmpipe_threads_observed']} | {cc_str} | {p_str} | "
            f"{fmt(c['compose_clock_jank_gt25ms_pct'], 1, '%')} | {simfb_str} | {t700_str} | "
            f"{cpu_str} | {mem_str} | {c['renderer_fault_lines']} | {c['app_survived']} |"
        )

    lines.append("")
    lines.append("## mtlvk Timing & Buffer Import Diagnostics")
    for c in cells:
        lines.append(f"### `LP_NUM_THREADS={c['threads']}` (buffer state: `{c['mtlvk_buffer_state'] or 'unknown'}`)")
        if c["mtlvk_timing_tail"]:
            lines.append("```")
            lines.extend(c["mtlvk_timing_tail"])
            lines.append("```")
        else:
            lines.append("_No mtlvk timing lines recorded._")

    md = "\n".join(lines) + "\n"
    (out_dir / "mesa-matrix-summary.md").write_text(md, encoding="utf-8")
    print(md)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
