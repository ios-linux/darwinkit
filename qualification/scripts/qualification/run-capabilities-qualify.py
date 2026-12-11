#!/usr/bin/env python3
"""Hosted x86Sim capability probes. This harness expects an Actions runner."""
import argparse
from contextlib import ExitStack, contextmanager
import fcntl
import hashlib
import json
import math
import os
from pathlib import Path
import plistlib
import re
import secrets
import signal
import socket
import subprocess
import sys
import tempfile
from threading import Event, Thread
import time

BUNDLE = "org.ioslinuxqualification.capabilities"
MC_STDERR = Path("tmp/capabilities-mc.stderr")
REGISTRY_RE = r"ghcr\.io/ios-linux/(?:qualification-)?x86sim-ci"
BUILD = "24B8117"
FIELDS = {"swiftui-secure": "CanarySecret#7721", "uikit-secure": "CanaryUIKit#8832"}
PLAIN = "VisibleProbe2468"
WG_HOST, WG_PEER, CONTROL_PORT = "10.204.0.1", "10.204.0.2", 15354
# Check overlapping canary fragments and the unique numbered tails. Shorter
# generic fragments include ordinary strings such as "UIKit" and "Secret".
MIN_FRAGMENT = 7
FRAGMENTS = {
    value[i:i + MIN_FRAGMENT].encode()
    for value in FIELDS.values()
    for i in range(len(value) - MIN_FRAGMENT + 1)
} | {b"#7721", b"#8832"}
UNICODE_ESCAPE = re.compile(rb"\\u00([0-9a-fA-F]{2})")


class Failure(Exception):
    pass


class WaitTimeout(Failure):
    def __init__(self, message, *, springboard_front):
        super().__init__(message)
        self.springboard_front = springboard_front


def require(condition, message):
    if not condition:
        raise Failure(message)


def guarded(data, surface):
    decoded = UNICODE_ESCAPE.sub(lambda match: bytes.fromhex(match[1].decode()), data)
    require(not any(part in data or part in decoded for part in FRAGMENTS),
            f"Secure canary fragment detected on {surface}")


def command(args, *, label=None, env=None, timeout=60, evidence=None, check=True):
    label = label or args[0]
    try:
        result = subprocess.run(args, env=env, capture_output=True, timeout=timeout)
    except subprocess.TimeoutExpired as exc:
        guarded(exc.stdout or b"", label)
        guarded(exc.stderr or b"", label)
        if evidence:
            save_streams(evidence, exc.stdout or b"", exc.stderr or b"")
        raise Failure(f"{label} timed out after {timeout}s") from None
    guarded(result.stdout, label)
    guarded(result.stderr, label)
    if evidence:
        save_streams(evidence, result.stdout, result.stderr)
    if check:
        require(result.returncode == 0, f"{label} exited {result.returncode}")
    return result


def save_streams(path, stdout, stderr):
    path.with_suffix(".stdout").write_bytes(stdout)
    path.with_suffix(".stderr").write_bytes(stderr)


def report(path, data):
    path.write_text(json.dumps(data, indent=2) + "\n")


def install(args):
    require(re.fullmatch(REGISTRY_RE + r"@sha256:[0-9a-f]{64}", args.image),
            "Expected a resolved CI image digest")
    with tempfile.TemporaryDirectory(dir=Path(os.environ["X86SIM_CI_DIR"]).parent) as directory:
        root = Path(directory)
        command(["oras", "pull", "--output", directory, args.image], timeout=600,
                evidence=args.out / "oras")
        images = list(root.glob("*-x86_64.AppImage"))
        require(len(images) == 1 and images[0].is_file(), "Expected one x86_64 AppImage")
        sums = root / "SHA256SUMS"
        require(sums.is_file(), "The CI package is missing SHA256SUMS")
        entries = {}
        for line in sums.read_text().splitlines():
            match = re.fullmatch(r"([0-9a-fA-F]{64}) [ *](?:\./)?([A-Za-z0-9_.+-]+)", line)
            require(match and match[2] not in (".", "..") and match[2] not in entries,
                    "Invalid or duplicate entry in SHA256SUMS")
            entries[match[2]] = match[1].lower()
        require(images[0].name in entries, "SHA256SUMS does not cover the AppImage")
        expected = entries[images[0].name]
        with images[0].open("rb") as payload:
            require(hashlib.file_digest(payload, "sha256").hexdigest() == expected,
                    f"SHA256 mismatch for {images[0].name}")
        report(args.out / "image.json", {"image": args.image, "sha256": expected})
        command(["bash", str(args.installer), "install", str(images[0])],
                label="upstream AppImage installer", timeout=240, evidence=args.out / "install")


class Device:
    def __init__(self, name, out, app, settings=None):
        self.name = name
        self.out = out / name
        self.out.mkdir()
        self.app = app
        self.env = os.environ | {"UI_TEST_IOS_SECURE_FIELD_IDS": ""} | (settings or {})
        self.state = Path(os.environ["X86SIM_DATA"]) / "var" / f"run-a64-{name}"
        self.data = None
        self.counter = 0

    def run(self, *args, label=None, timeout=60, env=None, check=True, phone=True, evidence=True):
        self.counter += 1
        label = label or args[0]
        prefix = ["x86sim", "--phone", self.name] if phone else ["x86sim"]
        return command(
            [*prefix, *map(str, args)], env=self.env | (env or {}), timeout=timeout, check=check,
            label=f"{self.name}/{label}",
            evidence=self.out / f"{self.counter:03d}-{label}" if evidence else None,
        )

    def boot(self, *, dedicated_renderer=False, admission_wait=120, home_wait=600,
             from_saved=None, install_app=True):
        if from_saved:
            self.run("saved", "restore", from_saved, self.name, phone=False, label="restore", timeout=180)
        else:
            self.run("device", "create", "--model", "iPhone 17 Pro", "--ios", BUILD, self.name,
                     phone=False, label="create")
        result = self.run("device", "path", self.name, phone=False, label="path")
        self.data = Path(result.stdout.decode().strip()) / "data"
        self.run("fidelity", self.name, "fast", phone=False)
        if dedicated_renderer:
            settings_path = self.data.parent / "launcher.json"
            settings = json.loads(settings_path.read_text()) if settings_path.exists() else {}
            report(settings_path, settings | {"share_mtlvk": False})
        boot_env = {"X86SIM_MAX_LOAD": "4x"} if self.name == "dev-b" else None
        self.run("start", self.name, "--wait", admission_wait, phone=False,
                 timeout=admission_wait + 180, env=boot_env)
        self.run("wait", "home", str(home_wait), timeout=home_wait + 30, label="home")
        if install_app:
            self.run("install", self.app, timeout=150)

    def launch(self, *, oslog=False, **settings):
        args = ["--oslog", "--stderr", str(MC_STDERR)] if oslog else []
        args.extend(part for key, value in settings.items() for part in ("--env", f"{key}={value}"))
        for attempt in range(3):
            try:
                self.run("launch", "--terminate-running-process", *args, BUNDLE, timeout=90)
                return
            except Failure:
                if attempt == 2:
                    raise
                time.sleep(3)

    def snapshot(self, *, label="snapshot", fast=True, timing=False):
        args = ["snapshot", "--json"]
        if fast:
            args.append("--no-ocr")
        result = self.run(*args, label=label, env={"X86SIM_AX_TIMING": "1"} if timing else None)
        # Save the original JSON bytes under an explicit evidence name as well.
        (self.out / f"{label}.json").write_bytes(result.stdout)
        try:
            return json.loads(result.stdout), result.stderr
        except (UnicodeError, ValueError):
            raise Failure(f"{self.name}/{label} did not return valid JSON") from None

    def tap(self, identifier, check=True):
        return self.run("tap", f"id:{identifier}", "--after", "none", label=f"tap-{identifier}", check=check)

    def wait(self, label, predicate, seconds=100):
        deadline = time.monotonic() + seconds
        last_error = None
        springboard_front = False
        while time.monotonic() < deadline:
            try:
                snapshot, _ = self.snapshot(label=f"{label}-last")
            except Failure as error:
                if "Secure canary fragment" in str(error):
                    raise
                last_error = error
                time.sleep(1.5)
                continue
            springboard_front = snapshot.get("front") == ["com.apple.springboard"]
            if is_front(snapshot) and predicate(snapshot):
                (self.out / f"{label}.json").write_bytes((self.out / f"{label}-last.json").read_bytes())
                return snapshot
            time.sleep(1)
        detail = f" (last error: {last_error})" if last_error else ""
        raise WaitTimeout(
            f"{self.name} did not reach {label}; see its last snapshot{detail}",
            springboard_front=springboard_front,
        )

    def stop(self):
        self.run("stop", self.name, phone=False, timeout=30, check=False)


def is_front(snapshot):
    front = snapshot.get("front", [])
    return BUNDLE in front and all(app in {BUNDLE, "com.apple.InputUI"} for app in front)


def element(snapshot, identifier):
    found = [el for el in snapshot["elements"] if el.get("app") == BUNDLE and el.get("id") == identifier]
    require(len(found) <= 1, f"Duplicate AX identifier {identifier}")
    return found[0] if found else {}


def has_label(snapshot, identifier, label):
    return element(snapshot, identifier).get("label") == label


def scan_logs(device):
    roots = [device.state, device.data / "var/log", device.data / "Library/Logs"]
    cache = Path(os.environ["X86SIM_CACHE"])
    roots.extend([cache / f"a64prefix-{device.name}/private/var/log",
                  cache / f"a64prefix-{device.name}/private/var/tmp"])
    candidates = set(cache.glob(f"*boot*{device.name}*.log"))
    for root in roots:
        candidates.update(path for path in root.rglob("*") if
                          path.suffix in {".log", ".out", ".err", ".txt", ".ips", ".json", ".stderr", ".stdout"})
    scanned = 0
    for path in sorted(candidates):
        if not path.is_file() or path.is_symlink():
            continue
        with path.open("rb") as stream:
            previous = b""
            while chunk := stream.read(256 * 1024):
                guarded(previous + chunk, "host/guest runtime logs")
                previous = chunk[-64:]
        scanned += 1
    require(scanned > 0, "No host or guest runtime logs could be checked")
    return scanned


def secure(device):
    device.launch(UI_TEST_IOS_SECURE_FIELD_IDS="")
    device.wait("secure-ready", lambda s: has_label(s, "entry-status", "ENTRY:0:0"))
    device.run("keyboard", "hardware", "connect", label="connect-hardware-keyboard")
    previous_entry = "ENTRY:0:0"
    for identifier, value in FIELDS.items():
        entered = "ENTRY:1:0" if identifier == "swiftui-secure" else "ENTRY:1:1"
        focus = "swiftui" if identifier == "swiftui-secure" else "uikit"
        label = f"type-{identifier}"
        def ready(snapshot):
            return (
                has_label(snapshot, "entry-status", previous_entry)
                and element(snapshot, identifier).get("role") == "securefield"
                and not any(snapshot.get(flag) for flag in ("busy", "animating", "overlay", "locked"))
            )

        def focused(snapshot):
            return (
                ready(snapshot)
                and has_label(snapshot, "focus-status", f"FOCUS:{focus}")
                and element(snapshot, identifier).get("focused") is True
            )

        for attempt in range(3):
            snapshot = device.wait(f"ready-to-focus-{focus}", ready)
            if not focused(snapshot):
                device.tap(identifier)
            try:
                device.wait(f"before-type-{focus}", focused, seconds=15 if attempt < 2 else 45)
            except WaitTimeout:
                if attempt == 2:
                    raise
                print(f"{device.name}/before-type-{focus}: field did not focus after tap. Retrying.", file=sys.stderr)
                time.sleep(1)
                continue
            result = device.run("type", value, label=label, check=False)
            if result.returncode == 0:
                break
            # This host-side refusal happens before the CLI binds or writes to any editor.
            if (attempt == 2 or result.returncode != 1 or result.stdout
                    or result.stderr.strip() != b"x86sim: cannot establish foreground input ownership"):
                raise Failure(f"{device.name}/{label} exited {result.returncode}")
            print(f"{device.name}/{label}: foreground ownership unconfirmed. Retrying.", file=sys.stderr)
            time.sleep(1)
        device.wait(f"typed-{focus}", lambda s: has_label(s, "entry-status", entered)
                    and has_label(s, "focus-status", f"FOCUS:{focus}"))
        previous_entry = entered

    def capture(stage, focus):
        device.wait(
            f"focus-{stage}",
            lambda s: (
                has_label(s, "focus-status", f"FOCUS:{focus}")
                and not any(s.get(flag) for flag in ("busy", "animating", "overlay", "locked"))
            ),
        )
        for attempt in range(3):
            snapshot, _ = device.snapshot(label=f"secure-{stage}", fast=False)
            if not snapshot.get("busy") or attempt == 2:
                break
            time.sleep(1)
        require(is_front(snapshot), "Fixture lost the foreground")
        require(has_label(snapshot, "focus-status", f"FOCUS:{focus}"), f"Focus changed at {stage}")
        require(has_label(snapshot, "entry-status", "ENTRY:1:1"), "Fixture could not confirm both canaries")
        require(element(snapshot, "plain-field").get("value") == PLAIN, "Plain AX value was unavailable")
        refs = (device.state / "ax-refs.json").read_bytes()
        guarded(refs, "AX refs")
        require(bool(json.loads(refs)), "AX refs file was empty")
        (device.out / f"secure-{stage}-ax-refs.json").write_bytes(refs)
        for identifier in FIELDS:
            field = element(snapshot, identifier)
            require(field.get("role") == "securefield", f"{stage}/{identifier} is missing or has the wrong role")
            require(field.get("value") is None, f"{stage}/{identifier} emitted an AX value")
            result = device.run("ax-inspect", field["ref"], "--json", label=f"inspect-{stage}-{identifier}")
            inspected = json.loads(result.stdout)
            require(inspected.get("id") == identifier and inspected.get("role") == "securefield"
                    and inspected.get("value") is None, f"{stage}/{identifier} was not redacted by the inspector")

    # UIKit is already focused with both fields populated. SwiftUI is checked via a fresh focus.
    capture("uikit-focused", "uikit")
    device.tap("swiftui-secure")
    capture("swiftui-focused", "swiftui")
    device.tap("blur-secure")
    capture("unfocused", "plain")


def video(device, min_fps):
    snapshot, stderr = device.snapshot(label="ax-timing", timing=True)
    require(is_front(snapshot) and snapshot.get("elements"), "Empty timing snapshot")
    require(snapshot.get("ocr") is None, "--no-ocr returned OCR data")
    require(re.search(rb"\[ax-timing\].*total=\d+ms.*ask_fg=\d+ms.*ocr=0ms.*refs=\d+ms", stderr),
            "Missing AX timing diagnostics or nonzero OCR time")

    # Ubuntu's FFmpeg may list NVENC even without a GPU. Hide only the NVENC
    # advertisement and log the actual encoding argv, leaving x86Sim's defaults intact.
    wrapper = device.out / "ffmpeg"
    wrapper.write_text("""#!/usr/bin/python3
import json, os, subprocess, sys
args = sys.argv[1:]
if args == ["-hide_banner", "-encoders"]:
    probe = subprocess.run(["/usr/bin/ffmpeg", *args], stdout=subprocess.PIPE)
    sys.stdout.buffer.writelines(line for line in probe.stdout.splitlines(keepends=True)
                                 if b"_nvenc" not in line)
    sys.exit(probe.returncode)
with open(os.environ["QUAL_FFMPEG_ARGV"], "w") as trace:
    json.dump(args, trace)
os.execv("/usr/bin/ffmpeg", ["/usr/bin/ffmpeg", *args])
""")
    wrapper.chmod(0o755)
    trace = device.out / "ffmpeg-argv.json"
    output = device.out / "recording.mp4"
    cpu = device.out / "recording-time.txt"
    env = {key: value for key, value in os.environ.items() if not key.startswith("X86SIM_RECORD_")}
    env.update(PATH=f"{device.out}:{env['PATH']}", QUAL_FFMPEG_ARGV=str(trace), LC_ALL="C")
    result = command(
        ["/usr/bin/time", "-o", str(cpu), "-f", "%U %S %e %P", "x86sim", "--phone", device.name,
         "io", "recordVideo", "--codec", "h264", "--secs", "10", "--fps", "30", str(output)],
        env=env, label="recordVideo", timeout=65, evidence=device.out / "record-video",
    )
    require(trace.is_file() and b"frames" in result.stdout + result.stderr, "Encoder invocation was not captured")
    argv = json.loads(trace.read_text())
    for option, expected in [("-c:v", "libx264"), ("-preset", "superfast"),
                             ("-tune", "zerolatency"), ("-threads", "2")]:
        require(option in argv and argv[argv.index(option) + 1] == expected,
                f"Unexpected software encoder argument {option}")
    probe = command(["ffprobe", "-v", "error", "-count_frames", "-select_streams", "v:0",
                     "-show_entries", "stream=codec_name,nb_read_frames,duration,avg_frame_rate",
                     "-of", "json", str(output)], evidence=device.out / "ffprobe")
    streams = json.loads(probe.stdout)["streams"]
    require(len(streams) == 1 and streams[0]["codec_name"] == "h264", "Missing H.264 stream")
    stream = streams[0]
    frames = int(stream["nb_read_frames"])
    duration = float(stream["duration"])
    user, system, elapsed, cpu_pct = cpu.read_text().split()
    user, system, elapsed = map(float, (user, system, elapsed))
    require(elapsed >= 9.8 and frames > 0 and duration > 0, "Incomplete recording")
    metrics = {
        "target_fps": 30, "decoded_frames": frames, "encoded_fps_wall": frames / elapsed,
        "avg_frame_rate_stream": stream["avg_frame_rate"], "media_seconds": duration,
        "elapsed_seconds": elapsed, "recorder_and_encoder_user_seconds": user,
        "recorder_and_encoder_system_seconds": system, "recorder_and_encoder_cpu_percent": cpu_pct,
    }
    report(device.out / "recording-metrics.json", metrics)
    print(json.dumps(metrics), flush=True)
    require(metrics["encoded_fps_wall"] >= min_fps, f"Software recording fell below {min_fps:g} fps")


def await_socket(listener, ip):
    # The current broker logs the requested :0, so read the assigned port from ss.
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline and listener.poll() is None:
        sockets = command(["ss", "-H", "-ltnp"], timeout=5).stdout.decode()
        for row in sockets.splitlines():
            address = row.split()[3]
            if address.startswith(f"{ip}:") and f"pid={listener.pid}," in row:
                return ip, int(address.rsplit(":", 1)[1])
        time.sleep(0.2)
    raise Failure("Could not find the broker's TCP listener")


@contextmanager
def broker(ip, token, out):
    with (out / "broker.log").open("wb") as log:
        listener = subprocess.Popen(
            ["x86sim", "ctl", "mdnsbroker", "--listen", f"{ip}:0", "--token-env", "X86SIM_MDNS_TOKEN"],
            env=os.environ | {"X86SIM_MDNS_TOKEN": token, "X86SIM_LOG": "x86sim_core::services::mdns=debug"},
            stdout=log, stderr=subprocess.STDOUT,
        )
        try:
            address = await_socket(listener, ip)
            report(out / "broker-address.json", {"address": f"{address[0]}:{address[1]}"})
            yield address
        finally:
            if listener.poll() is None:
                listener.terminate()
                try:
                    listener.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    listener.kill()
                    listener.wait()


def broker_auth(address, token, service, out):
    def hello(connection, credential):
        message = {"type": "Hello", "peer_id": f"qual-check-{secrets.token_hex(6)}", "token": credential}
        connection.sendall(json.dumps(message).encode() + b"\n")

    with socket.create_connection(address, timeout=5) as connection:
        hello(connection, secrets.token_hex(32))
        try:
            closed = connection.recv(1) == b""
        except ConnectionResetError:
            closed = True
        require(closed, "Broker did not reject the wrong token")
    with socket.create_connection(address, timeout=10) as connection, connection.makefile("rb") as stream:
        hello(connection, token)
        # The authenticated counterpart must receive real fixture state, proving the endpoint is live.
        for _ in range(128):
            line = stream.readline(1024 * 1024)
            require(bool(line), "Broker closed the authenticated connection")
            record = json.loads(line)
            if record.get("type") in {"Snapshot", "Upsert"} and service.encode() in line:
                report(out / "broker-auth.json", {"wrong_token_rejected": True, "valid_token_received_service": service})
                return
    raise Failure("Authenticated client did not receive the qualified service")


def network_device(name, address, advertise, token, args, stack, extra_env=None, *,
                   dedicated_renderer=False, admission_wait=120, home_wait=600,
                   from_saved=None, install_app=True):
    settings = {
        "X86SIM_MDNS_BROKER": f"{address[0]}:{address[1]}",
        "X86SIM_MDNS_TOKEN": token, "X86SIM_MDNS_ADVERTISE_IP": advertise,
        "X86SIM_MDNS_NODE": name, "X86SIM_LOG": "x86sim_core::services::mdns=debug",
    } | (extra_env or {})
    device = Device(name, args.out, args.app, settings)
    stack.callback(device.stop)
    device.boot(dedicated_renderer=dedicated_renderer, admission_wait=admission_wait,
                home_wait=home_wait, from_saved=from_saved, install_app=install_app)
    return device


def save_warm_home_template(device, template_name, stack):
    """Stop a booted device, capture a reusable home_reached template, and register cleanup."""
    device.stop()
    orphan_helper = Path(__file__).resolve().parent / "release-x86sim-orphan-sleeper.py"
    saved_ok = False
    for attempt in range(10):
        res = device.run("saved", "save", device.name, template_name,
                         phone=False, label=f"saved-save-{attempt}", timeout=180, check=False)
        if res.returncode == 0:
            saved_ok = True
            break
        combined = (res.stdout + res.stderr).decode("utf-8", "replace")
        if "is running, starting or stopping" in combined and device.data is not None and orphan_helper.is_file():
            command([sys.executable, "-B", str(orphan_helper), str(device.data.parent)],
                    timeout=30, check=False, label=f"{device.name}/release-orphan-{attempt}")
        elif "is running: stop it first" not in combined:
            break
        time.sleep(2)
    require(saved_ok, f"Failed to save warm-boot template {template_name} from {device.name}")
    stack.callback(lambda: device.run("saved", "delete", template_name,
                                      phone=False, label="saved-delete", timeout=60, check=False))
    listed = device.run("saved", "list", "--json", phone=False, label="saved-list", timeout=60)
    payload = json.loads(listed.stdout.decode("utf-8", "replace"))
    entries = payload.get("saved", []) if isinstance(payload, dict) else payload
    match = next(
        (
            e for e in entries
            if isinstance(e, dict)
            and (e.get("id") == template_name or e.get("name") == template_name)
        ),
        None,
    )
    require(bool(match and match.get("home_reached") is True),
            f"Saved template {template_name} missing home_reached=true")


def launch_network(device, other, run):
    for attempt in range(2):
        device.launch(oslog=True, QUAL_PEER=device.name, QUAL_OTHER=other, QUAL_RUN=run)
        try:
            device.wait(
                "published-init",
                lambda s: has_label(s, "publisher-status", "PUBLISH:init"),
                seconds=45 if attempt == 0 else 90,
            )
            return
        except WaitTimeout as error:
            if attempt == 1:
                raise
            print(f"{error}. Relaunching the network probe.", file=sys.stderr)


def discovery(device, other, run, ip, phase):
    label = f"BONJOUR:{other}-{run}:{ip}:phase={phase}"
    device.wait(f"bonjour-{phase}", lambda s: has_label(s, "bonjour-status", label))


def update(device):
    log = device.state / "mdnsresponder.log"
    marker = b"update_record reg_index="
    count = log.read_bytes().count(marker) if log.exists() else 0
    for attempt in range(3):
        device.tap("update-txt")
        try:
            device.wait(
                "published-updated",
                lambda s: has_label(s, "publisher-status", "PUBLISH:updated"),
                seconds=20 if attempt < 2 else 60,
            )
            break
        except WaitTimeout as error:
            if attempt == 2:
                raise
            print(f"{error}. Retrying the TXT update tap.", file=sys.stderr)
    require(log.is_file() and log.read_bytes().count(marker) > count, "No new broker-side UPDATE_RECORD request")
    lines = [line for line in log.read_bytes().splitlines() if marker in line]
    (device.out / "mdns-update.log").write_bytes(b"\n".join(lines[count:]) + b"\n")


def mc_result(device, other, run, payload):
    label = f"MC_CONNECTED:{other}-{run}:{payload}-{run}"
    device.wait("mc-payload", lambda s: has_label(s, "mc-status", label), seconds=150)


def diagnostic_command(argv, *, env=None, timeout=5):
    try:
        result = command(argv, check=False, env=env, timeout=timeout, label=" ".join(argv))
    except (Failure, OSError) as error:
        return {"error": str(error)}
    return {"returncode": result.returncode, "stdout": result.stdout.decode(errors="replace"),
            "stderr": result.stderr.decode(errors="replace")}


@contextmanager
def network_evidence(out, interface=None):
    state = {"interface": interface, "handshake": None, "rx_bytes": None, "tx_bytes": None}
    try:
        yield state
    finally:
        state["captured_at_unix"] = time.time()
        if interface:
            errors = {}
            for query, fields in (("latest-handshakes", ("handshake",)),
                                  ("transfer", ("rx_bytes", "tx_bytes"))):
                sample = diagnostic_command(["sudo", "-n", "wg", "show", interface, query])
                columns = sample.get("stdout", "").split()
                if sample.get("returncode") == 0 and len(columns) == len(fields) + 1:
                    try:
                        values = [int(value) for value in columns[1:]]
                        state.update(zip(fields, values))
                    except ValueError:
                        errors[query] = "Non-numeric WireGuard counters"
                else:
                    errors[query] = sample.get("error") or sample.get("stderr") or "Expected one WireGuard peer"
            if errors:
                state["wireguard_errors"] = errors
        elif "advertised_ip" in state:
            state["ip_route_to_advertised"] = diagnostic_command(["ip", "route", "get", state["advertised_ip"]])
        state["ip_br_addr"] = diagnostic_command(["ip", "-br", "addr"])
        state["ip_route"] = diagnostic_command(["ip", "route"])
        state["ip_j_addr"] = diagnostic_command(["ip", "-j", "addr"])
        state["ip_j_route"] = diagnostic_command(["ip", "-j", "route"])
        report(out / "wireguard.json", state)


def collect_network_device_evidence(device):
    paths = sorted((device.data / "var/log").glob(f"oslog.{device.app.stem}.*.log"))
    errors = [] if paths else ["No app oslog file found"]
    paths.extend([device.data / MC_STDERR, device.data / "var/run/x86sim-hostnet.plist"])
    for source in paths:
        if not source.is_file():
            errors.append(f"Missing {source.name}")
            continue
        try:
            data = source.read_bytes()
            guarded(data, source.name)
            (device.out / source.name).write_bytes(data)
        except (Failure, OSError) as error:
            errors.append(str(error))
    if errors:
        report(device.out / "mc-log-capture.json", {"errors": errors})

    # AppRun installs this simulator binary under X86SIM_DATA/host. Use the
    # device's bootstrap via spawn to read the guest-local dynamic store.
    netconfig = Path(os.environ["X86SIM_DATA"]) / "host/netconfig/arm64/netconfig"
    env = dict(os.environ)
    for key in ("X86SIM_HOST_STORE", "SIMCTL_CHILD_X86SIM_HOST_STORE"):
        env.pop(key, None)
    dump = diagnostic_command(
        ["x86sim", "--phone", device.name, "spawn", "--timeout", "35", str(netconfig), "-dump"],
        env=env, timeout=45,
    )
    report(device.out / "guest-netconfig.json", dump)


@contextmanager
def network_diagnostics(out, *devices):
    done = Event()

    def sample_udp():
        with (out / "mc-udp-sockets.jsonl").open("w", buffering=1) as log:
            while True:
                final_sample = done.is_set()
                timestamp = time.time()
                sample = diagnostic_command(["sudo", "-n", "ss", "-unap"])
                log.write(json.dumps({"captured_at_unix": timestamp, **sample}) + "\n")
                if final_sample:
                    return
                done.wait(1)

    sampler = Thread(target=sample_udp)
    sampler.start()
    try:
        yield
    finally:
        done.set()
        sampler.join()
        for device in devices:
            collect_network_device_evidence(device)


def same_host_initial_discovery(a, b, ip):
    for attempt in range(2):
        run = secrets.token_hex(8)
        launch_network(a, b.name, run)
        launch_network(b, a.name, run)
        try:
            discovery(a, b.name, run, ip, "init")
            discovery(b, a.name, run, ip, "init")
            return run
        except WaitTimeout as error:
            if attempt == 1 or not error.springboard_front:
                raise
            # Relaunch both with fresh service names so a guest cannot reuse its
            # earlier resolve result or qualify against a stale advertisement.
            print(f"{error}. Relaunching the pair after SpringBoard took focus.", file=sys.stderr)


def same_host(args):
    with ExitStack() as stack, network_evidence(args.out) as state:
        route = json.loads(command(["ip", "-j", "-4", "route", "get", "192.0.2.1"]).stdout)
        ip = route[0]["prefsrc"]
        state["advertised_ip"] = ip
        token = secrets.token_hex(32)
        address = stack.enter_context(broker("127.0.0.1", token, args.out))
        dual_env = {
            "LP_NUM_THREADS": "1",
            "X86SIM_MAX_DEVICES": "2",
            "X86SIM_TOTAL_MEM_MAX": "13G",
            "X86SIM_MIN_FREE_MEM": "4G",
            "X86SIM_MAX_LOAD": "4x",
        }
        a = network_device("dev-a", address, ip, token, args, stack, dual_env,
                           home_wait=600, install_app=False)
        # Capture a warm home-reached template from dev-a so dev-b skips the cold PosterBoard +
        # LaunchServices + DataMigrator first-boot storm while dev-a is live on 4 vCPUs.
        template_name = "capabilities-same-host-base"
        save_warm_home_template(a, template_name, stack)
        a.run("start", a.name, "--wait", 120, phone=False, timeout=300)
        a.run("wait", "home", "900", timeout=930, label="home-warm")
        a.run("install", a.app, timeout=150)
        # Keep the second boot queued while the one-minute load from the first boot decays.
        b = network_device("dev-b", address, ip, token, args, stack, dual_env,
                           dedicated_renderer=True, admission_wait=300, home_wait=900,
                           from_saved=template_name, install_app=True)
        stack.enter_context(network_diagnostics(args.out, a, b))
        run = same_host_initial_discovery(a, b, ip)
        broker_auth(address, token, f"{a.name}-{run}", args.out)
        update(a)
        discovery(b, a.name, run, ip, "updated")
        update(b)
        discovery(a, b.name, run, ip, "updated")
        a.tap("start-mc")
        b.tap("start-mc")
        mc_result(a, b.name, run, "ping")
        mc_result(b, a.name, run, "pong")
    print("Same-host Bonjour TXT mutation and Multipeer ping/pong passed.")


@contextmanager
def wireguard_channel(host):
    # Route through the repo's WireGuard interface, even if the runner image
    # changes its default routes. Run coordination stays on the private link.
    ip, remote = (WG_HOST, WG_PEER) if host else (WG_PEER, WG_HOST)
    route = command(["ip", "-j", "route", "get", remote, "from", ip]).stdout
    require(json.loads(route)[0]["dev"] == "ui-wg", "Peer route does not use WireGuard")
    if host:
        with socket.create_server((ip, CONTROL_PORT)) as server:
            server.settimeout(260)
            connection, peer = server.accept()
        require(peer[0] == remote, "Unexpected WireGuard control peer")
    else:
        deadline = time.monotonic() + 240
        while True:
            try:
                connection = socket.create_connection((remote, CONTROL_PORT), timeout=5, source_address=(ip, 0))
                break
            except OSError:
                require(time.monotonic() < deadline, "WireGuard control endpoint did not become ready")
                time.sleep(2)
    with connection, connection.makefile("rb") as stream:
        connection.settimeout(900)

        def exchange(stage, **payload):
            connection.sendall(json.dumps({"stage": stage, **payload}).encode() + b"\n")
            line = stream.readline(8192)
            require(bool(line), f"WireGuard peer disconnected at {stage}")
            message = json.loads(line)
            require(message.get("stage") == stage, f"WireGuard peer disagreed at {stage}")
            return message

        yield exchange


def ensure_mc_interface_primary_for_phone(phone, device_data, out_dir, interface, local_ip, router_ip):
    """Promote `interface` to primary IPv4 service in configd_sim / nwi_state for MCSession ICE.

    On iOS Simulator, MCSession's ICE (`AVConference` / `GCKSession` via
    `com.apple.SystemConfiguration.NetworkInformation_sim`) binds only loopback plus the
    primary DNS-bearing interface from `nwi_state` (`nwi_state_get_first_ifstate` /
    `NWI_IFSTATE_FLAGS_HAS_DNS`), omitting secondary links even when they carry a local
    `Router` key. Putting `interface` first in `Setup:/Network/Global/IPv4["ServiceOrder"]`,
    setting its `Router` to the peer gateway (`router_ip != local_ip` so `kRouteFlagsHasGateway`
    is set), and attaching the host DNS configuration lets `configd_sim`'s `IPMonitor` elect
    `interface` as `PrimaryInterface` in `nwi_state` without touching Linux host routes.
    """
    hostnet_path = Path(device_data) / "var/run/x86sim-hostnet.plist"
    require(hostnet_path.is_file(), f"Missing {hostnet_path.name} after simulator boot")
    hostnet = plistlib.loads(hostnet_path.read_bytes())
    service_key = None
    service_dict = None
    for key, value in hostnet.items():
        if (key.startswith("State:/Network/Service/") and key.endswith("/IPv4")
                and isinstance(value, dict) and value.get("InterfaceName") == interface):
            service_key = key
            service_dict = dict(value)
            break
    require(service_key is not None, f"No IPv4 service found for {interface} in {hostnet_path.name}")
    target_sid = service_key.split("/")[3]
    dns_key = f"State:/Network/Service/{target_sid}/DNS"
    setup_global = hostnet.get("Setup:/Network/Global/IPv4")
    existing_order = list(setup_global.get("ServiceOrder", [])) if isinstance(setup_global, dict) else []
    desired_order = [target_sid] + [sid for sid in existing_order if sid != target_sid]

    dns_dict = None
    existing_dns = hostnet.get(dns_key)
    if isinstance(existing_dns, dict) and existing_dns.get("ServerAddresses"):
        dns_dict = dict(existing_dns)
    else:
        for key, value in hostnet.items():
            if (key.startswith("State:/Network/Service/") and key.endswith("/DNS")
                    and isinstance(value, dict) and value.get("ServerAddresses")):
                dns_dict = dict(value)
                break
    if not dns_dict:
        dns_dict = {"ServerAddresses": ["127.0.0.53"]}

    already_primary = (
        existing_order[:1] == [target_sid]
        and service_dict.get("Router") == router_ip
        and isinstance(hostnet.get(dns_key), dict)
        and bool(hostnet[dns_key].get("ServerAddresses"))
    )
    if already_primary:
        if out_dir is not None:
            report(Path(out_dir) / "mc-router-update.json", {
                "interface": interface, "service_key": service_key, "dns_key": dns_key,
                "router": router_ip, "primary": True, "source": "boot-hostnet",
            })
        return

    service_dict["Router"] = router_ip
    delta = {
        "Setup:/Network/Global/IPv4": {"ServiceOrder": desired_order},
        service_key: service_dict,
        dns_key: dns_dict,
    }
    delta_path = Path(device_data) / "var/run/x86sim-mc-primary.plist"
    delta_path.write_bytes(plistlib.dumps(delta, fmt=plistlib.FMT_XML, sort_keys=True))
    netconfig = Path(os.environ["X86SIM_DATA"]) / "host/netconfig/arm64/netconfig"
    require(netconfig.is_file(), f"Missing simulator netconfig helper at {netconfig}")
    guest_delta = f"/Volumes/SystemRoot{delta_path.resolve()}"
    update_res = command(
        ["x86sim", "--phone", phone, "spawn", "--env", "X86SIM_HOST_STORE=1",
         "--timeout", "35", str(netconfig), guest_delta],
        timeout=45, label=f"{phone}/mc-primary-set",
    )
    stdout = update_res.stdout.decode(errors="replace")
    require("set 3 keys: ok" in stdout, f"{phone}: netconfig did not accept {interface} primary promotion")
    env = dict(os.environ)
    for key in ("X86SIM_HOST_STORE", "SIMCTL_CHILD_X86SIM_HOST_STORE"):
        env.pop(key, None)
    expected_primary_ifaces = (f"PrimaryInterface = {interface};", f'PrimaryInterface = "{interface}";')
    expected_primary_sid = f'PrimaryService = "{target_sid}";'
    expected_router = f'Router = "{router_ip}";'
    promoted = False
    for attempt in range(5):
        dump = command(
            ["x86sim", "--phone", phone, "spawn", "--timeout", "35", str(netconfig), "-dump", "1"],
            env=env, timeout=45, label=f"{phone}/mc-primary-verify-{attempt + 1}",
        ).stdout.decode(errors="replace")
        has_global_primary = False
        has_service_router = False
        has_service_dns = False
        for line in dump.splitlines():
            if (line.startswith("State:/Network/Global/IPv4 = ")
                    and any(token in line for token in expected_primary_ifaces)
                    and expected_primary_sid in line):
                has_global_primary = True
            elif line.startswith(f"{service_key} = ") and expected_router in line:
                has_service_router = True
            elif line.startswith(f"{dns_key} = "):
                has_service_dns = True
        if has_global_primary and has_service_router and has_service_dns:
            promoted = True
            break
        time.sleep(1)
    require(promoted, f"{phone}: guest IPMonitor did not elect {interface} as PrimaryInterface (router={router_ip})")
    if out_dir is not None:
        report(Path(out_dir) / "mc-router-update.json", {
            "interface": interface, "service_key": service_key, "dns_key": dns_key,
            "router": router_ip, "primary": True, "source": "netconfig-delta", "mirrored": True,
        })


def ensure_mc_interface_primary(device, interface, local_ip, router_ip):
    ensure_mc_interface_primary_for_phone(device.name, device.data, device.out, interface, local_ip, router_ip)


def wireguard(args, host):
    local, remote = (WG_HOST, WG_PEER) if host else (WG_PEER, WG_HOST)
    name, other = ("dev-a", "dev-b") if host else ("dev-b", "dev-a")
    with ExitStack() as stack, network_evidence(args.out, "ui-wg") as state:
        # A separate kernel boot ID proves the two matrix cells are on different VMs.
        identity = hashlib.sha256(Path("/proc/sys/kernel/random/boot_id").read_bytes()).hexdigest()
        exchange = stack.enter_context(wireguard_channel(host))
        peer = exchange("identity", identity=identity, image=args.image)
        require(peer["identity"] != identity and peer["image"] == args.image,
                "Expected separate VMs with an identical CI AppImage digest")
        report(args.out / "runner-pair.json", {"local": identity, "peer": peer["identity"], "image": args.image})
        if host:
            token, run = secrets.token_hex(32), secrets.token_hex(8)
            address = stack.enter_context(broker(local, token, args.out))
            exchange("broker", token=token, run=run, port=address[1])
        else:
            details = exchange("broker")
            token, run = details["token"], details["run"]
            address = remote, int(details["port"])
            report(args.out / "broker-address.json", {"address": f"{address[0]}:{address[1]}"})
        # MCSession's ICE omits point-to-point interfaces and non-Darwin prefixes (e.g. ui-*).
        # Use a Darwin-style en* Ethernet name + distinct MACs over WireGuard so ICE binds it.
        link = "en9"
        mc_local, mc_remote = ("10.204.1.1", "10.204.1.2") if host else ("10.204.1.2", "10.204.1.1")
        mc_mac = "02:cc:01:00:00:01" if host else "02:cc:01:00:00:02"
        command(["sudo", "-n", "ip", "link", "add", link, "address", mc_mac, "type", "gretap",
                 "local", local, "remote", remote, "dev", "ui-wg"])
        stack.callback(diagnostic_command, ["sudo", "-n", "ip", "link", "del", link])
        command(["sudo", "-n", "ip", "addr", "add", f"{mc_local}/30", "brd", "+", "dev", link])
        command(["sudo", "-n", "ip", "link", "set", "dev", link, "mtu", "1360", "up"])
        # Expose a high-metric default route on en9 (leaving eth0 metric 100 untouched) so
        # Darling NET_RT_DUMP / Apple ICE includes en9 as a routable interface candidate.
        command(["sudo", "-n", "ip", "route", "add", "default", "via", mc_remote, "dev", link, "metric", "9000"])
        route = command(["ip", "-j", "route", "get", mc_remote, "from", mc_local]).stdout
        require(json.loads(route)[0]["dev"] == link, "Multipeer Ethernet route is unavailable")
        exchange("mc-ethernet-ready")
        command(["ping", "-n", "-I", link, "-c", "2", "-w", "10", mc_remote], timeout=12,
                label="Multipeer Ethernet over WireGuard", evidence=args.out / "mc-ethernet-ping")

        device = network_device(
            name, address, mc_local, token, args, stack,
            extra_env={"X86SIM_PRIMARY_INTERFACE": link, "X86SIM_PRIMARY_ROUTER": mc_remote},
        )
        ensure_mc_interface_primary(device, link, mc_local, mc_remote)
        stack.enter_context(network_diagnostics(args.out, device))
        exchange("both-guests-ready")
        launch_network(device, other, run)
        exchange("both-published-init")
        discovery(device, other, run, mc_remote, "init")
        exchange("both-observed-init")
        update(device)
        discovery(device, other, run, mc_remote, "updated")
        exchange("both-observed-updated")
        link_stats = ["ip", "-s", "-j", "link", "show", "dev", link]
        state["mc_ethernet_before"] = diagnostic_command(link_stats)
        try:
            device.tap("start-mc")
            mc_result(device, other, run, "ping" if host else "pong")
            exchange("both-received-mc-payload")
        finally:
            state["mc_ethernet_after"] = diagnostic_command(link_stats)
    require(all((state[field] or 0) > 0 for field in ("handshake", "rx_bytes", "tx_bytes")),
            "WireGuard did not report a handshake and bidirectional traffic")
    print(f"{name}: cross-runner Bonjour TXT mutation and Multipeer ping/pong passed.")


def is_audio_flock_held(path: Path) -> bool:
    """Return True iff another live process currently holds an advisory flock on `path`."""
    if not path.is_file():
        return False
    fd = os.open(path, os.O_RDONLY)
    try:
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return True
        fcntl.flock(fd, fcntl.LOCK_UN)
        return False
    finally:
        os.close(fd)


def _wait_for_condition(predicate, *, timeout_s: float, interval_s: float = 0.1) -> float:
    started = time.monotonic()
    deadline = started + timeout_s
    while True:
        if predicate():
            return round(time.monotonic() - started, 3)
        if time.monotonic() >= deadline:
            return -1.0
        time.sleep(interval_s)


def audio_and_remote_commands(device):
    """Verify x86sim PR #19 (SIGKILL-safe audio flock) and PR #20 (MediaRemote remote-command)."""
    lock_path = device.state / "simaudio-out-bundle" / f"{BUNDLE}.lock"
    device.launch(QUAL_AUDIO="1", X86SIM_AUDIO_LOG="1")
    device.wait("audio-ready", lambda s: (
        has_label(s, "audio-state-label", "AUDIO:stopped:SEQ=0")
        and has_label(s, "remote-cmd-label", "RCMD:0:")
    ))

    init_state_raw = device.run("audio-state", "--bundle", BUNDLE, label="audio-state-init").stdout
    init_state = json.loads(init_state_raw)
    require(init_state.get("ok") is True, "audio-state did not return ok=true")
    remote_caps = init_state.get("remote_commands") or {}
    expected_verbs = ("play", "pause", "toggle_play_pause", "next", "previous")
    require(all(remote_caps.get(k) is True for k in expected_verbs),
            f"audio-state missing expected registered remote_commands: {remote_caps}")

    # Phase A: Start audio output and verify PR #19 advisory flock is held.
    device.tap("audio-start")
    device.wait("audio-playing-1", lambda s: has_label(s, "audio-state-label", "AUDIO:playing:SEQ=1"))
    acquire_s = _wait_for_condition(lambda: is_audio_flock_held(lock_path), timeout_s=8.0)
    require(acquire_s >= 0, f"Audio output flock was not acquired at {lock_path}")

    # PR #20: Deliver all 5 remote-command verbs via MediaRemote and observe live app receipt.
    cli_pairs = [
        ("play", "play"),
        ("pause", "pause"),
        ("toggle-play-pause", "toggle_play_pause"),
        ("next", "next"),
        ("previous", "previous"),
    ]
    delivered = []
    for idx, (cli_verb, norm_verb) in enumerate(cli_pairs, 1):
        res = device.run("remote-command", cli_verb, "--bundle", BUNDLE, label=f"rcmd-{cli_verb}")
        payload = json.loads(res.stdout)
        require(payload.get("ok") is True and payload.get("command") == norm_verb
                and payload.get("via") == "MediaRemote",
                f"remote-command {cli_verb} returned unexpected payload")
        delivered.append(norm_verb)
        expected_label = f"RCMD:{idx}:{','.join(delivered)}"
        device.wait(f"rcmd-received-{cli_verb}",
                    lambda s, want=expected_label: has_label(s, "remote-cmd-label", want),
                    seconds=25)

    # Phase B: Clean stop releases flock while leaving the lock file intact on disk.
    device.tap("audio-stop")
    device.wait("audio-stopped-2", lambda s: has_label(s, "audio-state-label", "AUDIO:stopped:SEQ=2"))
    clean_release_s = _wait_for_condition(lambda: not is_audio_flock_held(lock_path), timeout_s=15.0)
    require(clean_release_s >= 0, "Audio flock stayed held after clean AVAudioEngine stop")
    require(lock_path.is_file(), "Audio lock file should remain on disk after clean stop")

    # Phase C: Re-acquire flock, then SIGKILL the guest host_pid and prove instant flock release.
    device.tap("audio-start")
    device.wait("audio-playing-3", lambda s: has_label(s, "audio-state-label", "AUDIO:playing:SEQ=3"))
    reacquire_s = _wait_for_condition(lambda: is_audio_flock_held(lock_path), timeout_s=8.0)
    require(reacquire_s >= 0, "Audio flock was not re-acquired before SIGKILL test")

    app_state_raw = device.run("app-state", BUNDLE, "--json", label="app-state-before-sigkill").stdout
    app_state = json.loads(app_state_raw)
    apps = app_state.get("apps") or []
    procs = apps[0].get("processes") if apps else []
    host_pid = procs[0].get("host_pid") if procs else None
    require(isinstance(host_pid, int) and host_pid > 1, "Could not resolve live host_pid for SIGKILL probe")

    os.kill(host_pid, signal.SIGKILL)
    sigkill_release_s = _wait_for_condition(lambda: not is_audio_flock_held(lock_path), timeout_s=5.0)
    require(sigkill_release_s >= 0, "Audio flock stayed held after SIGKILL of app host_pid")
    stopped_s = _wait_for_condition(
        lambda: not (json.loads(device.run("app-state", BUNDLE, "--json",
                                           label="app-state-after-sigkill", evidence=False).stdout)
                     .get("apps", [{}])[0].get("running")),
        timeout_s=8.0,
        interval_s=0.3,
    )
    require(stopped_s >= 0, "app-state still reported running after SIGKILL")

    report(device.out / "audio-capabilities.json", {
        "lock_path": str(lock_path),
        "flock_acquire_s": acquire_s,
        "flock_clean_release_s": clean_release_s,
        "flock_reacquire_s": reacquire_s,
        "flock_sigkill_release_s": sigkill_release_s,
        "app_stop_after_sigkill_s": stopped_s,
        "remote_commands_delivered": delivered,
    })
    print("Audio flock (clean stop + SIGKILL) and all 5 MediaRemote remote-command verbs passed.")


def local(args):
    device = Device("dev-secure", args.out, args.app)
    try:
        device.boot()
        secure_error = None
        try:
            secure(device)
        except Failure as error:
            secure_error = error
            print(f"Secure fields: {error}", file=sys.stderr)
        finally:
            scanned = scan_logs(device)
            report(device.out / "secure-log-scan.json", {
                "files_scanned": scanned, "min_fragment_length": MIN_FRAGMENT,
                "checks_numbered_suffixes": True,
            })
        if secure_error is None:
            print("Both secure fields passed focused and unfocused AX redaction.")
        # Give the recorder the same clean screen even if the secure-field test failed.
        device.launch()
        device.wait("recording-ready", lambda s: has_label(s, "entry-status", "ENTRY:0:0"))
        video(device, args.min_fps)
        audio_and_remote_commands(device)
        if secure_error:
            raise secure_error
    finally:
        device.stop()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=["install", "local", "same-host", "wg-host", "wg-peer"])
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--image")
    parser.add_argument("--installer", type=Path)
    parser.add_argument("--app", type=Path)
    parser.add_argument("--min-fps", type=float, default=0, help="Optional wall-clock encoded FPS floor")
    args = parser.parse_args()
    require(os.environ.get("GITHUB_ACTIONS") == "true" and os.uname().machine == "x86_64",
            "Run on the GitHub-hosted Ubuntu x86_64 runner")
    require(math.isfinite(args.min_fps) and 0 <= args.min_fps <= 30, "--min-fps must be between 0 and 30")
    args.out = args.out.resolve()
    args.out.mkdir(parents=True, exist_ok=True)
    if args.mode == "install":
        require(args.installer is not None and args.image is not None, "Installation needs --image and --installer")
        install(args)
        return
    require(args.app is not None and args.app.is_dir(), "Missing fixture app directory")
    args.app = args.app.resolve()
    if args.mode == "local":
        local(args)
    elif args.mode == "same-host":
        same_host(args)
    else:
        wireguard(args, host=args.mode == "wg-host")


if __name__ == "__main__":
    try:
        main()
    except Failure as error:
        print(f"qualification failed: {error}", file=sys.stderr)
        sys.exit(1)
    except (OSError, ValueError, KeyError) as error:
        # Error representations can contain a command, a broker token, or raw AX.
        print(f"qualification failed: {type(error).__name__}; inspect the captured evidence", file=sys.stderr)
        sys.exit(1)
