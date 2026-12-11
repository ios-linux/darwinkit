"""Summarize completed hosted graphics artifacts without pooling frame sources."""

import csv
from html import escape
import json
from pathlib import Path
import re
import statistics
import subprocess
import sys

from graphics_metrics import assess_video, read_series, summary


def gh(*args):
    return subprocess.check_output(["gh", *args], text=True, timeout=420)


def retrieve(run, artifact, work):
    names = json.loads(gh("api", f"repos/{REPOSITORY}/actions/runs/{run}/artifacts"))
    found = [item["id"] for item in names["artifacts"] if item["name"] == artifact and not item["expired"]]
    if not found:
        return None, None
    path = work / f"{run}-{artifact}"
    gh("run", "download", run, "--name", artifact, "--dir", str(path))
    return path, found[0]


def contact_sheet(video, dest, sampling_interval):
    subprocess.run(["ffmpeg", "-hide_banner", "-loglevel", "error", "-y", "-i", str(video),
                    "-vf", f"fps=1/{sampling_interval},scale=200:-2,tile=5x2",
                    "-frames:v", "1", str(dest)], check=True, timeout=180)


def read_artifacts(records, work, out):
    all_trials = []
    manifest = None
    for record in records:
        config, run, artifact = record.split(":")
        if (not re.fullmatch(r"[a-z0-9-]+", config) or not re.fullmatch(r"[0-9]+", run)
                or not re.fullmatch(r"(?:macos-graphics-observations(?:-compose|-swiftui|-uikit|-orientation(?:-compose)?)?|ubuntu-graphics-observations)", artifact)):
            raise ValueError(f"Unexpected public observation specification: {record}")
        path, artifact_id = retrieve(run, artifact, work)
        if path is None:
            all_trials.append({"configuration": config, "run": run, "status": "artifact absent"})
            continue
        identity = path / "app.sha256"
        if identity.is_file():
            digest = identity.read_text().split()[0]
            if manifest is not None and manifest != digest:
                raise ValueError("The runner artifacts reference different app archive digests")
            manifest = digest
        url = f"https://github.com/{REPOSITORY}/actions/runs/{run}/artifacts/{artifact_id}"
        errors_file = path / "errors.json"
        errors = json.loads(errors_file.read_text()) if errors_file.exists() else []
        retries_file = path / "recording-retries.json"
        if retries_file.exists():
            retries = json.loads(retries_file.read_text())
            if retries:
                all_trials.append({"configuration": config, "run": run, "artifact": url, "status": "recording retries", "errors": retries})
        if errors:
            all_trials.append({"configuration": config, "run": run, "artifact": url, "status": "trial errors", "errors": errors})
        input_errors_file = path / "input-errors.json"
        if input_errors_file.exists():
            input_errors = json.loads(input_errors_file.read_text())
            if input_errors:
                all_trials.append({"configuration": config, "run": run, "artifact": url,
                                   "status": "input or orientation errors", "errors": input_errors})
        for folder in sorted(path.iterdir()):
            orientation = re.fullmatch(r"(compose|swiftui|uikit)-input", folder.name)
            if orientation and folder.is_dir():
                mode, = orientation.groups()
                result = folder / "result.json"
                trial = json.loads(result.read_text()) if result.is_file() else {}
                trial.update(configuration=config, run=run, artifact=url, mode=mode, condition="orientation")
                video = folder / "orientation.mp4"
                label = f"{config}-{mode}-orientation"
                if video.is_file() and video.stat().st_size:
                    try:
                        trial["video"] = assess_video(video, out / label, min_seconds=7, min_distinct=3)
                        contact_sheet(video, out / f"{label}-contact.png", 2)
                    except (OSError, subprocess.SubprocessError, ValueError, RuntimeError) as error:
                        trial["video_recovery_error"] = str(error)
                all_trials.append(trial)
                continue
            match = re.fullmatch(r"(compose|swiftui|uikit)-(baseline|video|video-30)", folder.name)
            if not match or not folder.is_dir():
                continue
            mode, condition = match.groups()
            item = folder / "summary.json"
            trial = json.loads(item.read_text()) if item.is_file() else {
                "mode": mode, "recorded": condition != "baseline"
            }
            trial.update(configuration=config, run=run, artifact=url, condition=condition,
                         status="summary available" if item.is_file() else "recovered raw observations")
            for channel, name, field, scale, reference in (
                ("display_link_callback_cadence", "graphics-display-link.csv", "callback_uptime_s", 1, True),
                ("compose_frame_clock", "graphics-compose-clock.csv", "frame_clock_ns", 1e9, False),
            ):
                source = folder / name
                if source.is_file():
                    try:
                        trial[channel] = summary(read_series(source, field, scale), callback_reference=reference)
                    except ValueError as error:
                        trial.setdefault("recovery_errors", {})[channel] = str(error)
            samples = folder / "host-samples.csv"
            if samples.is_file() and "host_process_samples" not in trial:
                for key in ("cpu_pct_reported_sum", "rss_kib_sum", "load_1m", "host_cpu_busy_pct"):
                    values = read_series(samples, key)
                    if values:
                        trial.setdefault("host_process_samples", {})[key] = {
                            "count": len(values), "median": statistics.median(values), "max": max(values)}
            animations = folder / "graphics-compose-animations.csv"
            if animations.is_file():
                with animations.open() as f:
                    rows = list(csv.DictReader(f))
                for requested in sorted({int(r["requested_ms"]) for r in rows}):
                    values = [int(r["elapsed_ms"]) for r in rows if int(r["requested_ms"]) == requested]
                    trial.setdefault("canvas_animation_durations_ms", {})[str(requested)] = {
                        "median": statistics.median(values), "min": min(values), "max": max(values), "n": len(values)}
            video = folder / "usage.mp4"
            if trial["recorded"] and "video" not in trial and video.is_file() and video.stat().st_size:
                capture = out / f"{config}-{mode}-{condition}"
                try:
                    trial["video"] = assess_video(video, capture)
                    trial["video_verified_by_hosted_analysis"] = True
                except (OSError, subprocess.SubprocessError, ValueError, RuntimeError) as error:
                    trial["video_recovery_error"] = str(error)
            if video.is_file() and video.stat().st_size:
                # Decode the actual hosted movie at scheduled visual review points.
                label = "contact" if "video" in trial else "diagnostic-contact"
                still = out / f"{config}-{mode}-{condition}-{label}.png"
                try:
                    contact_sheet(video, still, 15)
                except (OSError, subprocess.SubprocessError) as error:
                    trial["contact_sheet_error"] = str(error)
            all_trials.append(trial)
    return manifest, all_trials


def write_chart(trials, output):
    complete = [r for r in trials if "display_link_callback_cadence" in r]
    with output.open("w") as f:
        f.write("""<!doctype html><html lang="en"><meta charset="utf-8"><title>Hosted iOS frame cadence</title>
<style>body{font:16px system-ui;color:#172a39;max-width:1040px;margin:32px auto;padding:0 16px}
.bar{height:12px;border-radius:3px;background:#18747c}.unrecorded{background:#82715c}
.row{display:grid;grid-template-columns:245px 1fr 85px;gap:12px;align-items:center;margin:12px 0}</style>
<h1>Hosted iOS frame cadence</h1><p>Bars are app display-link callbacks per second, not video FPS or compositor frames.</p>""")
        for row in complete:
            info = row["display_link_callback_cadence"]
            rate = info["average_events_per_second"]
            label = escape(f"{row['configuration']} · {row['mode']} · {'video' if row['recorded'] else 'control'}")
            cls = "bar" if row["recorded"] else "bar unrecorded"
            f.write(f'<div class="row"><span>{label}</span><div class="{cls}" style="width:{min(rate/60*100,100):.1f}%"></div><span>{rate:.1f} Hz</span></div>')
        f.write("<h2>Frame-time distributions</h2><p>Each endpoint is reported independently. Linux video cadence can include repeated frames.</p>")
        f.write("<table><thead><tr><th>Trial</th><th>Channel</th><th>p50 ms</th><th>p95 ms</th><th>p99 ms</th></tr></thead><tbody>")
        for row in complete:
            channels = {k: row[k] for k in ("display_link_callback_cadence", "compose_frame_clock", "compositor_ring_publications") if k in row}
            if "video" in row:
                channels["encoded PTS"] = row["video"]["video_pts"]
            for name, info in channels.items():
                label = escape(f"{row['configuration']} · {row['mode']} · {'video' if row['recorded'] else 'control'}")
                f.write(f"<tr><td>{label}</td><td>{escape(name)}</td><td>{info['p50_ms']:.2f}</td><td>{info['p95_ms']:.2f}</td><td>{info['p99_ms']:.2f}</td></tr>")
        f.write("</tbody></table>")
        for key, title, unit, scale in (
            ("host_cpu_busy_pct", "Host CPU busy", "%", 1),
            ("rss_kib_sum", "Resident memory of matching processes", "GiB", 1024 * 1024),
        ):
            values = [(row, row.get("host_process_samples", {}).get(key)) for row in complete]
            values = [(row, value) for row, value in values if value]
            f.write(f"<h2>{title}</h2>")
            if not values:
                f.write("<p>Unmeasured in these artifacts.</p>")
                continue
            maximum = max(value["max"] / scale for _, value in values) or 1
            for row, value in values:
                median, peak = value["median"] / scale, value["max"] / scale
                label = escape(f"{row['configuration']} · {row['mode']} · {'video' if row['recorded'] else 'control'}")
                f.write(f'<div class="row"><span>{label}</span><div class="bar" style="width:{100 * median / maximum:.1f}%"></div>'
                        f'<span>{median:.1f} {unit}</span></div><small>Peak {peak:.1f} {unit} · {value["count"]} samples</small>')
        f.write("</html>\n")


if __name__ == "__main__":
    import os
    REPOSITORY = os.environ["GITHUB_REPOSITORY"]
    output = Path(sys.argv[1])
    output.mkdir(parents=True)
    work = Path(os.environ["RUNNER_TEMP"]) / "input-graphics-artifacts"
    work.mkdir(exist_ok=True)
    manifest, trials = read_artifacts(sys.argv[2:], work, output)
    pairs = {}
    for trial in trials:
        if "display_link_callback_cadence" in trial and (not trial["recorded"] or "video" in trial):
            key = (trial["configuration"], trial["mode"])
            pairs.setdefault(key, {})[trial["recorded"]] = trial
    overhead = []
    for (config, mode), pair in sorted(pairs.items()):
        if set(pair) != {False, True}:
            continue
        raw = pair[False]["display_link_callback_cadence"]
        recorded = pair[True]["display_link_callback_cadence"]
        overhead.append({
            "configuration": config, "mode": mode, "pairs": 1,
            "callback_rate_delta_events_s": recorded["average_events_per_second"] - raw["average_events_per_second"],
            "callback_p95_delta_ms": recorded["p95_ms"] - raw["p95_ms"],
            "recorded_run": pair[True]["run"], "unrecorded_run": pair[False]["run"],
        })
    (output / "graphics-comparison.json").write_text(json.dumps({
        "app_archive_sha256": manifest, "trials": trials, "recording_condition_deltas": overhead
    }, indent=2) + "\n")
    write_chart(trials, output / "graphics-cadence.html")
