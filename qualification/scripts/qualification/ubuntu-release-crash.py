"""Capture and replay the Ubuntu original-host Release crash contract."""

import copy
import hashlib
import json
from pathlib import Path
import re
import shutil
import struct
import subprocess
import sys
from time import monotonic, sleep
import uuid

from qualification_macho import ContractError, image_uuid, load_commands, require, unpack

APP = "QualificationReleaseCrash"
BUNDLE = "org.ioslinuxqualification.releasecrash"
FRAMEWORK = "CrashWitness"
SOURCE = APP + ".swift"
DSYM = APP + ".app.dSYM"
DWARF = f"{DSYM}/Contents/Resources/DWARF/{APP}"
METADATA = "capture-v1.json"
FILES = (APP, FRAMEWORK, SOURCE, DWARF, f"{DSYM}/Contents/Info.plist", "fixture.ips", METADATA)
LEGACY_FILES = ("Qualification", "fixture.ips")
REPORT = struct.Struct("<7Q16sQ16s")
EXPECTED_SIGNALS = {"SIGBUS": 10, "SIGSEGV": 11}
EXCEPTIONS = [{"type": "EXC_BAD_ACCESS", "signal": name} for name in EXPECTED_SIGNALS]


class UUIDMismatch(ContractError):
    pass


class SelectorMismatch(ContractError):
    pass


def write_json(path, value):
    path.write_text(json.dumps(value, indent=2) + "\n")


def command(*args, timeout=35):
    return subprocess.run(args, check=True, text=True, capture_output=True, timeout=timeout).stdout


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def select(digest_actual, digest_expected):
    if digest_actual != digest_expected:
        raise SelectorMismatch("selected fixture manifest digest mismatch")


def verify_input(handoff, expected, evidence):
    handoff = handoff.resolve()
    manifest = handoff / "inputs.sha256"
    require(manifest.is_file() and not manifest.is_symlink(), "regular archive manifest")
    actual = digest(manifest)
    select(actual, expected)
    wrong = ("1" if actual[0] == "0" else "0") + actual[1:]
    try:
        select(actual, wrong)
    except SelectorMismatch as error:
        (evidence / "wrong-selector.txt").write_text(str(error) + "\n")
    else:
        raise ContractError("wrong manifest selector was accepted")
    # Validate the allowlist before reading any declared files, including for legacy Apple archives.
    entries = {}
    for line in manifest.read_text().splitlines():
        entry = re.fullmatch(r"([0-9a-f]{64})  (.+)", line)
        require(entry is not None and entry[2] not in entries, "valid, unique manifest entry")
        entries[entry[2]] = entry[1]
    require(set(entries) in (set(FILES), set(LEGACY_FILES)), "recognized crash archive file set")
    for name, expected_hash in entries.items():
        path = handoff / name
        require(path.is_file() and path.resolve() == path, "archive members must be regular files within the handoff")
        require(digest(path) == expected_hash, f"archive digest mismatch: {name}")
    (evidence / "receipt.txt").write_text(manifest.read_text())
    print("ubuntu-v1" if METADATA in entries else "macos-reference")


def macho(binary, kind):
    data = binary.read_bytes()
    text = []
    platforms = []
    for cmd, size, offset in load_commands(data, kind):
        if cmd == 0x32:  # LC_BUILD_VERSION
            require(size >= 24, "LC_BUILD_VERSION size")
            platforms.append(unpack("<I", data, offset + 8)[0])
        if cmd == 0x19 and data[offset + 8:offset + 24].rstrip(b"\0") == b"__TEXT":
            require(size >= 72, "LC_SEGMENT_64 size")
            address, length, file_offset = unpack("<QQQ", data, offset + 24)
            require(file_offset == 0 and length > 0, "file-backed __TEXT image base")
            text.append((address, length))
    require(platforms == [7] and len(text) == 1, "thin ARM64 iOS Simulator image")
    identifier, _ = image_uuid(binary, kind)
    return str(uuid.UUID(bytes=identifier)), *text[0]


def validate_build(product, receipt):
    app_uuid, _, _ = macho(product / APP, 2)
    framework_uuid, _, _ = macho(product / f"Frameworks/{FRAMEWORK}.framework/{FRAMEWORK}", 6)
    dwarf_uuid, _ = image_uuid(product.parent / DWARF, 0xA)
    require(uuid.UUID(app_uuid).bytes == dwarf_uuid, "native Release dSYM UUID")
    require(receipt["schemaVersion"] == 2 and receipt["product"] == APP and receipt["bundleID"] == BUNDLE
            and receipt["destination"]["platform"] == "iPhoneSimulator"
            and receipt["dSYMBundleName"] == DSYM
            and [Path(source).name for source in receipt["hostSources"]] == [SOURCE],
            "native original-host Release receipt")
    require([entry["uuid"].lower() for entry in receipt["hostMachOUUIDs"]] == [app_uuid],
            "native receipt app UUID")
    framework, = receipt["frameworks"]
    require(framework["name"] == FRAMEWORK and framework["embedded"] is True
            and framework["linkage"] == "dynamic"
            and [entry["uuid"].lower() for entry in framework["machOUUIDs"]] == [framework_uuid],
            "native receipt embedded framework UUID")


def expected_line(source):
    lines = [number for number, line in enumerate(source.read_text().splitlines(), 1)
             if line.strip() == "return address.pointee // qualification-crash-site"]
    require(len(lines) == 1, "unique explicit Swift crash site")
    return lines[0]


def capture(device, product, project, handoff, provenance, evidence):
    receipt = json.loads((project / "release.json").read_text())
    validate_build(product, receipt)
    sim = ("x86sim", "--phone", device)

    def state():
        reply = json.loads(command(*sim, "app-state", BUNDLE, "--json"))
        app, = reply["apps"]
        require(reply["schema"] == 1 and reply["phone"] == device and app["bundle_id"] == BUNDLE
                and app["installed"], "x86Sim installed the requested fixture on the requested guest")
        return app

    command(*sim, "install", product, timeout=150)
    installed = Path(command(*sim, "get_app_container", BUNDLE, "app").strip())
    data = Path(command(*sim, "get_app_container", BUNDLE, "data").strip())
    for name in (APP, f"Frameworks/{FRAMEWORK}.framework/{FRAMEWORK}"):
        require(digest(installed / name) == digest(product / name), "guest executable differs from Release build")
    raw = data / "tmp/qualification-crash.raw"
    before = state()
    require(not before["running"] and not raw.exists(), "fresh crash fixture and data container")
    launch = command(*sim, "launch", BUNDLE, "--qualification-intentional-crash", timeout=65)
    pids = re.findall(rf"^{re.escape(BUNDLE)}: ([1-9][0-9]*)$", launch, re.M)
    require(len(pids) == 1, "guest launch produced the fixture PID")
    pid = int(pids[0])
    write_json(evidence / "capture-status.json", {"guest_pid": pid, "stage": "launched"})
    exit_signal = None
    deadline = monotonic() + 90
    while monotonic() < deadline:
        after = state()
        exit_report = after.get("last_exit") or {}
        if not after["running"] and exit_report and exit_report != before.get("last_exit"):
            exit_signal = exit_report.get("how")
            write_json(evidence / "capture-status.json", {
                "guest_pid": pid, "stage": "exited", "signal": exit_signal,
            })
            require(exit_signal in EXPECTED_SIGNALS, f"guest exited with unexpected signal {exit_signal!r}")
            if raw.is_file() and raw.stat().st_size == REPORT.size:
                break
        sleep(1)
    else:
        raise ContractError("no complete fault report for the launched fixture and fatal guest exit")

    schema, reported_pid, signal, pc, fault, page, app_base, app_uuid, fw_base, fw_uuid = REPORT.unpack(raw.read_bytes())
    require(schema == 1 and reported_pid == pid and signal == EXPECTED_SIGNALS[exit_signal] and fault == page != 0,
            "fault context matched the launched PID, EXC_BAD_ACCESS signal and the protected page")
    require(app_base > 0 and fw_base > 0 and fw_base != app_base and pc >= app_base,
            "runtime image bases and instruction address")

    handoff.mkdir()
    shutil.copyfile(product / APP, handoff / APP)
    shutil.copyfile(product / f"Frameworks/{FRAMEWORK}.framework/{FRAMEWORK}", handoff / FRAMEWORK)
    shutil.copyfile(project / SOURCE, handoff / SOURCE)
    for name in (DWARF, f"{DSYM}/Contents/Info.plist"):
        (handoff / name).parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(product.parent / name, handoff / name)

    header = {"app_name": APP, "bundleID": BUNDLE}
    sanitized = {
        "faultingThread": 0,
        "threads": [{"frames": [{"imageIndex": 0, "imageOffset": pc - app_base}]}],
        "usedImages": [
            {"name": APP, "uuid": str(uuid.UUID(bytes=app_uuid))},
            {"name": FRAMEWORK, "uuid": str(uuid.UUID(bytes=fw_uuid))},
        ],
        "exception": {"type": "EXC_BAD_ACCESS", "signal": exit_signal},
    }
    (handoff / "fixture.ips").write_text(json.dumps(header) + "\n" + json.dumps(sanitized) + "\n")
    metadata = json.loads(provenance.read_text()) | {
        "schema": 1, "configuration": "release", "target": "arm64-apple-ios-simulator",
        "capture": "guest-sigaction", "source": SOURCE, "expected_line": expected_line(project / SOURCE),
    }
    write_json(handoff / METADATA, metadata)
    (handoff / "inputs.sha256").write_text("".join(f"{digest(handoff / name)}  {name}\n" for name in FILES))


def report_address(body, app_uuid, framework_uuid, preferred_base, text_size):
    require(body["exception"] in EXCEPTIONS, "unexpected crash exception")
    app, framework = body["usedImages"]
    require(app["name"] == APP and framework["name"] == FRAMEWORK, "crash-report image names")
    for image, expected in ((app, app_uuid), (framework, framework_uuid)):
        reported = uuid.UUID(image["uuid"])
        if reported != uuid.UUID(expected):
            raise UUIDMismatch(f"crash-report image UUID mismatch for {image['name']}: {reported} != {expected}")
    require(body["faultingThread"] == 0, "sanitized faulting thread")
    thread, = body["threads"]
    frame, = thread["frames"]
    offset = frame["imageOffset"]
    require(frame["imageIndex"] == 0 and type(offset) is int and 0 < offset < text_size and offset % 4 == 0,
            "faulting PC belongs to the app __TEXT image")
    return preferred_base + offset


def analyze(handoff, evidence):
    app_uuid, base, size = macho(handoff / APP, 2)
    framework_uuid, _, _ = macho(handoff / FRAMEWORK, 6)
    dwarf = handoff / DWARF
    dwarf_uuid, _ = image_uuid(dwarf, 0xA)
    require(uuid.UUID(app_uuid).bytes == dwarf_uuid, "app and dSYM UUID mismatch")

    header, body = map(json.loads, (handoff / "fixture.ips").read_text().split("\n", 1))
    require(header == {"app_name": APP, "bundleID": BUNDLE}, "sanitized crash header")
    address = report_address(body, app_uuid, framework_uuid, base, size)
    metadata = json.loads((handoff / METADATA).read_text())
    line_number = expected_line(handoff / SOURCE)
    require(metadata["schema"] == 1 and metadata["source"] == SOURCE and metadata["expected_line"] == line_number,
            "versioned expected Swift crash line")
    frames = json.loads(command("llvm-symbolizer-18", "--output-style=JSON", "--inlines",
                                "--obj", dwarf, hex(address)))
    result, = frames
    symbols = result["Symbol"]
    write_json(evidence / "symbolizer-frames.json", {
        "link_address": hex(address),
        "image_offset": body["threads"][0]["frames"][0]["imageOffset"],
        "expected_file": SOURCE,
        "expected_line": line_number,
        "symbols": symbols,
    })
    def demangle_swift(name):
        if name.startswith("$s") and shutil.which("swift"):
            return command("swift", "demangle", "--compact", name).strip()
        return name

    # Swift word-substitution mangles "qualificationIntentionalCrash" in module
    # "QualificationReleaseCrash" to "$s25QualificationReleaseCrash024qualificationIntentionalC0ys6UInt64VSPyADGF".
    mangled_crash = "$s25QualificationReleaseCrash024qualificationIntentionalC0ys6UInt64VSPyADGF"
    matched = []
    for frame in symbols:
        demangled = demangle_swift(frame["FunctionName"])
        if (("qualificationIntentionalCrash" in demangled or frame["FunctionName"] == mangled_crash)
                and Path(frame["FileName"]).name == SOURCE
                and frame["Line"] == line_number):
            matched.append((frame, demangled))
    require(len(matched) >= 1,
            f"faulting PC {hex(address)} did not resolve to {SOURCE}:{line_number}; got {symbols!r}")
    frame, function = matched[0]

    for index, image in enumerate((APP, FRAMEWORK)):
        wrong = copy.deepcopy(body)
        wrong_uuid = uuid.UUID(int=uuid.UUID(body["usedImages"][index]["uuid"]).int ^ 1)
        wrong["usedImages"][index]["uuid"] = str(wrong_uuid)
        try:
            report_address(wrong, app_uuid, framework_uuid, base, size)
        except UUIDMismatch as error:
            (evidence / f"wrong-uuid-{image}.txt").write_text(str(error) + "\n")
        else:
            raise ContractError(f"wrong crash-report UUID was accepted for {image}")

    write_json(evidence / "release-crash-proof.json", {
        "capture": metadata,
        "images": {APP: app_uuid, FRAMEWORK: framework_uuid},
        "dsym_uuid": str(uuid.UUID(bytes=dwarf_uuid)),
        "image_offset": body["threads"][0]["frames"][0]["imageOffset"],
        "link_address": hex(address), "function": function, "file": SOURCE, "line": line_number,
        "exception": body["exception"], "wrong_app_uuid": "rejected", "wrong_framework_uuid": "rejected",
    })


if __name__ == "__main__":
    try:
        stage, *args = sys.argv[1:]
        if stage == "capture":
            capture(args[0], *map(Path, args[1:]))
        elif stage == "manifest":
            verify_input(Path(args[0]), args[1], Path(args[2]))
        elif stage == "analyze":
            analyze(*map(Path, args))
        else:
            raise ContractError("unknown Release crash stage")
    except (ContractError, subprocess.CalledProcessError, subprocess.TimeoutExpired) as error:
        # Command error objects may contain paths. Log the executable and status only.
        if isinstance(error, ContractError):
            raise SystemExit(str(error)) from None
        raise SystemExit(f"{Path(error.cmd[0]).name} failed or timed out") from None
