import csv
import os
import subprocess
import sys
import time
from pathlib import Path


def available_bytes(path):
    filesystem = os.statvfs(path)
    return filesystem.f_bavail * filesystem.f_frsize


def sample(start, data_path):
    with open("/proc/meminfo", encoding="ascii") as meminfo:
        available_kib = next(
            int(line.split()[1]) for line in meminfo if line.startswith("MemAvailable:")
        )
    return (
        round(time.monotonic() - start, 3),
        available_kib * 1024,
        available_bytes("/"),
        available_bytes(data_path),
    )


def observe(output_path, data_path, command):
    start = time.monotonic()
    with Path(output_path).open("w", newline="", encoding="ascii") as stream:
        writer = csv.writer(stream)
        writer.writerow((
            "elapsed_seconds",
            "host_memory_available_bytes",
            "root_available_bytes",
            "data_available_bytes",
        ))
        writer.writerow(sample(start, data_path))
        stream.flush()
        with subprocess.Popen(command) as process:
            while True:
                try:
                    result = process.wait(timeout=1)
                except subprocess.TimeoutExpired:
                    writer.writerow(sample(start, data_path))
                    stream.flush()
                else:
                    writer.writerow(sample(start, data_path))
                    return result if result >= 0 else 128 - result


if __name__ == "__main__":
    output_path, data_path, *command = sys.argv[1:]
    sys.exit(observe(output_path, data_path, command))
