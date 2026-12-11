#!/usr/bin/env python3
"""Provision Actions-owned x86Sim seats and run the Parlor UITA journeys."""
from contextlib import ExitStack, contextmanager
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import signal
import socket
import subprocess
import sys
from threading import Event, Thread
import time
from urllib.parse import urlsplit

from parlor_transport import MC_ADDRESSES, MC_INTERFACE, WG_INTERFACE, wireguard_snapshot

BUNDLE = "me.parlor.ios.debug"
WG = {"host": "10.204.0.1", "peer": "10.204.0.2"}
RENDEZVOUS_PORT = 15354
CONTROLLER_PORT_BASE = 18780
# The six-guest Compose boot budget from run-acceptance.sh: a later seat boots while the
# earlier guests idle at home, and its first home screen can take longer than ten minutes.
CREATE_TIMEOUT = 180
FIDELITY_TIMEOUT = 30
START_MARGIN = 180
HOME_WAIT = 900
HOME_MARGIN = 45
RENDERER_ENV_DROP = ("SIMFB_RING", "SIMFB_RING_LINUX")
LIMIT_KEY = re.compile(r"[a-z][a-z0-9_]{0,47}")


class QualificationError(RuntimeError):
    pass


def load_module(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def require(condition, message):
    if not condition:
        raise QualificationError(message)


def run(args, *, timeout=60, env=None):
    return subprocess.run(args, env=env, timeout=timeout, check=True, capture_output=True).stdout


def write_json(path, payload):
    temporary = path.with_suffix(".tmp")
    temporary.write_text(json.dumps(payload, indent=2) + "\n")
    temporary.replace(path)


def wait_for_file(path, process):
    deadline = time.monotonic() + 185
    while not path.is_file() and process.poll() is None and time.monotonic() < deadline:
        time.sleep(0.25)
    require(path.is_file() and process.poll() is None, "Controller startup did not complete")
    return json.loads(path.read_text())


def stop_process(process, control):
    (control / "stop").touch()
    try:
        process.wait(timeout=12)
    except subprocess.TimeoutExpired:
        os.killpg(process.pid, signal.SIGTERM)
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            os.killpg(process.pid, signal.SIGKILL)
            process.wait(timeout=5)


def stop_guest(device):
    try:
        run(["x86sim", "stop", device], timeout=25)
    except (subprocess.SubprocessError, OSError):
        # The workflow's always step retries stopping every owned device.
        pass


def host_limits(env):
    # Publish only numeric admission fields. Device names and paths stay private.
    try:
        values = json.loads(run(["x86sim", "limits", "--json"], env=env, timeout=12))
    except (subprocess.SubprocessError, OSError, ValueError):
        return "unavailable"
    if not isinstance(values, dict):
        return "unavailable"
    result = {key: value for key, value in sorted(values.items())[:20]
              if LIMIT_KEY.fullmatch(key) and type(value) in (int, float, bool)}
    usage = values.get("usage")
    if isinstance(usage, dict):
        for key in ("mem_available_mb", "mem_total_mb", "load1", "devices", "nproc"):
            val = usage.get(key)
            if type(val) in (int, float, bool):
                result[key] = val
        sl = usage.get("slice")
        if isinstance(sl, dict):
            for key in ("memory_current", "memory_max"):
                val = sl.get(key)
                if type(val) in (int, float):
                    result[f"slice_{key}"] = val
    lim = values.get("limits")
    if isinstance(lim, dict):
        for key in ("max_devices", "min_free_mem_mb", "total_mem_max_mb", "device_swap"):
            val = lim.get(key)
            if type(val) in (int, float, bool):
                result[f"limit_{key}"] = val
    return result


def parse_wait_home_stdout(raw):
    text = raw.decode("utf-8", errors="replace") if isinstance(raw, (bytes, bytearray)) else str(raw or "")
    for line in reversed(text.splitlines()):
        stripped = line.strip()
        if stripped.startswith("{") and stripped.endswith("}"):
            try:
                parsed = json.loads(stripped)
            except ValueError:
                continue
            if isinstance(parsed, dict):
                return {k: parsed[k] for k in ("seq", "dark", "bright", "sat") if type(parsed.get(k)) in (int, float)}
    return None


def boot_step(report, lane, step, args, *, env, timeout):
    # Record fixed step labels, exit statuses and durations. x86Sim output stays private.
    report["boot_step"] = step
    started = time.monotonic()
    home_frame = None
    try:
        run(args, env=env, timeout=timeout)
    except subprocess.CalledProcessError as error:
        outcome, detail = "exited", f"exited {error.returncode}"
        status = error.returncode
        if step in ("home", "template-home"):
            home_frame = parse_wait_home_stdout(error.stdout)
    except subprocess.TimeoutExpired as error:
        outcome, detail, status = "command-timeout", f"exceeded its {timeout} s budget", None
        if step in ("home", "template-home"):
            home_frame = parse_wait_home_stdout(error.stdout)
    else:
        report.setdefault("boot_seconds", {}).setdefault(lane, {})[step] = round(time.monotonic() - started)
        return
    failure = {
        "lane": lane, "step": step, "outcome": outcome, "exit_status": status,
        "elapsed_seconds": round(time.monotonic() - started), "budget_seconds": timeout,
        "limits": host_limits(env),
    }
    if home_frame:
        failure["home_frame"] = home_frame
    report["boot_failure"] = failure
    raise QualificationError(f"x86Sim {step} for {lane} {detail}")


def seat_env(device, broker_address, broker_token, advertise_ip, limits,
             *, primary_interface=None, primary_router=None):
    inherited = {key: value for key, value in os.environ.items() if key not in RENDERER_ENV_DROP}
    config = inherited | limits | {
        "LP_NUM_THREADS": "1",
        "X86SIM_MDNS_BROKER": f"{broker_address[0]}:{broker_address[1]}",
        "X86SIM_MDNS_TOKEN": broker_token,
        "X86SIM_MDNS_ADVERTISE_IP": advertise_ip,
        "X86SIM_MDNS_NODE": device,
    }
    if primary_interface:
        config["X86SIM_PRIMARY_INTERFACE"] = primary_interface
    if primary_router:
        config["X86SIM_PRIMARY_ROUTER"] = primary_router
    return config


def remove_saved_template(template_id):
    try:
        run(["x86sim", "saved", "delete", template_id], timeout=30)
    except (subprocess.SubprocessError, OSError):
        pass


def save_home_template(stack, device, template_id, config, report, lane):
    workspace = Path(os.environ["GITHUB_WORKSPACE"])
    orphan_helper = workspace / "scripts/qualification/release-x86sim-orphan-sleeper.py"
    stack.callback(remove_saved_template, template_id)
    report["boot_step"] = "template-save"
    started = time.monotonic()
    saved_ok = False
    for attempt in range(9):
        result = subprocess.run(
            ["x86sim", "saved", "save", device, template_id],
            env=config, timeout=180, capture_output=True, text=True,
        )
        if result.returncode == 0:
            saved_ok = True
            break
        combined = (result.stdout or "") + "\n" + (result.stderr or "")
        if "is running, starting or stopping" in combined and orphan_helper.is_file():
            try:
                dev_path = run(["x86sim", "device", "path", device], env=config, timeout=30).decode().strip()
                subprocess.run([sys.executable, str(orphan_helper), dev_path], env=config, timeout=30)
            except (subprocess.SubprocessError, OSError):
                pass
        elif "is running: stop it first" not in combined:
            break
        if attempt < 8:
            time.sleep(5)
    if saved_ok:
        listed = json.loads(run(["x86sim", "saved", "list", "--json"], env=config, timeout=30))
        saved_ok = any(
            (item.get("id") == template_id or item.get("name") == template_id)
            and item.get("home_reached") is True
            for item in listed.get("saved", [])
        )
    if not saved_ok:
        raise QualificationError(f"x86Sim saved template failed for {lane}")
    report.setdefault("boot_seconds", {}).setdefault(lane, {})["template-save"] = round(time.monotonic() - started)


def boot_seat(
    stack, temp, lane, broker_address, broker_token, advertise_ip, limits, report,
    *, admission_wait, primary_interface=None, primary_router=None, capabilities=None,
    device=None, created=False,
):
    if device is None:
        device = f"parlor-{os.environ['GITHUB_RUN_ID']}-{os.environ['GITHUB_RUN_ATTEMPT']}-{lane}"
        with (temp / "parlor-devices").open("a") as file:
            file.write(device + "\n")
        stack.callback(stop_guest, device)
    config = seat_env(
        device, broker_address, broker_token, advertise_ip, limits,
        primary_interface=primary_interface, primary_router=primary_router,
    )
    if not created:
        boot_step(report, lane, "create",
                  ["x86sim", "device", "create", "--model", "iPhone 17 Pro", "--ios", os.environ["IOS_BUILD"], device],
                  env=config, timeout=CREATE_TIMEOUT)
        boot_step(report, lane, "fidelity", ["x86sim", "fidelity", device, "fast"], env=config, timeout=FIDELITY_TIMEOUT)
    boot_step(report, lane, "start", ["x86sim", "start", device, "--wait", str(admission_wait)],
              env=config, timeout=admission_wait + START_MARGIN)
    boot_step(report, lane, "home", ["x86sim", "--phone", device, "wait", "home", str(HOME_WAIT)],
              env=config, timeout=HOME_WAIT + HOME_MARGIN)
    if primary_interface and primary_router and capabilities is not None:
        report["boot_step"] = "mc-primary"
        device_data = Path(run(["x86sim", "device", "path", device], env=config, timeout=30).decode().strip()) / "data"
        try:
            capabilities.ensure_mc_interface_primary_for_phone(
                device, device_data, None, primary_interface, advertise_ip, primary_router,
            )
        except capabilities.Failure as error:
            raise QualificationError(str(error)) from None
    report.pop("boot_step", None)
    return device


def boot_owned_seats(
    stack, temp, owned, broker_address, broker_token, advertise_ip, limits, report,
    *, primary_interface=None, primary_router=None, capabilities=None,
):
    owned_lanes = list(owned)
    devices = {}
    if len(owned_lanes) <= 1:
        for lane in owned_lanes:
            report.update(phase="guest-boot", lane=lane)
            devices[lane] = boot_seat(
                stack, temp, lane, broker_address, broker_token, advertise_ip, limits, report,
                admission_wait=120, primary_interface=primary_interface,
                primary_router=primary_router, capabilities=capabilities,
            )
        return devices

    # Multi-seat runner: cold-boot the first seat once, save a home-reached template, restore
    # sibling seats from it, and warm-boot all seats sequentially (matching run-acceptance.sh).
    first_lane = owned_lanes[0]
    for lane in owned_lanes:
        device = f"parlor-{os.environ['GITHUB_RUN_ID']}-{os.environ['GITHUB_RUN_ATTEMPT']}-{lane}"
        with (temp / "parlor-devices").open("a") as file:
            file.write(device + "\n")
        stack.callback(stop_guest, device)
        devices[lane] = device

    first_dev = devices[first_lane]
    first_cfg = seat_env(
        first_dev, broker_address, broker_token, advertise_ip, limits,
        primary_interface=primary_interface, primary_router=primary_router,
    )
    report.update(phase="guest-boot", lane=first_lane)
    boot_step(report, first_lane, "create",
              ["x86sim", "device", "create", "--model", "iPhone 17 Pro", "--ios", os.environ["IOS_BUILD"], first_dev],
              env=first_cfg, timeout=CREATE_TIMEOUT)
    boot_step(report, first_lane, "fidelity", ["x86sim", "fidelity", first_dev, "fast"],
              env=first_cfg, timeout=FIDELITY_TIMEOUT)
    boot_step(report, first_lane, "template-start", ["x86sim", "start", first_dev, "--wait", "120"],
              env=first_cfg, timeout=120 + START_MARGIN)
    boot_step(report, first_lane, "template-home", ["x86sim", "--phone", first_dev, "wait", "home", str(HOME_WAIT)],
              env=first_cfg, timeout=HOME_WAIT + HOME_MARGIN)
    boot_step(report, first_lane, "template-stop", ["x86sim", "stop", first_dev],
              env=first_cfg, timeout=120)
    template_id = f"pb-{os.environ['GITHUB_RUN_ID'][-10:]}-{os.environ['GITHUB_RUN_ATTEMPT']}"
    save_home_template(stack, first_dev, template_id, first_cfg, report, first_lane)

    for lane in owned_lanes[1:]:
        report.update(phase="guest-boot", lane=lane)
        dev = devices[lane]
        cfg = seat_env(
            dev, broker_address, broker_token, advertise_ip, limits,
            primary_interface=primary_interface, primary_router=primary_router,
        )
        boot_step(report, lane, "restore", ["x86sim", "saved", "restore", template_id, dev],
                  env=cfg, timeout=CREATE_TIMEOUT)
        boot_step(report, lane, "fidelity", ["x86sim", "fidelity", dev, "fast"],
                  env=cfg, timeout=FIDELITY_TIMEOUT)

    for idx, lane in enumerate(owned_lanes):
        report.update(phase="guest-boot", lane=lane)
        boot_seat(
            stack, temp, lane, broker_address, broker_token, advertise_ip, limits, report,
            admission_wait=300 if idx else 120, primary_interface=primary_interface,
            primary_router=primary_router, capabilities=capabilities,
            device=devices[lane], created=True,
        )
    return devices


def start_controller(stack, private, lane, seat, device, address, app, uita):
    executable = shutil.which("x86sim")
    require(executable, "x86Sim executable is unavailable")
    for attempt in range(2):
        control = private / (f"server-{lane}" if attempt == 0 else f"server-{lane}-retry")
        control.mkdir()
        token = secrets.token_hex(32)
        port = CONTROLLER_PORT_BASE + seat
        config = os.environ | {
            "UI_TEST_TARGET": "ios",
            "UI_TEST_TRANSPORT": "private" if address else "local",
            "UI_TEST_DEVICE": device,
            "UI_TEST_DEVICE_ISOLATION": "1",
            "UI_TEST_IOS_X86SIM": executable,
            "UI_TEST_IOS_SECURE_FIELD_IDS": "",
            "UI_TEST_IOS_X86SIM_OCR": "0",
            "UI_TEST_IOS_X86SIM_TEXT_MODE": "software-targeted",
            "UI_TEST_IOS_X86SIM_LONG_INSTALL": "1",
            "UI_TEST_APP_IDS": BUNDLE,
            "UI_TEST_APP_INSTALLS": json.dumps({BUNDLE: str(app)}),
            "UI_TEST_TOKEN_SHA256": hashlib.sha256(token.encode()).hexdigest(),
            "UI_TEST_DURATION": "180",
            "UI_TEST_MAX_DURATION": "180",
            "UI_TEST_STARTUP_TIMEOUT": "180",
            "GITHUB_STEP_SUMMARY": str(control / "summary.md"),
        }
        if address:
            config.update(UI_TEST_PRIVATE_ADDRESS=address, UI_TEST_ORIGIN_PORT=str(port))
        with (control / "server.log").open("wb") as log:
            process = subprocess.Popen(
                [sys.executable, "-u", str(uita / "session.py"), str(control)],
                env=config, stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT,
                start_new_session=True,
            )
        try:
            connection = wait_for_file(control / "connection.json", process)
        except QualificationError:
            stop_process(process, control)
            if attempt == 1:
                raise
            time.sleep(3)
            continue
        stack.callback(stop_process, process, control)
        return {"connection": connection, "token": token}, (control, process)


@contextmanager
def keep_alive(controllers):
    stop = Event()

    def renew():
        while not stop.is_set():
            for control, process in controllers:
                if process.poll() is None:
                    (control / "hold-heartbeat").touch()
            stop.wait(2)

    worker = Thread(target=renew, daemon=True)
    worker.start()
    try:
        yield
    finally:
        stop.set()
        worker.join(timeout=3)


@contextmanager
def rendezvous(role):
    local = WG[role]
    remote = WG["peer" if role == "host" else "host"]
    route = json.loads(run(["ip", "-j", "-4", "route", "get", remote, "from", local]))
    require(route[0]["dev"] == WG_INTERFACE, "Runner peer route does not use WireGuard")
    if role == "host":
        with socket.create_server((local, RENDEZVOUS_PORT)) as server:
            server.settimeout(25 * 60)
            connection, peer = server.accept()
        if peer[0] != remote:
            connection.close()
            raise QualificationError("Unexpected rendezvous peer")
    else:
        deadline = time.monotonic() + 25 * 60
        while True:
            try:
                connection = socket.create_connection((remote, RENDEZVOUS_PORT), timeout=4,
                                                      source_address=(local, 0))
                break
            except OSError:
                require(time.monotonic() < deadline, "Private coordinator did not become available")
                time.sleep(2)
    with connection, connection.makefile("rb", buffering=0) as stream:
        connection.settimeout(210 * 60)

        def exchange(stage, **payload):
            connection.sendall(json.dumps({"stage": stage, **payload}).encode() + b"\n")
            response = stream.readline(65536)
            require(response.endswith(b"\n"), "Incomplete peer rendezvous frame")
            message = json.loads(response)
            require(message.pop("stage", None) == stage, "Unexpected peer rendezvous stage")
            return message

        yield exchange, connection


def create_device_map(private, lanes, settings, role):
    require(set(settings) == set(lanes), "Controller lane allocation mismatch")
    mapping = {}
    ids, urls = set(), set()
    for lane, seat in lanes.items():
        details = settings[lane]
        conn, token = details["connection"], details["token"]
        require(re.fullmatch(r"[a-f0-9]{64}", token), "Malformed controller bearer")
        url = urlsplit(conn["url"])
        if role == "solo":
            require(conn["transport"] == "local" and url.scheme == "http" and
                    url.hostname == "127.0.0.1", "Expected an isolated loopback controller")
        else:
            address = WG["host" if seat % 2 else "peer"]
            require(conn["transport"] == "private" and conn["url"] == f"https://{address}:{CONTROLLER_PORT_BASE + seat}"
                    and isinstance(conn.get("ca_pem"), str), "Expected a pinned private endpoint on WireGuard")
        require(conn["session_id"] not in ids and conn["url"] not in urls, "Duplicate controller")
        ids.add(conn["session_id"])
        urls.add(conn["url"])
        connection_file = private / f"{lane}.connection.json"
        token_file = private / f"{lane}.token"
        write_json(connection_file, conn)
        token_file.write_text(token + "\n")
        mapping[lane] = {"connection": connection_file.name, "token_file": token_file.name}
    manifest = private / "devices.json"
    write_json(manifest, mapping)
    return manifest


def configure_mc_ethernet(stack, role, exchange):
    # Give MCSession an Ethernet ICE candidate before x86Sim snapshots the interfaces.
    peer_role = "peer" if role == "host" else "host"
    local, remote = MC_ADDRESSES[role], MC_ADDRESSES[peer_role]
    ip = ["sudo", "-n", "ip"]
    firewall = ["sudo", "-n", "iptables", "-w", "5"]
    # Linux can match a GRE tunnel even when the ingress device differs from its bound link.
    rule = ["INPUT", "!", "-i", WG_INTERFACE, "-p", "gre", "-d", WG[role],
            "-m", "comment", "--comment", "parlor-qualification-gretap", "-j", "DROP"]
    run([*firewall, "-I", *rule])
    stack.callback(run, [*firewall, "-D", *rule], timeout=10)
    mc_mac = "02:cc:01:00:00:01" if role == "host" else "02:cc:01:00:00:02"
    run([*ip, "link", "add", MC_INTERFACE, "address", mc_mac, "type", "gretap",
         "local", WG[role], "remote", WG[peer_role], "dev", WG_INTERFACE])
    stack.callback(run, [*ip, "link", "del", MC_INTERFACE], timeout=10)
    run([*ip, "addr", "add", f"{local}/30", "brd", "+", "dev", MC_INTERFACE])
    run([*ip, "link", "set", "dev", MC_INTERFACE, "mtu", "1360", "up"])
    # Expose a high-metric default route on en9 (leaving eth0 metric 100 untouched) so
    # Darling NET_RT_DUMP / Apple ICE includes en9 as a routable interface candidate.
    run([*ip, "route", "add", "default", "via", remote, "dev", MC_INTERFACE, "metric", "9000"])
    route = json.loads(run(["ip", "-j", "-4", "route", "get", remote, "from", local]))
    require(route[0]["dev"] == MC_INTERFACE, "Multipeer Ethernet route is unavailable")
    exchange("mc-ethernet-ready")
    run(["ping", "-n", "-I", MC_INTERFACE, "-c", "2", "-w", "10", remote], timeout=12)


def link_recovery(path, remote_lanes, uita):
    """Temporarily block the remote UI TCP ports. Leave the private rendezvous alive."""
    sys.path.insert(0, str(uita))
    from agent import ClientError
    from ui_sdk import LiveUI

    device_map = json.loads(path.read_text())

    def identify(lane):
        details = device_map[lane]
        ui = LiveUI.open(path.parent / details["connection"], path.parent / details["token_file"],
                         timeout=2, retries=0)
        try:
            return ui.identify(force=True)["id"]
        finally:
            ui.close()

    identities = {lane: identify(lane) for lane in remote_lanes}
    ports = ",".join(str(CONTROLLER_PORT_BASE + seat) for seat in remote_lanes.values())
    rule = ["OUTPUT", "-o", WG_INTERFACE, "-d", WG["peer"], "-p", "tcp", "-m", "multiport", "--dports", ports,
            "-m", "comment", "--comment", "parlor-qualification-control-fault", "-j", "DROP"]
    run(["sudo", "iptables", "-I", *rule])
    try:
        for lane in remote_lanes:
            try:
                identify(lane)
            except (ClientError, OSError):
                continue
            raise QualificationError("Controller remained reachable during WireGuard path fault")
    finally:
        run(["sudo", "iptables", "-D", *rule])
    require({lane: identify(lane) for lane in remote_lanes} == identities,
            "Remote controllers did not resume with their original session IDs")
    wireguard_snapshot()


def run_suite(private, evidence, manifest, uita, source, connection, binding, count):
    from parlor_matrix import validate_journey

    output = evidence / "journeys"
    cmd = [
        sys.executable, "-B", str(Path(__file__).with_name("parlor-uita-suite.py")),
        "--devices", str(manifest), "--client-dir", str(uita), "--source", str(source),
        "--topology", os.environ["TOPOLOGY"], "--game", os.environ["GAME"], "--out", str(output),
    ]
    with (private / "journeys.log").open("wb") as log:
        proc = subprocess.Popen(
            cmd,
            stdout=log, stderr=subprocess.STDOUT,
            pass_fds=(connection.fileno(),) if connection else (),
            env=os.environ | ({"PARLOR_COORDINATOR_FD": str(connection.fileno())} if connection else {}),
        )
        try:
            returncode = proc.wait(timeout=180 * 60)
        except subprocess.TimeoutExpired:
            proc.send_signal(signal.SIGTERM)
            try:
                proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
            raise
    report = output / "report.json"
    require(report.is_file(), "Journey runner produced no sanitized report")
    if returncode != 0:
        return False
    validate_journey(json.loads(report.read_text()), os.environ["TOPOLOGY"], count, binding, os.environ["GAME"])
    return True


def qualify(report, temp, evidence):
    private = temp / "parlor-private"
    private.mkdir()
    workspace = Path(os.environ["GITHUB_WORKSPACE"])
    uita, source = workspace / ".deps/ui-test-actions", workspace / ".deps/parlor"
    product = temp / "parlor-app/Parlor.app"
    capabilities = load_module("parlor_capability_helpers",
                               workspace / "scripts/qualification/run-capabilities-qualify.py")
    suite = load_module("parlor_uita_journeys", Path(__file__).with_name("parlor-uita-suite.py"))
    role = os.environ["ROLE"]
    count = int(os.environ["COUNT"])
    require(count in {2, 3, 4, 6, 8} and role in {"solo", "host", "peer"}, "Invalid topology or roster")
    require(count != 8 or role != "solo", "Eight-seat exploration requires two runners")
    game = os.environ["GAME"]
    if game != "all":
        lower, upper = suite.RANGES[game]
        require(lower <= count <= upper, "The requested game does not support this roster")
    lanes = {"host" if seat == 1 else f"p{seat}": seat for seat in range(1, count + 1)}
    owned = {lane: seat for lane, seat in lanes.items()
             if role == "solo" or (role == "host") == bool(seat % 2)}
    remote = {lane: seat for lane, seat in lanes.items() if lane not in owned}
    address = WG.get(role)
    memory = int(Path("/proc/meminfo").read_text().splitlines()[0].split()[1]) // (1024 * 1024)
    require(memory >= 12, "Runner has insufficient memory for x86Sim")
    limits = {
        "X86SIM_MAX_DEVICES": str(len(owned)),
        # 13G on the standard 16G runner, as in the six-guest Compose budget.
        "X86SIM_TOTAL_MEM_MAX": f"{memory - 3}G",
        "X86SIM_MIN_FREE_MEM": "2G" if len(owned) >= 4 else ("3G" if len(owned) >= 3 else "5G"),
        "X86SIM_MAX_LOAD": "6x" if len(owned) >= 4 else ("5x" if len(owned) >= 3 else "4x"),
    }
    report["seats_on_runner"] = len(owned)
    receipt = suite.binding()
    report.update(binding=receipt, topology=os.environ["TOPOLOGY"], devices=count, game=game)

    with ExitStack() as stack:
        report["phase"] = "network-setup"
        exchange, connection = stack.enter_context(rendezvous(role)) if address else (None, None)
        if exchange:
            boot_id = hashlib.sha256(Path("/proc/sys/kernel/random/boot_id").read_bytes()).hexdigest()
            other = exchange("provenance", boot_id=boot_id, **receipt)
            remote_boot_id = other.pop("boot_id", "")
            require(re.fullmatch(r"[a-f0-9]{64}", remote_boot_id) and remote_boot_id != boot_id
                    and other == receipt, "Runner or artifact provenance mismatch")
            report["separate_runner_verified"] = True
            configure_mc_ethernet(stack, role, exchange)
        if role != "peer":
            broker_token = secrets.token_hex(32)
            broker_address = stack.enter_context(capabilities.broker(address or "127.0.0.1", broker_token, private))
            if exchange:
                exchange("broker", port=broker_address[1], token=broker_token)
        else:
            broker_settings = exchange("broker")
            broker_token = broker_settings["token"]
            port = broker_settings["port"]
            require(re.fullmatch(r"[a-f0-9]{64}", broker_token) and 1024 <= port <= 65535,
                    "Invalid private mDNS broker configuration")
            broker_address = WG["host"], port
        if address:
            peer_role = "peer" if role == "host" else "host"
            advertise_ip = MC_ADDRESSES[role]
            primary_interface, primary_router = MC_INTERFACE, MC_ADDRESSES[peer_role]
        else:
            advertise_ip = json.loads(run(["ip", "-j", "-4", "route", "get", "192.0.2.1"]))[0]["prefsrc"]
            primary_interface, primary_router = None, None

        devices = boot_owned_seats(
            stack, temp, owned, broker_address, broker_token, advertise_ip, limits, report,
            primary_interface=primary_interface, primary_router=primary_router, capabilities=capabilities,
        )
        report.pop("lane", None)
        if exchange:
            report["phase"] = "guests-ready"
            exchange("guests-ready")

        local_settings, controls = {}, []
        stack.enter_context(keep_alive(controls))
        for lane, seat in owned.items():
            report.update(phase="controller-start", lane=lane)
            setup, process = start_controller(stack, private, lane, seat, devices[lane], address, product, uita)
            local_settings[lane] = setup
            controls.append(process)
        report.pop("lane", None)

        if exchange:
            report["phase"] = "private-rendezvous"
            other = exchange("controllers", seats=local_settings)
            require(set(other["seats"]) == set(remote), "Unexpected remote controller allocation")

        if role == "peer":
            report["phase"] = "remote-hold"
            from parlor_transport import host_pid, ports
            while True:
                command = exchange("command")
                if "passed" in command:
                    return command["passed"] is True
                pid = host_pid(devices["p2"], BUNDLE, command["p2_pid"])
                exchange("ports", ports=ports(pid))

        passed = False
        try:
            report["phase"] = "controller-preflight"
            settings = local_settings | other["seats"] if exchange else local_settings
            manifest = create_device_map(private, lanes, settings, role)
            if exchange:
                link_recovery(manifest, remote, uita)
                report["wireguard_control_recovered"] = True
            report["phase"] = "multiplayer-journeys"
            passed = run_suite(private, evidence, manifest, uita, source, connection, receipt, count)
        finally:
            if exchange:
                exchange("command", passed=passed)
        return passed


def main():
    if os.environ.get("GITHUB_ACTIONS") != "true":
        raise SystemExit("Run this qualification in GitHub Actions.")
    os.umask(0o077)
    temp = Path(os.environ["RUNNER_TEMP"])
    evidence = temp / "parlor-evidence"
    report = {"role": os.environ["ROLE"], "phase": "preflight", "status": "failed"}
    try:
        if qualify(report, temp, evidence):
            report["status"] = "passed"
    except QualificationError as error:
        report["reason"] = str(error)
    except (Exception, KeyboardInterrupt) as error:
        report["error_type"] = type(error).__name__
    finally:
        write_json(evidence / "runner.json", report)
        print(f"Parlor {report['role']}: {report['status']} at {report['phase']}", flush=True)
    return 0 if report["status"] == "passed" else 1


def cancel(_signal, _frame):
    raise KeyboardInterrupt


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, cancel)
    raise SystemExit(main())
