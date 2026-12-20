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


def _link_dir(src: Path, dst: Path) -> None:
    if dst.exists() or dst.is_symlink():
        if dst.is_symlink() or dst.is_file():
            dst.unlink()
        else:
            shutil.rmtree(dst)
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

    if dest.exists():
        shutil.rmtree(dest)
    dest_bin = dest / "bin"
    dest_lib = dest / "lib"
    dest_bin.mkdir(parents=True, exist_ok=True)
    dest_lib.mkdir(parents=True, exist_ok=True)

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

    if os.name == "nt":
        shim_src = _find_shim_exe()
        for name, llvm_name in specs:
            src = None
            extra_args = []
            extra_envs = []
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
                        _write_win_shim(dest_bin, name, shim_src, shim_src, mode="noop")
                        continue
                elif src is None:
                    w = shutil.which(llvm_name)
                    if w:
                        src = Path(os.path.abspath(w))
            if src is None or not src.is_file():
                sys.exit(f"Missing required LLVM/Darwin tool '{llvm_name}' in {llvm_bin}")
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
        ld_wrapper_src = Path(__file__).resolve().with_name("ld_wrapper.py")
        if not ld_wrapper_src.is_file():
            sys.exit(f"Missing ld wrapper script: {ld_wrapper_src}")
        ld_wrapper_dst = dest_bin / "_ld_wrapper.py"
        shutil.copy2(ld_wrapper_src, ld_wrapper_dst)
        ld_wrapper_dst.chmod(ld_wrapper_dst.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
        py_exe = sys.executable or shutil.which("python3") or "/usr/bin/python3"

        for name, llvm_name in specs:
            if name == "ld" and ld64_override and Path(ld64_override).is_file():
                # Preserve symlink basename for LLVM multicall binaries (e.g. ld64.lld -> lld).
                src = Path(os.path.abspath(ld64_override))
            else:
                src = llvm_bin / llvm_name
                if not (src.is_file() and os.access(src, os.X_OK)):
                    cands = [llvm_name, "llvm-dsymutil"] if name == "dsymutil" else [llvm_name]
                    for cand in cands:
                        p = llvm_bin / cand
                        if p.is_file() and os.access(p, os.X_OK):
                            src = p
                            break
                        w = shutil.which(cand)
                        if w:
                            src = Path(os.path.abspath(w))
                            break
            if not src.is_file() or not os.access(src, os.X_OK):
                sys.exit(f"Missing executable tool: {src}")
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
            elif name in ("libtool", "strip"):
                dst.write_text(f"#!/usr/bin/env bash\nexec {shlex.quote(str(src))} \"$@\"\n", encoding="utf-8")
                dst.chmod(dst.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
            else:
                os.symlink(src, dst)

    for subdir in ("clang", "swift"):
        src_dir = apple_usr / "lib" / subdir
        if not src_dir.is_dir():
            sys.exit(f"Missing Apple toolchain lib directory: {src_dir}")
        _link_dir(src_dir, dest_lib / subdir)

    print(f"Prepared Apple toolchain view at {dest}", flush=True)


if __name__ == "__main__":
    main()
