#!/usr/bin/env python3
"""Darwin ld64.lld wrapper for kotlin-linux-apple (darwinkit#74).

Rewrites hardcoded macOS `/Applications/Xcode*.app/Contents/Developer/...` and
`/Library/Developer/CommandLineTools/...` library/framework search paths (in
direct argv and recursively inside `@responsefile` inputs) to the staged Apple
SDK and toolchain directories, and appends Swift runtime/overlay library search
paths (`-L<sdkroot>/usr/lib/swift` and `-L<toolchain>/lib/swift/<platform>`)
when missing.
"""
from __future__ import annotations

import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile

_XCODE_DEV_RE = re.compile(
    r"^/Applications/Xcode[^/]*/Contents/Developer/(.+)$",
    re.IGNORECASE,
)
_CLT_RE = re.compile(
    r"^/Library/Developer/CommandLineTools/(.+)$",
    re.IGNORECASE,
)
_TOOLCHAIN_USR_RE = re.compile(
    r"^Toolchains/[^/]+\.xctoolchain/usr/(.+)$",
    re.IGNORECASE,
)
_PLATFORM_SDK_RE = re.compile(
    r"^Platforms/([^/]+)\.platform/Developer/SDKs/[^/]+\.sdk(?:/(.*))?$",
    re.IGNORECASE,
)
_PLATFORM_REL_RE = re.compile(
    r"^Platforms/([^/]+)\.platform/(.+)$",
    re.IGNORECASE,
)
_SWIFT_VERSIONED_RE = re.compile(
    r"^lib/swift-[0-9]+(?:\.[0-9]+)*/(.+)$",
    re.IGNORECASE,
)

_PLATFORM_TO_SWIFT_SUBDIR = {
    "ios": "iphoneos",
    "iphoneos": "iphoneos",
    "2": "iphoneos",
    "ios-simulator": "iphonesimulator",
    "ios_simulator": "iphonesimulator",
    "iphonesimulator": "iphonesimulator",
    "7": "iphonesimulator",
    "macos": "macosx",
    "macosx": "macosx",
    "1": "macosx",
    "tvos": "appletvos",
    "appletvos": "appletvos",
    "3": "appletvos",
    "tvos-simulator": "appletvsimulator",
    "tvos_simulator": "appletvsimulator",
    "appletvsimulator": "appletvsimulator",
    "8": "appletvsimulator",
    "watchos": "watchos",
    "4": "watchos",
    "watchos-simulator": "watchsimulator",
    "watchos_simulator": "watchsimulator",
    "watchsimulator": "watchsimulator",
    "9": "watchsimulator",
    "xros": "xros",
    "visionos": "xros",
    "11": "xros",
    "xros-simulator": "xrsimulator",
    "xros_simulator": "xrsimulator",
    "visionos-simulator": "xrsimulator",
    "visionos_simulator": "xrsimulator",
    "xrsimulator": "xrsimulator",
    "12": "xrsimulator",
}

_VERSION_MIN_TO_SWIFT_SUBDIR = {
    "-ios_simulator_version_min": "iphonesimulator",
    "-iphoneos_version_min": "iphoneos",
    "-ios_version_min": "iphoneos",
    "-macos_version_min": "macosx",
    "-macosx_version_min": "macosx",
    "-tvos_simulator_version_min": "appletvsimulator",
    "-tvos_version_min": "appletvos",
    "-watchos_simulator_version_min": "watchsimulator",
    "-watchos_version_min": "watchos",
    "-xros_simulator_version_min": "xrsimulator",
    "-xros_version_min": "xros",
}


def _read_rsp_text(path: Path) -> str | None:
    try:
        data = path.read_bytes()
    except OSError:
        return None
    if data.startswith(b"\xff\xfe"):
        return data[2:].decode("utf-16-le", errors="replace")
    if data.startswith(b"\xfe\xff"):
        return data[2:].decode("utf-16-be", errors="replace")
    if len(data) >= 4 and len(data) % 2 == 0 and data[1] == 0 and data[3] == 0:
        return data.decode("utf-16-le", errors="replace")
    text = data.decode("utf-8", errors="replace")
    return text.lstrip("\ufeff")


def _tokenize_rsp(content: str) -> list[str]:
    tokens: list[str] = []
    cur: list[str] = []
    in_quote: str | None = None
    i = 0
    n = len(content)
    while i < n:
        c = content[i]
        if in_quote is not None:
            if c == in_quote:
                in_quote = None
            elif c == "\\" and in_quote == '"' and i + 1 < n and content[i + 1] in ('"', "\\"):
                cur.append(content[i + 1])
                i += 1
            else:
                cur.append(c)
        elif c in ('"', "'"):
            in_quote = c
        elif c == "\\" and i + 1 < n and content[i + 1].isspace():
            cur.append(content[i + 1])
            i += 1
        elif c.isspace():
            if cur:
                tokens.append("".join(cur))
                cur.clear()
        else:
            cur.append(c)
        i += 1
    if cur:
        tokens.append("".join(cur))
    return tokens


def _format_rsp_token(token: str) -> str:
    if token and not any(ch.isspace() or ch in ('"', "'", "\\") for ch in token):
        return token
    escaped = token.replace("\\", "\\\\").replace('"', '\\"')
    return f'"{escaped}"'


def _expand_tokens(args: list[str], depth: int = 0, seen: set[Path] | None = None) -> list[str]:
    if seen is None:
        seen = set()
    out: list[str] = []
    for arg in args:
        if arg.startswith("@") and len(arg) > 1 and depth < 4:
            rsp_path = Path(arg[1:])
            try:
                resolved = rsp_path.resolve()
            except OSError:
                resolved = rsp_path
            if resolved not in seen and rsp_path.is_file():
                content = _read_rsp_text(rsp_path)
                if content is not None:
                    seen.add(resolved)
                    out.extend(_expand_tokens(_tokenize_rsp(content), depth + 1, seen))
                    continue
        out.append(arg)
    return out


def _infer_apple_dev(apple_usr: Path | None) -> Path | None:
    xcode_app = os.environ.get("XCODE_APP", "").strip()
    if xcode_app:
        cand = Path(xcode_app) / "Contents" / "Developer"
        if cand.is_dir():
            return cand
    if apple_usr is not None:
        parents = apple_usr.parents
        if len(parents) >= 3:
            tc_dir = parents[0]
            toolchains = parents[1]
            dev = parents[2]
            if tc_dir.name.lower().endswith(".xctoolchain") and toolchains.name.lower() == "toolchains":
                return dev
    return None


def _detect_sdkroot(tokens: list[str]) -> Path | None:
    i = 0
    while i < len(tokens):
        tok = tokens[i]
        if tok in ("-syslibroot", "-isysroot") and i + 1 < len(tokens):
            p = Path(tokens[i + 1])
            if p.is_dir():
                return p
            i += 2
            continue
        i += 1
    env_sdk = os.environ.get("SDKROOT", "").strip()
    if env_sdk:
        p = Path(env_sdk)
        if p.is_dir():
            return p
    return None


def _detect_swift_platform(tokens: list[str], sdkroot: Path | None) -> str | None:
    i = 0
    while i < len(tokens):
        tok = tokens[i]
        if tok == "-platform_version" and i + 1 < len(tokens):
            plat = tokens[i + 1].strip().lower()
            mapped = _PLATFORM_TO_SWIFT_SUBDIR.get(plat)
            if mapped:
                return mapped
            i += 2
            continue
        if tok in _VERSION_MIN_TO_SWIFT_SUBDIR:
            return _VERSION_MIN_TO_SWIFT_SUBDIR[tok]
        i += 1
    if sdkroot is not None:
        low = str(sdkroot).lower()
        for hint, mapped in (
            ("iphonesimulator", "iphonesimulator"),
            ("iphoneos", "iphoneos"),
            ("appletvsimulator", "appletvsimulator"),
            ("appletvos", "appletvos"),
            ("watchsimulator", "watchsimulator"),
            ("watchos", "watchos"),
            ("xrsimulator", "xrsimulator"),
            ("xros", "xros"),
            ("macosx", "macosx"),
        ):
            if hint in low:
                return mapped
    return None


def _sdkroot_matches_platform(sdkroot: Path | None, plat_name: str) -> bool:
    if sdkroot is None:
        return False
    want = plat_name.lower()
    sdk_name = sdkroot.name.lower()
    if sdk_name.startswith(want):
        rem = sdk_name[len(want) :]
        if rem == ".sdk" or (rem.endswith(".sdk") and rem[:1].isdigit()):
            return True
    norm_full = str(sdkroot).replace("\\", "/").lower()
    return f"/{want}.platform/" in norm_full


def _find_staged_sdk_in_dev(apple_dev: Path | None, plat_name: str) -> Path | None:
    if apple_dev is None:
        return None
    sdks_dir = apple_dev / "Platforms" / f"{plat_name}.platform" / "Developer" / "SDKs"
    if not sdks_dir.is_dir():
        return None
    versioned = sorted(
        (p for p in sdks_dir.iterdir() if p.is_dir() and p.name.lower().endswith(".sdk") and any(ch.isdigit() for ch in p.name)),
        key=lambda p: p.name,
    )
    if versioned:
        return versioned[-1]
    plain = sdks_dir / f"{plat_name}.sdk"
    if plain.is_dir():
        return plain
    return None


def _rewrite_xcode_path(
    raw_path: str,
    sdkroot: Path | None,
    apple_usr: Path | None,
    toolchain_dest: Path | None,
    apple_dev: Path | None,
) -> str:
    norm = raw_path.replace("\\", "/")
    m_xcode = _XCODE_DEV_RE.match(norm)
    if m_xcode:
        rel = m_xcode.group(1)
        m_tc = _TOOLCHAIN_USR_RE.match(rel)
        if m_tc:
            sub = m_tc.group(1)
            candidates: list[Path] = []
            if apple_usr is not None:
                candidates.append(apple_usr / sub)
            if toolchain_dest is not None and sub.lower().startswith(("lib/swift", "lib/clang")):
                candidates.append(toolchain_dest / sub)
            m_ver = _SWIFT_VERSIONED_RE.match(sub)
            if m_ver:
                rest = m_ver.group(1)
                if toolchain_dest is not None:
                    candidates.append(toolchain_dest / "lib" / "swift" / rest)
                if apple_usr is not None:
                    candidates.append(apple_usr / "lib" / "swift" / rest)
            for cand in candidates:
                if cand.exists():
                    return str(cand)
            if candidates:
                return str(candidates[0])
            return raw_path

        m_sdk = _PLATFORM_SDK_RE.match(rel)
        if m_sdk:
            plat_name = m_sdk.group(1)
            sub = m_sdk.group(2) or ""
            # Only map into the active sdkroot when it belongs to the same Apple platform
            # (avoid silently mapping iPhoneOS.sdk paths into iPhoneSimulator.sdk).
            if _sdkroot_matches_platform(sdkroot, plat_name):
                assert sdkroot is not None
                cand = sdkroot / sub if sub else sdkroot
                if cand.exists():
                    return str(cand)
            staged_sdk = _find_staged_sdk_in_dev(apple_dev, plat_name)
            if staged_sdk is not None:
                cand = staged_sdk / sub if sub else staged_sdk
                if cand.exists():
                    return str(cand)
            if _sdkroot_matches_platform(sdkroot, plat_name):
                assert sdkroot is not None
                return str(sdkroot / sub if sub else sdkroot)
            return raw_path

        m_plat = _PLATFORM_REL_RE.match(rel)
        if m_plat and apple_dev is not None:
            cand = apple_dev / "Platforms" / f"{m_plat.group(1)}.platform" / m_plat.group(2)
            if cand.exists():
                return str(cand)

        if apple_dev is not None:
            cand = apple_dev / rel
            if cand.exists():
                return str(cand)
        return raw_path

    m_clt = _CLT_RE.match(norm)
    if m_clt:
        rel = m_clt.group(1)
        if rel.lower().startswith("usr/"):
            sub = rel[4:]
            if apple_usr is not None:
                cand = apple_usr / sub
                if cand.exists():
                    return str(cand)
            m_ver = _SWIFT_VERSIONED_RE.match(sub)
            if m_ver:
                rest = m_ver.group(1)
                for base in (toolchain_dest, apple_usr):
                    if base is not None:
                        cand = base / "lib" / "swift" / rest
                        if cand.exists():
                            return str(cand)
        m_clt_sdk = re.match(r"^SDKs/([^/]+)\.sdk(?:/(.*))?$", rel, re.IGNORECASE)
        if m_clt_sdk and sdkroot is not None:
            sdk_stem = re.sub(r"[0-9.]+$", "", m_clt_sdk.group(1))
            sub = m_clt_sdk.group(2) or ""
            if _sdkroot_matches_platform(sdkroot, sdk_stem):
                cand = sdkroot / sub if sub else sdkroot
                if cand.exists():
                    return str(cand)
    return raw_path


def _write_temp_rsp(tokens: list[str], temp_files: list[Path]) -> Path:
    fd, tmp_name = tempfile.mkstemp(prefix="dk-ld-", suffix=".rsp")
    try:
        with os.fdopen(fd, "w", encoding="utf-8", newline="\n") as fp:
            fp.write("\n".join(_format_rsp_token(t) for t in tokens) + "\n")
    except Exception:
        try:
            os.unlink(tmp_name)
        except OSError:
            pass
        raise
    tmp_path = Path(tmp_name)
    temp_files.append(tmp_path)
    return tmp_path


def _rewrite_args_recursive(
    args: list[str],
    sdkroot: Path | None,
    apple_usr: Path | None,
    toolchain_dest: Path | None,
    apple_dev: Path | None,
    temp_files: list[Path],
    depth: int = 0,
    seen: set[Path] | None = None,
) -> tuple[list[str], bool]:
    if seen is None:
        seen = set()
    out: list[str] = []
    changed = False
    i = 0
    while i < len(args):
        arg = args[i]
        if arg in ("-L", "-F") and i + 1 < len(args):
            nxt = args[i + 1]
            rewritten = _rewrite_xcode_path(nxt, sdkroot, apple_usr, toolchain_dest, apple_dev)
            if rewritten != nxt:
                changed = True
            out.append(arg)
            out.append(rewritten)
            i += 2
            continue
        if len(arg) > 2 and arg[:2] in ("-L", "-F"):
            prefix = arg[:2]
            val = arg[2:]
            rewritten = _rewrite_xcode_path(val, sdkroot, apple_usr, toolchain_dest, apple_dev)
            if rewritten != val:
                changed = True
            out.append(prefix + rewritten)
            i += 1
            continue
        if arg.startswith("@") and len(arg) > 1 and depth < 4:
            rsp_path = Path(arg[1:])
            try:
                resolved = rsp_path.resolve()
            except OSError:
                resolved = rsp_path
            if resolved not in seen and rsp_path.is_file():
                content = _read_rsp_text(rsp_path)
                if content is not None:
                    seen_branch = set(seen)
                    seen_branch.add(resolved)
                    rsp_tokens = _tokenize_rsp(content)
                    new_tokens, rsp_changed = _rewrite_args_recursive(
                        rsp_tokens,
                        sdkroot,
                        apple_usr,
                        toolchain_dest,
                        apple_dev,
                        temp_files,
                        depth=depth + 1,
                        seen=seen_branch,
                    )
                    if rsp_changed:
                        tmp_path = _write_temp_rsp(new_tokens, temp_files)
                        out.append("@" + str(tmp_path))
                        changed = True
                        i += 1
                        continue
        out.append(arg)
        i += 1
    return out, changed


def _collect_existing_lib_dirs(tokens: list[str]) -> set[str]:
    dirs: set[str] = set()
    i = 0
    while i < len(tokens):
        tok = tokens[i]
        if tok == "-L" and i + 1 < len(tokens):
            val = tokens[i + 1]
            i += 2
        elif tok.startswith("-L") and len(tok) > 2:
            val = tok[2:]
            i += 1
        else:
            i += 1
            continue
        try:
            dirs.add(str(Path(val).resolve()))
        except OSError:
            dirs.add(val)
    return dirs


def transform_linker_args(
    user_args: list[str],
    apple_usr: Path | None,
    toolchain_dest: Path | None,
) -> tuple[list[str], list[Path]]:
    """Return `(final_args, temp_rsp_files_to_cleanup)` for `ld64.lld`."""
    expanded = _expand_tokens(user_args)
    sdkroot = _detect_sdkroot(expanded)
    swift_plat = _detect_swift_platform(expanded, sdkroot)
    apple_dev = _infer_apple_dev(apple_usr)
    relocatable = "-r" in expanded

    temp_files: list[Path] = []
    try:
        rewritten_top, _ = _rewrite_args_recursive(
            user_args,
            sdkroot,
            apple_usr,
            toolchain_dest,
            apple_dev,
            temp_files,
        )
    except Exception:
        for tf in temp_files:
            try:
                tf.unlink(missing_ok=True)
            except OSError:
                pass
        raise

    if not relocatable:
        effective_after = _expand_tokens(rewritten_top)
        existing_libs = _collect_existing_lib_dirs(effective_after)
        candidates: list[Path] = []
        if sdkroot is not None:
            candidates.append(sdkroot / "usr" / "lib" / "swift")
        if swift_plat is not None:
            if toolchain_dest is not None and (toolchain_dest / "lib" / "swift" / swift_plat).is_dir():
                candidates.append(toolchain_dest / "lib" / "swift" / swift_plat)
            elif apple_usr is not None and (apple_usr / "lib" / "swift" / swift_plat).is_dir():
                candidates.append(apple_usr / "lib" / "swift" / swift_plat)
        for cand in candidates:
            if not cand.is_dir():
                continue
            try:
                key = str(cand.resolve())
            except OSError:
                key = str(cand)
            if key not in existing_libs:
                existing_libs.add(key)
                rewritten_top.append(f"-L{cand}")

    return rewritten_top, temp_files


def main(argv: list[str] | None = None) -> int:
    raw = list(sys.argv[1:] if argv is None else argv)
    real_ld = os.environ.get("DARWINKIT_LD_REAL", "")
    apple_usr_str = os.environ.get("DARWINKIT_APPLE_TOOLCHAIN_USR", "")
    dest_str = os.environ.get("DARWINKIT_APPLE_TOOLCHAIN_DEST", "")

    user_args: list[str] = []
    i = 0
    while i < len(raw):
        tok = raw[i]
        if tok == "--":
            user_args = raw[i + 1 :]
            break
        if tok == "--real-ld" and i + 1 < len(raw):
            real_ld = raw[i + 1]
            i += 2
        elif tok == "--apple-usr" and i + 1 < len(raw):
            apple_usr_str = raw[i + 1]
            i += 2
        elif tok == "--toolchain-dest" and i + 1 < len(raw):
            dest_str = raw[i + 1]
            i += 2
        else:
            user_args = raw[i:]
            break

    if not real_ld:
        sys.exit("ld_wrapper: missing --real-ld")

    apple_usr = Path(apple_usr_str) if apple_usr_str else None
    toolchain_dest = Path(dest_str) if dest_str else Path(__file__).resolve().parent.parent

    final_args, temp_files = transform_linker_args(user_args, apple_usr, toolchain_dest)
    argv0 = real_ld
    if os.name != "nt":
        real_name = Path(real_ld).name.lower()
        # Defense-in-depth for LLVM multicall binaries (e.g. lld / lld-18 / llvm):
        # ensure argv[0] selects the Mach-O ld64.lld driver flavor.
        if real_name in ("lld", "llvm") or real_name.startswith(("lld-", "llvm-")):
            argv0 = str(Path(real_ld).with_name("ld64.lld"))
    if not temp_files and os.name != "nt":
        os.execv(real_ld, [argv0, *final_args])
    try:
        if os.name != "nt" and argv0 != real_ld:
            res = subprocess.run([argv0, *final_args], executable=real_ld)
        else:
            res = subprocess.run([real_ld, *final_args])
        return res.returncode
    finally:
        for tf in temp_files:
            try:
                tf.unlink(missing_ok=True)
            except OSError:
                pass


if __name__ == "__main__":
    raise SystemExit(main())
