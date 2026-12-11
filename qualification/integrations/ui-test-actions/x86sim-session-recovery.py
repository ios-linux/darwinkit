"""Verify recovery from a killed automation server on the same booted guest."""

import json
import os
from pathlib import Path
import signal
import sys
from time import monotonic, sleep
from urllib.error import HTTPError, URLError
from urllib.request import Request, urlopen

from agent import ClientError
from device_isolation import DeviceLockStore, canonical_device_key
from ui_sdk import LiveUI
from x86sim_leases import server


def observe_count(ui, bundle, count):
    deadline = monotonic() + 45
    while monotonic() < deadline:
        try:
            result = ui.action("tree.snapshot", {"scope": "active"}, timeout=20)["result"]
        except ClientError as error:
            if error.status not in (503, 504):
                raise
        else:
            if (result["foreground_app"] == bundle and result["performance"]["engine"] == "x86sim_ax"
                    and any(node["owner_app"] == bundle and node["visible"]
                            and node["label"] == f"Qualification count: {count}" for node in result["nodes"])):
                return result
        sleep(0.5)
    raise TimeoutError(f"The original UIKit guest did not expose native counter {count}")


def main(upstream, work, evidence):
    device = os.environ["UI_TEST_DEVICE"]
    bundle = os.environ["UI_TEST_APP_IDS"]
    app = {"id": bundle}
    isolation = work / "devices"
    store = DeviceLockStore(isolation)
    device_key = canonical_device_key("ios", device)
    first = work / "initial"
    second = work / "replacement"
    metrics = {}
    try:
        with server(upstream, first, evidence / "initial.log", isolation) as (process, before):
            with LiveUI.open(first / "connection.json", first / "token", retries=0) as ui:
                if ui.device_info()["result"]["device_id"] != device:
                    raise RuntimeError("The original session selected the wrong guest")
                ui.action("app.terminate", app)
                ui.action("app.launch", {**app, "timeout_ms": 50000}, timeout=55)
                observe_count(ui, bundle, 0)
                ui.action("element.click", {"selector": {"label": "Increment"}, "settle": "off"})
                initial = observe_count(ui, bundle, 1)
                (evidence / "count-before-interruption.json").write_text(json.dumps(initial, indent=2) + "\n")
                pids = ui.action("app.status", app)["result"]["process_ids"]
                if len(pids) != 1:
                    raise RuntimeError("The original UIKit fixture must have one live process")
                (evidence / "before-interruption.png").write_bytes(ui.screenshot())
            first_lease = store.inspect(device_key)["lease"]
            if first_lease["owner"]["pid"] != process.pid:
                raise RuntimeError("The initial device reservation does not belong to the owned server")
            started = monotonic()
            os.killpg(process.pid, signal.SIGKILL)
            metrics["first_server_exit"] = process.wait(timeout=10)
            if metrics["first_server_exit"] != -signal.SIGKILL:
                raise RuntimeError("The original automation process did not exit through SIGKILL")

        try:
            with urlopen(before["url"] + "/v1/session", timeout=3):
                raise RuntimeError("The old automation listener remained reachable")
        except URLError as error:
            if not isinstance(error.reason, ConnectionRefusedError):
                raise
        metrics["old_listener_refused_connection"] = True

        with server(upstream, second, evidence / "replacement.log", isolation) as (process, after):
            reservation = store.inspect(device_key)
            expired = reservation["last_expired_owner"]
            replacement = reservation["lease"]
            if (expired["reason"] != "owner_process_dead"
                    or expired["owner"]["pid"] != first_lease["owner"]["pid"]
                    or replacement["owner"]["pid"] != process.pid
                    or replacement["fence_token"] <= first_lease["fence_token"]
                    or before["session_id"] == after["session_id"]):
                raise RuntimeError("The replacement did not acquire a new reservation from the dead owner")
            metrics["lease_reclaimed_reason"] = expired["reason"]
            metrics["fence_advanced"] = True
            stale = Request(after["url"] + "/v1/session",
                            headers={"Authorization": f"Bearer {(first / 'token').read_text().strip()}"})
            try:
                with urlopen(stale, timeout=5):
                    raise RuntimeError("The replacement accepted the old session token")
            except HTTPError as error:
                if error.code != 401:
                    raise
                metrics["old_token_status_on_replacement"] = error.code

            with LiveUI.open(second / "connection.json", second / "token", retries=0) as ui:
                if (ui.device_info()["result"]["device_id"] != device
                        or ui.action("app.status", app)["result"]["process_ids"] != pids):
                    raise RuntimeError("The original guest or app process changed during recovery")
                observe_count(ui, bundle, 1)
                metrics["same_guest_and_app_process"] = True
                metrics["native_state_recovery_seconds"] = round(monotonic() - started, 3)
                ui.action("element.click", {"selector": {"label": "Increment"}, "settle": "off"})
                changed = observe_count(ui, bundle, 2)
                (evidence / "count-after-recovery.json").write_text(json.dumps(changed, indent=2) + "\n")
                (evidence / "after-recovery.png").write_bytes(ui.screenshot())
                metrics["native_counts"] = [0, 1, 1, 2]
        if process.returncode != 0 or (second / "outcome").read_text().strip() != "success":
            raise RuntimeError("The replacement automation server did not shut down normally")
        if store.inspect(device_key)["lease"] is not None:
            raise RuntimeError("The replacement automation server left a stale reservation")
        metrics["replacement_closed_and_released"] = True
    finally:
        (evidence / "recovery.json").write_text(json.dumps(metrics, indent=2) + "\n")


if __name__ == "__main__":
    main(*map(Path, sys.argv[1:]))
