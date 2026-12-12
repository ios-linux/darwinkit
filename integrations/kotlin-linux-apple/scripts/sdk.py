from pathlib import Path
import json
import os
import re
import sys

root, target = sys.argv[1:]
sdks = {"ios_arm64": "iphoneos", "ios_simulator_arm64": "iphonesimulator", "ios_x64": "iphonesimulator"}
if target not in sdks:
    sys.exit(f"Unsupported XTOOL_KONAN_TARGET {target!r}; supported: {', '.join(sdks)}")
expected = sdks[target]
settings = json.loads((Path(root) / "SDKSettings.json").read_text())
version = str(settings["Version"])
canonical = settings["CanonicalName"].lower()
# EXPECTED_SDK_VERSION pins the SDK version (e.g. 27.2); without it any well-formed iOS SDK version is accepted
pinned = os.environ.get("EXPECTED_SDK_VERSION", "")
if (canonical not in (expected, expected + version) or not re.fullmatch(r"[0-9]+\.[0-9]+(\.[0-9]+)?", version)
        or (pinned and version != pinned)):
    sys.exit(f"SDK/target mismatch: expected {expected} {pinned or version}")
print(version)
