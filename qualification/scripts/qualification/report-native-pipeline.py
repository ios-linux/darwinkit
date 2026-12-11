"""Measure hosted workflow intervals for UIKit, Compose and XCUITest workloads."""

from hashlib import sha256
import json
import math
import os
from datetime import datetime
from functools import lru_cache
from html import escape
from pathlib import Path
import re
from statistics import median
import subprocess
import sys
from xml.etree import ElementTree


@lru_cache
def github(path):
    repository = os.environ["GITHUB_REPOSITORY"]
    return json.loads(subprocess.check_output(["gh", "api", f"repos/{repository}/actions/{path}"], text=True))


def seconds(first, last):
    return int((datetime.fromisoformat(last) - datetime.fromisoformat(first)).total_seconds())


def job_record(platform, sample, success, *, workload_kind="uikit"):
    run_id = sample["run"]
    workflow = github(f"runs/{run_id}")
    slot = sample.get("slot")
    if platform == "macos":
        name = {"uikit": "reference", "compose": "compose", "xcuitest": "exercise-xcuitest"}[workload_kind]
    else:
        name = "runtime" if slot is None else f"runtime (runner {slot})"
    job, = (item for item in github(f"runs/{run_id}/jobs?per_page=100")["jobs"] if item["name"] == name)
    expected = "success" if success else "failure"
    if job["conclusion"] != expected:
        raise RuntimeError(f"{run_id} {name}: {job['conclusion']!r}, expected {expected!r}")
    steps = [step for step in job["steps"] if step["started_at"] and step["completed_at"] and step["conclusion"] != "skipped"]
    labels = {
        "uikit": ("Run the same UIKit source", "Exercise the patched ui-test-actions session"),
        "compose": ("Build source into an iOS framework", "Verify the matched Compose native tap"),
        "xcuitest": ("Run an interaction test and verify injected failure", "Verify XCUITest accessibility"),
    }[workload_kind]
    workload, = (step for step in steps if step["name"].startswith(labels))
    if success and workload["conclusion"] != "success":
        raise RuntimeError(f"{run_id} {name} lacks the matched native workload")
    if success and workload_kind != "xcuitest" and len(sample["forced_observation_seconds"]) != 15:
        raise RuntimeError(f"{run_id} {name} lacks the 15 native observations")
    duration = seconds(job["started_at"], job["completed_at"])
    result = {
        "run": workflow["html_url"], "job": job["html_url"], "name": name,
        "artifact": sample["artifact"], "revision": workflow["head_sha"],
        "verdict": job["conclusion"],
        "workflow_creation_to_job_start_seconds": seconds(workflow["created_at"], job["started_at"]),
        "workflow_creation_to_workload_step_end_seconds": seconds(workflow["created_at"], workload["completed_at"]),
        "workflow_creation_to_job_end_seconds": seconds(workflow["created_at"], job["completed_at"]),
        "job_occupancy_seconds": duration, "rounded_job_minutes": math.ceil(duration / 60),
        "steps": [{"number": step["number"], "name": step["name"], "conclusion": step["conclusion"],
                   "seconds": seconds(step["started_at"], step["completed_at"])} for step in steps],
    }
    if success and workload_kind != "xcuitest":
        result["verified_native_observations"] = len(sample["forced_observation_seconds"])
    if not success:
        result["failure_stage"] = sample["stage"]
        result["failure_message"] = sample["message"]
    return result


def summarize(success, failed):
    return {
        "attempted_jobs": len(success) + len(failed), "successful_jobs": len(success),
        "median_success_queue_seconds": median(item["workflow_creation_to_job_start_seconds"] for item in success),
        "median_success_elapsed_seconds": median(item["workflow_creation_to_job_end_seconds"] for item in success),
        "median_success_occupancy_seconds": median(item["job_occupancy_seconds"] for item in success),
        "success_rounded_job_minutes": sum(item["rounded_job_minutes"] for item in success),
        "failure_rounded_job_minutes": sum(item["rounded_job_minutes"] for item in failed),
    }


def chart(results, destination, caption):
    summaries = {platform: values["summary"] for platform, values in results.items()}
    metrics = {
        "median_success_queue_seconds": "Queue to assigned job",
        "median_success_elapsed_seconds": "Workflow creation to completed job",
        "median_success_occupancy_seconds": "Assigned job occupancy",
    }
    lines = []
    for metric, label in metrics.items():
        values = [summaries[platform][metric] for platform in ("ubuntu", "macos")]
        maximum = max(1, *values)
        names = ("Ubuntu x86-64", "macOS ARM64")
        bars = "".join(f'<li><span>{name}</span><meter min="0" max="{maximum}" value="{value}"></meter>'
                       f'<strong>{value:g} s</strong></li>' for name, value in zip(names, values))
        lines.append(f"<h2>{escape(label)}</h2><ul>{bars}</ul>")
    destination.write_text("""<!doctype html><html lang="en"><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>Hosted iOS native pipeline timing</title>
<style>body{font:1rem/1.6 system-ui;max-width:55rem;margin:4rem auto;padding:0 1.5rem}h1{line-height:1.1}
h2{font-size:1.12rem;margin-top:2rem}ul{padding:0}li{display:grid;grid-template-columns:8rem 1fr 6rem;
gap:.8rem;align-items:center;margin:.4rem 0}meter{width:100%;height:1.1rem;accent-color:#126e53}</style>
<h1>Hosted iOS native pipeline timing</h1><p>""" + escape(caption) + """ Each chart section has its own scale.
The Ubuntu jobs include runtime download and SDK receipt. Prior component preparation is recorded separately.</p>"""
                           + "\n".join(lines) + "\n</html>\n")


def paired_compose(root, runs):
    layout = {
        "ubuntu": ("x86sim-runtime-observations", "compose-pipeline-source.sha256", "xcross-pipeline"),
        "macos": ("macos-compose-reference", "compose-evidence/compose-pipeline-source.sha256", "reference-evidence"),
    }
    data = {}
    manifests = []
    for platform, run in zip(layout, runs):
        name, sources, evidence = layout[platform]
        root_dir = root / platform
        manifests.append((root_dir / sources).read_bytes())
        if not manifests[-1]:
            raise RuntimeError(f"Missing source checksum list for {run}")
        files = root_dir / evidence
        report = json.loads((files / "compose-pipeline-verification.json").read_text())
        if report["native_counter"] != [42, 43] or report["pixel_checks"] != ["before", "after"]:
            raise RuntimeError(f"Run {run} did not verify both original Compose states")
        pixels = {}
        for state in report["pixel_checks"]:
            observation = (files / f"compose-{state}-pixels.txt").read_text()
            counted = re.search(rf"^compose_{state}_background_matches=(\d+)/400$", observation, re.MULTILINE)
            if not counted or not 240 <= int(counted[1]) <= 400:
                raise RuntimeError(f"Run {run} has no passing {state} pixel sample")
            with (files / f"compose-{state}.png").open("rb") as image:
                if image.read(8) != b"\x89PNG\r\n\x1a\n":
                    raise RuntimeError(f"Run {run} did not produce the {state} PNG")
            pixels[state] = int(counted[1])
        workflow = github(f"runs/{run}")
        if workflow["conclusion"] != "success":
            raise RuntimeError(f"Run {run} did not complete successfully")
        artifact, = (item for item in github(f"runs/{run}/artifacts")["artifacts"]
                     if item["name"] == name and not item["expired"])
        sample = {**report, "run": run, "artifact": f"{workflow['html_url']}/artifacts/{artifact['id']}"}
        result = job_record(platform, sample, True, workload_kind="compose")
        result["native_timings"] = report
        result["matching_pixels_out_of_400"] = pixels
        if platform == "ubuntu":
            install_log = (root_dir / "xcross-runtime/compose-linux.log").read_text()
            attempts = re.findall(r"^compose_install_attempt=(\d+)$", install_log, re.MULTILINE)
            if attempts:
                result["compose_install_attempts"] = len(attempts)
            build_log = (root_dir / "xcross-build.log").read_text()
            build_attempts = re.findall(r"^xcross_build_attempt=(\d+)$", build_log, re.MULTILINE)
            if build_attempts:
                result["compose_build_attempts"] = len(build_attempts)
        data[platform] = result
    if manifests[0] != manifests[1]:
        raise RuntimeError("The original Compose source manifests differ")
    return data, sha256(manifests[0]).hexdigest()


def compose_series(root, run_lists):
    jobs = {"ubuntu": [], "macos": []}
    hashes = set()
    pairs = list(zip(*(argument.split(",") for argument in run_lists), strict=True))
    for index, runs in enumerate(pairs):
        result, source_hash = paired_compose(root / str(index), runs)
        hashes.add(source_hash)
        for platform in jobs:
            jobs[platform].append(result[platform])
    if len(hashes) != 1:
        raise RuntimeError("The original Compose source manifest changed between pairs")

    series = {}
    for platform, samples in jobs.items():
        timings = [job["native_timings"] for job in samples]
        observations = sorted(duration for job in timings for duration in job["forced_observation_seconds"])
        series[platform] = {
            "summary": {
                **summarize(samples, []),
                "native_observation_count": len(observations),
                "native_observation_p50_seconds": median(observations),
                "native_observation_p95_nearest_rank_seconds": observations[math.ceil(0.95 * len(observations)) - 1],
                "median_tap_response_seconds": median(job["tap_response_seconds"] for job in timings),
                "median_tap_to_verified_state_seconds": median(
                    job["tap_to_verified_tree_and_frame_seconds"] for job in timings),
            },
            "successful_jobs": samples,
            "failed_jobs": [],
        }
    return series, hashes.pop(), len(pairs)


def logged_seconds(path):
    value, = re.findall(r"^real ([0-9]+(?:\.[0-9]+)?)$", path.read_text(), re.MULTILINE)
    return float(value)


def apple_cases(node):
    if isinstance(node, dict):
        if node.get("nodeType") == "Test Case":
            yield node
        for child in node.values():
            yield from apple_cases(child)
    elif isinstance(node, list):
        for child in node:
            yield from apple_cases(child)


def paired_xcuitest(root, runs):
    data = {}
    manifests = []
    methods = {"pass": "testNativeAccessibilityAndInteraction", "fail": "testInjectedFailure"}
    for platform, run in zip(("ubuntu", "macos"), runs):
        directory = root / platform
        manifests.append((directory / "xcuitest-source.sha256").read_bytes())
        if not manifests[-1]:
            raise RuntimeError(f"Missing XCUITest source checksum list for {run}")
        timings = {}
        for state, method in methods.items():
            suffix = "success" if state == "pass" else "failure"
            if platform == "macos":
                case, = apple_cases(json.loads((directory / f"{state}-cases.json").read_text()))
                correct = method in case["name"] and case["result"] == ("Passed" if state == "pass" else "Failed")
                log = directory / f"{suffix}.log"
            else:
                report = ElementTree.parse(directory / f"xcuitest-{suffix}.xml")
                case, = report.findall(".//testcase")
                failure = case.find("failure")
                correct = (method in case.attrib["name"] and case.find("skipped") is None
                           and case.find("error") is None and (failure is None) == (state == "pass"))
                log = directory / f"xcuitest-{suffix}.log"
            if not correct or (state == "fail" and "QUALIFICATION_EXPECTED_FAILURE" not in log.read_text()):
                raise RuntimeError(f"{run} did not verify the expected {state} verdict for {method}")
            timings[f"{state}_command_seconds"] = logged_seconds(log)
        if platform == "macos":
            timings["build_for_testing_seconds"] = logged_seconds(directory / "build-for-testing.log")
        workflow = github(f"runs/{run}")
        name = "x86sim-runtime-observations" if platform == "ubuntu" else "macos-native-accessibility"
        artifact, = (item for item in github(f"runs/{run}/artifacts")["artifacts"]
                     if item["name"] == name and not item["expired"])
        sample = {"run": run, "artifact": f"{workflow['html_url']}/artifacts/{artifact['id']}"}
        result = job_record(platform, sample, True, workload_kind="xcuitest")
        result["verified_case_commands"] = timings
        data[platform] = {"summary": summarize([result], []), "successful_jobs": [result], "failed_jobs": []}
    if manifests[0] != manifests[1]:
        raise RuntimeError("The original XCUITest source manifests differ")
    return data, sha256(manifests[0]).hexdigest()


destination = Path(sys.argv[1])
destination.mkdir(parents=True, exist_ok=True)
if len(sys.argv) > 5 and sys.argv[5] == "xcuitest":
    results, source_hash = paired_xcuitest(Path(sys.argv[2]), sys.argv[3:5])
    record = {
        "workload": "Original SwiftUI XCUITest interaction and secure-field case followed by the expected injected failure",
        "source_manifest_sha256": source_hash,
    }
    caption = "One verified XCUITest job per host using the matched iOS 27.2 runtime."
elif len(sys.argv) > 2:
    results, source_hash, pair_count = compose_series(Path(sys.argv[2]), sys.argv[3:5])
    record = {
        "workload": "Original Compose Kotlin and Swift app, native 42-to-43 transition, two checked frames and 15 observations",
        "source_manifest_sha256": source_hash,
        "matched_pairs": pair_count,
    }
    caption = f"Matched Compose source-to-native interactions across {pair_count} successful runs on each platform."
else:
    source = Path("evidence/results/ios-27-2-repeated-native-runtime-timing.json")
    cohort = json.loads(source.read_text())
    results = {}
    for platform in ("ubuntu", "macos"):
        attempts = cohort[platform]
        passed = [job_record(platform, sample, True) for sample in attempts["sessions"]]
        failed = [job_record(platform, sample, False) for sample in attempts.get("failed_attempts", [])]
        results[platform] = {"summary": summarize(passed, failed), "successful_jobs": passed, "failed_jobs": failed}
    record = {"workload": cohort["workload"], "cohort_source": str(source)}
    caption = "Medians from five verified UIKit jobs per host. Two additional Apple setups failed."
record.update(analysis_run=os.environ["GITHUB_RUN_ID"], platforms=results,
              scope="Observed dispatch and job windows. The job windows exclude prior private preparation.")
(destination / "native-pipeline.json").write_text(json.dumps(record, indent=2) + "\n")
chart(results, destination / "native-pipeline.html", caption)
print(json.dumps({platform: values["summary"] for platform, values in results.items()}, indent=2))
