"""Deterministic statistics and admission policy for the Compose endurance cells."""

import argparse
import json
import math
from statistics import mean

KIB_PER_GIB = 1024 ** 2
BASELINE_COUNTS = (3, 6)
FEASIBILITY_COUNTS = (7, 8)
FEASIBILITY_INITIAL_LIMITS = {
    "logical_cpus": 4,
    "memory_available_kib": 10 * KIB_PER_GIB,
    "swap_free_kib": 4 * KIB_PER_GIB,
}
FEASIBILITY_RESIDENT_LIMITS = {
    "memory_available_kib": KIB_PER_GIB,
    "disk_free_kib": 2 * KIB_PER_GIB,
}


def device_counts(value, *, allow_feasibility=False, allow_single=False):
    allowed = BASELINE_COUNTS
    if allow_feasibility:
        allowed += FEASIBILITY_COUNTS
    if allow_single:
        allowed += (1,)
    if (not isinstance(value, list) or not value
            or any(type(count) is not int or count not in allowed for count in value)
            or len(value) != len(set(value))):
        raise ValueError(f"Expected a nonempty JSON array of distinct counts from {sorted(allowed)}")
    return value


def admission_failures(expected, running, resources, *, feasibility=False, initial=False):
    failures = []
    if sorted(expected) != sorted(running):
        failures.append(f"Expected running devices {sorted(expected)}; observed {sorted(running)}")
    if feasibility:
        limits = FEASIBILITY_RESIDENT_LIMITS.copy()
        if initial:
            limits.update(FEASIBILITY_INITIAL_LIMITS)
        for key, minimum in limits.items():
            if resources.get(key, -1) < minimum:
                failures.append(f"{key}={resources.get(key)} is below the admission minimum of {minimum}")
    return failures


def distribution(values):
    values = sorted(value for value in values if value is not None)
    n = len(values)
    return {
        "n": n,
        **{f"p{p}": round(values[math.ceil(p * n / 100) - 1], 3) if n else None
           for p in (50, 95, 99)},
        "max": round(values[-1], 3) if n else None,
    }


def measured(values):
    """Give failed/missing attempts a denominator without putting them in the quantiles."""
    values = list(values)
    stats = distribution(values)
    failures = len(values) - stats["n"]
    return {**stats, "attempts": len(values), "failures": failures,
            "failure_rate": failures / len(values) if values else None}


def growth(points):
    """Least-squares slope per minute using actual monotonic sample times in seconds."""
    points = [(t, y) for t, y in points if y is not None]
    if len(points) < 2:
        return None
    times, values = zip(*points)
    elapsed = [t - times[0] for t in times]
    center = mean(elapsed)
    variance = sum((t - center) ** 2 for t in elapsed)
    if not variance:
        return None
    value_center = mean(values)
    return round(60 * sum((t - center) * (y - value_center)
                          for t, y in zip(elapsed, values)) / variance, 3)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--counts", required=True)
    parser.add_argument("--allow-feasibility", action="store_true")
    parser.add_argument("--allow-single", action="store_true")
    args = parser.parse_args()
    try:
        counts = device_counts(json.loads(args.counts), allow_feasibility=args.allow_feasibility,
                               allow_single=args.allow_single)
    except ValueError as exc:
        parser.error(str(exc))
    print(json.dumps(counts))


if __name__ == "__main__":
    main()
