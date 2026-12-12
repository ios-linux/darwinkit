#!/usr/bin/env python3
"""darwinkit CI (x86sim #14): SDK identity in `xcodebuild -showBuildSettings` (text and -json) for iphonesimulator and
iphoneos, checked against the staged SDKs' own SDKSettings.json (any SDK version, not one pinned release).

  xcodebuild_settings.py SIM_TEXT SIM_JSON IOS_JSON SIM_SDK_DIR IOS_SDK_DIR
"""
import json
import sys
from pathlib import Path


def expected(sdk_dir, platform):
    version = str(json.loads((Path(sdk_dir) / "SDKSettings.json").read_text())["Version"])
    parts = [int(p) for p in version.split(".")] + [0, 0]
    major, minor, patch = parts[:3]
    return {
        "name": f"{platform}{version}",
        "dir_key": f"SDK_DIR_{platform}{version.replace('.', '_')}",
        "SDK_VERSION": version,
        "SDK_VERSION_ACTUAL": str(major * 10000 + minor * 100 + patch),
        "SDK_VERSION_MAJOR": str(major * 10000),
        "SDK_VERSION_MINOR": str(major * 10000 + minor * 100),
        "suffix": Path(sdk_dir).name,
    }


def verify(settings, platform, sdk_dir):
    e = expected(sdk_dir, platform)
    sdkroot = settings["SDKROOT"]
    print(platform, {k: v for k, v in sorted(settings.items()) if k.startswith("SDK") or k in ("PLATFORM_NAME", "EFFECTIVE_PLATFORM_NAME")})
    assert sdkroot.endswith(e["suffix"]), f"unexpected SDKROOT {sdkroot} (expected …/{e['suffix']})"
    assert settings["SDK_DIR"] == sdkroot
    assert settings[f"SDK_DIR_{platform}"] == sdkroot
    assert settings[e["dir_key"]] == sdkroot, e["dir_key"]
    assert settings["SDK_NAME"] == e["name"], settings["SDK_NAME"]
    assert settings["SDK_NAMES"] == e["name"], settings["SDK_NAMES"]
    for key in ("SDK_VERSION", "SDK_VERSION_ACTUAL", "SDK_VERSION_MAJOR", "SDK_VERSION_MINOR"):
        assert settings[key] == e[key], f"{key}={settings[key]} expected {e[key]}"
    assert settings.get("SDK_PRODUCT_BUILD_VERSION"), "missing SDK_PRODUCT_BUILD_VERSION"


def main():
    sim_text, sim_json, ios_json, sim_sdk, ios_sdk = sys.argv[1:6]
    sim = json.loads(Path(sim_json).read_text())
    ios = json.loads(Path(ios_json).read_text())
    assert sim and ios, "-showBuildSettings -json returned an empty list"
    sim, ios = sim[0]["buildSettings"], ios[0]["buildSettings"]
    verify(sim, "iphonesimulator", sim_sdk)
    verify(ios, "iphoneos", ios_sdk)
    text = Path(sim_text).read_text()
    for key in ("SDK_DIR", "SDK_NAME", "SDK_NAMES", "SDK_VERSION", "SDK_VERSION_ACTUAL", "SDK_VERSION_MAJOR",
                "SDK_VERSION_MINOR", "SDK_PRODUCT_BUILD_VERSION"):
        line = f"    {key} = {sim[key]}"
        assert line in text, f"missing text line: {line}"
    print("ALL SDK IDENTITY ASSERTIONS PASSED")


if __name__ == "__main__":
    main()
