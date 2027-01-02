#!/usr/bin/env python3
"""Target-list parsing, per-target Apple SDK resolution, and SDK validation for kotlin-linux-apple."""
from pathlib import Path
import json
import os
import re
import sys
from typing import Mapping, Sequence

SUPPORTED_TARGETS = ("ios_arm64", "ios_simulator_arm64", "ios_x64")
STATIC_CACHE_TARGETS = ("ios_simulator_arm64", "ios_arm64", "ios_x64")
STATIC_CACHE_STAMP = "darwinkit-static-cache.json"
STATIC_CACHE_ARTIFACT_SUFFIXES = (".a", ".o", ".bc")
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


def is_static_cache_enabled(env: Mapping[str, str] | None = None) -> bool:
    """Return True iff DARWINKIT_KMP_STATIC_CACHE opts into staged static klib caches."""
    src_env = os.environ if env is None else env
    raw = (src_env.get("DARWINKIT_KMP_STATIC_CACHE") or "").strip().lower()
    return raw in ("1", "true", "yes", "on")


def static_cache_dir(kn_dir: Path | str, target: str) -> Path:
    """Return the Kotlin/Native static klib cache directory for ``target``."""
    if target not in TARGET_PLATFORM:
        raise ValueError(
            f"Unsupported XTOOL_KONAN_TARGET {target!r}; supported: {', '.join(SUPPORTED_TARGETS)}"
        )
    return Path(kn_dir) / "klib" / "cache" / f"{target}-gSTATIC"


def static_cache_manifest_path(kn_dir: Path | str, target: str) -> Path:
    """Return the DarwinKit verification manifest path inside a target's static klib cache."""
    return static_cache_dir(kn_dir, target) / STATIC_CACHE_STAMP


def read_konan_version(kn_dir: Path | str) -> str | None:
    """Extract the Kotlin/Konan compiler version from a prepared ``kn/`` distribution, if present."""
    kn = Path(kn_dir)
    props_path = kn / "konan" / "konan.properties"
    if props_path.is_file():
        try:
            for line in props_path.read_text(encoding="utf-8").splitlines():
                stripped = line.strip()
                if not stripped or stripped.startswith("#") or "=" not in stripped:
                    continue
                k, v = stripped.split("=", 1)
                if k.strip() in ("compilerVersion", "kotlinVersion", "konanVersion"):
                    val = v.strip()
                    if val:
                        return val
        except OSError:
            pass
    build_txt = kn / "build.txt"
    if build_txt.is_file():
        try:
            text = build_txt.read_text(encoding="utf-8").strip()
            if text:
                return text
        except OSError:
            pass
    return None


def _has_compiled_cache_artifacts(cache_dir: Path) -> bool:
    if not cache_dir.is_dir():
        return False
    for root_str, _dirs, files in os.walk(cache_dir):
        for fname in files:
            if fname.endswith(STATIC_CACHE_ARTIFACT_SUFFIXES):
                fpath = Path(root_str) / fname
                try:
                    if fpath.stat().st_size > 0:
                        return True
                except OSError:
                    continue
    return False


def verify_staged_static_cache(
    kn_dir: Path | str,
    target: str,
    kotlin_version: str,
    *,
    host_key: str | None = None,
) -> tuple[bool, str]:
    """Verify that a staged static klib cache exists for ``target`` and matches ``kotlin_version``.

    Never returns True unless real compiled cache artifacts (`.a`/`.o`/`.bc`) are present AND
    the version matches ``kotlin_version`` (preventing broken Linux/Windows builds when caches
    are missing, empty, or stale from another Kotlin release).
    """
    if target not in STATIC_CACHE_TARGETS:
        return False, f"unsupported static cache target {target!r}"
    version = kotlin_version.strip()
    if not version:
        return False, "empty kotlin_version"

    kn = Path(kn_dir)
    cache_dir = static_cache_dir(kn, target)
    if not cache_dir.is_dir():
        return False, f"missing staged cache directory: {cache_dir}"
    if not _has_compiled_cache_artifacts(cache_dir):
        return False, f"staged cache directory has no compiled artifacts: {cache_dir}"

    konan_ver = read_konan_version(kn)
    manifest_path = cache_dir / STATIC_CACHE_STAMP
    if manifest_path.is_file():
        try:
            manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError) as exc:
            return False, f"unreadable static cache manifest {manifest_path}: {exc}"
        if not isinstance(manifest, dict):
            return False, f"invalid static cache manifest object: {manifest_path}"
        m_ver = str(manifest.get("kotlin_version") or "").strip()
        m_target = str(manifest.get("target") or "").strip()
        m_kind = str(manifest.get("cache_kind") or "").strip().upper()
        m_host = str(manifest.get("host_key") or "").strip()
        m_konan = str(manifest.get("konan_version") or "").strip()
        if m_ver != version:
            return False, f"static cache kotlin_version mismatch for {target}: staged={m_ver!r}, expected={version!r}"
        if m_target != target:
            return False, f"static cache target mismatch: staged={m_target!r}, expected={target!r}"
        if m_kind != "STATIC":
            return False, f"static cache kind mismatch for {target}: staged={m_kind!r}"
        if host_key and m_host and m_host != host_key:
            return False, f"static cache host mismatch for {target}: staged={m_host!r}, expected={host_key!r}"
        if konan_ver and m_konan and m_konan != konan_ver:
            return False, f"static cache konan_version mismatch for {target}: staged={m_konan!r}, distribution={konan_ver!r}"
        return True, f"verified manifest static cache for {target} ({version})"

    # Externally staged cache without DarwinKit manifest: require stdlib-cache AND matching distribution version.
    stdlib_cache = cache_dir / "stdlib-cache"
    if not _has_compiled_cache_artifacts(stdlib_cache):
        return False, f"missing stdlib-cache artifacts under {cache_dir}"
    if konan_ver is None:
        return False, f"cannot confirm Kotlin/konan version match for unmanifested cache {cache_dir}"
    if konan_ver != version:
        return False, f"distribution version mismatch for {target}: konan={konan_ver!r}, expected={version!r}"
    return True, f"verified stdlib static cache for {target} ({version})"


def verify_all_staged_static_caches(
    kn_dir: Path | str,
    targets: Sequence[str],
    kotlin_version: str,
    *,
    host_key: str | None = None,
) -> tuple[bool, list[str]]:
    """Verify staged static klib caches for every target in ``targets``."""
    target_list = list(dict.fromkeys(targets))
    if not target_list:
        return False, ["no targets specified"]
    reasons: list[str] = []
    all_ok = True
    for target in target_list:
        ok, msg = verify_staged_static_cache(kn_dir, target, kotlin_version, host_key=host_key)
        reasons.append(msg)
        if not ok:
            all_ok = False
    return all_ok, reasons


def resolve_cache_kind(
    kn_dir: Path | str,
    targets: Sequence[str],
    kotlin_version: str,
    *,
    env: Mapping[str, str] | None = None,
    host_key: str | None = None,
) -> tuple[str, str]:
    """Return ``('static', reason)`` ONLY when DARWINKIT_KMP_STATIC_CACHE is enabled AND all requested
    targets have verified staged static klib caches matching ``kotlin_version``; otherwise fail open
    to ``('none', reason)`` so Linux/Windows builds never break when caches are not staged.
    """
    if not is_static_cache_enabled(env=env):
        return "none", "DARWINKIT_KMP_STATIC_CACHE not enabled"
    ok, reasons = verify_all_staged_static_caches(kn_dir, targets, kotlin_version, host_key=host_key)
    if ok:
        return "static", "; ".join(reasons)
    return "none", "falling back to cacheKind=none (" + "; ".join(reasons) + ")"


def emit_gradle_cache_kind_args(
    kn_dir: Path | str,
    targets: Sequence[str],
    kotlin_version: str,
    *,
    env: Mapping[str, str] | None = None,
    host_key: str | None = None,
) -> list[str]:
    """Return Gradle `-Pkotlin.native.cacheKind=...` argument after verifying staged caches."""
    kind, _ = resolve_cache_kind(kn_dir, targets, kotlin_version, env=env, host_key=host_key)
    return [f"-Pkotlin.native.cacheKind={kind}"]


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
        if len(argv) >= 4 and argv[1] == "--check-static-cache":
            kn_dir = Path(argv[2])
            kotlin_ver = argv[3]
            targets = argv[4:] if len(argv) > 4 else parse_targets()
            ok, reasons = verify_all_staged_static_caches(kn_dir, targets, kotlin_ver)
            for reason in reasons:
                print(reason)
            return 0 if ok else 1
        if len(argv) == 3:
            root, target = argv[1], argv[2]
            print(validate_sdk(root, target))
            return 0
        sys.exit(
            "Usage: sdk.py <sdkroot> <target> | sdk.py --parse-targets "
            "| sdk.py --single-target <tool> | sdk.py --resolve-sdk <target> "
            "| sdk.py --check-static-cache <kn_dir> <kotlin_version> [target...]"
        )
    except ValueError as exc:
        sys.exit(str(exc))


if __name__ == "__main__":
    raise SystemExit(_cli(sys.argv))
