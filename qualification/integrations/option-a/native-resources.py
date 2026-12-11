"""Prepare target resources before xtool stages and signs the bundle on Actions."""
import json
import os
import plistlib
import re
from tempfile import TemporaryDirectory
from catalog_resources import merge_plist, publish, verify_inputs
from pathlib import Path

if os.environ.get("GITHUB_ACTIONS") != "true":
    raise SystemExit("Requires GitHub Actions")
app = os.environ["APP"]
src = Path({"kirabot": "app/ios/Kira", "nativecmpkit": "sample/ios/NativeCmpKit"}.get(app, "iosApp/iosApp"))


def prepare(work):
    verify_inputs(app, src)
    if app == "kirabot":
        import yaml  # PyYAML in the Actions tool environment
        spec = yaml.safe_load(Path("app/ios/project.yml").read_text())
        info = spec["targets"]["Kira"]["info"]["properties"]
    else:
        info = plistlib.loads((src / "Info.plist").read_bytes())

    if app == "parlor":
        info["CFBundleDisplayName"] = "Parlor Debug"
        resources = work / "resources"
        resources.mkdir()
        # Linux equivalent of the pinned Debug copy_localized_metadata phase.
        for locale in ("en", "ar"):
            relative = Path(locale + ".lproj") / "InfoPlist.strings"
            entries = {}
            for line in (src / relative).read_text().splitlines():
                key, value = re.fullmatch(r'("[^"]+") = ("[^"]+");', line).groups()
                entries[json.loads(key)] = json.loads(value)
            if "CFBundleDisplayName" not in entries:
                raise ValueError(relative)
            entries["CFBundleDisplayName"] = info["CFBundleDisplayName"]
            (resources / relative.parent).mkdir()
            (resources / relative).write_bytes(plistlib.dumps(entries, fmt=plistlib.FMT_BINARY))
        identifier = "PRLR000000.me.parlor.ios.debug"
        (work / "simulator.entitlements").write_bytes(plistlib.dumps({
            "application-identifier": identifier,
            "keychain-access-groups": [identifier],
        }))
    if app == "nativecmpkit":
        info = merge_plist(info, {"UILaunchScreen": {}})
        info["NCKPhysicalApnsVariant"] = "Unentitled Control Build"
        info.setdefault("UIApplicationSceneManifest", {"UIApplicationSupportsMultipleScenes": False})
    if app in ("passvault", "nativecmpkit"):
        rotations = ["UIInterfaceOrientation" + s for s in ("Portrait", "LandscapeLeft", "LandscapeRight")]
        info.update(UIApplicationSupportsIndirectInputEvents=True, UISupportedInterfaceOrientations=rotations)
        info["UISupportedInterfaceOrientations~ipad"] = rotations + ["UIInterfaceOrientationPortraitUpsideDown"]
    if app == "passvault":
        info["CFBundleDisplayName"] = "PassVault Dev"
        ent = plistlib.loads((src / "iosApp.entitlements").read_bytes())
        identifier = "PVTEST0000.com.passvault.ios.debug"
        ent.update({"application-identifier": identifier, "keychain-access-groups": [identifier]})
        (work / "simulator.entitlements").write_bytes(plistlib.dumps(ent))

    (work / "Info.plist").write_bytes(plistlib.dumps(info))

# The existing Option A runner allocates a separate .option-a per Actions job.
output = Path(".option-a")
with TemporaryDirectory(dir=output) as temp:
    stage = Path(temp)
    prepare(stage)
    publish(stage, output)
