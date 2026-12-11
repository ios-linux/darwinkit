"""Verify and exercise the UIKit counter through private HTTPS from another runner."""

import json
from math import ceil
import os
from pathlib import Path
import ssl
from statistics import median
import subprocess
import sys
from time import monotonic, monotonic_ns, sleep
from urllib.error import HTTPError, URLError
from urllib.request import HTTPSHandler, ProxyHandler, Request, build_opener

from agent import ClientError
from ui_sdk import LiveUI


connection, token_file, evidence = map(Path, sys.argv[1:])
evidence.mkdir(parents=True, exist_ok=True)
metadata = json.loads(connection.read_text())
assert metadata["transport"] == "private" and metadata["url"] == "https://10.204.0.1:8787"
endpoint = metadata["url"] + "/v1/session"
try:
    build_opener(ProxyHandler({}), HTTPSHandler(context=ssl.create_default_context())).open(endpoint, timeout=15)
except URLError as error:
    assert isinstance(error.reason, ssl.SSLCertVerificationError)
else:
    raise RuntimeError("The client accepted the private certificate without the session trust anchor")

tls = ssl.create_default_context(cadata=metadata["ca_pem"])
opener = build_opener(ProxyHandler({}), HTTPSHandler(context=tls))
for headers in ({}, {"Authorization": "Bearer unrelated-synthetic-token"}):
    try:
        opener.open(Request(endpoint, headers=headers), timeout=15)
    except HTTPError as error:
        assert error.code == 401
    else:
        raise RuntimeError("The simulator control session accepted an unauthenticated client")

repository = os.environ["GITHUB_REPOSITORY"]
run = os.environ["GITHUB_RUN_ID"]
jobs = json.loads(subprocess.check_output(["gh", "api", f"repos/{repository}/actions/runs/{run}/attempts/{os.environ['GITHUB_RUN_ATTEMPT']}/jobs"], text=True))["jobs"]
host, = (job for job in jobs if job["name"] == "runtime")
controller, = (job for job in jobs if job["name"] == "private-controller")
assert host["runner_id"] > 0 and controller["runner_id"] > 0 and host["runner_id"] != controller["runner_id"]



BUNDLE = "org.ioslinuxqualification.reference"
APP = {"id": BUNDLE}
EXPECTED_SOURCE = ("x86sim-direct-pixel-tap" if os.environ["UI_TEST_IOS_X86SIM_DIRECT_TAP"] == "1"
                   else "x86sim-native-element")


def append(name, record):
    with (evidence / name).open("a") as stream:
        stream.write(json.dumps(record) + "\n")


def verify_count(ui, expected, trace):
    deadline = monotonic() + 20
    trace["inspect_attempts"] = 0
    trace["inspect_errors"] = 0
    while monotonic() < deadline:
        trace["inspect_attempts"] += 1
        try:
            result = ui.inspect(force_refresh=True)["result"]
        except (ClientError, OSError) as error:
            # Only these read-only probes can be retried. Never replay a tap.
            trace["inspect_errors"] += 1
            trace["last_inspect_error_type"] = type(error).__name__
            trace["last_inspect_http_status"] = getattr(error, "status", None)
            sleep(0.05)
            continue
        perf = result["performance"]
        assert perf["engine"] == "x86sim_ax" and perf["ocr_disabled"] is True
        counters = {
            node["label"] for node in result["nodes"]
            if node["owner_app"] == BUNDLE and node["visible"]
            and node.get("accessibility_id") == "qualification-count"
        }
        if len(counters) == 1:
            label, = counters
            counter = int(label.removeprefix("Qualification count: "))
            trace["last_observed_counter"] = counter
            if counter == expected:
                return
            if expected > 0 and not expected - 1 <= counter <= expected:
                raise RuntimeError("Native counter discontinuity")
        sleep(0.05)
    raise TimeoutError("Native counter did not reach the expected value")


def tap(ui, target, trace):
    started = monotonic_ns()
    trace["phase"] = "action"
    try:
        response = ui.click(selector={"label": "Increment"}, settle="off")
    finally:
        trace["action_ns"] = monotonic_ns() - started
    trace["source"] = response["result"]["source"]
    if trace["source"] != EXPECTED_SOURCE:
        raise RuntimeError("Unexpected tap backend")
    trace["phase"] = "verify"
    verify_started = monotonic_ns()
    try:
        verify_count(ui, target, trace)
    finally:
        ended = monotonic_ns()
        trace["verify_ns"] = ended - verify_started
        trace["tap_to_verified_ns"] = ended - started


def latency_ms(rows, key):
    values = sorted(row[key] for row in rows)
    if not values:
        return None
    return {
        "samples": len(values),
        "p50": median(values) / 1_000_000,
        "p95": values[ceil(0.95 * len(values)) - 1] / 1_000_000,
        "p99": values[ceil(0.99 * len(values)) - 1] / 1_000_000,
        "max": values[-1] / 1_000_000,
    }


def series(ui, size):
    rows = []
    try:
        for target in range(1, size + 1):
            if monotonic() >= ACTION_BUDGET_END:
                raise TimeoutError("Endurance action budget exhausted")
            trace = {"series": size, "action": target, "tap_retries": 0}
            try:
                tap(ui, target, trace)
                trace["verified"] = True
            except Exception as error:
                trace.update(verified=False, error_type=type(error).__name__)
                raise
            finally:
                rows.append(trace)
                append("actions.jsonl", trace)
    finally:
        successes = [row for row in rows if row.get("verified")]
        failed = len(rows) - len(successes)
        record = {
            "device_model": os.environ["UI_TEST_ENDURANCE_MODEL"],
            "transport": "private HTTPS over WireGuard",
            "planned": size,
            "attempted": len(rows),
            "verified": len(successes),
            "unattempted": size - len(rows),
            "failed": failed,
            "failure_rate_attempted": failed / len(rows) if rows else None,
            "tap_retries": 0,
            "verify_retries": sum(max(0, row.get("inspect_attempts", 0) - 1) for row in rows),
            "verify_errors": sum(row.get("inspect_errors", 0) for row in rows),
            "successful_latency_ms": {
                key.removesuffix("_ns"): latency_ms(successes, key)
                for key in ("action_ns", "verify_ns", "tap_to_verified_ns")
            },
        }
        (evidence / f"series-{size}.json").write_text(json.dumps(record, indent=2) + "\n")
        with open(os.environ["GITHUB_STEP_SUMMARY"], "a") as summary:
            summary.write(f"### {size} consecutive actions\n\n```json\n{json.dumps(record, indent=2)}\n```\n")


def restart(ui, phase, cycle):
    trace = {"phase": phase, "cycle": cycle}
    try:
        previous = ui.action("app.status", APP)["result"]
        assert previous["running"] and previous["process_ids"]
        ui.action("app.terminate", APP, timeout=60)
        deadline = monotonic() + 10
        while ui.action("app.status", APP)["result"]["running"]:
            if monotonic() >= deadline:
                raise TimeoutError("App did not terminate")
            sleep(0.25)
        launch_started = monotonic_ns()
        ui.action("app.launch", {**APP, "timeout_ms": 60000}, timeout=65)
        trace["launch_ns"] = monotonic_ns() - launch_started
        verify_count(ui, 0, trace)
        trace["ready_ns"] = monotonic_ns() - launch_started
        current = ui.action("app.status", APP)["result"]
        assert current["running"] and current["process_ids"]
        assert not set(previous["process_ids"]) & set(current["process_ids"])
        trace.update(previous_process_ids=previous["process_ids"], process_ids=current["process_ids"])
        if phase == "recovery":
            trace["probe"] = {}
            tap(ui, 1, trace["probe"])
        trace["verified"] = True
    except Exception as error:
        trace.update(verified=False, error_type=type(error).__name__)
        raise
    finally:
        append("lifecycle.jsonl", trace)


ACTION_BUDGET_END = monotonic() + 19 * 60

with LiveUI.open(connection, token_file, timeout=40, retries=0) as ui:
    assert ui.device_info()["result"]["driver"]["name"] == "ios_x86sim"
    try:
        ui.screenshot()  # Warm capture geometry for native-resolved direct pixel input.
        verify_count(ui, 0, {})
        series(ui, 100)
        restart(ui, "between-series", 1)
        series(ui, 1000)
        for cycle in range(1, 6):
            restart(ui, "recovery", cycle)
    finally:
        ui.close_session()
