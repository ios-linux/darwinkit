#!/usr/bin/env python3
"""Target-list parsing, per-target Apple SDK resolution, and SDK validation for kotlin-linux-apple."""
from pathlib import Path
import json
import os
import re
import sys
from typing import Mapping, Sequence

SUPPORTED_TARGETS = ("ios_arm64", "ios_simulator_arm64", "ios_x64")
TARGET_PLATFORM = {
    "ios_arm64": "iphoneos",
    "ios_simulator_arm64": "iphonesimulator",
    "ios_x64": "iphonesimulator",
}
PLATFORM_DIR = {
    "iphoneos": "iPhoneOS",
    "iphonesimulator": "iPhoneSimulator",
}
PLATFORM_SDK_ENV_KEYS = {
    "iphoneos": ("XTOOL_IOS_SDKROOT", "IPHONEOS_SDKROOT", "IPHONEOS_SDK"),
    "iphonesimulator": ("XTOOL_IOS_SIMULATOR_SDKROOT", "IPHONESIMULATOR_SDKROOT", "IPHONESIMULATOR_SDK"),
}


def parse_targets(raw: str | None = None, env: Mapping[str, str] | None = None) -> list[str]:
    """Parse XTOOL_KONAN_TARGETS (preferred) or XTOOL_KONAN_TARGET into a deduplicated target list.

    Supports single targets, comma-separated target lists, and the ``all_ios`` alias.
    """
    src_env = os.environ if env is None else env
    if raw is None:
        raw = (src_env.get("XTOOL_KONAN_TARGETS") or "").strip() or (src_env.get("XTOOL_KONAN_TARGET") or "").strip()
    if not raw or not raw.strip():
        raise ValueError(
            "Neither XTOOL_KONAN_TARGETS nor XTOOL_KONAN_TARGET is set; "
            f"supported: {', '.join(SUPPORTED_TARGETS)}, all_ios"
        )
    out: list[str] = []
    seen: set[str] = set()
    for tok in raw.split(","):
        name = tok.strip()
        if not name:
            continue
        expanded = SUPPORTED_TARGETS if name == "all_ios" else (name,)
        for t in expanded:
            if t not in TARGET_PLATFORM:
                raise ValueError(
                    f"Unsupported XTOOL_KONAN_TARGET {name!r}; "
                    f"supported: {', '.join(SUPPORTED_TARGETS)}, all_ios"
                )
            if t not in seen:
                seen.add(t)
                out.append(t)
    if not out:
        raise ValueError(
            "No valid targets in XTOOL_KONAN_TARGETS / XTOOL_KONAN_TARGET; "
            f"supported: {', '.join(SUPPORTED_TARGETS)}, all_ios"
        )
    return out


def _sdk_version_key(path: Path) -> tuple[int, ...]:
    m = re.search(r"([0-9]+(?:\.[0-9]+)*)\.sdk$", path.name)
    if not m:
        return ()
    return tuple(int(part) for part in m.group(1).split("."))


def _discover_xcode_sdk(xcode_app: Path, platform: str) -> Path | None:
    plat_dir = PLATFORM_DIR[platform]
    sdks_dir = xcode_app / "Contents/Developer/Platforms" / f"{plat_dir}.platform" / "Developer/SDKs"
    if not sdks_dir.is_dir():
        return None
    versioned = [
        p for p in sdks_dir.iterdir()
        if p.is_dir() and re.fullmatch(rf"{re.escape(plat_dir)}[0-9]+(?:\.[0-9]+)*\.sdk", p.name)
    ]
    if versioned:
        versioned.sort(key=_sdk_version_key, reverse=True)
        return versioned[0].resolve()
    unversioned = sdks_dir / f"{plat_dir}.sdk"
    if unversioned.is_dir():
        return unversioned.resolve()
    return None


def resolve_sdk_for_target(
    target: str,
    all_targets: Sequence[str] | None = None,
    env: Mapping[str, str] | None = None,
) -> Path:
    """Resolve the Apple SDK directory for ``target``.

    Resolution order:
    1. Per-platform env vars (XTOOL_IOS_SDKROOT / IPHONEOS_SDKROOT / IPHONEOS_SDK or simulator equivalents)
    2. Single-platform fallback ONLY (XTOOL_APPLE_SDKROOT -> SDKROOT) when all requested targets share
       one Apple platform (prevents cross-contaminating iPhoneOS and iPhoneSimulator SDKs)
    3. XCODE_APP auto-discovery under Contents/Developer/Platforms/<Platform>.platform/Developer/SDKs/
    """
    if target not in TARGET_PLATFORM:
        raise ValueError(
            f"Unsupported XTOOL_KONAN_TARGET {target!r}; supported: {', '.join(SUPPORTED_TARGETS)}"
        )
    src_env = os.environ if env is None else env
    platform = TARGET_PLATFORM[target]

    for key in PLATFORM_SDK_ENV_KEYS[platform]:
        val = (src_env.get(key) or "").strip()
        if val:
            return Path(val).resolve()

    if all_targets is None:
        try:
            all_targets = parse_targets(env=src_env)
        except ValueError:
            all_targets = (target,)
    platforms = {TARGET_PLATFORM[t] for t in all_targets if t in TARGET_PLATFORM}
    platforms.add(platform)

    if len(platforms) == 1:
        for key in ("XTOOL_APPLE_SDKROOT", "SDKROOT"):
            val = (src_env.get(key) or "").strip()
            if val:
                return Path(val).resolve()

    xcode_app = (src_env.get("XCODE_APP") or "").strip()
    if xcode_app:
        found = _discover_xcode_sdk(Path(xcode_app), platform)
        if found is not None:
            return found

    if len(platforms) > 1:
        hint = " and ".join(
            f"{PLATFORM_SDK_ENV_KEYS[p][1]}" for p in ("iphoneos", "iphonesimulator") if p in platforms
        )
        raise ValueError(
            f"No {platform} SDK root configured for target {target!r} in multi-platform build "
            f"({', '.join(all_targets)}). Set {hint} (or XCODE_APP); refusing to reuse single SDKROOT across platforms."
        )
    raise ValueError(
        f"No Apple SDK root configured for target {target!r}. "
        f"Set {PLATFORM_SDK_ENV_KEYS[platform][1]}, SDKROOT, or XCODE_APP."
    )


def validate_sdk(
    root: Path | str,
    target: str,
    expected_version: str | None = None,
    env: Mapping[str, str] | None = None,
) -> str:
    """Validate that ``root`` is an Apple SDK matching ``target`` and return its version string."""
    if target not in TARGET_PLATFORM:
        raise ValueError(
            f"Unsupported XTOOL_KONAN_TARGET {target!r}; supported: {', '.join(SUPPORTED_TARGETS)}"
        )
    expected = TARGET_PLATFORM[target]
    settings_path = Path(root) / "SDKSettings.json"
    if not settings_path.is_file():
        raise ValueError(f"Missing SDKSettings.json in {root}")
    try:
        settings = json.loads(settings_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as exc:
        raise ValueError(f"Invalid SDKSettings.json in {root}: {exc}") from exc
    if not isinstance(settings, dict):
        raise ValueError(f"Invalid SDKSettings.json in {root}: expected JSON object")
    raw_version = settings.get("Version")
    raw_canonical = settings.get("CanonicalName")
    if not isinstance(raw_version, (str, int, float)) or not isinstance(raw_canonical, str):
        raise ValueError(f"Invalid SDKSettings.json in {root}: missing string 'Version' or 'CanonicalName'")
    version = str(raw_version).strip()
    canonical = raw_canonical.strip().lower()
    src_env = os.environ if env is None else env
    raw_pinned = expected_version if expected_version is not None else src_env.get("EXPECTED_SDK_VERSION", "")
    pinned = raw_pinned.strip()
    if (
        canonical not in (expected, expected + version)
        or not re.fullmatch(r"[0-9]+\.[0-9]+(\.[0-9]+)?", version)
        or (pinned and version != pinned)
    ):
        raise ValueError(f"SDK/target mismatch: expected {expected} {pinned or version}, got {canonical} {version}")
    return version


def resolve_single_target(tool: str, env: Mapping[str, str] | None = None) -> str:
    """Resolve a single target for single-slice CLI tools (clang-c, clang, cinterop).

    Precedence:
    - If XTOOL_KONAN_TARGETS is non-blank:
      - 1 target -> return it directly (ignoring any stale leftover XTOOL_KONAN_TARGET).
      - >1 targets -> require XTOOL_KONAN_TARGET to narrow to a single target that is a
        member of the resolved XTOOL_KONAN_TARGETS set.
    - Otherwise parse XTOOL_KONAN_TARGET and require exactly 1 target.
    """
    src_env = os.environ if env is None else env
    raw_multi = (src_env.get("XTOOL_KONAN_TARGETS") or "").strip()
    if raw_multi:
        allowed = parse_targets(raw=raw_multi, env=src_env)
        if len(allowed) == 1:
            return allowed[0]
        raw_single = (src_env.get("XTOOL_KONAN_TARGET") or "").strip()
        if not raw_single:
            raise ValueError(
                f"{tool} requires a single target; set XTOOL_KONAN_TARGET to one of: {', '.join(allowed)}"
            )
        narrowed = parse_targets(raw=raw_single, env=src_env)
        if len(narrowed) != 1:
            raise ValueError(
                f"{tool} requires a single target in XTOOL_KONAN_TARGET (got: {', '.join(narrowed)})"
            )
        if narrowed[0] not in allowed:
            raise ValueError(
                f"XTOOL_KONAN_TARGET={narrowed[0]!r} is not in XTOOL_KONAN_TARGETS ({', '.join(allowed)})"
            )
        return narrowed[0]
    parsed = parse_targets(env=src_env)
    if len(parsed) != 1:
        raise ValueError(
            f"{tool} requires a single target; set XTOOL_KONAN_TARGET=<target> "
            f"(currently resolved: {', '.join(parsed)})"
        )
    return parsed[0]


def _cli(argv: list[str]) -> int:
    try:
        if len(argv) == 2 and argv[1] == "--parse-targets":
            for t in parse_targets():
                print(t)
            return 0
        if len(argv) == 3 and argv[1] == "--single-target":
            print(resolve_single_target(argv[2]))
            return 0
        if len(argv) == 3 and argv[1] == "--resolve-sdk":
            print(resolve_sdk_for_target(argv[2]))
            return 0
        if len(argv) == 3:
            root, target = argv[1], argv[2]
            print(validate_sdk(root, target))
            return 0
        sys.exit(
            "Usage: sdk.py <sdkroot> <target> | sdk.py --parse-targets "
            "| sdk.py --single-target <tool> | sdk.py --resolve-sdk <target>"
        )
    except ValueError as exc:
        sys.exit(str(exc))


if __name__ == "__main__":
    raise SystemExit(_cli(sys.argv))
