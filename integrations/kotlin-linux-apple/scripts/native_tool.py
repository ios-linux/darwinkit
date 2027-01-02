#!/usr/bin/env python3
"""Cross-platform native-tool wrapper (clang-c, clang, cinterop, gradle) for Linux and Windows."""
import os
from pathlib import Path
import re
import subprocess
import sys
from typing import Mapping

sys.path.insert(0, str(Path(__file__).resolve().parent))
import macho as macho_mod  # noqa: E402
import sdk as sdk_mod  # noqa: E402


def _quote_win_bat_arg(arg: str) -> str:
    # cmd.exe treats =, ;, , and shell metacharacters as delimiters in .bat files unless quoted.
    if not arg or any(ch in arg for ch in ' \t=;,!&|^()%<>"'):
        escaped = arg.replace('"', '\\"')
        # Double trailing backslashes so they do not escape the closing quote.
        bs = len(escaped) - len(escaped.rstrip('\\'))
        if bs:
            escaped += '\\' * bs
        return f'"{escaped}"'
    return arg


def format_win_bat_cmdline(cmd: list[str]) -> str:
    """Format a Windows .bat/.cmd command line wrapped in `cmd.exe /d /s /c "..."`.

    Using a single raw command string with `/s` prevents Python's `subprocess.list2cmdline()`
    escaping and ensures `cmd.exe` deterministically strips only the single outer quote pair
    even when both `cmd[0]` and the last argument contain spaces or `=`.
    """
    if not cmd:
        raise ValueError("Empty command")
    # Normalize forward slashes in cmd[0] (e.g. ./gradlew.bat -> .\gradlew.bat) because cmd.exe
    # treats '/' as a command option switch.
    norm0 = cmd[0].replace("/", "\\")
    if norm0.startswith(".\\") or "\\" in norm0:
        norm0 = os.path.normpath(norm0).replace("/", "\\")
    cmdline = " ".join(_quote_win_bat_arg(a) for a in [norm0, *cmd[1:]])
    return f'cmd.exe /d /s /c "{cmdline}"'


def run_bat_safe(cmd: list[str], **kwargs) -> subprocess.CompletedProcess:
    if os.name == "nt" and cmd and cmd[0].lower().endswith((".bat", ".cmd")):
        return subprocess.run(format_win_bat_cmdline(cmd), **kwargs)
    return subprocess.run(cmd, **kwargs)


def _run_cmd(cmd: list[str], env: dict[str, str]) -> subprocess.CompletedProcess:
    return run_bat_safe(cmd, env=env)


def _require_env(env: Mapping[str, str], key: str, context: str) -> str:
    val = (env.get(key) or "").strip()
    if not val:
        raise ValueError(f"{context}: {key} environment variable must be set and non-empty")
    return val


def _resolve_single_target(tool: str, env: Mapping[str, str]) -> str:
    return sdk_mod.resolve_single_target(f"native_tool.py {tool}", env=env)


def build_command(
    argv: list[str],
    env: Mapping[str, str] | None = None,
    is_win: bool | None = None,
) -> tuple[list[str], dict[str, str]]:
    if len(argv) < 2:
        raise ValueError("Usage: native_tool.py <clang-c|clang|cinterop|gradle> [args...]")
    src_env = os.environ if env is None else env
    win = (os.name == "nt") if is_win is None else is_win
    base = Path(__file__).resolve().parent.parent
    tool = argv[1]
    rest = argv[2:]
    if tool not in ("gradle", "clang-c", "clang", "cinterop"):
        raise ValueError(f"Unknown native_tool subcommand: {tool}")

    apple_tc = Path(_require_env(src_env, "APPLE_TOOLCHAIN", f"native_tool.py {tool}")).resolve()
    work = Path(_require_env(src_env, "XTOOL_WORK", f"native_tool.py {tool}")).resolve()
    ios_min = macho_mod.normalize_ios_min(src_env.get("IOS_MIN"))

    clang_res = apple_tc / "lib/swift/clang"
    if not (clang_res / "include/float.h").is_file():
        raise ValueError(f"Missing Clang resource dir headers at {clang_res}")

    out_env = dict(src_env)
    out_env["CLANG_RESOURCE_DIR"] = str(clang_res)

    if tool == "gradle":
        if not rest:
            raise ValueError("native_tool.py gradle requires <wrapper> [args...]")
        kotlin_version = src_env.get("KOTLIN_VERSION", "").strip()
        if not kotlin_version:
            raise ValueError(
                "native_tool.py gradle: KOTLIN_VERSION environment variable must be set for kotlin-linux-apple overlay"
            )
        if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+(-[A-Za-z0-9._-]+)?", kotlin_version):
            raise ValueError(
                f"native_tool.py gradle: invalid KOTLIN_VERSION {kotlin_version!r} "
                "(expected semver such as 2.2.21 or 2.4.21)"
            )
        targets = sdk_mod.parse_targets(env=src_env)
        for t in targets:
            t_sdk = sdk_mod.resolve_sdk_for_target(t, targets, env=src_env)
            sdk_mod.validate_sdk(t_sdk, t, env=src_env)
        wrapper = rest[0]
        gradle_args = rest[1:]
        # Case-insensitive PATH update on Windows so child Gradle/Konan inherits APPLE_TOOLCHAIN/bin first.
        path_key = next((k for k in out_env if k.lower() == "path"), "PATH")
        path_sep = ";" if win else ":"
        out_env[path_key] = f"{apple_tc / 'bin'}{path_sep}{out_env.get(path_key, '')}"
        host_key = "mingw_x64" if win else "linux_x64"
        cache_kind_args = sdk_mod.emit_gradle_cache_kind_args(
            work / "kn",
            targets,
            kotlin_version,
            env=src_env,
            host_key=host_key,
        )
        cmd = [
            wrapper,
            "--no-daemon",
            "--no-configuration-cache",
            "--no-build-cache",
            "-I", str(base / "scripts/repos.init.gradle"),
            f"-Pkotlin.native.home={work / 'kn'}",
            *cache_kind_args,
            "-Pkotlin.native.binary.enableDebugTransparentStepping=false",
            *gradle_args,
        ]
        return cmd, out_env

    target = _resolve_single_target(tool, src_env)
    sdkroot = sdk_mod.resolve_sdk_for_target(target, [target], env=src_env)
    sdk_mod.validate_sdk(sdkroot, target, env=src_env)
    triples = {
        "ios_arm64": f"arm64-apple-ios{ios_min}",
        "ios_simulator_arm64": f"arm64-apple-ios{ios_min}-simulator",
        "ios_x64": f"x86_64-apple-ios{ios_min}-simulator",
    }
    triple = triples[target]
    flags = [
        "-target", triple,
        "-isysroot", str(sdkroot),
        "-iframework", str(sdkroot / "System/Library/Frameworks"),
    ]
    sub_fw = sdkroot / "System/Library/SubFrameworks"
    if sub_fw.is_dir():
        flags += ["-iframework", str(sub_fw)]
    if tool in ("clang-c", "clang"):
        llvm_home = Path(_require_env(src_env, "LLVM_HOME", f"native_tool.py {tool}")).resolve()
        clang_exe = str(llvm_home / "bin" / ("clang.exe" if win else "clang"))
        if tool == "clang-c":
            return [clang_exe, *flags, *rest], out_env
        return [clang_exe, "-resource-dir", str(clang_res), *flags, *rest], out_env

    cinterop_bin = str(work / "kn/bin" / ("cinterop.bat" if win else "cinterop"))
    opts: list[str] = []
    for f in flags:
        opts += ["-compiler-option", f]
    return [cinterop_bin, "-target", target, *opts, *rest], out_env


def main() -> None:
    try:
        cmd, env = build_command(sys.argv)
    except ValueError as exc:
        sys.exit(str(exc))
    res = _run_cmd(cmd, env=env)
    sys.exit(res.returncode)


if __name__ == "__main__":
    main()
