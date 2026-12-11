"""Verify and stage-profile the patched guest through private HTTPS from another runner."""

import json
import os
from pathlib import Path
import ssl
from statistics import median
import subprocess
import sys
from time import monotonic, sleep
from urllib.error import HTTPError, URLError
from urllib.request import HTTPSHandler, ProxyHandler, Request, build_opener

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
jobs = json.loads(subprocess.check_output(["gh", "api", f"repos/{repository}/actions/runs/{run}/jobs"], text=True))["jobs"]
host, = (job for job in jobs if job["name"] == "runtime")
controller, = (job for job in jobs if job["name"] == "private-controller")
assert host["runner_id"] > 0 and controller["runner_id"] > 0 and host["runner_id"] != controller["runner_id"]


def check_count(ui, count, *, save_name=None, timeout_seconds=20):
    deadline = monotonic() + timeout_seconds
    attempts = 0
    observed = None
    while monotonic() < deadline:
        attempts += 1
        req_start = monotonic()
        observed = ui.inspect(force_refresh=True)
        req_ms = round((monotonic() - req_start) * 1000, 2)
        payload = observed["result"]
        assert payload["performance"]["engine"] == "x86sim_ax"
        if any(node["owner_app"] == "org.ioslinuxqualification.reference" and node["visible"]
               and node["label"] == f"Qualification count: {count}" for node in payload["nodes"]):
            if save_name:
                (evidence / save_name).write_text(json.dumps(observed, indent=2) + "\n")
            return observed, attempts, req_ms
        sleep(0.05)
    raise RuntimeError(f"Native tree did not report Qualification count: {count} within {timeout_seconds}s")


def percentile(values, q):
    ordered = sorted(values)
    return ordered[max(0, int(q * len(ordered) + 0.999999) - 1)]


repeat_clicks = int(os.environ.get("UI_TEST_REMOTE_CLICKS", "5"))
repeat_inspects = int(os.environ.get("UI_TEST_REMOTE_INSPECTS", "15"))

with LiveUI.open(connection, token_file, timeout=40, retries=0) as ui:
    assert ui.device_info()["result"]["driver"]["name"] == "ios_x86sim"
    initial_obs, _, initial_ms = check_count(ui, 0, save_name="native-0.json")
    # Warm capture geometry once so direct pixel tap mode has capture_size populated
    (evidence / "remote-native-before.png").write_bytes(ui.screenshot())

    click_traces = []
    for target_count in range(1, repeat_clicks + 1):
        started = monotonic()
        click_resp = ui.click(selector={"label": "Increment"}, settle="off")
        responded = monotonic()
        verified_obs, verify_attempts, last_verify_ms = check_count(
            ui, target_count, save_name=f"native-{target_count}.json" if target_count == 1 else None
        )
        seen = monotonic()
        perf = verified_obs["result"]["performance"]
        click_res = click_resp.get("result") or {}
        verify_total_ms = round((seen - responded) * 1000, 2)
        backend_total_ms = perf.get("total_ms")
        click_traces.append({
            "target_count": target_count,
            "tap_response_ms": round((responded - started) * 1000, 2),
            "post_response_verify_ms": verify_total_ms,
            "tap_to_verified_native_state_ms": round((seen - started) * 1000, 2),
            "click_action_source": click_res.get("source"),
            "click_dispatch_ms": click_res.get("dispatch_ms"),
            "verify_attempts": verify_attempts,
            "verify_last_inspect_ms": last_verify_ms,
            "verify_backend_total_ms": backend_total_ms,
            "verify_cli_and_parse_ms": perf.get("x86sim_cli_and_parse_ms"),
            "verify_x86sim_reported_ms": perf.get("x86sim_reported_ms"),
            "verify_x86sim_ocr_ms": perf.get("x86sim_ocr_ms"),
            "verify_excluded_ocr_nodes": perf.get("excluded_ocr_nodes"),
            "verify_ocr_disabled": perf.get("ocr_disabled"),
            "verify_busy_count": perf.get("x86sim_busy_count"),
            "verify_non_backend_overhead_ms": (
                round(last_verify_ms - backend_total_ms, 2) if backend_total_ms is not None else None
            ),
        })
        (evidence / "remote-click-traces-partial.json").write_text(json.dumps(click_traces, indent=2) + "\n")

    warm_inspects = []
    for i in range(1, repeat_inspects + 1):
        t0 = monotonic()
        obs = ui.inspect(force_refresh=True)
        elapsed_ms = round((monotonic() - t0) * 1000, 2)
        perf = obs["result"]["performance"]
        assert any(node["owner_app"] == "org.ioslinuxqualification.reference" and node["visible"]
                   and node["label"] == f"Qualification count: {repeat_clicks}" for node in obs["result"]["nodes"])
        warm_inspects.append({
            "sample": i,
            "client_roundtrip_ms": elapsed_ms,
            "backend_total_ms": perf.get("total_ms"),
            "cli_and_parse_ms": perf.get("x86sim_cli_and_parse_ms"),
            "x86sim_reported_ms": perf.get("x86sim_reported_ms"),
            "x86sim_ocr_ms": perf.get("x86sim_ocr_ms"),
            "excluded_ocr_nodes": perf.get("excluded_ocr_nodes"),
            "ocr_disabled": perf.get("ocr_disabled"),
            "busy_count": perf.get("x86sim_busy_count"),
            "non_backend_overhead_ms": (
                round(elapsed_ms - perf["total_ms"], 2) if perf.get("total_ms") is not None else None
            ),
        })

    (evidence / "remote-native-after.png").write_bytes(ui.screenshot())
    first = click_traces[0]
    click_totals = [t["tap_to_verified_native_state_ms"] for t in click_traces]
    click_resps = [t["tap_response_ms"] for t in click_traces]
    inspect_rtts = [s["client_roundtrip_ms"] for s in warm_inspects]
    inspect_x86 = [s["x86sim_reported_ms"] for s in warm_inspects if s["x86sim_reported_ms"] is not None]

    summary = {
        "transport": "private HTTPS over WireGuard",
        "separate_standard_hosted_runners": True,
        "untrusted_certificate": "rejected",
        "missing_and_wrong_bearer": 401,
        "verified_native_counter": [0, repeat_clicks],
        "initial_inspect_ms": initial_ms,
        "tap_response_seconds": round(first["tap_response_ms"] / 1000, 4),
        "tap_to_verified_native_state_seconds": round(first["tap_to_verified_native_state_ms"] / 1000, 4),
        "click_summary_ms": {
            "count": len(click_traces),
            "tap_response_p50_ms": round(median(click_resps), 2),
            "tap_response_p95_ms": round(percentile(click_resps, 0.95), 2),
            "tap_to_verified_p50_ms": round(median(click_totals), 2),
            "tap_to_verified_p95_ms": round(percentile(click_totals, 0.95), 2),
            "tap_to_verified_max_ms": max(click_totals),
        },
        "warm_inspect_summary_ms": {
            "count": len(warm_inspects),
            "client_rtt_p50_ms": round(median(inspect_rtts), 2),
            "client_rtt_p95_ms": round(percentile(inspect_rtts, 0.95), 2),
            "client_rtt_max_ms": max(inspect_rtts),
            "x86sim_reported_p50_ms": round(median(inspect_x86), 2) if inspect_x86 else None,
            "x86sim_reported_p95_ms": round(percentile(inspect_x86, 0.95), 2) if inspect_x86 else None,
            "x86sim_reported_max_ms": max(inspect_x86) if inspect_x86 else None,
        },
        "click_traces": click_traces,
        "warm_inspects": warm_inspects,
    }
    (evidence / "verified-private-native-session.json").write_text(json.dumps(summary, indent=2) + "\n")
    ui.close_session()
