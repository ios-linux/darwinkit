#!/usr/bin/env python3
"""Cross-platform native-tool wrapper (clang-c, clang, cinterop, gradle) for Linux and Windows."""
import os
from pathlib import Path
import subprocess
import sys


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


def main() -> None:
    if len(sys.argv) < 2:
        sys.exit("Usage: native_tool.py <clang-c|clang|cinterop|gradle> [args...]")
    base = Path(__file__).resolve().parent.parent
    sdkroot = Path(os.environ.get("XTOOL_APPLE_SDKROOT") or os.environ["SDKROOT"]).resolve()
    target = os.environ["XTOOL_KONAN_TARGET"]
    apple_tc = Path(os.environ["APPLE_TOOLCHAIN"]).resolve()
    llvm_home = Path(os.environ["LLVM_HOME"]).resolve()
    work = Path(os.environ["XTOOL_WORK"]).resolve()
    ios_min = os.environ.get("IOS_MIN", "17.0")
    is_win = os.name == "nt"

    subprocess.run(
        [sys.executable, str(base / "scripts/sdk.py"), str(sdkroot), target],
        stdout=subprocess.DEVNULL,
        check=True,
    )

    triples = {
        "ios_arm64": f"arm64-apple-ios{ios_min}",
        "ios_simulator_arm64": f"arm64-apple-ios{ios_min}-simulator",
        "ios_x64": f"x86_64-apple-ios{ios_min}-simulator",
    }
    if target not in triples:
        sys.exit(f"Unsupported XTOOL_KONAN_TARGET: {target}")
    triple = triples[target]

    clang_res = apple_tc / "lib/swift/clang"
    if not (clang_res / "include/float.h").is_file():
        sys.exit(f"Missing Clang resource dir headers at {clang_res}")

    env = os.environ.copy()
    env["CLANG_RESOURCE_DIR"] = str(clang_res)
    flags = [
        "-target", triple,
        "-isysroot", str(sdkroot),
        "-iframework", str(sdkroot / "System/Library/Frameworks"),
    ]
    sub_fw = sdkroot / "System/Library/SubFrameworks"
    if sub_fw.is_dir():
        flags += ["-iframework", str(sub_fw)]

    tool = sys.argv[1]
    rest = sys.argv[2:]
    clang_exe = str(llvm_home / "bin" / ("clang.exe" if is_win else "clang"))

    if tool == "clang-c":
        cmd = [clang_exe, *flags, *rest]
    elif tool == "clang":
        cmd = [clang_exe, "-resource-dir", str(clang_res), *flags, *rest]
    elif tool == "cinterop":
        cinterop_bin = str(work / "kn/bin" / ("cinterop.bat" if is_win else "cinterop"))
        opts = []
        for f in flags:
            opts += ["-compiler-option", f]
        cmd = [cinterop_bin, "-target", target, *opts, *rest]
    elif tool == "gradle":
        if not rest:
            sys.exit("native_tool.py gradle requires <wrapper> [args...]")
        wrapper = rest[0]
        gradle_args = rest[1:]
        # Case-insensitive PATH update on Windows so child Gradle/Konan inherits APPLE_TOOLCHAIN/bin first.
        path_key = next((k for k in env if k.lower() == "path"), "PATH")
        env[path_key] = f"{apple_tc / 'bin'}{os.pathsep}{env.get(path_key, '')}"
        extra_props = []
        has_spm_prop = any(
            a.startswith((
                "-Pkotlin.disableSwiftPMImport=",
                "-P=kotlin.disableSwiftPMImport=",
                "--project-prop=kotlin.disableSwiftPMImport=",
                "-Dorg.gradle.project.kotlin.disableSwiftPMImport=",
                "kotlin.disableSwiftPMImport=",
            ))
            for a in gradle_args
        )
        if sys.platform != "darwin" and not has_spm_prop:
            extra_props.append("-Pkotlin.disableSwiftPMImport=true")
        cmd = [
            wrapper,
            "--no-daemon",
            "--no-configuration-cache",
            "--no-build-cache",
            "-I", str(base / "scripts/repos.init.gradle"),
            f"-Pkotlin.native.home={work / 'kn'}",
            "-Pkotlin.native.cacheKind=none",
            "-Pkotlin.native.binary.enableDebugTransparentStepping=false",
            *extra_props,
            *gradle_args,
        ]
    else:
        sys.exit(f"Unknown native_tool subcommand: {tool}")

    res = _run_cmd(cmd, env=env)
    sys.exit(res.returncode)


if __name__ == "__main__":
    main()
