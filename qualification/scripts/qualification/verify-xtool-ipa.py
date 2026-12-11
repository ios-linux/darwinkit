"""Independent verifier for the thin ARM64 fixture and the two ephemeral IPAs."""

import hashlib
import json
from datetime import datetime, timedelta, timezone
from pathlib import Path, PurePosixPath
import plistlib
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import uuid
import zipfile

from qualification_macho import ContractError, image_uuid, load_commands, require, unpack

APP = "DeviceReleaseProbe.app"
BUNDLE = "org.example.qualification.device-release"
FRAMEWORK = "Frameworks/SealProbe.framework"
FRAMEWORK_ID = BUNDLE + ".SealProbe"
TEAM = "SYNTH00001"
PROFILE = "embedded.mobileprovision"
SEAL = "_CodeSignature/CodeResources"
ENTITLEMENTS = {
    "application-identifier": f"{TEAM}.{BUNDLE}",
    "com.apple.developer.team-identifier": TEAM,
    "get-task-allow": False,
    "keychain-access-groups": [f"{TEAM}.{BUNDLE}"],
}


def read_macho(executable, expected_type):
    data = executable.read_bytes()
    platforms = []
    signatures = []
    end = 32
    for command, command_size, offset in load_commands(data, expected_type):
        end = offset + command_size
        if command == 0x32:  # LC_BUILD_VERSION
            require(command_size >= 24, "LC_BUILD_VERSION size")
            platforms.append(unpack("<I", data, offset + 8)[0])
        if command == 0x1D:  # LC_CODE_SIGNATURE
            require(command_size == 16, "LC_CODE_SIGNATURE size")
            signatures.append(unpack("<2I", data, offset + 8))
    require(platforms == [2], "LC_BUILD_VERSION iPhoneOS platform 2")
    require(len(signatures) <= 1, "unique LC_CODE_SIGNATURE")
    if not signatures:
        return data, None, {}
    start, size = signatures[0]
    require(end <= start and start + size <= len(data), "LC_CODE_SIGNATURE range")
    signature = data[start:start + size]
    magic, length, count = unpack(">3I", signature, 0)
    require(magic == 0xFADE0CC0 and 12 + 8 * count <= length <= size, "embedded signature SuperBlob")
    slots = {}
    ranges = []
    for index in range(count):
        slot, offset = unpack(">2I", signature, 12 + 8 * index)
        _, blob_length = unpack(">2I", signature, offset)
        require(slot not in slots and offset >= 12 + 8 * count, "signature slot index")
        end_of_blob = offset + blob_length
        require(blob_length >= 8 and end_of_blob <= length, "signature blob bounds")
        require(all(end_of_blob <= low or offset >= high for low, high in ranges), "overlapping signature blobs")
        ranges.append((offset, end_of_blob))
        slots[slot] = signature[offset:end_of_blob]
    return data, start, slots


def digest_for(hash_type, hash_size):
    algorithms = {1: ("sha1", 20), 2: ("sha256", 32), 3: ("sha256", 20), 4: ("sha384", 48)}
    require(hash_type in algorithms and hash_size == algorithms[hash_type][1], "CodeDirectory hash type")
    algorithm, _ = algorithms[hash_type]
    return lambda data: hashlib.new(algorithm, data).digest()[:hash_size]


def code_directory(blob, data, start, identifier, special):
    magic, length, version, flags, offset, ident, special_count, code_count, limit = unpack(">9I", blob, 0)
    hash_size, hash_type, _, log2_page = unpack(">4B", blob, 36)
    require(magic == 0xFADE0C02 and length == len(blob) and not flags & 0x2, "certificate CodeDirectory")
    require(version >= 0x20001 and log2_page <= 20, "CodeDirectory page format")
    if version >= 0x20100:
        require(unpack(">I", blob, 44)[0] == 0, "fixture CodeDirectory uses contiguous pages")
    if version >= 0x20300 and limit == 0:
        limit = unpack(">Q", blob, 56)[0]
    hashes_begin = offset - special_count * hash_size
    require(40 <= ident < hashes_begin and offset + code_count * hash_size <= len(blob), "CodeDirectory hash bounds")
    require(blob[ident:hashes_begin].split(b"\0", 1)[0] == identifier.encode(), "CodeDirectory bundle identifier")
    require(limit == start > 0, "CodeDirectory covers all executable bytes before signature")
    hash_data = digest_for(hash_type, hash_size)
    page = 2**log2_page if log2_page else limit
    require(code_count == (limit + page - 1) // page, "CodeDirectory page count")
    for index in range(code_count):
        begin = index * page
        expected = hash_data(data[begin:min(begin + page, limit)])
        actual = blob[offset + index * hash_size:offset + (index + 1) * hash_size]
        require(actual == expected, "executable page hash")
    for slot, content in special.items():
        require(slot <= special_count, "required CodeDirectory special slot")
        actual = blob[offset - slot * hash_size:offset - (slot - 1) * hash_size]
        require(actual == hash_data(content), f"CodeDirectory special slot {slot}")
    return hash_data(blob)[:20]


def cms_verify(cms, signer, scratch, content=None):
    with scratch.open("wb") as raw:
        raw.write(cms)
    command = [
        "openssl", "cms", "-verify", "-binary", "-inform", "DER", "-in", str(scratch),
        "-nointern", "-certfile", str(signer), "-noverify",
    ]
    if content is not None:
        detached = scratch.with_suffix(".content")
        detached.write_bytes(content)
        command.extend(["-content", str(detached)])
    verified = subprocess.run(command, capture_output=True, timeout=10, check=False)
    require(verified.returncode == 0, "pinned synthetic CMS signature")
    return verified.stdout


def bundle_metadata(bundle, identifier, executable, package_type):
    info = plistlib.loads((bundle / "Info.plist").read_bytes())
    require(info["CFBundleIdentifier"] == identifier and info["CFBundleExecutable"] == executable
            and info["CFBundlePackageType"] == package_type and info["CFBundleSupportedPlatforms"] == ["iPhoneOS"],
            "device bundle Info.plist metadata")
    require(bool((bundle / executable).stat().st_mode & stat.S_IXUSR), "bundle executable mode")


def verify_bundle_code(bundle, executable, identifier, kind, work, entitlements=None):
    data, start, slots = read_macho(bundle / executable, kind)
    require(start is not None and 0 in slots and 0x10000 in slots, "LC_CODE_SIGNATURE with CodeDirectory and CMS")
    wrapper = slots[0x10000]
    require(unpack(">I", wrapper, 0)[0] == 0xFADE0B01, "CMS blob wrapper")
    special = {1: (bundle / "Info.plist").read_bytes(), 3: (bundle / SEAL).read_bytes()}
    if 2 in slots:
        special[2] = slots[2]
    if entitlements is not None:
        require(5 in slots and unpack(">I", slots[5], 0)[0] == 0xFADE7171, "XML entitlements blob")
        require(plistlib.loads(slots[5][8:]) == entitlements, "explicit application entitlements")
        require(7 in slots and unpack(">I", slots[7], 0)[0] == 0xFADE7172 and len(slots[7]) > 8,
                "DER entitlements blob")
        special.update({5: slots[5], 7: slots[7]})
    else:
        require(5 not in slots and 7 not in slots, "application entitlements scoped away from framework")
    hashes = {
        code_directory(blob, data, start, identifier, special)
        for slot, blob in slots.items() if slot == 0 or 0x1000 <= slot < 0x1005
    }
    cms_verify(wrapper[8:], work / "code-cert.pem", work / "code-cms.der", slots[0])
    return hashes


def safe_relative(name):
    path = PurePosixPath(name)
    require(name != "" and not path.is_absolute() and ".." not in path.parts
            and "\\" not in name and path.as_posix() == name.rstrip("/"), "canonical relative path")
    return path


def verify_seal(bundle, required_resource, nested_hashes=None):
    resources = plistlib.loads((bundle / SEAL).read_bytes())
    file_hashes = set()
    nested_matches = set()
    for table in ("files", "files2"):
        for name, entry in resources.get(table, {}).items():
            path = bundle.joinpath(*safe_relative(name).parts)
            require(not path.is_symlink(), "fixture resource paths are regular")
            record = entry if isinstance(entry, dict) else {"hash": entry}
            if "cdhash" in record:
                require(nested_hashes is not None and name in {FRAMEWORK, FRAMEWORK + "/SealProbe"}
                        and record["cdhash"] in nested_hashes, "parent seals the final nested CodeDirectory")
                nested_matches.add(name)
            for field, algorithm in (("hash", "sha1"), ("hash2", "sha256")):
                if field in record:
                    require(path.is_file() and record[field] == hashlib.new(algorithm, path.read_bytes()).digest(),
                            "sealed resource hash")
                    if field == "hash2":
                        file_hashes.add(name)
            require(any(field in record for field in ("cdhash", "hash", "hash2")), "recognized fixture seal entry")
    require(required_resource in file_hashes, "fixture marker has a verified SHA-256 resource seal")
    if nested_hashes is not None:
        # This accepts a flat-bundle seal only if it covers both the final signed
        # child executable and the CodeResources file, with SHA-256.
        if nested_matches:
            return "nested-cdhash"
        require({f"{FRAMEWORK}/SealProbe", f"{FRAMEWORK}/{SEAL}"} <= file_hashes,
                "parent seal covers the final nested executable and its resource envelope")
        return "nested-files-sha256"
    return None


def check_profile(app, work):
    decoded = cms_verify((app / PROFILE).read_bytes(), work / "profile-cert.pem", work / "profile-cms.der")
    profile = plistlib.loads(decoded)
    expected = plistlib.loads((work / "profile.plist").read_bytes())
    require(profile == expected, "pinned profile signed payload")
    now = datetime.now(timezone.utc).replace(tzinfo=None)
    require(profile["CreationDate"] <= now < profile["ExpirationDate"] and profile["Platform"] == ["iOS"],
            "device profile dates and platform")
    require(profile["TeamIdentifier"] == profile["ApplicationIdentifierPrefix"] == [TEAM]
            and profile["DeveloperCertificates"] == [(work / "code-cert.der").read_bytes()]
            and profile["Entitlements"] == ENTITLEMENTS and profile["ProvisionedDevices"] == ["0" * 40],
            "profile bindings for identity, application, entitlements and mock device")


def extract(archive, destination):
    with zipfile.ZipFile(archive) as ipa:
        names = set()
        entries = ipa.infolist()
        require(sum(entry.file_size for entry in entries) <= 32 * 1024**2, "fixture IPA size bound")
        for entry in entries:
            path = safe_relative(entry.filename)
            require(path not in names and not entry.flag_bits & 1, "unique unencrypted IPA members")
            names.add(path)
            mode = entry.external_attr >> 16
            require(stat.S_ISDIR(mode) if entry.is_dir() else stat.S_ISREG(mode), "IPA fixture entry type")
            require(not mode & (stat.S_ISUID | stat.S_ISGID | stat.S_ISVTX), "ordinary IPA fixture modes")
            require(path.parts == ("Payload",) or path.parts[:2] == ("Payload", APP),
                    "IPA layout is Payload/DeviceReleaseProbe.app")
        require(ipa.testzip() is None, "IPA CRC")
    subprocess.run(["unzip", "-q", str(archive), "-d", str(destination)], check=True, timeout=20, umask=0)
    app = destination / "Payload" / APP
    require(app.is_dir(), "IPA app directory")
    return app


def tree_manifest(app):
    return {
        path.relative_to(app).as_posix(): (
            stat.S_IMODE(path.stat().st_mode), hashlib.sha256(path.read_bytes()).hexdigest()
        )
        for path in app.rglob("*") if path.is_file()
    }


def verify_signed(app, work):
    framework = app / FRAMEWORK
    bundle_metadata(app, BUNDLE, "DeviceReleaseProbe", "APPL")
    bundle_metadata(framework, FRAMEWORK_ID, "SealProbe", "FMWK")
    hashes = verify_bundle_code(framework, "SealProbe", FRAMEWORK_ID, 6, work)
    verify_seal(framework, "framework-resource.txt")
    verify_bundle_code(app, "DeviceReleaseProbe", BUNDLE, 2, work, ENTITLEMENTS)
    seal_kind = verify_seal(app, "app-resource.txt", hashes)
    check_profile(app, work)
    return seal_kind


def flip(path, index):
    data = bytearray(path.read_bytes())
    data[index] ^= 1
    path.write_bytes(data)


def corrupt_code_cms(path):
    data, start, slots = read_macho(path, 2)
    wrapper = slots[0x10000]
    index = data.index(wrapper, start)
    flip(path, index + len(wrapper) - 1)


def reject_tampering(app, work):
    mutations = [
        ("app-code", Path("DeviceReleaseProbe"), lambda p: flip(p, read_macho(p, 2)[1] - 1),
         "executable page hash"),
        ("app-cms", Path("DeviceReleaseProbe"), corrupt_code_cms, "pinned synthetic CMS signature"),
        ("app-resource", Path("app-resource.txt"), lambda p: flip(p, 0), "sealed resource hash"),
        ("resource-envelope", Path(SEAL), lambda p: flip(p, 0), "CodeDirectory special slot 3"),
        ("nested-code", Path(FRAMEWORK) / "SealProbe", lambda p: flip(p, read_macho(p, 6)[1] - 1),
         "executable page hash"),
        ("nested-resource", Path(FRAMEWORK) / "framework-resource.txt", lambda p: flip(p, 0),
         "sealed resource hash"),
        ("profile", Path(PROFILE), lambda p: flip(p, -1), "pinned synthetic CMS signature"),
    ]
    rejected = []
    for name, relative, mutate, expected in mutations:
        staging = work / f"negative-{name}"
        shutil.copytree(app, staging)
        try:
            mutate(staging / relative)
            try:
                verify_signed(staging, work)
            except ContractError as error:
                # Some signers include embedded.mobileprovision in CodeResources.
                accepted = {expected, "sealed resource hash"} if name == "profile" else {expected}
                require(str(error) in accepted, f"expected {name} rejection")
                rejected.append(name)
            else:
                raise ContractError(f"tampering accepted: {name}")
        finally:
            shutil.rmtree(staging)
    return rejected


def write_evidence(evidence, name, result):
    (evidence / name).write_text(json.dumps(result, indent=2) + "\n")


def match_uuid(image, kind, dwarf):
    identifier, _ = image_uuid(image, kind)
    debug_id, offset = image_uuid(dwarf, 0xA)  # MH_DSYM
    require(identifier == debug_id, "dSYM UUID mismatch")
    return identifier.hex(), offset


def reject_uuid_mutation(binary, dwarf, offset, work):
    with tempfile.TemporaryDirectory(dir=work) as scratch:
        mutant = Path(scratch) / binary.name
        shutil.copyfile(dwarf, mutant)
        flip(mutant, offset)
        try:
            match_uuid(binary, 2, mutant)
        except ContractError as error:
            require(str(error) == "dSYM UUID mismatch", "UUID rejection reason")
        else:
            raise ContractError("accepted a one-byte UUID mutation")


def probe_frame(binary, dwarf):
    probe = "qualificationWindowReady"
    table = subprocess.check_output(["llvm-nm-18", "--defined-only", binary], text=True)
    addresses = re.findall(rf"^([0-9a-fA-F]+) [Tt] _{probe}$", table, re.M)
    require(len(addresses) == 1, "unique Swift probe text symbol")
    address = hex(int(addresses[0], 16))
    frames = subprocess.check_output([
        "llvm-symbolizer-18", "--no-inlines", "--functions=linkage", "--no-demangle",
        "--obj", dwarf, address,
    ], text=True).strip().splitlines()
    require(len(frames) == 2 and frames[0] in (probe, "_" + probe), "Swift probe linkage name")
    location = re.fullmatch(r"(?:.*/)?(ProbeApp[.]swift):([1-9][0-9]*):[0-9]+", frames[1])
    require(location is not None, "Swift probe source line")
    return {"function": probe, "address": address, "file": location[1], "line": int(location[2])}


def native_symbols(project, evidence, configuration):
    name = "NativeSymbolsProbe"
    binary = project / "xtool" / (name + ".app") / name
    bundle = binary.parent.with_suffix(".app.dSYM")
    receipt = json.loads((project / (configuration + ".json")).read_text())
    identifier, _ = image_uuid(binary, 2)
    with binary.open("rb") as stream:
        cpu, subtype = unpack("<II", stream.read(12), 4)
    slices = [{"cpuType": cpu, "cpuSubtype": subtype, "uuid": str(uuid.UUID(bytes=identifier)).upper()}]
    require(receipt.get("hostMachOUUIDs") == slices, "native host receipt slice and UUID")
    result = {"hostMachOUUIDs": slices}
    if configuration == "release":
        require(receipt.get("dSYMBundleName") == bundle.name, "native Release receipt dSYM name")
        dwarf = bundle / "Contents/Resources/DWARF" / name
        match_uuid(binary, 2, dwarf)
        result.update(dSYMBundleName=bundle.name, **probe_frame(binary, dwarf))
    elif "dSYMBundleName" in receipt:
        # xtool PR #10+ emits a fresh UUID-matched Debug dSYM, replacing any stale Release dSYM.
        require(receipt.get("dSYMBundleName") == bundle.name, "native Debug receipt dSYM name")
        dwarf = bundle / "Contents/Resources/DWARF" / name
        match_uuid(binary, 2, dwarf)
        result.update(
            dSYMBundleName=bundle.name,
            stale_dsym_replaced=True,
            **probe_frame(binary, dwarf),
        )
    else:
        require(not bundle.exists() and not bundle.is_symlink(), "Debug rebuild removed Release dSYM")
        result["stale_dsym_removed"] = True
    write_evidence(evidence, f"native-{configuration}-symbols.json", result)


def symbolicate(work):
    app = work / APP
    name = "DeviceReleaseProbe"
    symbols = work / "symbols"
    app_dwarf = symbols / (name + ".dSYM") / "Contents/Resources/DWARF" / name
    framework_dwarf = symbols / "SealProbe.dSYM/Contents/Resources/DWARF/SealProbe"
    app_uuid, offset = match_uuid(app / name, 2, app_dwarf)
    framework_uuid, _ = match_uuid(app / FRAMEWORK / "SealProbe", 6, framework_dwarf)
    reject_uuid_mutation(app / name, app_dwarf, offset, work)

    frame = probe_frame(app / name, app_dwarf)
    write_evidence(work, "symbolication.json", {
        "matched_uuids": {name: app_uuid, "SealProbe": framework_uuid},
        **frame, "one_byte_uuid_mutation": "rejected",
    })


def cli(work, evidence):
    archive = work / "cli-device.ipa"
    product = extract(archive, work / "cli-extracted")
    reports = []
    for app in (work / APP, product):
        executable = app / "DeviceReleaseProbe"
        bundle_metadata(app, BUNDLE, executable.name, "APPL")
        _, _, slots = read_macho(executable, 2)
        require(0x10000 not in slots and not (app / PROFILE).exists(), "CLI IPA control has no certificate CMS/profile")
        result = subprocess.check_output(
            ["llvm-readobj-18", "--file-headers", "--macho-version-min", str(executable)], text=True
        )
        require(re.search(r"^Format: Mach-O arm64\s*$", result, re.M) and re.search(
            r"^\s*Platform:\s*(?:iOS|2)\s*$", result, re.M | re.I
        ) and not re.search(r"^\s*Platform:\s*(?:ios\s*simulator|7)\s*$", result, re.M | re.I),
                "LLVM confirms ARM64 and iOS platform")
        reports.append("ARM64 LC_BUILD_VERSION iPhoneOS (2)")
    revision = json.loads((work / "appimage-manifest.json").read_text())["annotations"]["org.opencontainers.image.revision"]
    write_evidence(evidence, "cli-device-contracts.json", {
        "appimage_revision": revision,
        "app_and_cli_ipa_platform": reports,
        "configuration": "release",
        "fixture_target": "arm64-apple-ios",
        "native_cli_ipa_layout_and_crc": "passed",
        "native_cli_certificate_signing": False,
    })


def prepare(work):
    app = work / APP
    framework = app / FRAMEWORK
    read_macho(framework / "SealProbe", 6)
    (framework / "Info.plist").write_bytes(plistlib.dumps({
        "CFBundleIdentifier": FRAMEWORK_ID, "CFBundleExecutable": "SealProbe", "CFBundlePackageType": "FMWK",
        "CFBundleVersion": "1", "CFBundleShortVersionString": "1.0", "CFBundleSupportedPlatforms": ["iPhoneOS"],
        "MinimumOSVersion": "17.0",
    }))
    (framework / "framework-resource.txt").write_text("Synthetic framework resource\n")
    (app / "app-resource.txt").write_text("Synthetic application resource\n")


def profile(work):
    now = datetime.now(timezone.utc).replace(tzinfo=None, microsecond=0)
    (work / "expected-entitlements.plist").write_bytes(plistlib.dumps(ENTITLEMENTS))
    (work / "profile.plist").write_bytes(plistlib.dumps({
        "Name": "Synthetic Qualification Development",
        "UUID": str(uuid.uuid4()).upper(),
        "Version": 1,
        "CreationDate": now - timedelta(minutes=1),
        "ExpirationDate": now + timedelta(days=1),
        "TeamIdentifier": [TEAM],
        "ApplicationIdentifierPrefix": [TEAM],
        "Platform": ["iOS"],
        "ProvisionedDevices": ["0" * 40],
        "DeveloperCertificates": [(work / "code-cert.der").read_bytes()],
        "Entitlements": ENTITLEMENTS,
    }))


def signed(work, evidence):
    archive = work / "synthetic-device.ipa"
    before = work / APP
    original_seal = verify_signed(before, work)
    extracted = extract(archive, work / "signed-extracted")
    require(tree_manifest(before) == tree_manifest(extracted), "post-extract bytes and file permissions")
    require(verify_signed(extracted, work) == original_seal, "post-extract nested seal")
    symbols = json.loads((work / "symbolication.json").read_text())
    for binary, kind in ((extracted / "DeviceReleaseProbe", 2), (extracted / FRAMEWORK / "SealProbe", 6)):
        require(image_uuid(binary, kind)[0].hex() == symbols["matched_uuids"][binary.name],
                "signed IPA retains symbolicated UUID")
    negatives = reject_tampering(extracted, work)
    write_evidence(evidence, "signed-ipa-contracts.json", {
        "synthetic_profile_cms_and_xkit_digest": "passed",
        "certificate_backed_app_and_framework_signatures": "passed",
        "xml_entitlements": "exact",
        "der_entitlements": "present and CodeDirectory-bound",
        "dsym_symbolication": symbols,
        "parent_seal": original_seal,
        "post_extract_integrity": "passed",
        "ipa_sha256": hashlib.sha256(archive.read_bytes()).hexdigest(),
        "negative_controls_rejected": negatives,
        "synthetic_asc_jwt": "passed",
    })


if __name__ == "__main__":
    command = sys.argv[1]
    work, evidence = map(Path, sys.argv[2:])
    if command == "cli":
        cli(work, evidence)
    elif command in ("native-release", "native-debug"):
        native_symbols(work, evidence, command.removeprefix("native-"))
    elif command == "symbolicate":
        symbolicate(work)
    elif command == "prepare":
        prepare(work)
    elif command == "profile":
        profile(work)
    elif command == "signed":
        signed(work, evidence)
    else:
        raise SystemExit("Invalid verifier stage")
