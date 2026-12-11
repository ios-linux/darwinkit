"""Cadence calculations shared by the hosted runner and its evidence report."""

import csv
import json
import mmap
import statistics
import struct
import subprocess
import time


def summary(timestamps, callback_reference=False):
    intervals = [(b - a) * 1000 for a, b in zip(timestamps, timestamps[1:]) if b > a]
    if len(intervals) < 2:
        raise ValueError("Too few timing intervals")
    ordered = sorted(intervals)
    def percentile(q):
        return ordered[max(0, int(q * len(ordered) + .999999) - 1)]
    windows = {}
    for t in timestamps:
        second = int(t - timestamps[0])
        windows[second] = windows.get(second, 0) + 1
    # Omit the last partial window, but retain empty complete seconds.
    rates = [windows.get(second, 0) for second in range(max(windows))]
    if not rates:
        raise ValueError("Timing series spans less than one complete second")
    result = dict(samples=len(timestamps), span_seconds=timestamps[-1] - timestamps[0],
                average_events_per_second=1000 / statistics.mean(intervals),
                median_one_second_rate=statistics.median(rates), min_one_second_rate=min(rates),
                max_one_second_rate=max(rates), p50_ms=percentile(.5), p95_ms=percentile(.95),
                p99_ms=percentile(.99),
                interval_over_25_ms_count=sum(ms > 25 for ms in intervals), interval_over_25_ms_pct=100 * sum(ms > 25 for ms in intervals) / len(intervals))
    if callback_reference:
        periods = sum(max(1, round(ms * 60 / 1000)) for ms in intervals)
        result["estimated_missed_60hz_callback_opportunities_pct"] = 100 * (periods - len(intervals)) / periods
    return result


def read_series(path, key, scale=1):
    with path.open() as f:
        return [float(r[key]) / scale for r in csv.DictReader(f) if r.get(key)]


def sample_ring(path, dest, stop):
    """Observe the pinned SIMFB v3 header in both recording conditions."""
    with path.open("r+b") as f, mmap.mmap(f.fileno(), 4096) as header, dest.open("w") as out:
        slots = struct.unpack_from("<I", header, 8)[0]
        w = csv.writer(out)
        w.writerow(["host_monotonic_ns", "sequence", "publish_realtime_ns", "age_us",
                    "submits", "superseded", "watchdog_copies", "copied"])
        previous = -1
        next_stamp = 0
        while not stop.is_set():
            now = time.monotonic_ns()
            if now >= next_stamp:
                struct.pack_into("<Q", header, 48, time.time_ns() + 3_000_000_000)
                next_stamp = now + 1_000_000_000
            seq, slot = struct.unpack_from("<QI", header, 32)
            if seq and seq != previous and slot < slots:
                slot_seq, published, _, _, _, age = struct.unpack_from("<QQIIII", header, 64 + 32 * slot)
                counters = struct.unpack_from("<4Q", header, 192)
                if slot_seq == seq and struct.unpack_from("<Q", header, 32)[0] == seq:
                    w.writerow([now, seq, published, age, *counters])
                    previous = seq
            stop.wait(.003)


def assess_video(video, evidence, min_seconds=150, min_distinct=20):
    """Read encoded presentation timestamps and check sampled visual variation."""
    probe = ["ffprobe", "-v", "error", "-select_streams", "v:0"]
    stream_command = probe + ["-show_entries", "stream=codec_name,width,height,avg_frame_rate,duration,nb_frames",
                              "-of", "json", str(video)]
    stream, = json.loads(subprocess.check_output(stream_command, text=True, timeout=40))["streams"]
    evidence.mkdir(parents=True, exist_ok=True)
    (evidence / "video-stream.json").write_text(json.dumps(stream, indent=2) + "\n")
    if float(stream["duration"]) < min_seconds:
        raise RuntimeError(f"Video did not cover {min_seconds} seconds: {stream}")
    # One packet per encoded frame in these H.264 streams. Sorting restores presentation
    # order when the encoder writes packets with B-frame reordering.
    pts_command = probe + ["-show_entries", "packet=pts_time", "-of", "csv=p=0", str(video)]
    raw = subprocess.check_output(pts_command, text=True, timeout=100)
    timestamps = sorted(float(line.split(",")[0]) for line in raw.splitlines()
                        if line and line.split(",")[0] != "N/A")
    (evidence / "video-pts.csv").write_text("video_pts_s\n" + "\n".join(map(str, timestamps)) + "\n")
    digests = subprocess.check_output([
        "ffmpeg", "-v", "error", "-i", str(video), "-vf", "fps=1,scale=96:-2", "-f", "framemd5", "-"
    ], text=True, timeout=240)
    unique = {line.rsplit(",", 1)[-1].strip() for line in digests.splitlines() if line and not line.startswith("#")}
    (evidence / "video-sampled-digests.txt").write_text(digests + "\n")
    if len(unique) < min_distinct:
        raise RuntimeError(f"Recording shows fewer than {min_distinct} distinct one-Hz sampled images")
    return {"encoded_stream": stream, "distinct_one_hz_samples": len(unique), "video_pts": summary(timestamps)}
