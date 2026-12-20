#!/usr/bin/env python3
"""Run Kotlin/Native Apple cinterop, Gradle framework, Mach-O, and negative-control qualification (Linux + Windows)."""
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import time
import zipfile

TARGET_META = {
    "ios_arm64": {
        "suffix": "IosArm64",
        "platform": 2,
        "arch": "arm64",
        "opposite": "ios_simulator_arm64",
        "other_triple": "arm64-apple-ios17.0-simulator",
        "other_arch": "arm64",
        "other_platform": 7,
        "rejection": "Mach-O platform mismatch (expected 2, found 7)",
    },
    "ios_simulator_arm64": {
        "suffix": "IosSimulatorArm64",
        "platform": 7,
        "arch": "arm64",
        "opposite": "ios_arm64",
        "other_triple": "arm64-apple-ios17.0",
        "other_arch": "arm64",
        "other_platform": 2,
        "rejection": "Mach-O platform mismatch (expected 7, found 2)",
    },
    "ios_x64": {
        "suffix": "IosX64",
        "platform": 7,
        "arch": "x86_64",
        "opposite": "ios_arm64",
        "other_triple": "arm64-apple-ios17.0-simulator",
        "other_arch": "arm64",
        "other_platform": 7,
        "rejection": "is not thin x86_64 Mach-O",
    },
}


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def _quote_win_bat_arg(arg: str) -> str:
    if not arg or any(ch in arg for ch in ' \t=;,!&|^()%<>'):
        escaped = arg.replace('"', '\\"')
        bs = len(escaped) - len(escaped.rstrip('\\'))
        if bs:
            escaped += '\\' * bs
        return f'"{escaped}"'
    return arg


def _run_bat_safe(cmd: list[str], **kwargs) -> subprocess.CompletedProcess:
    if os.name == "nt" and cmd[0].lower().endswith((".bat", ".cmd")):
        cmdline = " ".join(_quote_win_bat_arg(a) for a in cmd)
        return subprocess.run(cmdline, **kwargs)
    return subprocess.run(cmd, **kwargs)


def run_tool(base: Path, args: list[str], **kwargs) -> subprocess.CompletedProcess:
    return subprocess.run([sys.executable, str(base / "scripts/native_tool.py"), *args], **kwargs)


def check_fixture_archive(base: Path, llvm_ar: str, out: Path, archive: Path, member: str, expected_platform: int, expected_arch: str) -> subprocess.CompletedProcess:
    members = subprocess.check_output([llvm_ar, "t", str(archive)], text=True).strip()
    if members != member:
        return subprocess.CompletedProcess([], 1, "", f"Expected {archive} to contain exactly {member}, got {members!r}\n")
    obj_bytes = subprocess.check_output([llvm_ar, "p", str(archive), member])
    obj_path = out / "archive-member.o"
    obj_path.write_bytes(obj_bytes)
    return subprocess.run(
        [sys.executable, str(base / "scripts/macho.py"), str(obj_path), str(expected_platform), "1", "--arch", expected_arch],
        capture_output=True,
        text=True,
    )


def main() -> None:
    base = Path(__file__).resolve().parent.parent
    sys.path.insert(0, str(base / "scripts"))
    import macho as macho_mod

    work = Path(os.environ["XTOOL_WORK"]).resolve()
    target = os.environ["XTOOL_KONAN_TARGET"]
    sdkroot = Path(os.environ["SDKROOT"]).resolve()
    apple_tc = Path(os.environ["APPLE_TOOLCHAIN"]).resolve()
    llvm_home = Path(os.environ["LLVM_HOME"]).resolve()
    version = os.environ["KOTLIN_VERSION"]
    gradle_bin = os.environ.get("GRADLE_BIN", "gradle.bat" if os.name == "nt" else "gradle")
    is_win = os.name == "nt"
    ext = ".exe" if is_win else ""

    raw_ios_min = os.environ.get("IOS_MIN")
    ios_min = raw_ios_min.strip() if raw_ios_min and raw_ios_min.strip() else "17.0"
    try:
        _, ios_min = macho_mod.parse_ios_min(ios_min)
    except ValueError as exc:
        sys.exit(str(exc))
    os.environ["IOS_MIN"] = ios_min
    if target not in TARGET_META:
        sys.exit(f"Unsupported XTOOL_KONAN_TARGET: {target}")
    meta = dict(TARGET_META[target])
    meta["other_triple"] = meta["other_triple"].replace("ios17.0", f"ios{ios_min}")
    suffix = meta["suffix"]
    platform = meta["platform"]
    arch = meta["arch"]

    os.chdir(work)
    fixture_dst = work / "fixture"
    if fixture_dst.exists():
        shutil.rmtree(fixture_dst)
    shutil.copytree(base / "fixture", fixture_dst)

    src = fixture_dst / "native-lib/src/nativeInterop/cinterop"
    out = work / target
    (out).mkdir(parents=True, exist_ok=True)
    (work / "modules").mkdir(parents=True, exist_ok=True)
    (work / "standalone").mkdir(parents=True, exist_ok=True)

    # Negative control #1: SDK/target mismatch must fail loudly.
    mismatch = subprocess.run(
        [sys.executable, str(base / "scripts/sdk.py"), str(sdkroot), meta["opposite"]],
        capture_output=True,
        text=True,
    )
    if mismatch.returncode == 0 or "SDK/target mismatch" not in mismatch.stderr:
        sys.exit(f"Negative control #1 failed: rc={mismatch.returncode}, stderr={mismatch.stderr!r}")

    llvm_ar = str(llvm_home / "bin" / f"llvm-ar{ext}")
    clang_exe = str(llvm_home / "bin" / f"clang{ext}")

    # Standalone C (pair) and Obj-C modules (apple) cinterop builds.
    for binding in ("pair", "apple"):
        if binding == "apple":
            ext_src = "m"
            cflags = ["-fobjc-arc", "-fblocks", "-fmodules", f"-fmodules-cache-path={work / 'modules'}"]
        else:
            ext_src = "c"
            cflags = []
        run_tool(base, ["clang", *cflags, "-c", str(src / f"{binding}.{ext_src}"), "-o", str(out / f"{binding}.o")], check=True)
        subprocess.run([llvm_ar, "rcs", str(out / f"lib{binding}.a"), str(out / f"{binding}.o")], check=True)
        chk = check_fixture_archive(base, llvm_ar, out, out / f"lib{binding}.a", f"{binding}.o", platform, arch)
        if chk.returncode != 0:
            sys.exit(f"Fixture archive check failed for lib{binding}.a: {chk.stdout} {chk.stderr}")

        if binding == "apple":
            cache_dir = Path(tempfile.mkdtemp(prefix="apple-modules.", dir=out))
            ci_flags = [
                "-fobjc-arc",
                "-fblocks",
                "-fmodules",
                f"-fmodules-cache-path={cache_dir}",
                "-Xclang",
                "-fallow-pch-with-different-modules-cache-path",
            ]
        else:
            ci_flags = []
        ci_opts = []
        for f in ci_flags:
            ci_opts += ["-compiler-option", f]

        cinterop_env = os.environ.copy()
        cinterop_extra = []
        if is_win:
            # Windows run_konan.bat splits unquoted '=' and checks raw -J prefix; pass via JAVA_OPTS.
            existing_java_opts = cinterop_env.get("JAVA_OPTS", "").strip()
            prop = f"-Dkotlin.internal.native.test.nativeHome={str(work / 'kn').replace(os.sep, '/')}"
            cinterop_env["JAVA_OPTS"] = f"{existing_java_opts} {prop}".strip()
        else:
            cinterop_extra.append(f"-J-Dkotlin.internal.native.test.nativeHome={work / 'kn'}")

        run_tool(
            base,
            [
                "cinterop",
                *cinterop_extra,
                "-def", str(src / f"{binding}.def"),
                "-compiler-option", f"-I{src}",
                *ci_opts,
                "-libraryPath", str(out),
                "-o", str(work / "standalone" / binding),
            ],
            env=cinterop_env,
            check=True,
        )

        klib_path = work / "standalone" / f"{binding}.klib"
        if klib_path.is_dir():
            manifest = (klib_path / "default/manifest").read_text(encoding="utf-8")
            entries = [str(p.relative_to(klib_path)).replace("\\", "/") for p in klib_path.rglob("*")]
        else:
            with zipfile.ZipFile(klib_path) as zf:
                manifest = zf.read("default/manifest").decode("utf-8")
                entries = zf.namelist()
        if f"native_targets={target}" not in manifest.splitlines():
            sys.exit(f"{klib_path.name} missing native_targets={target}")
        if not any(f"/lib{binding}.a" in e for e in entries):
            sys.exit(f"{klib_path.name} missing /lib{binding}.a in entries")
        print(f"Verified standalone cinterop klib: {klib_path.name}", flush=True)

    # Standalone konanc compile against both klibs.
    (work / "standalone/Main.kt").write_text(
        'import fixture.binding.exercise\n'
        'fun main() {\n'
        '    check(exercise() == 27)\n'
        '    println("XTOOL_STANDALONE=27")\n'
        '}\n',
        encoding="utf-8",
    )
    konanc = str(work / "kn/bin" / ("konanc.bat" if is_win else "konanc"))
    _run_bat_safe(
        [
            konanc,
            "-target", target,
            "-produce", "program",
            "-o", str(work / "standalone/check"),
            "-Xbinary=enableDebugTransparentStepping=false",
            "-library", str(work / "standalone/pair.klib"),
            "-library", str(work / "standalone/apple.klib"),
            str(fixture_dst / "native-lib/src/iosMain/kotlin/Binding.kt"),
            str(work / "standalone/Main.kt"),
        ],
        check=True,
    )
    subprocess.run(
        [sys.executable, str(base / "scripts/macho.py"), str(work / "standalone/check.kexe"), str(platform), "--arch", arch],
        check=True,
    )
    print("Verified standalone/check.kexe Mach-O", flush=True)

    # Gradle static + dynamic framework builds with transient repo retry.
    gradle_env = os.environ.copy()
    gradle_env["XTOOL_FIXTURE_CENTRAL_MIRROR"] = "1"
    gradle_base_args = [
        "gradle",
        gradle_bin,
        "-p", str(fixture_dst),
        "--console=plain",
        "--no-build-cache",
        "-Dorg.gradle.jvmargs=-Xmx2g",
        "-Pkotlin.native.disableCompilerDaemon=true",
        "-Pkotlin.native.jvmArgs=-Xmx4g",
        "-Pkotlin.native.binary.enableDebugTransparentStepping=false",
    ]
    transient_re = re.compile(
        r"Could not resolve|Could not parse POM|status code (429|50[0-4])|Connection reset|Read timed out"
    )
    gradle_log = work / "gradle.log"
    gradle_ok = False
    for attempt in range(1, 4):
        res = run_tool(
            base,
            [*gradle_base_args, f":app-shared:linkDebugFramework{suffix}", f":app-shared:linkDynamicDebugFramework{suffix}"],
            env=gradle_env,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
        )
        gradle_log.write_text(res.stdout or "", encoding="utf-8")
        if res.returncode == 0:
            gradle_ok = True
            break
        if attempt < 3 and transient_re.search(res.stdout or ""):
            print(f"Transient Gradle resolution error (attempt {attempt}/3); retrying...", file=sys.stderr, flush=True)
            time.sleep(attempt * 15)
            continue
        break
    if not gradle_ok:
        tail = "\n".join(gradle_log.read_text(encoding="utf-8").splitlines()[-120:])
        print(tail, file=sys.stderr, flush=True)
        sys.exit("Gradle framework build failed")

    log_lines = set(gradle_log.read_text(encoding="utf-8").splitlines())
    for task in (":native-lib:cinteropPair", ":native-lib:cinteropApple", ":native-lib:compileKotlin", ":app-shared:compileKotlin"):
        expected_line = f"> Task {task}{suffix}"
        if expected_line not in log_lines:
            sys.exit(f"Missing expected Gradle task line: {expected_line}")

    lower_suffix = suffix[0].lower() + suffix[1:]
    framework = fixture_dst / "app-shared/build/bin" / lower_suffix / "debugFramework"
    static_bin = framework / "Probe.framework/Probe"
    if not static_bin.is_file() or static_bin.stat().st_size == 0:
        sys.exit(f"Missing or empty static framework binary: {static_bin}")
    dynamic_bin = framework.parent / "dynamicDebugFramework/ProbeDynamic.framework/ProbeDynamic"
    subprocess.run(
        [sys.executable, str(base / "scripts/macho.py"), str(dynamic_bin), str(platform), "6", "--arch", arch],
        check=True,
    )

    ld_path = apple_tc / "bin" / f"ld{ext}"
    run_tool(
        base,
        [
            "clang",
            "-fuse-ld=lld",
            f"--ld-path={ld_path}",
            "-fobjc-arc",
            f"-F{framework}",
            str(fixture_dst / "host.m"),
            "-framework", "Probe",
            "-framework", "Foundation",
            "-framework", "UIKit",
            "-lc++", "-lobjc", "-lz", "-liconv",
            f"-Wl,-map,{out / 'link.map'}",
            "-o", str(out / "host"),
        ],
        check=True,
    )
    subprocess.run(
        [sys.executable, str(base / "scripts/macho.py"), str(out / "host"), str(platform), "--arch", arch],
        check=True,
    )
    print("Verified Gradle static & dynamic frameworks + Obj-C host link", flush=True)

    # Optional guest runtime execution when an x86sim device is booted (Wave W4+ on Windows, always on Linux sim cells).
    x86sim_dev = os.environ.get("X86SIM_DEVICE", "")
    if target == "ios_simulator_arm64" and x86sim_dev:
        x86sim_bin = os.environ.get("X86SIM_BIN") or shutil.which("x86sim") or "x86sim"
        for exe, marker in ((work / "standalone/check.kexe", "XTOOL_STANDALONE=27"), (out / "host", "XTOOL_PROBE=27")):
            run_res = subprocess.run(
                [x86sim_bin, "--phone", x86sim_dev, "spawn", "--timeout", "120", str(exe)],
                capture_output=True,
                text=True,
                timeout=150,
                check=True,
            )
            (out / f"{marker}.log").write_text(run_res.stdout, encoding="utf-8")
            if marker not in run_res.stdout.splitlines():
                sys.exit(f"Missing guest runtime marker {marker} in output:\n{run_res.stdout}")

    # Negative control #2: delete probe_sum declaration and verify unresolved reference failure.
    pair_h = src / "pair.h"
    filtered = [ln for ln in pair_h.read_text(encoding="utf-8").splitlines(keepends=True) if ln.strip() != "int64_t probe_sum(ProbePair pair);"]
    pair_h.write_text("".join(filtered), encoding="utf-8")
    missing_res = run_tool(
        base,
        [*gradle_base_args, "--rerun-tasks", f":native-lib:compileKotlin{suffix}"],
        env=gradle_env,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
    )
    if missing_res.returncode == 0 or not re.search(r"unresolved reference.*probe_sum", missing_res.stdout or "", re.IGNORECASE):
        sys.exit(f"Negative control #2 failed: rc={missing_res.returncode}")
    print("Verified negative control #2 (missing binding rejected)", flush=True)

    # Negative control #3: wrong-slice archive preflight must reject opposite arch/platform.
    print(
        f"Checking wrong-slice archive ({meta['other_triple']}: {meta['other_arch']} platform {meta['other_platform']}; "
        f"target {arch} platform {platform})",
        flush=True,
    )
    subprocess.run(
        [clang_exe, "-target", meta["other_triple"], "-x", "c", "-c", "-", "-o", str(out / "opposite.o")],
        input="int wrong_slice(void) { return 1; }\n",
        text=True,
        check=True,
    )
    subprocess.run([llvm_ar, "rcs", str(out / "opposite.a"), str(out / "opposite.o")], check=True)
    ok_other = check_fixture_archive(base, llvm_ar, out, out / "opposite.a", "opposite.o", meta["other_platform"], meta["other_arch"])
    if ok_other.returncode != 0:
        sys.exit(f"Failed to verify opposite.a against its own slice: {ok_other.stderr}")
    bad_slice = check_fixture_archive(base, llvm_ar, out, out / "opposite.a", "opposite.o", platform, arch)
    if bad_slice.returncode == 0 or meta["rejection"] not in (bad_slice.stdout + bad_slice.stderr):
        sys.exit(f"Negative control #3 failed: rc={bad_slice.returncode}, out={bad_slice.stdout!r}, err={bad_slice.stderr!r}")
    print("Verified negative control #3 (wrong-slice archive rejected)", flush=True)

    sdk_version = subprocess.check_output(
        [sys.executable, str(base / "scripts/sdk.py"), str(sdkroot), target],
        text=True,
    ).strip()
    paths = [
        dynamic_bin,
        static_bin,
        out / "host",
        work / "standalone/check.kexe",
        work / "standalone/pair.klib",
        work / "standalone/apple.klib",
        work / "patched-utils.jar",
    ]
    runtime_note = {
        "ios_simulator_arm64": (
            "standalone and Gradle framework returned 27"
            if x86sim_dev
            else "compiled, linked, and Mach-O verified on Windows host (guest runtime executed in Wave W4)"
        ),
        "ios_arm64": "physical device pending",
        "ios_x64": "not executed: x86sim runs arm64 simulator binaries; qualified at link and Mach-O level",
    }[target]
    receipt = {
        "host": "mingw_x64" if is_win else "linux_x64",
        "version": version,
        "target": target,
        "arch": arch,
        "platform": platform,
        "sdk": sdk_version,
        "minimumOS": ios_min,
        "sha256": {p.name: sha256_file(p) for p in paths},
        "negativeControls": [
            "SDK/target mismatch",
            "missing binding",
            f"wrong-slice archive preflight ({meta['other_triple']})",
        ],
        "runtime": runtime_note,
    }
    (work / "receipt.json").write_text(json.dumps(receipt, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(receipt, indent=2), flush=True)


if __name__ == "__main__":
    main()
