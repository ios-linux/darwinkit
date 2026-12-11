from pathlib import Path
import json
import sys

root, target = sys.argv[1:]
sdks = {"ios_arm64": "iphoneos", "ios_simulator_arm64": "iphonesimulator", "ios_x64": "iphonesimulator"}
if target not in sdks:
    sys.exit(f"Unsupported XTOOL_KONAN_TARGET {target!r}; supported: {', '.join(sdks)}")
expected = sdks[target]
settings = json.loads((Path(root) / "SDKSettings.json").read_text())
version = str(settings["Version"])
canonical = settings["CanonicalName"].lower()
if canonical not in (expected, expected + version) or version != "27.2":
    sys.exit(f"SDK/target mismatch: expected {expected} 27.2")
print(version)
