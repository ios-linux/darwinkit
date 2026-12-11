#!/usr/bin/env python3
"""Drive a pinned production app on a dedicated Linux x86Sim runner."""

import argparse
from contextlib import contextmanager
from dataclasses import dataclass
import json
import math
import os
from pathlib import Path
import plistlib
import re
import secrets
import shutil
import subprocess
from time import monotonic, sleep, time


BUNDLES = {
    "parlor": "me.parlor.ios.debug",
    "nativecmpkit": "io.github.apdelrahman1911.nativecmpkit.sample",
    "passvault": "com.passvault.ios.debug",
    "veyra": "dev.veyra.app",
    "kira": "dev.kira.app",
}
LAUNCH_MARKERS = {
    "parlor": "parlor-home-brand",
    "nativecmpkit": "home.search",
    "passvault": "onboard.next",
    "veyra": "home-search",
    "kira": "onboarding.root",
}
SYNTHETIC_PLAYER = "Test Avery"
SECOND_PAGE = "NativeCmpKit Second Page · Second deterministic page"
KERNEL_FAULT = re.compile(
    r"(?:mtlvk|llvmpipe|vulkan|x86sim|darling|a64).{0,200}"
    r"(?:segfault|general protection|oom.kill|killed process|device lost)"
    r"|(?:segfault|general protection|oom.kill|killed process).{0,200}"
    r"(?:mtlvk|llvmpipe|vulkan|x86sim|darling|a64)",
    re.IGNORECASE,
)
RENDERER_FAULT = re.compile(
    r"VK_ERROR_DEVICE_LOST|device (?:is )?lost|(?:GPU|renderer) (?:hang|fault)"
    r"|mtlvk gone under a running phone|mtlvk did not start"
    r"|segmentation fault|panicked at|fatal native fault|(?:fatal|unhandled) signal",
    re.IGNORECASE,
)


class QualificationError(RuntimeError):
    """A command or a required observation failed."""


class PlaintextCanaryError(QualificationError):
    """A raw PassVault snapshot exposed a synthetic secret."""


def write_json(path, document):
    temporary = path.with_suffix(".tmp")
    temporary.write_text(json.dumps(document, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    temporary.replace(path)


def elapsed(start):
    return round(monotonic() - start, 3)


def normalized(value):
    return " ".join(value.casefold().split()) if isinstance(value, str) else ""


@dataclass(frozen=True)
class Target:
    labels: tuple[str, ...] = ()
    identifier: str = ""
    roles: tuple[str, ...] = ()
    enabled: bool | None = None

    def match(self, element):
        if self.roles and element.get("role") not in self.roles:
            return 0
        if self.enabled is not None and element.get("enabled", True) is not self.enabled:
            return 0
        if self.identifier and element.get("id") == self.identifier:
            return (len(self.labels) + 1) * 2
        fields = [normalized(v) for v in (element.get("label"), element.get("value")) if isinstance(v, str)]
        for index, label in enumerate(self.labels):
            want = normalized(label)
            if want in fields:
                return (len(self.labels) - index) * 2
            if any(want in [seg.strip() for seg in f.split(",")] for f in fields):
                return (len(self.labels) - index) * 2 - 1
        return 0


def control(*labels, identifier="", enabled=True):
    return Target(labels, identifier, ("button", "link", "cell"), enabled)


def field(*labels, identifier=""):
    return Target(labels, identifier, ("textfield", "textview", "searchfield"), True)


def password_field(*labels, identifier):
    return Target(labels, identifier, ("textfield", "securefield", "textview"), True)


class Journey:
    def __init__(self, args):
        self.app = args.app
        self.bundle = BUNDLES[self.app]
        self.phone = args.phone
        self.evidence = args.evidence
        self.evidence.mkdir(parents=True, exist_ok=True)
        self.cli = args.x86sim
        self.env = {**os.environ, "X86SIM_OCR": "0"}
        self.sequence = 0
        self.initial_state = None
        self.relaunch_state = None
        self.expected_last_exit = None
        self.boot_attempted = False
        self.launch_attempted = False
        self.executable = args.app_bundle.stem
        self.app_bundle = args.app_bundle
        self.parlor_launch_time = None
        self.parlor_console_paths = []
        self.kernel_before = None
        self.started = monotonic()
        self.canaries = ()
        self.canary_pattern = None
        if self.app == "passvault":
            self.canaries = (f"QaPassVault!{secrets.token_hex(12)}#", f"QaCredSecret!{secrets.token_hex(12)}")
            # Snapshot strings may encode ASCII characters as JSON Unicode escapes.
            alternatives = (
                "".join(rf"(?:{re.escape(char)}|\\u(?i:{ord(char):04x}))" for char in canary)
                for canary in self.canaries
            )
            self.canary_pattern = re.compile("|".join(alternatives))
        self.summary = {
            "schema": 1,
            "app": self.app,
            "bundle_id": self.bundle,
            "phone": self.phone,
            "status": "running",
            "ocr": False,
            "timings_seconds": {},
            "checkpoints": [],
            "screenshots": [],
            "peak_app_rss_kib": None,
            "peak_app_rss_source": None,
            "crash_fault_check": {},
        }

    def save(self):
        write_json(self.evidence / "summary.json", self.summary)

    def path(self, label, extension):
        self.sequence += 1
        return self.evidence / f"{self.sequence:04d}-{label}.{extension}"

    def redact(self, text):
        return self.canary_pattern.sub("[REDACTED]", text) if self.canary_pattern else text

    def command(self, label, *args, timeout=25, device=True, extension="txt"):
        command = [self.cli, "--phone", self.phone] if device else [self.cli]
        output = self.path(label, extension)
        errors = output.with_suffix(".stderr.txt")
        try:
            if self.canary_pattern:
                # Keep raw outputs in memory, even if the command fails or times out.
                result = subprocess.run(
                    [*command, *args], capture_output=True, text=True, encoding="utf-8",
                    errors="replace", timeout=timeout, env=self.env, check=False,
                )
                raw = result.stdout
                occurrences = len(self.canary_pattern.findall(raw)) if args[0] == "snapshot" else 0
                output.write_text(self.redact(raw), encoding="utf-8")
                if result.stderr:
                    errors.write_text(self.redact(result.stderr), encoding="utf-8")
                if occurrences:
                    raise PlaintextCanaryError(f"{label}: raw AX snapshot exposed {occurrences} plaintext canary occurrence(s)")
            else:
                with output.open("wb") as stdout, errors.open("wb") as stderr:
                    result = subprocess.run(
                        [*command, *args], stdout=stdout, stderr=stderr,
                        timeout=timeout, env=self.env, check=False,
                    )
                if errors.stat().st_size == 0:
                    errors.unlink()
        except (OSError, subprocess.TimeoutExpired) as error:
            if self.canary_pattern:
                raise QualificationError(f"{label}: x86Sim command could not finish ({type(error).__name__})") from None
            raise QualificationError(f"{label}: {error} (see {output.name})") from error
        if result.returncode:
            raise QualificationError(f"{label}: x86Sim exited {result.returncode} (see {output.name})")
        return output

    @contextmanager
    def timed(self, key):
        start = monotonic()
        try:
            yield
        finally:
            self.summary["timings_seconds"][key] = elapsed(start)

    def snapshot(self, label):
        path = self.command(label, "snapshot", "--json", timeout=15, extension="json")
        try:
            tree = json.loads(path.read_text(encoding="utf-8"))
            width, height = tree["screen"]
            if (
                tree["schema"] != 1 or tree.get("platform", "ios") != "ios"
                or not isinstance(tree["front"], list) or not isinstance(tree["elements"], list)
                or not all(type(n) in (int, float) and 1 <= n <= 8192 for n in (width, height))
            ):
                raise ValueError("unsupported AX snapshot schema")
        except (ValueError, KeyError, TypeError) as error:
            raise QualificationError(f"{path.name}: invalid AX snapshot ({error})") from error
        return path, tree

    def find(self, label, matcher, *, timeout=36, scroll=False, relaunch_if_springboard=False):
        started = monotonic()
        deadline = started + timeout
        last_error = None
        scrolls = 0
        relaunched = False
        while monotonic() < deadline:
            try:
                path, tree = self.snapshot(label)
            except PlaintextCanaryError:
                raise
            except QualificationError as error:
                last_error = error
                sleep(0.7)
                continue
            front = tree["front"]
            if self.bundle in front and all(app in {self.bundle, "com.apple.InputUI"} for app in front):
                matches = []
                for node in tree["elements"]:
                    if node.get("app") != self.bundle or node.get("ocr") or not node.get("ref"):
                        continue
                    if node.get("covered") or node.get("offscreen"):
                        continue
                    score = matcher(node)
                    if score:
                        matches.append((score, node))
                if matches:
                    best = max(score for score, _ in matches)
                    nodes = {node["ref"]: node for score, node in matches if score == best}
                    if len(nodes) == 1:
                        return next(iter(nodes.values())), path
                    last_error = f"ambiguous AX targets {', '.join(nodes)} in {path.name}"
                elif scroll and scrolls < 5 and monotonic() - started >= 2:
                    # Let a freshly navigated screen settle before moving its scroll viewport.
                    sleep(0.5)
                    self.command(label + "-scroll", "scroll", "down")
                    scrolls += 1
            elif (
                relaunch_if_springboard
                and not relaunched
                and tree["front"][:1] == ["com.apple.springboard"]
                and not tree.get("busy")
                and monotonic() - started >= 25
            ):
                # Re-activate if SpringBoard kept foreground while the cold-boot poster settled.
                relaunched = True
                if self.parlor_launch_time is not None:
                    state = self.app_state("first-launch-state")
                    exit_signal = self.exit_signal(state)
                    if exit_signal:
                        raise QualificationError(f"{label}: first Parlor launch exited due to {exit_signal}")
                try:
                    self.launch(label + "-relaunch")
                except QualificationError as error:
                    last_error = error
            sleep(0.7)
        detail = f" ({last_error})" if last_error else ""
        raise QualificationError(f"{label}: expected foreground AX target never resolved uniquely{detail}")

    def screenshot(self, label, *, require_nonblank=True):
        from PIL import Image

        path = self.path(label, "png")
        self.command(label + "-screenshot", "screenshot", str(path), timeout=20)
        try:
            with Image.open(path, formats=["PNG"]) as image:
                width, height = image.size
                # Ignore the system status and home indicator when checking app content.
                content = image.convert("L").crop((width // 12, height // 10, width * 11 // 12, height * 9 // 10))
                histogram = content.histogram()
                count = sum(histogram)
                darkest = next((i for i, n in enumerate(histogram) if n), 0)
                lightest = next((i for i in range(255, -1, -1) if histogram[i]), 0)
                outliers = count - max(histogram)
                nonblank = width >= 100 and height >= 100 and lightest - darkest >= 16 and outliers >= count * 0.005
        except (OSError, ValueError) as error:
            raise QualificationError(f"{path.name}: invalid PNG ({error})") from error
        self.summary["screenshots"].append({
            "file": path.name,
            "width": width,
            "height": height,
            "nonblank": nonblank,
            "content_luma_range": [darkest, lightest],
        })
        if require_nonblank and not nonblank:
            raise QualificationError(f"{path.name}: screenshot is blank or nearly uniform")
        return path

    def check(self, label, target, *, timeout=36, scroll=False, launch_started=None, relaunch_if_springboard=False):
        with self.timed(label):
            matcher = target.match if isinstance(target, Target) else target
            node, ax = self.find(
                label, matcher, timeout=timeout, scroll=scroll,
                relaunch_if_springboard=relaunch_if_springboard,
            )
            if launch_started is not None:
                self.summary["timings_seconds"]["launch_to_ax"] = elapsed(launch_started)
            # Let the compositor publish the settled frame before taking screenshot evidence.
            if not self.canary_pattern:
                sleep(1.5)
            # A pixel capture cannot be scrubbed reliably if a secure field regresses.
            png = self.screenshot(label) if not self.canary_pattern else None
            checkpoint = {
                "name": label, "ax": ax.name, "png": png.name if png else None,
                "ref": node["ref"], "id": node.get("id"), "label": node.get("label"),
                "value": node.get("value"), "enabled": node.get("enabled", True),
            }
            if self.canary_pattern:
                checkpoint.update(focused=node.get("focused", False), plaintext_canary_occurrences=0)
            self.summary["checkpoints"].append(checkpoint)
        self.save()
        return node

    def tap(self, label, target, *, scroll=False):
        with self.timed(label):
            matcher = target.match if isinstance(target, Target) else target
            for attempt in range(3):
                node, _ = self.find(label, matcher, scroll=scroll)
                try:
                    self.command(label + "-tap", "tap", "@" + node["ref"], "--after", "none")
                    sleep(0.8)
                    return
                except QualificationError as error:
                    stderr_files = sorted(self.evidence.glob(f"*-{label}-tap.stderr.txt"))
                    stderr_text = stderr_files[-1].read_text(encoding="utf-8", errors="replace") if stderr_files else ""
                    if "no element @" in stderr_text and attempt < 2:
                        sleep(0.8)
                        continue
                    raise error

    def type_into(self, label, target, text, *, scroll=False):
        with self.timed(label):
            after = ("--after", "none") if self.canary_pattern else ()
            for attempt in range(3):
                node, _ = self.find(label, target.match, scroll=scroll)
                try:
                    self.command(label + "-type", "type", "--into", "@" + node["ref"], "--clear", *after, text)
                    return
                except QualificationError as error:
                    stderr_files = sorted(self.evidence.glob(f"*-{label}-type.stderr.txt"))
                    stderr_text = stderr_files[-1].read_text(encoding="utf-8", errors="replace") if stderr_files else ""
                    if "ComposeTextInputView" in stderr_text or "the text would land there" in stderr_text:
                        # Compose Multiplatform moves iOS focus to a hidden 0x0 ComposeTextInputView on tap.
                        self.command(label + "-type-focused", "type", "--clear", *after, text)
                        return
                    if (
                        "no element @" in stderr_text
                        or "failed to type into protected field" in stderr_text
                        or "no text field took the focus" in stderr_text
                    ) and attempt < 2:
                        sleep(1.5)
                        continue
                    raise error

    def app_state(self, label):
        path = self.command(label, "app-state", self.bundle, "--json", timeout=20, extension="json")
        response = json.loads(path.read_text(encoding="utf-8"))
        state, = response["apps"]
        if response["schema"] != 1 or response["phone"] != self.phone or state["bundle_id"] != self.bundle:
            raise QualificationError(f"{path.name}: app-state identity mismatch")
        processes = state.get("processes", [])
        if not state["installed"] or state["running"] != bool(processes):
            raise QualificationError(f"{path.name}: inconsistent app-state")
        high_water_marks = []
        samples = []
        for process in processes:
            if type(process["host_pid"]) is not int or process["host_pid"] <= 0:
                raise QualificationError(f"{path.name}: invalid Linux PID in app-state")
            try:
                proc_status = Path(f"/proc/{process['host_pid']}/status").read_text(encoding="ascii", errors="replace")
            except OSError:
                proc_status = ""
            resident_peak = re.search(r"^VmHWM:\s+(\d+)\s+kB$", proc_status, re.MULTILINE)
            if resident_peak:
                high_water_marks.append(int(resident_peak[1]))
            if type(process.get("memory_mb")) in (int, float) and math.isfinite(process["memory_mb"]):
                samples.append(round(process["memory_mb"] * 1024))
        peak = self.summary["peak_app_rss_kib"]
        if high_water_marks:
            self.summary["peak_app_rss_kib"] = max(max(high_water_marks), peak or 0)
            self.summary["peak_app_rss_source"] = "Linux VmHWM, largest app process"
        if samples:
            self.summary["max_sampled_app_rss_kib"] = max(
                max(samples), self.summary.get("max_sampled_app_rss_kib", 0),
            )
        return state

    @staticmethod
    def pids(state):
        return {(process["pid"], process["host_pid"]) for process in state["processes"]}

    def read_kernel(self, name):
        output = self.evidence / name
        try:
            result = subprocess.run(
                ["sudo", "-n", "dmesg"], capture_output=True, check=True, text=True,
                encoding="utf-8", errors="replace", timeout=10,
            )
        except (OSError, subprocess.SubprocessError) as error:
            output.write_text(self.redact(str(error)) + "\n", encoding="utf-8")
            return None
        matches = [line for line in result.stdout.splitlines() if KERNEL_FAULT.search(line)]
        output.write_text(self.redact("".join(line + "\n" for line in matches)), encoding="utf-8")
        return matches

    @staticmethod
    def exit_signal(state):
        how = (state.get("last_exit") or {}).get("how", "")
        match = re.match(r"(SIG[A-Z0-9]+)\b", how) if isinstance(how, str) else None
        return match[1] if match else None

    def parlor_device_roots(self):
        root = Path(self.env["X86SIM_DATA"])
        return [area / f"device-a64-{self.phone}" for area in (root / "var", root)]

    def launch(self, label):
        if self.app != "parlor" or not all(self.env.get(key) for key in ("X86SIM_DATA", "X86SIM_SCRATCH")):
            return self.command(label, "launch", self.bundle, timeout=40)
        if self.parlor_launch_time is None:
            self.parlor_launch_time = time()
        device = next((root for root in self.parlor_device_roots() if (root / "data").is_dir()), None)
        if device is None:
            raise QualificationError("Parlor diagnostic launch could not locate the device data directory")
        folder = device / "data/tmp/x86sim-console"
        folder.mkdir(parents=True, exist_ok=True)
        paths = [folder / f"{label}.{stream}" for stream in ("stdout", "stderr")]
        for path in paths:
            path.touch()
        self.parlor_console_paths.extend(paths)
        return self.command(
            label, "launch", "--oslog",
            "--stdout", f"tmp/x86sim-console/{paths[0].name}",
            "--stderr", f"tmp/x86sim-console/{paths[1].name}",
            self.bundle, timeout=60,
        )

    def collect_parlor_launch_evidence(self):
        output = self.evidence / "parlor-launch"
        output.mkdir(exist_ok=True)
        try:
            state = self.app_state("parlor-exit-state")
        except (QualificationError, OSError, ValueError, KeyError, TypeError) as error:
            self.summary.setdefault("evidence_errors", []).append(str(error))
            state = {}
        signal = self.exit_signal(state)
        self.summary["parlor_launch_signal"] = signal
        if signal:
            self.summary["status"] = "failed"
            self.summary.setdefault("error", f"Parlor exited due to {signal}")
        scratch = Path(self.env["X86SIM_SCRATCH"])
        prefix = Path(self.env.get("A64_DPREFIX") or scratch / f"a64prefix-{self.phone}")
        devices = self.parlor_device_roots()

        def reports():
            return sorted({
                path for root in devices
                for directory in ("DiagnosticReports", "CrashReporter")
                for path in (root / "data/Library/Logs" / directory).glob(f"**/{self.executable}*")
                if path.suffix in (".ips", ".crash") and path.is_file()
                and path.stat().st_mtime >= self.parlor_launch_time
            })

        if signal or not state.get("running"):
            deadline = monotonic() + 15
            while not reports() and monotonic() < deadline:
                sleep(1)

        sources = [(path.name, path) for path in self.parlor_console_paths]
        for root in devices:
            log_dir = root / "data/var/log"
            for pattern in (f"oslog.{self.executable}.*.log", f"x86sim-exit/{self.executable}.*.log"):
                sources.extend((path.name, path) for path in log_dir.glob(pattern))
        for directory in ("x86sim-a64", "x86sim-a64.prev"):
            sources.extend(
                (f"{directory}-{path.name}", path)
                for path in (prefix / "private/var/tmp" / directory).glob(f"{self.executable}.*.log")
            )
        sources.extend(
            ("launcher-boot.log", scratch / f"launcher-boot-{root.name}.log") for root in devices
        )
        logs = []
        for name, path in sources:
            if not path.is_file() or (
                name != "launcher-boot.log" and path.stat().st_mtime < self.parlor_launch_time
            ):
                continue
            with path.open("rb") as source:
                source.seek(max(0, path.stat().st_size - (8 << 20)))
                target = output / name
                target.write_bytes(source.read(8 << 20))
            if name != "launcher-boot.log":
                logs.append(target)

        crash_reports = []
        for index, path in enumerate(reports()):
            target = output / f"{index:02d}-{path.name}"
            shutil.copyfile(path, target)
            crash_reports.append(target)
        if self.summary["status"] == "passed":
            return
        symbolized = self.symbolize_parlor(output, crash_reports, logs)
        if signal and not symbolized:
            # Keep the original launch evidence intact and label this as a reproduction.
            try:
                self.command(
                    "parlor-lldb-reproduction", "debug", self.bundle, "--launch", "--batch",
                    "-o", "process continue", "-o", "thread backtrace all",
                    "-o", "register read pc lr sp", "-o", "disassemble --pc --count 8",
                    "-o", "image list -o -f", timeout=90,
                )
            except QualificationError as error:
                self.summary.setdefault("evidence_errors", []).append(str(error))

    def symbolize_parlor(self, output, reports, logs):
        # Read only app-owned binaries from the verified handoff. Translator frames carry a
        # mapped file offset, while IPS frames carry a virtual offset from the loaded image base.
        images = {}
        binaries = [self.app_bundle / self.executable]
        frameworks = self.app_bundle / "Frameworks"
        binaries.extend(path / path.stem for path in frameworks.glob("*.framework"))
        for binary in binaries:
            if not binary.is_file():
                continue
            headers = subprocess.run(
                ["llvm-objdump-18", "--macho", "--arch=arm64", "--private-headers", str(binary)],
                capture_output=True, text=True, timeout=10, check=True,
            ).stdout
            text = re.search(
                r"segname __TEXT\s+vmaddr (0x[0-9a-f]+)\s+vmsize (0x[0-9a-f]+)\s+"
                r"fileoff (\d+)\s+filesize (\d+)", headers, re.IGNORECASE,
            )
            uuid = re.search(r"\buuid ([0-9a-f-]{36})", headers, re.IGNORECASE)
            if text and uuid:
                images[binary.relative_to(self.app_bundle).as_posix()] = (
                    binary, uuid[1].lower(), *(int(value, 0) for value in text.groups()),
                )

        fault_disassembled = False
        with (output / "symbolication.txt").open("w", encoding="utf-8") as stream:
            def frame(image, runtime_base, address, site, *, fault=False):
                nonlocal fault_disassembled
                binary, uuid, text_vm, _, _, _ = image
                print(f"{site} {binary.name} uuid={uuid} load={runtime_base:#x} "
                      f"slide={runtime_base - text_vm:#x} vmaddr={address:#x}", file=stream)
                commands = [["llvm-symbolizer-18", "--default-arch=arm64", f"--obj={binary}",
                             "--demangle", "--inlines", hex(address)]]
                if fault:
                    commands.append(["llvm-objdump-18", "--disassemble",
                                     f"--start-address={address:#x}", f"--stop-address={address + 4:#x}",
                                     str(binary)])
                for command in commands:
                    result = subprocess.run(command, capture_output=True, text=True, timeout=10, check=False)
                    stream.write(result.stdout + result.stderr)
                    if fault and command[0] == "llvm-objdump-18" and result.returncode == 0:
                        fault_disassembled |= bool(re.search(rf"\b0*{address:x}\s*:", result.stdout, re.I))

            for report in reports:
                if report.suffix != ".ips":
                    continue
                try:
                    raw = report.read_text(encoding="utf-8")
                    decoder = json.JSONDecoder()
                    body, end = decoder.raw_decode(raw.lstrip())
                    if "usedImages" not in body:
                        body = json.loads(raw.lstrip()[end:])
                    used = body["usedImages"]
                    crashed = body["threads"][body["faultingThread"]]["frames"]
                    for index, entry in enumerate(crashed):
                        loaded = used[entry["imageIndex"]]
                        image = next((im for im in images.values()
                                      if im[1] == loaded.get("uuid", "").lower()), None)
                        if image is None:
                            print(f"{report.name} frame {index}: {loaded.get('name')} "
                                  f"+{entry['imageOffset']:#x} base={loaded['base']:#x} "
                                  f"symbol={entry.get('symbol', '?')}", file=stream)
                            continue
                        frame(image, loaded["base"], image[2] + entry["imageOffset"],
                              f"{report.name} frame {index}", fault=index == 0)
                except (KeyError, IndexError, TypeError, ValueError) as error:
                    print(f"{report.name}: {error}", file=stream)

            for log in logs:
                if log.suffix not in (".stderr", ".log"):
                    continue
                for line in log.read_text(encoding="utf-8", errors="replace").splitlines():
                    if "arm64host:" in line and ("guest exception" in line or "guest fault at pc" in line):
                        print(f"{log.name}: {line}", file=stream)
                    match = re.search(
                        r"arm64host:\s+(?:(?:guest exception .*? at pc|guest fault at pc) "
                        r"|(?:#\d+|lr)\s+)(0x[0-9a-f]+)\s+(/.+?)\+(0x[0-9a-f]+)(?:\s|$)", line,
                    )
                    if not match:
                        continue
                    pc, path, offset = match.groups()
                    for relative, image in images.items():
                        if not path.endswith(f"/{self.app_bundle.name}/{relative}"):
                            continue
                        _, _, vmaddr, _, fileoff, size = image
                        delta = int(offset, 16) - fileoff
                        if 0 <= delta < size:
                            fault = " at pc " in line
                            frame(image, int(pc, 16) - delta, vmaddr + delta,
                                  log.name, fault=fault)
            if not fault_disassembled:
                print("No faulting instruction was recovered from an app-owned Mach-O.", file=stream)
        return fault_disassembled

    def collect_diagnostics(self):
        check = self.summary["crash_fault_check"]
        kernel_after = self.read_kernel("kernel-faults-after.txt")
        faults = [line for line in kernel_after or [] if line not in (self.kernel_before or [])]
        check["kernel_checked"] = kernel_after is not None and self.kernel_before is not None
        check["new_kernel_fault_lines"] = len(faults) if check["kernel_checked"] else None

        logs = set()
        device_reports = set()
        for variable in ("X86SIM_DATA", "X86SIM_CACHE", "X86SIM_CI_DIR", "XDG_RUNTIME_DIR"):
            value = self.env.get(variable)
            if value:
                root = Path(value)
                for area in (root, root / "var", root / "appimage" / "usr" / "share" / "x86sim" / "var"):
                    logs.update(area.glob("mtlvk*.log"))
                    logs.update(area.glob("run-a64*/mtlvk*.log"))
                    device = area / f"device-a64-{self.phone}" / "data" / "Library" / "Logs"
                    for directory in ("DiagnosticReports", "CrashReporter"):
                        for suffix in (".ips", ".crash"):
                            device_reports.update((device / directory).glob(f"{self.executable}*{suffix}"))

        renderer_faults = []
        copied_logs = []
        for log in sorted(logs):
            if not log.is_file():
                continue
            output = self.path("renderer", "log")
            with log.open("rb") as source:
                source.seek(max(0, log.stat().st_size - (4 << 20)))
                data = source.read(4 << 20)
            text = data.decode("utf-8", errors="replace")
            if self.canary_pattern:
                output.write_text(self.redact(text), encoding="utf-8")
            else:
                output.write_bytes(data)
            copied_logs.append(output.name)
            renderer_faults.extend(f"{output.name}: {line}" for line in text.splitlines() if RENDERER_FAULT.search(line))
        check["renderer_logs"] = copied_logs
        check["renderer_log_available"] = bool(copied_logs)
        check["renderer_fault_lines"] = len(renderer_faults)
        (self.evidence / "renderer-and-kernel-faults.txt").write_text(
            self.redact("".join(line + "\n" for line in faults + renderer_faults)), encoding="utf-8",
        )

        reports = [report for report in sorted(device_reports) if report.is_file()]
        check["crash_report_count"] = len(reports)
        check["crash_reports"] = []
        if not self.canary_pattern:
            for report in reports:
                output = self.path("app-crash", report.suffix.lstrip("."))
                shutil.copyfile(report, output)
                check["crash_reports"].append(output.name)

        check["app_running"] = None
        check["app_process_unchanged"] = None
        failure = None
        if self.launch_attempted:
            try:
                final_state = self.app_state("app-state-final")
                check["app_running"] = final_state["running"]
                check["app_last_exit"] = final_state.get("last_exit")
                reference = self.relaunch_state or self.initial_state
                if reference:
                    check["app_process_unchanged"] = self.pids(reference) == self.pids(final_state)
                unexpected_exit = final_state.get("last_exit") not in (None, self.expected_last_exit)
                if not final_state["running"] or unexpected_exit or check["app_process_unchanged"] is False:
                    failure = "the app exited or changed process during the journey"
            except (QualificationError, OSError, ValueError, KeyError, TypeError) as error:
                failure = f"final app state unavailable: {error}"

        if renderer_faults or check["new_kernel_fault_lines"] or reports:
            failure = "app crash or simulator renderer/kernel fault observed"
        if failure:
            check["status"] = "failed"
            raise QualificationError(failure)
        check["status"] = "passed" if self.initial_state and check["kernel_checked"] else "incomplete"

    def run(self, args):
        self.save()
        try:
            with (args.app_bundle / "Info.plist").open("rb") as info:
                plist = plistlib.load(info)
            if plist["CFBundleIdentifier"] != self.bundle:
                raise QualificationError("The supplied simulator app has the wrong bundle identifier")
            self.executable = plist["CFBundleExecutable"]
            if not re.fullmatch(r"[A-Za-z0-9_. -]+", self.executable):
                raise QualificationError("The app executable has an unsupported name")
            receipt = self.evidence / "build-receipt.json"
            if receipt.is_file():
                self.summary["timings_seconds"]["build"] = json.loads(receipt.read_text(encoding="utf-8"))["build_seconds"]

            self.kernel_before = self.read_kernel("kernel-faults-before.txt")
            if args.fresh_boot:
                self.boot_attempted = True
                self.command("device-create", "device", "create", "--model", "iPhone 17 Pro", self.phone,
                             device=False, timeout=60)
                self.command("device-fidelity", "fidelity", self.phone, "fast", device=False)
                with self.timed("boot"):
                    self.command("device-start", "start", self.phone, "--wait", "120", device=False, timeout=300)
                    self.command("device-home", "wait", "home", "600", timeout=620)

            with self.timed("install"):
                self.command("install", "install", str(args.app_bundle), timeout=180)
            apps = self.command("listapps", "listapps", "--json", timeout=35, extension="json")
            listed = json.loads(apps.read_text(encoding="utf-8"))
            app_map = listed.get("apps") if isinstance(listed, dict) and isinstance(listed.get("apps"), dict) else listed
            if not isinstance(app_map, dict) or self.bundle not in app_map:
                raise QualificationError("The pinned bundle ID is missing from listapps")

            launch_started = monotonic()
            self.launch_attempted = True
            with self.timed("launch_command"):
                self.launch("launch")
            marker = Target(identifier=LAUNCH_MARKERS[self.app])
            if self.app == "nativecmpkit":
                marker = field("Search components", identifier="home.search")
            elif self.app == "kira":
                onboard_root = Target(identifier="onboarding.root")
                chat_input = field("Message Kira", identifier="chat.composer.input")
                marker = lambda node: onboard_root.match(node) or chat_input.match(node)
            launch_label = {"veyra": "home", "kira": "launch-ready"}.get(self.app, "launch-ready")
            self.check(
                launch_label, marker, timeout=120, launch_started=launch_started,
                relaunch_if_springboard=True,
            )
            self.initial_state = self.app_state("app-state-ready")
            if not self.initial_state["running"]:
                raise QualificationError("The app exited after producing its initial AX tree")

            with self.timed("interactions"):
                getattr(self, self.app)()
            self.summary["status"] = "passed"
        except (QualificationError, OSError, ValueError, KeyError, TypeError, ImportError) as error:
            self.summary["status"] = "failed"
            self.summary["error"] = self.redact(str(error))
        finally:
            if self.summary["status"] != "passed" and (self.boot_attempted or self.launch_attempted):
                captures = [lambda: self.snapshot("failure")]
                if not self.canary_pattern:
                    captures.append(lambda: self.screenshot("failure", require_nonblank=False))
                for capture in captures:
                    try:
                        capture()
                    except (QualificationError, OSError, ValueError, ImportError) as error:
                        self.summary.setdefault("evidence_errors", []).append(self.redact(str(error)))
            try:
                self.collect_diagnostics()
            except (QualificationError, OSError, ValueError, KeyError, TypeError) as error:
                self.summary["status"] = "failed"
                self.summary["diagnostics_error"] = self.redact(str(error))
            if self.parlor_launch_time is not None:
                try:
                    self.collect_parlor_launch_evidence()
                except (QualificationError, OSError, subprocess.SubprocessError, ValueError, KeyError, TypeError) as error:
                    self.summary.setdefault("evidence_errors", []).append(str(error))
            self.summary["timings_seconds"]["total"] = elapsed(self.started)
            self.save()
        if self.summary["status"] != "passed":
            print(self.summary.get("error", self.summary.get("diagnostics_error", "Qualification failed")))
            return 1
        print(f"{self.app}: qualification passed ({self.evidence / 'summary.json'})")
        return 0

    def parlor(self):
        self.tap("open-last-light", control(
            "Play Last Light", "Open Last Light and choose local or nearby play", "Last Light",
        ), scroll=True)
        self.check("last-light-mode-picker", Target((
            "Pass and Play", "Start a pass-and-play session on this device.",
        )), scroll=True)
        self.tap("choose-pass-and-play", control("Start a pass-and-play session on this device.", "Pass and Play"), scroll=True)
        self.check("pass-and-play-setup", Target(("Gather around one device",)))
        self.tap("add-player", control("Add a player"), scroll=True)
        player = field("Player 3")
        self.check("third-player-added", player)
        self.type_into("type-player-name", player, SYNTHETIC_PLAYER)
        self.check("player-name-entered", lambda node: (
            node.get("role") in player.roles and node.get("value") == SYNTHETIC_PLAYER
        ))
        self.command("dismiss-player-keyboard", "key", "return")
        self.tap("back-to-games", control("Back to games"), scroll=True)

        self.tap("open-whodunit", control(
            "Open Whodunit", "Open Whodunit and pick how you want to play.", "Whodunit",
        ), scroll=True)
        self.tap("join-whodunit", control("Enter the host's room code to join their table.", "Join a Room"), scroll=True)

        # Whodunit gates the room form behind a local-network explainer and a seat name.
        # The journey ends at the empty room form before making a discovery request.
        gate = control("Continue", "Continue and retry the real local-network operation.")
        name = field("Your name")
        node, _ = self.find("join-entry", lambda item: gate.match(item) or name.match(item))
        if gate.match(node):
            self.tap("continue-to-join-name", gate)
        self.type_into("type-join-seat-name", name, SYNTHETIC_PLAYER)
        self.check("join-seat-name-entered", lambda item: (
            item.get("role") in name.roles and item.get("value") == SYNTHETIC_PLAYER
        ))
        self.tap("continue-to-room-code", control(
            "Continue to Code", "Save your name and continue to enter a room code.",
        ), scroll=True)

        room = field("Room code")
        self.check("empty-room-code", lambda item: room.match(item) if item.get("value") in (None, "", "Room code") else 0)
        self.check("find-room-disabled", control(
            "Find the room", "Connect to the host using the entered room code.", enabled=False,
        ))

    def nativecmpkit(self):
        search = field("Search components", identifier="home.search")
        self.type_into("search-for-bottom-sheet", search, "Adaptive Bottom Sheet")
        self.tap("open-bottom-sheet-demo", Target(("Adaptive Bottom Sheet",), "home.entry.BottomSheet"))
        self.check("bottom-sheet-initial-count", Target(("Sheet dismissals: 0",)))
        self.tap("show-bottom-sheet", control("Show Bottom Sheet"))
        self.check("bottom-sheet-presented", control("Close"))
        self.tap("close-bottom-sheet", control("Close"))
        self.check("bottom-sheet-dismissed-once", Target(("Sheet dismissals: 1",)))

        self.tap("back-to-components", control("Back"))
        self.type_into("search-for-web-view", search, "Web View")
        self.tap("open-web-view", Target(("Web View",), "home.entry.WebView"))
        self.tap("load-second-page", control("Load second HTML page"))
        self.check("second-page-loaded", Target(("Second deterministic page",)))
        self.tap("evaluate-javascript-title", control("Evaluate JavaScript title"))
        self.check(
            "javascript-title-and-visible-heading",
            lambda node: (
                2
                if node.get("role") == "text"
                and f"js: {normalized(SECOND_PAGE)}" in normalized(node.get("label"))
                else 0
            ),
        )

    def check_masked_input(self, label, target, secret):
        self.type_into(label, target, secret, scroll=True)
        self.check(label + "-focused", lambda node: target.match(node) if node.get("focused") is True else 0)
        self.tap(label + "-dismiss-keyboard", control("Done", identifier="nav.dismissKeyboard"))
        self.check(label + "-blurred", lambda node: target.match(node) if not node.get("focused") else 0)

    def passvault(self):
        master, password = self.canaries
        title = "QA Login"
        username = "qa@example.invalid"
        back = control("Back", "Go back", identifier="nav.back")
        row = Target((title,), roles=("button", "cell"))

        def credential_row(node):
            return 2 if (node.get("id") or "").startswith("vault.row.") else row.match(node)

        def check_detail(prefix):
            self.check(prefix + "-title", Target((title,), roles=("heading", "text")))
            self.check(prefix + "-username", Target((username,)), scroll=True)
            self.check(prefix + "-masked-password", Target(("Password is hidden",)), scroll=True)

        self.tap("get-started", control("Get Started", identifier="onboard.next"))
        self.check_masked_input("master-passphrase", password_field("Master password", identifier="onboard.password"), master)
        self.tap("continue-to-confirmation", control("Continue", identifier="onboard.next"), scroll=True)
        self.check_masked_input(
            "confirm-master-passphrase",
            password_field("Confirm master password", identifier="onboard.confirmPassword"),
            master,
        )
        self.tap("create-encrypted-vault", control("Create Encrypted Vault", identifier="onboard.next"), scroll=True)
        self.tap("continue-to-vault", control("Continue", identifier="onboard.finish"), scroll=True)

        add = control("Add Credential", identifier="vault.create")
        # The empty state and the dock can expose the same action. Use the upper button.
        self.tap("add-credential", lambda node: 1 / (1 + max(0, node["frame"][1])) if add.match(node) else 0)
        self.type_into("credential-title", field("Title", identifier="credential.title"), title, scroll=True)
        self.type_into("credential-username", field("Username", identifier="credential.username"), username, scroll=True)
        self.check_masked_input(
            "credential-password", password_field("Password", identifier="credential.password"), password,
        )
        self.tap("save-credential", control("Save", identifier="credential.save"))
        self.find("credential-saved", Target(("Edit credential", "Edit"), identifier="credential.edit").match)
        self.tap("return-to-vault-after-save", back)
        self.tap("open-credential-row", credential_row, scroll=True)
        check_detail("saved-credential")

        self.tap("back-to-vault", back)
        self.tap("lock-vault", control("Lock Vault", "Lock", identifier="nav.lock"))
        self.check_masked_input("unlock-passphrase", password_field("Master password", identifier="unlock.password"), master)
        self.tap("unlock-vault", control("Unlock Vault", "Unlock", identifier="unlock.submit"))
        self.tap("reopen-credential-row", credential_row, scroll=True)
        check_detail("unlocked-credential")

    def veyra(self):
        playlist = "QA Offline Playlist"
        library = Target(("Library",), "nav-LIBRARY", ("button", "tab"), True)
        row = Target((playlist,), roles=("button", "cell"))

        def playlist_row(node):
            return 2 if (node.get("id") or "").startswith("playlist-row-") else row.match(node)

        def body_playlist_heading(node):
            if node.get("role") not in ("heading", "text") or normalized(node.get("label")) != normalized(playlist):
                return 0
            frame = node.get("frame") or [0, 0, 0, 0]
            return 2 if frame[1] >= 100 else 1

        # Create playlist from Home's Compose card (which reports a valid on-screen AX frame).
        self.tap("new-playlist", control("New playlist", identifier="home-new-playlist"), scroll=True)
        self.type_into("playlist-name", field("Playlist name", identifier="playlist-name"), playlist)
        self.tap("save-playlist", control("Create", "Save", identifier="playlist-save"))
        self.check("playlist-detail", body_playlist_heading)
        self.check("playlist-empty", Target(("This playlist is empty",)), scroll=True)
        self.tap("return-from-playlist", control("Back", identifier="header-back"))

        self.tap("open-search", control("Search", identifier="home-search"))
        self.tap("open-podcasts-from-search", control("Podcasts", identifier="search-explore-podcasts"), scroll=True)
        self.check("podcasts", Target(("Find Podcasts", "Add RSS Feed"), "podcasts-screen"))
        self.tap("open-library", library)
        self.check("library-screen", Target(("Library",), roles=("heading",)))
        self.tap("reopen-playlist-row", playlist_row, scroll=True)
        self.check("reopened-playlist-detail", body_playlist_heading)
        self.check("reopened-playlist-empty", Target(("This playlist is empty",)), scroll=True)

    def kira(self):
        # Kira may open either to onboarding or directly to the main Chat shell.
        _, initial_tree = self.snapshot("kira-initial-state")
        texts = " ".join(str(e.get("label") or "") for e in initial_tree.get("elements", []))
        if "secure key storage is locked or unavailable" in texts.casefold():
            self.summary["keychain_notice"] = (
                "Kira reported iOS secure key storage locked/unavailable on x86Sim; "
                "chat shell remained interactive"
            )
        if any(e.get("id") == "onboarding.root" for e in initial_tree.get("elements", [])):
            next_page = control("Continue", identifier="onboarding.next")
            self.tap("onboarding-continue-from-welcome", next_page, scroll=True)
            self.check("onboarding-privacy", Target(("Private by default",)))
            self.tap("onboarding-continue-from-privacy", next_page, scroll=True)
            self.check("onboarding-models", Target(("Bring your models",)))
            self.tap("skip-model-setup", control("Skip for now", "Skip", identifier="onboarding.skip"), scroll=True)

        for tab_name, aliases in (
            ("chats", ("Chats", "Chat")),
            ("memory", ("Memory",)),
            ("agents", ("Agents", "Machines")),
            ("inbox", ("Inbox",)),
        ):
            self.check("shell-" + tab_name, Target(aliases, "nav." + tab_name))

        # Verify navigation across top-level tabs and return to Chats.
        self.tap("open-memory-tab", control("Memory", identifier="nav.memory"))
        self.tap("open-agents-tab", control("Agents", "Machines", identifier="nav.agents"))
        self.tap("open-chats-tab", control("Chats", "Chat", identifier="nav.chats"))
        self.check("chats-composer", field("Message Kira", identifier="chat.composer.input"))

        # Check More options menu and theme toggle if exposed.
        more = control("More options", "More Options", identifier="shell.more")
        self.tap("open-more-menu", more)
        _, menu_tree = self.snapshot("more-menu-open")
        actions = Target(("Light Mode", "Dark Mode"), "shell.theme")
        theme_matches = [e for e in menu_tree.get("elements", []) if e.get("app") == self.bundle and actions.match(e)]
        reverse = None
        if theme_matches:
            current = theme_matches[0]
            light_mode = Target(("Light Mode",))
            dark_mode = Target(("Dark Mode",))
            if light_mode.match(current):
                action, reverse = light_mode, dark_mode
            elif dark_mode.match(current):
                action, reverse = dark_mode, light_mode
            if reverse is not None:
                self.tap("toggle-theme", action)
                sleep(2.5)
                self.tap("reopen-more-menu", more)
                sleep(1.0)
                try:
                    self.check("theme-action-reversed", reverse, timeout=15)
                except QualificationError:
                    self.tap("reopen-more-menu-retry", more)
                    sleep(1.0)
                    self.check("theme-action-reversed", reverse)

        before = self.app_state("app-state-before-terminate")
        if not before["running"] or before.get("last_exit") or self.pids(before) != self.pids(self.initial_state):
            raise QualificationError("Kira exited or changed process before the planned relaunch")
        self.command("terminate", "terminate", self.bundle, timeout=55)
        deadline = monotonic() + 20
        while True:
            stopped = self.app_state("app-state-terminated")
            if not stopped["running"]:
                break
            if monotonic() >= deadline:
                raise QualificationError("Kira was still running after termination")
            sleep(0.7)
        self.expected_last_exit = stopped.get("last_exit")

        self.command("relaunch", "launch", self.bundle, timeout=40)
        self.check("relaunch-ready", more, timeout=120, relaunch_if_springboard=True)
        self.relaunch_state = self.app_state("app-state-relaunched")
        if not self.relaunch_state["running"] or self.pids(before) == self.pids(self.relaunch_state):
            raise QualificationError("Kira did not start a new process after termination")
        if reverse is not None:
            self.tap("open-more-menu-after-relaunch", more)
            self.check("theme-persisted-after-relaunch", reverse)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("app", choices=BUNDLES)
    parser.add_argument("--phone", required=True)
    parser.add_argument("--fresh-boot", action="store_true", help="Create and boot a fresh iPhone 17 Pro")
    parser.add_argument("--app-bundle", required=True, type=Path)
    parser.add_argument("--evidence", required=True, type=Path)
    parser.add_argument("--x86sim", default="x86sim")
    args = parser.parse_args()
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,127}", args.phone):
        parser.error("--phone must be a device name")
    args.app_bundle = args.app_bundle.resolve()
    args.evidence = args.evidence.resolve()
    return Journey(args).run(args)


if __name__ == "__main__":
    raise SystemExit(main())
