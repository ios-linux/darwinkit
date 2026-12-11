"""Run against the patched UITA HTTP server with either CLI fixtures or two booted guests."""

from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import signal
import sys
from threading import Barrier
from time import monotonic, sleep
from tempfile import TemporaryDirectory
from urllib.error import HTTPError, URLError
from urllib.request import Request, urlopen
from uuid import UUID

from agent import ClientError
from device_isolation import DeviceLockStore, canonical_device_key
from ui_sdk import LiveUI
from x86sim_leases import cancellation, lease_group, leased_session, server


def denied(url, token):
    request = Request(url + "/v1/session", headers={"Authorization": "Bearer " + token})
    try:
        with urlopen(request, timeout=5):
            raise AssertionError("Another lease's token was accepted")
    except HTTPError as error:
        assert error.code == 401


def mismatch(url, token, wrong_session_id):
    request = Request(
        url + "/v1/session",
        headers={
            "Authorization": "Bearer " + token,
            "X-UI-Session-ID": wrong_session_id,
        },
    )
    try:
        with urlopen(request, timeout=5):
            raise AssertionError("Mismatched X-UI-Session-ID was accepted")
    except HTTPError as error:
        assert error.code == 409
        payload = json.loads(error.read().decode("utf-8"))
        assert payload.get("error", {}).get("code") == "session_mismatch"
        return error.code


def closed(url):
    try:
        with urlopen(url + "/v1/session", timeout=3):
            raise AssertionError("Released listener is still reachable")
    except URLError as error:
        assert isinstance(error.reason, ConnectionRefusedError)


def observe(control, device, bundle, other_bundle, output, ready):
    with LiveUI.open(control / "connection.json", control / "token", retries=0) as ui:
        info = ui.device_info()["result"]
        assert info["device_id"] == device and info["driver"]["name"] == "ios_x86sim"
        try:
            ui.action("app.launch", {"id": other_bundle})
        except ClientError as error:
            assert (error.status, error.code) == (403, "app_not_allowed")
        else:
            raise AssertionError("Peer bundle accepted")
        before = ui.action("tree.snapshot", {"scope": "active"})["result"]
        assert before["foreground_app"] == bundle
        assert any(node["owner_app"] == bundle and node["label"] == "Qualification count: 0"
                   for node in before["nodes"])
        ready.wait(timeout=40)
        ui.action("element.click", {"selector": {"label": "Increment"}, "settle": "off"})
        deadline = monotonic() + 30
        while True:
            tree = ui.action("tree.snapshot", {"scope": "active"})["result"]
            if tree["foreground_app"] == bundle and any(
                node["owner_app"] == bundle and node["label"] == "Qualification count: 1"
                for node in tree["nodes"]
            ):
                break
            if monotonic() >= deadline:
                raise AssertionError("Lease did not observe its own increment")
            sleep(0.2)
        output.mkdir()
        (output / "after.png").write_bytes(ui.screenshot())


def main(upstream, root, output, driver, mode, devices):
    assert mode in ("fixture", "guest") and len(set(devices)) == len(devices) == 2
    bundles = ["org.ioslinuxqualification.reference", "org.ioslinuxqualification.peer"]
    root.mkdir(mode=0o700)
    output.mkdir(parents=True, exist_ok=True)
    with cancellation() as cancelled, TemporaryDirectory(dir=root) as directory:
        work = Path(directory)
        state = work / "devices"
        store = DeviceLockStore(state)
        udids = []
        settings = []
        for index, (device, bundle) in enumerate(zip(devices, bundles)):
            data = work / "data" if mode == "fixture" else Path(os.environ["X86SIM_DATA"])
            profile = data / "var" / f"device-a64-{device}" / "sim.env"
            fixture = work / f"fixture-{index}"
            if mode == "fixture":
                fixture.mkdir()
                profile.parent.mkdir(parents=True)
                profile.write_text(f"SIMULATOR_UDID={UUID(int=index + 1)}\n")
            profile_env = dict(line.split("=", 1) for line in profile.read_text().splitlines() if "=" in line)
            udids.append(str(UUID(profile_env["SIMULATOR_UDID"])))
            settings.append(dict(UI_TEST_DEVICE=device, UI_TEST_APP_IDS=bundle, X86SIM_DATA=str(data),
                                 UI_TEST_DEVICE_ISOLATION="1", UI_TEST_TARGET="ios", UI_TEST_TRANSPORT="local",
                                 UI_TEST_IOS_BACKEND="x86sim", UI_TEST_IOS_X86SIM=driver, UI_TEST_DURATION="6",
                                 UI_TEST_STARTUP_TIMEOUT="120", QUALIFICATION_X86SIM_FIXTURE_STATE=str(fixture / "count"),
                                 FIXTURE_PHONE=device, FIXTURE_BUNDLE=bundle))
        assert len(set(udids)) == 2
        # Exercise a real 1-minute short-TTL lease expiry in BOTH fixture and real-guest modes.
        settings[0]["UI_TEST_DURATION"] = "1"
        session_mismatch_status = None
        with lease_group(upstream, work, state, settings, cancelled) as pair:
            tokens = [(control / "token").read_text().strip() for control, _, _ in pair]
            urls = [metadata["url"] for _, _, metadata in pair]
            assert tokens[0] != tokens[1] and urls[0] != urls[1]
            assert pair[0][2]["session_id"] != pair[1][2]["session_id"]
            for i, (_, process, _) in enumerate(pair):
                key = canonical_device_key("ios", devices[i])
                assert store.inspect(key)["lease"]["owner"]["pid"] == process.pid
                denied(urls[i], tokens[1 - i])
            ready = Barrier(2)
            with ThreadPoolExecutor(max_workers=2) as pool:
                futures = [pool.submit(observe, control, devices[i], bundles[i], bundles[1 - i], output / devices[i], ready)
                           for i, (control, _, _) in enumerate(pair)]
                for future in futures:
                    future.result()
            # Let lease A reach its real server deadline while peer B continues serving requests.
            first, process, _ = pair[0]
            assert process.wait(timeout=75) == 0
            assert (first / "outcome").read_text().strip() == "success"
            closed(urls[0])
            assert store.inspect(canonical_device_key("ios", devices[0]))["lease"] is None
            with leased_session(upstream, work, state, settings[0], cancelled) as (control, _, fresh):
                assert fresh["session_id"] != pair[0][2]["session_id"]
                denied(fresh["url"], tokens[0])
                fresh_token = (control / "token").read_text().strip()
                session_mismatch_status = mismatch(fresh["url"], fresh_token, pair[0][2]["session_id"])
                with LiveUI.open(control / "connection.json", control / "token", retries=0) as ui:
                    assert ui.device_info()["result"]["device_id"] == devices[0]
            peer = pair[1][0]
            with LiveUI.open(peer / "connection.json", peer / "token", retries=0) as ui:
                assert ui.device_info()["result"]["device_id"] == devices[1]
            if cancelled():
                raise InterruptedError("Lease group cancelled")
        for device, url in zip(devices, urls):
            assert store.inspect(canonical_device_key("ios", device))["lease"] is None
            closed(url)
        assert not list(work.glob("lease-*"))
        # Prove in-flight SIGTERM on a real session.py process cleanly tears down its socket,
        # leaves zero orphan process-group members, releases DeviceLockStore, and permits immediate reacquisition.
        cancel_work = work / "sigterm-check"
        cancel_work.mkdir(mode=0o700)
        cancel_control = cancel_work / "control"
        with server(
            upstream, cancel_control, cancel_work / "server.log", state,
            settings={**settings[0], "UI_TEST_DURATION": "6", "TMPDIR": str(cancel_work)},
            cancelled=cancelled,
        ) as (cancel_proc, cancel_meta):
            cancel_url = cancel_meta["url"]
            cancel_token = (cancel_control / "token").read_text().strip()
            cancel_pid = cancel_proc.pid
            assert store.inspect(canonical_device_key("ios", devices[0]))["lease"]["owner"]["pid"] == cancel_pid
            with LiveUI.open(cancel_control / "connection.json", cancel_control / "token", retries=0) as ui:
                assert ui.device_info()["result"]["device_id"] == devices[0]
            os.kill(cancel_pid, signal.SIGTERM)
            sigterm_rc = cancel_proc.wait(timeout=15)
            assert sigterm_rc in (0, 1, -signal.SIGINT, -signal.SIGTERM, 130, 143), (
                f"Unexpected SIGTERM exit code: {sigterm_rc}"
            )
        try:
            os.killpg(cancel_pid, 0)
            raise AssertionError("Orphan process survived SIGTERM session teardown")
        except ProcessLookupError:
            pass
        closed(cancel_url)
        assert store.inspect(canonical_device_key("ios", devices[0]))["lease"] is None
        with leased_session(upstream, work, state, settings[0], cancelled) as (control, _, metadata):
            denied(metadata["url"], cancel_token)
            denied(metadata["url"], tokens[0])
            with LiveUI.open(control / "connection.json", control / "token", retries=0) as ui:
                assert ui.device_info()["result"]["device_id"] == devices[0]
    assert not list(root.iterdir())
    (output / "leases.json").write_text(json.dumps(dict(
        devices=devices,
        bundles=bundles,
        udids=udids,
        cross_token_status=[401, 401],
        session_mismatch_status=session_mismatch_status,
        expiry_reacquired=True,
        sigterm_cleanup=True,
        sigterm_exit_code=sigterm_rc,
        mode=mode,
    ), indent=2) + "\n")


if __name__ == "__main__":
    main(*map(Path, sys.argv[1:4]), *sys.argv[4:6], sys.argv[6:])
