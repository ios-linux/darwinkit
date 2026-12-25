#!/usr/bin/env python3
"""Construct a destination-specific executable view of a staged Xcode toolchain (Linux + Windows)."""
import os
from pathlib import Path
import shlex
import shutil
import stat
import subprocess
import sys


def _find_exe(base_dir: Path, stem: str) -> Path | None:
    candidates = [base_dir / f"{stem}.exe", base_dir / stem] if os.name == "nt" else [base_dir / stem]
    for c in candidates:
        if c.is_file():
            return c
    return None


def _find_shim_exe() -> Path:
    env_shim = os.environ.get("DARWINKIT_SHIM_EXE", "")
    if env_shim and Path(env_shim).is_file():
        return Path(env_shim).resolve()
    found = shutil.which("darwinkit-shim.exe") or shutil.which("darwinkit-shim")
    if found:
        return Path(found).resolve()
    raise FileNotFoundError("darwinkit-shim.exe not found (set DARWINKIT_SHIM_EXE or add to PATH)")


def _write_win_shim(
    dest_bin: Path,
    name: str,
    target: Path,
    shim_src: Path,
    mode: str = "passthrough",
    extra_args=None,
    extra_envs=None,
) -> None:
    exe_dst = dest_bin / f"{name}.exe"
    shim_dst = dest_bin / f"{name}.shim"
    lines = [f"mode={mode}", f"target={target}"]
    for a in extra_args or []:
        lines.append(f"arg={a}")
    for k, v in extra_envs or []:
        lines.append(f"env={k}={v}")
    shim_dst.write_text("\n".join(lines) + "\n", encoding="utf-8")
    shutil.copy2(shim_src, exe_dst)


_LLVM_VERSION_SUFFIXES = ("21", "20", "19", "18")
_FILE_ATTRIBUTE_REPARSE_POINT = 0x400


def _is_reparse_or_junction(path: Path) -> bool:
    if hasattr(os.path, "isjunction"):
        try:
            if os.path.isjunction(path):
                return True
        except OSError:
            pass
    try:
        st = os.lstat(path)
    except OSError:
        return False
    return bool(getattr(st, "st_file_attributes", 0) & _FILE_ATTRIBUTE_REPARSE_POINT)


def _rmtree_junction_safe(path: Path) -> None:
    """Remove a file, symlink, NTFS junction, or directory tree without traversing junctions (Python 3.11 safe)."""
    if not os.path.lexists(path):
        return
    if path.is_symlink() or path.is_file():
        path.unlink()
        return
    if _is_reparse_or_junction(path):
        os.rmdir(path)
        return
    with os.scandir(path) as it:
        for entry in it:
            child = Path(entry.path)
            if entry.is_symlink() or not entry.is_dir(follow_symlinks=False):
                os.unlink(entry.path)
            elif _is_reparse_or_junction(child):
                os.rmdir(entry.path)
            else:
                _rmtree_junction_safe(child)
    os.rmdir(path)


def _needs_script_wrapper(src: Path) -> bool:
    """Return True if a POSIX script uses $0 / dirname / BASH_SOURCE / readlink (breaks if symlinked)."""
    try:
        with src.open("rb") as fp:
            head = fp.read(4096)
    except OSError:
        return False
    if not head.startswith(b"#!"):
        return False
    return any(tok in head for tok in (b"dirname", b"$0", b"${0", b"BASH_SOURCE", b"readlink"))


def _swift_bin_dir() -> Path | None:
    swift = shutil.which("swift")
    if not swift:
        return None
    try:
        return Path(swift).resolve().parent
    except OSError:
        return Path(swift).parent


def _find_posix_tool(
    llvm_bin: Path,
    cands: list[str],
    *,
    avoid_dir: Path | None = None,
) -> Path | None:
    def _is_exec(p: Path) -> bool:
        return p.is_file() and os.access(p, os.X_OK)

    def _is_avoided(p: Path) -> bool:
        if avoid_dir is None:
            return False
        try:
            return p.resolve().parent == avoid_dir
        except OSError:
            return p.parent == avoid_dir

    # 1. Explicit llvm_bin (exact and versioned suffixes)
    for cand in cands:
        for suffix in ("", *(f"-{v}" for v in _LLVM_VERSION_SUFFIXES)):
            p = llvm_bin / f"{cand}{suffix}"
            if _is_exec(p):
                return Path(os.path.abspath(p))

    # 2. PATH search (avoiding Swift's bundled ld64.lld when a real LLVM ld64.lld exists; #51)
    fallback: Path | None = None
    path_dirs = [Path(d) for d in os.environ.get("PATH", "").split(os.pathsep) if d]
    for cand in cands:
        for suffix in ("", *(f"-{v}" for v in _LLVM_VERSION_SUFFIXES)):
            name = f"{cand}{suffix}"
            for d in path_dirs:
                p = d / name
                if _is_exec(p):
                    if _is_avoided(p):
                        if fallback is None:
                            fallback = Path(os.path.abspath(p))
                    else:
                        return Path(os.path.abspath(p))
    return fallback


def _link_dir(src: Path, dst: Path) -> None:
    if os.path.lexists(dst):
        _rmtree_junction_safe(dst)
    try:
        os.symlink(src, dst, target_is_directory=True)
        return
    except OSError:
        pass
    if os.name == "nt":
        # Junctions work without Developer Mode or Administrator elevation on NTFS.
        res = subprocess.run(
            ["cmd.exe", "/c", "mklink", "/J", str(dst), str(src)],
            capture_output=True,
            text=True,
        )
        if res.returncode == 0 and dst.exists():
            return
    shutil.copytree(src, dst, symlinks=True)


def main() -> None:
    if len(sys.argv) != 4:
        sys.exit("Usage: toolchain.py <dest> <llvm_tools_root> <apple_toolchain_usr>")
    dest = Path(sys.argv[1]).resolve()
    llvm_tools = Path(sys.argv[2]).resolve()
    apple_usr = Path(sys.argv[3]).resolve()

    if not llvm_tools.is_dir():
        sys.exit(f"Missing LLVM tools directory: {llvm_tools}")
    if not apple_usr.is_dir():
        sys.exit(f"Missing Apple toolchain usr directory: {apple_usr}")
    for subdir in ("clang", "swift"):
        src_dir = apple_usr / "lib" / subdir
        if not src_dir.is_dir():
            sys.exit(f"Missing Apple toolchain lib directory: {src_dir}")

    llvm_bin = llvm_tools / "bin"
    ld64_override = os.environ.get("LD64_LLD", "")
    pkgtools = os.environ.get("DARWINKIT_PKGTOOLS_EXE", "") or shutil.which("darwinkit-pkgtools") or ""

    specs = [
        ("ld", "ld64.lld"),
        ("libtool", "llvm-libtool-darwin"),
        ("strip", "llvm-strip"),
        ("dsymutil", "dsymutil"),
        ("clang", "clang"),
        ("clang++", "clang++"),
    ]

    # Pre-resolve and validate all required tools BEFORE wiping any existing dest view.
    resolved_win: list[tuple[str, Path, str, list[str], list[tuple[str, str]]]] = []
    resolved_posix: list[tuple[str, Path, list[str]]] = []
    shim_src: Path | None = None
    ld_wrapper_src: Path | None = None

    if os.name == "nt":
        shim_src = _find_shim_exe()
        for name, llvm_name in specs:
            src = None
            extra_args: list[str] = []
            extra_envs: list[tuple[str, str]] = []
            mode = "passthrough"
            if name == "ld":
                mode = "ld64_lld"
                extra_envs = [
                    ("DARWINKIT_APPLE_TOOLCHAIN_USR", str(apple_usr)),
                    ("DARWINKIT_APPLE_TOOLCHAIN_DEST", str(dest)),
                ]
            if name == "ld" and ld64_override and Path(ld64_override).is_file():
                # Preserve symlink basename for LLVM multicall binaries (e.g. ld64.lld -> lld).
                src = Path(os.path.abspath(ld64_override))
            else:
                src = _find_exe(llvm_bin, llvm_name)
                if src is None and name == "libtool" and pkgtools and Path(pkgtools).is_file():
                    src = Path(os.path.abspath(pkgtools))
                    extra_args = ["libtool"]
                elif src is None and name == "dsymutil":
                    # Check llvm-dsymutil, PATH, and Swift for Windows toolchain before noop fallback.
                    src = _find_exe(llvm_bin, "llvm-dsymutil")
                    if src is None:
                        w = shutil.which("dsymutil") or shutil.which("llvm-dsymutil")
                        if w:
                            src = Path(os.path.abspath(w))
                    if src is None:
                        local_app = os.environ.get("LOCALAPPDATA", "")
                        if local_app:
                            swift_tc = Path(local_app) / "Programs/Swift/Toolchains"
                            if swift_tc.is_dir():
                                for cand in sorted(swift_tc.glob("*/usr/bin/dsymutil.exe"), reverse=True):
                                    if cand.is_file():
                                        src = Path(os.path.abspath(cand))
                                        break
                    if src is None:
                        # Write a clean PE64 noop shim when dsymutil is not installed alongside LLVM.
                        resolved_win.append((name, shim_src, "noop", [], []))
                        continue
                elif src is None:
                    w = shutil.which(llvm_name)
                    if w:
                        src = Path(os.path.abspath(w))
            if src is None or not src.is_file():
                sys.exit(f"Missing required LLVM/Darwin tool '{llvm_name}' in {llvm_bin}")
            resolved_win.append((name, src, mode, extra_args, extra_envs))
    else:
        ld_wrapper_src = Path(__file__).resolve().with_name("ld_wrapper.py")
        if not ld_wrapper_src.is_file():
            sys.exit(f"Missing ld wrapper script: {ld_wrapper_src}")
        swift_dir = _swift_bin_dir()

        for name, llvm_name in specs:
            extra_args = []
            src: Path | None = None
            if name == "ld" and ld64_override and Path(ld64_override).is_file():
                # Preserve symlink basename for LLVM multicall binaries (e.g. ld64.lld -> lld).
                src = Path(os.path.abspath(ld64_override))
            else:
                cands = [llvm_name, "llvm-dsymutil"] if name == "dsymutil" else [llvm_name]
                src = _find_posix_tool(
                    llvm_bin,
                    cands,
                    avoid_dir=swift_dir if name == "ld" else None,
                )
                if src is None and name == "libtool" and pkgtools and Path(pkgtools).is_file() and os.access(pkgtools, os.X_OK):
                    src = Path(os.path.abspath(pkgtools))
                    extra_args = ["libtool"]
            if src is None or not src.is_file() or not os.access(src, os.X_OK):
                sys.exit(f"Missing executable tool '{llvm_name}' in {llvm_bin}")
            resolved_posix.append((name, src, extra_args))

    if os.path.lexists(dest):
        _rmtree_junction_safe(dest)
    dest_bin = dest / "bin"
    dest_lib = dest / "lib"
    dest_bin.mkdir(parents=True, exist_ok=True)
    dest_lib.mkdir(parents=True, exist_ok=True)

    if os.name == "nt":
        assert shim_src is not None
        for name, src, mode, extra_args, extra_envs in resolved_win:
            _write_win_shim(
                dest_bin,
                name,
                src,
                shim_src,
                mode=mode,
                extra_args=extra_args,
                extra_envs=extra_envs,
            )
    else:
        assert ld_wrapper_src is not None
        ld_wrapper_dst = dest_bin / "_ld_wrapper.py"
        shutil.copy2(ld_wrapper_src, ld_wrapper_dst)
        ld_wrapper_dst.chmod(ld_wrapper_dst.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
        py_exe = sys.executable or shutil.which("python3") or "/usr/bin/python3"

        for name, src, extra_args in resolved_posix:
            dst = dest_bin / name
            if name == "ld":
                dst.write_text(
                    "#!/usr/bin/env bash\n"
                    f"exec {shlex.quote(py_exe)} \"$(dirname \"$0\")/_ld_wrapper.py\" "
                    f"--real-ld {shlex.quote(str(src))} "
                    f"--apple-usr {shlex.quote(str(apple_usr))} "
                    f"--toolchain-dest {shlex.quote(str(dest))} "
                    "-- \"$@\"\n",
                    encoding="utf-8",
                )
                dst.chmod(dst.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
            elif name in ("libtool", "strip") or extra_args or _needs_script_wrapper(src):
                extra_part = (" " + " ".join(shlex.quote(a) for a in extra_args)) if extra_args else ""
                dst.write_text(
                    f"#!/usr/bin/env bash\nexec {shlex.quote(str(src))}{extra_part} \"$@\"\n",
                    encoding="utf-8",
                )
                dst.chmod(dst.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
            else:
                os.symlink(src, dst)

    for subdir in ("clang", "swift"):
        _link_dir(apple_usr / "lib" / subdir, dest_lib / subdir)

    print(f"Prepared Apple toolchain view at {dest}", flush=True)


if __name__ == "__main__":
    main()
