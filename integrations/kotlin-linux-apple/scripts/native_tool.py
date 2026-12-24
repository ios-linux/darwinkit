#!/usr/bin/env python3
"""Cross-platform native-tool wrapper (clang-c, clang, cinterop, gradle) for Linux and Windows."""
import os
from pathlib import Path
import re
import subprocess
import sys
from typing import Mapping

sys.path.insert(0, str(Path(__file__).resolve().parent))
import sdk as sdk_mod  # noqa: E402


def _quote_win_bat_arg(arg: str) -> str:
    # cmd.exe treats =, ;, , as argument delimiters in .bat files unless quoted.
    if not arg or any(ch in arg for ch in ' \t=;,!&|^()%<>'):
        escaped = arg.replace('"', '\\"')
        # Double trailing backslashes so they do not escape the closing quote.
        bs = len(escaped) - len(escaped.rstrip('\\'))
        if bs:
            escaped += '\\' * bs
        return f'"{escaped}"'
    return arg


def _run_cmd(cmd: list[str], env: dict[str, str]) -> subprocess.CompletedProcess:
    if os.name == "nt" and cmd[0].lower().endswith((".bat", ".cmd")):
        cmdline = " ".join(_quote_win_bat_arg(a) for a in cmd)
        return subprocess.run(cmdline, env=env)
    return subprocess.run(cmd, env=env)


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
    apple_tc = Path(src_env["APPLE_TOOLCHAIN"]).resolve()
    llvm_home = Path(src_env["LLVM_HOME"]).resolve()
    work = Path(src_env["XTOOL_WORK"]).resolve()
    ios_min = src_env.get("IOS_MIN", "17.0")

    clang_res = apple_tc / "lib/swift/clang"
    if not (clang_res / "include/float.h").is_file():
        raise ValueError(f"Missing Clang resource dir headers at {clang_res}")

    out_env = dict(src_env)
    out_env["CLANG_RESOURCE_DIR"] = str(clang_res)

    tool = argv[1]
    rest = argv[2:]
    clang_exe = str(llvm_home / "bin" / ("clang.exe" if win else "clang"))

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
        cmd = [
            wrapper,
            "--no-daemon",
            "--no-configuration-cache",
            "--no-build-cache",
            "-I", str(base / "scripts/repos.init.gradle"),
            f"-Pkotlin.native.home={work / 'kn'}",
            "-Pkotlin.native.cacheKind=none",
            "-Pkotlin.native.binary.enableDebugTransparentStepping=false",
            *gradle_args,
        ]
        return cmd, out_env

    if tool in ("clang-c", "clang", "cinterop"):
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
        if tool == "clang-c":
            return [clang_exe, *flags, *rest], out_env
        if tool == "clang":
            return [clang_exe, "-resource-dir", str(clang_res), *flags, *rest], out_env
        cinterop_bin = str(work / "kn/bin" / ("cinterop.bat" if win else "cinterop"))
        opts: list[str] = []
        for f in flags:
            opts += ["-compiler-option", f]
        return [cinterop_bin, "-target", target, *opts, *rest], out_env

    raise ValueError(f"Unknown native_tool subcommand: {tool}")


def main() -> None:
    try:
        cmd, env = build_command(sys.argv)
    except ValueError as exc:
        sys.exit(str(exc))
    res = _run_cmd(cmd, env=env)
    sys.exit(res.returncode)


if __name__ == "__main__":
    main()
