"""Check actual build outputs and export only allowlisted qualification artifacts."""
import hashlib
import json
import os
from pathlib import Path
import plistlib
import re
import shutil
import stat
import subprocess
import sys
import tarfile
from tempfile import TemporaryDirectory
import zipfile

import yaml
from kirabot_sqlite3mc import export_sqlite3mc
from macho import inspect, need, read_dsym_uuid


def expand_template(raw, gradle_target, konan_target, configuration):
    cap_target = gradle_target[:1].upper() + gradle_target[1:]
    cap_config = configuration[:1].upper() + configuration[1:]
    return (raw.replace("{gradleTarget}", gradle_target)
               .replace("{GradleTarget}", cap_target)
               .replace("{konanTarget}", konan_target)
               .replace("{configuration}", configuration)
               .replace("{Configuration}", cap_config))


def extract_ipa(ipa_path, product, dest_dir):
    prefix = f"Payload/{product}.app/"
    with zipfile.ZipFile(ipa_path, "r") as zf:
        entries = zf.infolist()
        need(len(entries) > 0, "Empty IPA archive")
        for info in entries:
            name = info.filename
            parts = Path(name).parts
            need(not Path(name).is_absolute() and ".." not in parts, "Unsafe IPA entry: " + name)
            mode = info.external_attr >> 16
            need(not stat.S_ISLNK(mode), "Symlink in IPA archive: " + name)
            if info.is_dir():
                need(name in ("Payload/", prefix) or name.startswith(prefix), "Unexpected IPA directory: " + name)
                target = dest_dir / name
                target.mkdir(parents=True, exist_ok=True)
            else:
                need(name.startswith(prefix), "Unexpected IPA entry outside app bundle: " + name)
                target = dest_dir / name
                target.parent.mkdir(parents=True, exist_ok=True)
                with zf.open(info, "r") as src, target.open("wb") as dst:
                    shutil.copyfileobj(src, dst)
                if mode & 0o111:
                    target.chmod(0o755)
    bundle = dest_dir / "Payload" / (product + ".app")
    need(bundle.is_dir() and not bundle.is_symlink(), "Missing Payload/<Product>.app in IPA")
    return bundle


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def inventory(root):
    files = {}
    for path in root.rglob("*"):
        need(not path.is_symlink() and (path.is_file() or path.is_dir()), "Nonregular bundle entry")
        if path.is_file():
            files[path.relative_to(root)] = path
    return files


def check_map(app):
    if app == "parlor":
        link = Path(".option-a/framework-link.map").read_text()
        # compat.init.gradle verifies and supplies 56, Concurrency, and Packs;
        # ld64.lld pulls archive members on demand (56 and Concurrency are referenced by ComposeApp).
        for name in ["56", "Concurrency"]:
            need(re.search(r"(?m)^\[\s*\d+\].*libswiftCompatibility" + name + r"\.a\(", link),
                 "Missing compatibility archive member: " + name)
    if app == "passvault":
        link = Path(".option-a/host-link.map").read_text()
        live = link.split("# Dead Stripped Symbols:")[0]
        owners = re.findall(r"(?m)^0x\w+\s+0x\w+\s+\[\s*(\d+)\]\s+_crypto_pwhash\s*$", live)
        need(len(owners) == 1, "Expected exactly one live crypto_pwhash provider")
        provider = (r"(?m)^\[\s*" + owners[0] + r"\]\s+"
                    r"(?:.*/)?PassVaultShared\.framework/PassVaultShared"
                    r"\(libsodium_la-crypto_pwhash\.o\)\s*$")
        need(re.search(provider, live), "PassVaultShared's libsodium did not provide crypto_pwhash")


def compiled_resources(app, spec, bundle, plist, *, expect_signed=True):
    generated = set()
    for raw in spec["host"].get("stringsFiles") or []:
        src = Path(raw)
        if src.parent.name.endswith(".lproj"):
            generated.add(Path(src.parent.name) / src.name)
        else:
            generated.add(Path(src.name))
    if app in {"parlor", "passvault", "kirabot"}:
        asset_outputs = {Path("Assets.car"), Path("AppIcon60x60@2x.png"), Path("AppIcon76x76@2x~ipad.png")}
        generated.update(asset_outputs)
        need("NSAccentColorName" not in plist, "Unexpected accent metadata")
        for key, names in [("CFBundleIcons", ["AppIcon60x60"]),
                           ("CFBundleIcons~ipad", ["AppIcon60x60", "AppIcon76x76"])]:
            primary = {"CFBundleIconName": "AppIcon", "CFBundleIconFiles": names}
            need(plist.get(key) == {"CFBundlePrimaryIcon": primary}, "Unexpected icon metadata: " + key)
        for path in asset_outputs:
            if path.suffix == ".png":
                with (bundle / path).open("rb") as stream:
                    need(stream.read(8) == b"\x89PNG\r\n\x1a\n", "Invalid loose icon: " + str(path))
    if app == "passvault":
        story = Path("PassVaultLaunchScreen.storyboardc")
        entry = "UIViewController-launch-controller"
        manifest = plistlib.loads((bundle / story / "Info.plist").read_bytes())
        need(manifest["UIViewControllerIdentifiersToNibNames"][manifest["UIStoryboardDesignatedEntryPointIdentifier"]]
             == entry, "Unexpected launch scene layout")
        generated.add(story / "Info.plist")
        for name in (entry, "launch-controller-view-launch-view"):
            nib = story / (name + ".nib")
            with (bundle / nib).open("rb") as stream:
                need(stream.read(10) == b"NIBArchive", "Invalid launch scene nib: " + name)
            generated.add(nib)
    if expect_signed and generated:
        seal = plistlib.loads((bundle / "_CodeSignature/CodeResources").read_bytes())["files2"]
        for path in generated:
            need(seal[path.as_posix()]["hash2"].hex() == digest(bundle / path), "Invalid resource seal: " + str(path))
    return generated


def check_app(app, spec, fw, built, result, *, phase):
    is_device = phase == "device-ipa"
    gradle_target = "iosArm64" if is_device else "iosSimulatorArm64"
    konan_target = "ios_arm64" if is_device else "ios_simulator_arm64"
    configuration = "release" if is_device else "debug"
    expected_platform = 2 if is_device else 7
    expected_triple = "arm64-apple-ios" if is_device else "arm64-apple-ios-simulator"
    expected_plist_platform = "iPhoneOS" if is_device else "iPhoneSimulator"
    expect_signed = (not is_device) or bool(spec["host"].get("entitlementsPath") or spec.get("entitlementsPath"))

    product = spec["product"]
    expected_bundle = Path("xtool") / (product + ".app")
    ipa_path = Path("xtool") / (product + ".ipa")
    with TemporaryDirectory() as tmp:
        if is_device:
            need(ipa_path.is_file() and not ipa_path.is_symlink(), "Expected a regular device IPA file")
            bundle = extract_ipa(ipa_path, product, Path(tmp))
        else:
            bundle = expected_bundle
            need(bundle.is_dir() and not bundle.is_symlink(), "Expected a regular app bundle directory")
        return _verify_bundle(
            app, spec, fw, built, result, bundle, expected_bundle,
            is_device=is_device, ipa_path=ipa_path, gradle_target=gradle_target,
            konan_target=konan_target, configuration=configuration,
            expected_platform=expected_platform, expected_triple=expected_triple,
            expected_plist_platform=expected_plist_platform, expect_signed=expect_signed,
        )


def _verify_bundle(
    app, spec, fw, built, result, bundle, expected_bundle, *,
    is_device, ipa_path, gradle_target, konan_target, configuration,
    expected_platform, expected_triple, expected_plist_platform, expect_signed,
):
    product = spec["product"]
    files = inventory(bundle)
    plist = plistlib.loads((bundle / "Info.plist").read_bytes())
    sources = spec["host"]["sources"]
    raw = json.loads(Path(".option-a/receipt.json").read_bytes())
    arch = raw["destination"]
    need(raw["schemaVersion"] == 2 and raw["product"] == product and
         raw["bundleID"] == spec["bundleID"] == plist["CFBundleIdentifier"] and
         Path(raw["appBundlePath"]).resolve() == expected_bundle.resolve(), "Bundle identity mismatch")
    need([Path(p).resolve().relative_to(Path.cwd()).as_posix() for p in raw["hostSources"]] == sources,
         "Original host source list mismatch")
    subprocess.run(["git", "diff", "--exit-code", "HEAD", "--", *sources], check=True)
    need(arch["triple"] == expected_triple and arch["platform"] == expected_plist_platform and
         Path(arch["sdkRootPath"]).resolve() == Path(os.environ["SDKROOT"]), "Unexpected destination")
    need(plist["CFBundleExecutable"] == product and plist["CFBundleSupportedPlatforms"] == [expected_plist_platform],
         "Unexpected host executable or platform")
    loads, rpaths = inspect(bundle / product, 2, spec["host"]["deploymentTarget"],
                            receipt_slices=raw.get("hostMachOUUIDs"),
                            expected_platform=expected_platform, require_signature=expect_signed)
    need("@executable_path/Frameworks" in rpaths, "Missing framework search path")
    allowed = {Path(product), Path("Info.plist")}
    if expect_signed:
        allowed.add(Path("_CodeSignature/CodeResources"))
    expected = {}

    def include(source, dest):
        if source.is_dir():
            for rel, path in inventory(source).items():
                expected[dest / rel] = path
        else:
            expected[dest] = source

    compose = Path(expand_template(fw["composeResourcesPath"], gradle_target, konan_target, configuration))
    need(any(p.is_file() for p in compose.rglob("*")), "Empty Compose aggregate")
    include(compose, Path("compose-resources"))
    for item in spec.get("resources", []):
        include(Path(item), Path(Path(item).name))
    if "processedResourcesDirectory" in spec["host"]:
        include(Path(spec["host"]["processedResourcesDirectory"]), Path("."))
    dyn = fw["linkage"] == "dynamic"
    name = fw["name"]
    frameworks = raw["frameworks"]
    need(isinstance(frameworks, list) and len(frameworks) == 1 and isinstance(frameworks[0], dict),
         "Wrong framework receipt")
    identity = dict(frameworks[0])
    framework_slices = identity.pop("machOUUIDs", None) if dyn else None
    need(identity == dict(name=name, bundleID=fw["bundleID"], linkage=fw["linkage"], embedded=dyn),
         "Wrong framework receipt")
    if dyn:
        rel = Path("Frameworks") / (name + ".framework")
        nested = plistlib.loads((bundle / rel / "Info.plist").read_bytes())
        need(nested["CFBundleIdentifier"] == fw["bundleID"] != spec["bundleID"] and
             nested["CFBundleExecutable"] == name, "Nested identity mismatch")
        inspect(bundle / rel / name, 6, None, receipt_slices=framework_slices,
                expected_platform=expected_platform, require_signature=expect_signed)
        need("@rpath/" + name + ".framework/" + name in loads, "Missing dynamic framework load")
        fw_allowed = [name, "Info.plist", "_CodeSignature/CodeResources"] if expect_signed else [name, "Info.plist"]
        allowed.update(rel / p for p in fw_allowed)
        for item in ["Headers/" + name + ".h", "Modules/module.modulemap"]:
            if (built / item).is_file():
                expected[rel / item] = built / item

    for rel, src in expected.items():
        need(rel in files and digest(files[rel]) == digest(src), "Bundle resource mismatch: " + str(rel))
    generated = compiled_resources(app, spec, bundle, plist, expect_signed=expect_signed)
    unexpected = sorted(p.as_posix() for p in (set(files) - (allowed | set(expected) | generated)))
    need(not unexpected, "Unexpected files in bundle: " + ", ".join(unexpected))
    # Resources may be generated by Gradle. Reject embedded development files and
    # executable/archive payloads even when named like an ordinary app resource.
    for rel in set(expected) | generated:
        if dyn and rel in {Path("Frameworks") / (name + ".framework") / item
                           for item in ["Headers/" + name + ".h", "Modules/module.modulemap"]}:
            continue
        with files[rel].open("rb") as stream:
            magic = stream.read(8)
        need(not any(part.lower().endswith((".sdk", ".xctoolchain")) for part in rel.parts) and
             rel.suffix.lower() not in {".h", ".hpp", ".a", ".o", ".dylib", ".tbd", ".swiftinterface",
                                        ".swiftmodule", ".modulemap", ".pkg", ".xip", ".xcframework"} and
             magic[:4] not in {bytes.fromhex(h) for h in
                               ("feedface", "cefaedfe", "feedfacf", "cffaedfe", "cafebabe", "bebafeca",
                                "cafebabf", "bfbafeca", "7f454c46")} and magic != b"!<arch>\n",
             "Development material in bundle resource: " + str(rel))
    if app in ("kirabot", "parlor", "passvault"):
        need((bundle / "Assets.car").read_bytes()[:8] == b"BOMStore", "Missing compiled catalog")
    if app in ("passvault", "parlor") and expect_signed:
        verifier = Path(__file__).resolve().parents[2] / "scripts/qualification/check-storage-entitlements.py"
        expected_ent = {}
        base_ent = spec["host"].get("entitlementsPath")
        if base_ent:
            expected_ent.update(plistlib.loads(Path(base_ent).read_bytes()))
        expected_ent.update(spec["host"].get("entitlementsOverrides") or {})
        if not is_device:
            expected_ent.update(spec["host"].get("simulatorEntitlementsOverrides") or {})
        with TemporaryDirectory() as ent_dir:
            ent_file = Path(ent_dir) / "expected.entitlements"
            ent_file.write_bytes(plistlib.dumps(expected_ent))
            verified = subprocess.run(
                [sys.executable, str(verifier), str(bundle / product), str(ent_file), "signature"],
                capture_output=True,
            )
        need(verified.returncode == 0, f"{app} signing entitlements mismatch")
    if app == "passvault":
        need(str(plist["CFBundleVersion"]) == spec["host"]["buildVersion"], "Wrong PassVault baseline build")
        need(plist["UILaunchStoryboardName"] == "PassVaultLaunchScreen" and "UILaunchScreen" not in plist, "Wrong launch storyboard")
        story = bundle / "PassVaultLaunchScreen.storyboardc"
        need(len(list(story.glob("*.nib"))) == 2, "Missing compiled launch scene")
    if app == "parlor":
        compose_root = Path("compose-resources/composeResources")
        need(any(compose_root in rel.parents for rel in files), "Missing Parlor Compose resources")
    if app in ("parlor", "passvault"):
        for locale in ("ar", "en"):
            loc = (bundle / (locale + ".lproj") / "InfoPlist.strings").read_bytes()
            if app == "parlor":
                need(plistlib.loads(loc)["CFBundleDisplayName"] == "Parlor Debug", "Wrong localized name")
            else:
                need(b"NSCameraUsageDescription" in loc and b"NSFaceIDUsageDescription" in loc,
                     "Missing localized privacy keys")
    check_map(app)

    # Compare whole-file hashes to private SDK headers/libraries even for renamed files.
    # Scan only size candidates, across both the original store and installed SDK.
    sizes = {}
    for path in files.values():
        sizes.setdefault(path.stat().st_size, set()).add(digest(path))
    for root in [Path(os.environ["PACKAGE_SDK_TREE"]), Path(os.environ["SDKROOT"])]:
        for base, _, names in os.walk(root):
            for n in names:
                p = Path(base) / n
                if not p.is_file() or p.stat().st_size not in sizes:
                    continue
                if p.suffix.lower() in {".h", ".hpp", ".a", ".o", ".tbd", ".dylib", ".swiftinterface",
                                        ".swiftmodule", ".modulemap"} or not p.suffix:
                    need(digest(p) not in sizes[p.stat().st_size], "SDK material matched app payload")
    provenance = {
        "repository": os.environ["SOURCE_REPOSITORY"],
        "product": expected_bundle.name,
        "bundle_id": plist["CFBundleIdentifier"],
        "platform": "iOS" if is_device else "iOS Simulator",
        "configuration": configuration,
        "architecture": "arm64",
        "build_source": "ubuntu-option-a",
        "build_host": "ubuntu-24.04",
        "producer_workflow_sha": os.environ["GITHUB_SHA"],
        "producer_run_id": os.environ["GITHUB_RUN_ID"],
        "sdk_xcode_build": os.environ["SDK_XCODE_BUILD"],
        "hostSources": sources,
        "hostMachOUUIDs": raw.get("hostMachOUUIDs"),
    }
    if app == "veyra":
        source_plist = spec["host"]["infoPath"]
        subprocess.run(["git", "diff", "--exit-code", "HEAD", "--", source_plist], check=True)
        need("audio" in plist.get("UIBackgroundModes", []), "Missing Veyra audio background mode")
        resource_root = Path("compose-resources/composeResources/dev.veyra.generated.resources")
        resource_names = [
            "font/ibm_plex_sans_arabic_regular.ttf",
            "font/ibm_plex_sans_arabic_medium.ttf",
            "font/ibm_plex_sans_arabic_semibold.ttf",
            "files/licenses/font_manifest.json",
            "files/legal/index.json",
        ]
        provenance.update(
            host="original-swift",
            source_plist=source_plist,
            executable_sha256=digest(files[Path(product)]),
            plist_sha256=digest(files[Path("Info.plist")]),
            framework_bundle_id=fw["bundleID"],
            resources={name: digest(files[resource_root / name]) for name in resource_names},
        )

    if is_device:
        if spec["host"].get("emitDSYM"):
            dsym_name = product + ".app.dSYM"
            need(raw.get("dSYMBundleName") == dsym_name, "Missing dSYMBundleName in receipt")
            dsym_bundle = Path("xtool") / dsym_name
            dwarf = dsym_bundle / "Contents/Resources/DWARF" / product
            need(dwarf.is_file() and not dwarf.is_symlink(), "Missing dSYM DWARF binary")
            dsym_slice = read_dsym_uuid(dwarf)
            need(raw.get("hostMachOUUIDs") == [dsym_slice], "dSYM UUID mismatch with host executable")
            dsym_manifest = result / "dsym-manifest.json"
            dsym_manifest.write_text(json.dumps({
                "dSYMBundleName": dsym_name,
                "dwarfSHA256": digest(dwarf),
                "slice": dsym_slice,
            }, indent=2) + "\n")
            provenance["dSYMBundleName"] = dsym_name
            provenance["dSYMDwarfSHA256"] = digest(dwarf)
            provenance["dSYMUUID"] = dsym_slice["uuid"]
        exported_ipa = result / "device-release.ipa"
        shutil.copyfile(ipa_path, exported_ipa)
        ipa_sha256 = digest(exported_ipa)
        (result / "ipa.sha256").write_text(f"{ipa_sha256}  {exported_ipa.name}\n")
        provenance["ipaSHA256"] = ipa_sha256
        if app == "kirabot":
            device_archive = Path("core/database/build/sqlite3mc/iosArm64/libsqlite3mc.a")
            provenance.update(export_sqlite3mc(
                result, bundle / product, built / name, ipa_sha256,
                archive=device_archive, include_probe=False,
            ))
        return provenance

    archive = result / "simulator-app.tar"
    with tarfile.open(archive, "w", dereference=True) as tar:
        # Add only the inspected regular files, preserving executable mode.
        for rel, path in sorted(files.items()):
            tar.add(path, arcname=(Path(bundle.name) / rel).as_posix(), recursive=False)
    archive_sha256 = digest(archive)
    (result / "app.sha256").write_text(f"{archive_sha256}  {archive.name}\n")
    provenance["appArchiveSHA256"] = archive_sha256
    if app == "kirabot":
        provenance.update(export_sqlite3mc(result, bundle / product, built / name, archive_sha256))
        provenance["kiraProviderFixture"] = "loopback-native-v1"
    return provenance


def tool_refs(env):
    """The pinned tools for the receipt: darwinkit's single AppImage (DARWINKIT_REF, exported by
    actions/setup-toolchain) holds both xtool and x86sim; ios-on-linux's XTOOL_REF / SIM_REF still win when set."""
    darwinkit = env.get("DARWINKIT_REF", "")
    xtool = env.get("XTOOL_REF") or darwinkit
    x86sim = env.get("SIM_REF") or darwinkit
    if not xtool or not x86sim:
        sys.exit("check_bundle: set DARWINKIT_REF (actions/setup-toolchain exports it: <release url>/<AppImage>"
                 "#sha256=<digest>), or the legacy XTOOL_REF and SIM_REF")
    refs = dict(xtool=xtool, x86sim=x86sim)
    if darwinkit:
        refs["darwinkit"] = darwinkit
    return refs


if os.environ.get("CHECK_BUNDLE_SELFTEST") == "tool_refs":
    ref = "https://github.com/ios-linux/darwinkit/releases/download/v1/darwinkit.AppImage#sha256=" + "0" * 64
    assert tool_refs({"DARWINKIT_REF": ref}) == dict(xtool=ref, x86sim=ref, darwinkit=ref)
    assert tool_refs({"XTOOL_REF": "x", "SIM_REF": "s"}) == dict(xtool="x", x86sim="s")
    assert tool_refs({"DARWINKIT_REF": ref, "XTOOL_REF": "x"}) == dict(xtool="x", x86sim=ref, darwinkit=ref)
    try:
        tool_refs({})
        raise AssertionError("no refs accepted")
    except SystemExit:
        pass
    print("check_bundle tool_refs: OK")
    sys.exit(0)

app = os.environ["APP"]
phase = os.environ["PHASE"]
is_device = phase == "device-ipa"
spec = yaml.safe_load((Path(__file__).parent / app / "xtool.yml").read_bytes())
fw, = spec["frameworks"]
module = Path(*fw["module"].strip(":").split(":"))
gradle_target = "iosArm64" if is_device else "iosSimulatorArm64"
fw_config = "releaseFramework" if is_device else "debugFramework"
built = module / "build/bin" / gradle_target / fw_config / (fw["name"] + ".framework")
result = Path(os.environ["EXPORT_DIR"])
result.mkdir(mode=0o700)
receipt = dict(app=app, phase=phase, commit=subprocess.check_output(
    ["git", "rev-parse", "HEAD"], text=True).strip(),
    target="arm64-apple-ios" if is_device else "arm64-apple-ios-simulator",
    frameworkSHA256=digest(built / fw["name"]),
    **tool_refs(os.environ))
if phase in ("app", "device-ipa"):
    receipt.update(check_app(app, spec, fw, built, result, phase=phase))
    receipt_name = "build-receipt.json"
else:
    receipt["bundleID"] = spec["bundleID"]
    receipt_name = "receipt.json"
(result / receipt_name).write_text(json.dumps(receipt, indent=2) + "\n")
