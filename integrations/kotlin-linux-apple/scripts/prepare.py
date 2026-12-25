#!/usr/bin/env python3
"""Prepare a patched Kotlin/Native distribution for Linux (linux_x64) or Windows (mingw_x64) hosts."""
import hashlib
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tarfile
import time
import urllib.request
import zipfile

# Reuse pure-Python Maven downloader from patch-compiler/compile.py and target/SDK helpers from sdk.py
_BASE = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(_BASE / "patch-compiler"))
sys.path.insert(0, str(Path(__file__).resolve().parent))
from compile import fetch_maven  # noqa: E402
import macho as macho_mod  # noqa: E402
import sdk as sdk_mod  # noqa: E402


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def download_url(url: str, dest: Path) -> None:
    last_err = None
    tmp = dest.with_name(f"{dest.name}.{os.getpid()}.part")
    for attempt in range(1, 6):
        try:
            req = urllib.request.Request(url, headers={"User-Agent": "darwinkit-kmp/1.0"})
            with urllib.request.urlopen(req, timeout=180) as resp, tmp.open("wb") as out:
                while True:
                    chunk = resp.read(1 << 20)
                    if not chunk:
                        break
                    out.write(chunk)
            os.replace(tmp, dest)
            return
        except Exception as exc:
            last_err = exc
            try:
                tmp.unlink(missing_ok=True)
            except OSError:
                pass
            if attempt < 5:
                time.sleep(attempt * 5)
    raise RuntimeError(f"Failed to download {url}: {last_err}")


def _win_long_path(p: Path) -> str:
    """Return an extended-length ``\\\\?\\`` path on Windows so >260-char `.knm` paths succeed even with LongPathsEnabled=0."""
    s = os.path.abspath(str(p))
    if os.name != "nt":
        return s
    if s.startswith("\\\\?\\") or s.startswith("\\\\.\\"):
        return s
    if s.startswith("\\\\"):
        return "\\\\?\\UNC\\" + s[2:]
    return "\\\\?\\" + s


def _rmtree_safe(p: Path) -> None:
    target = _win_long_path(p)
    if os.path.exists(target):
        shutil.rmtree(target)


def _ensure_within(root: Path, candidate: Path, label: str) -> Path:
    if os.name == "nt":
        root_res = root.resolve()
        cand_res = candidate.resolve()
        root_norm = os.path.normcase(os.path.normpath(_win_long_path(root_res)))
        cand_norm = os.path.normcase(os.path.normpath(_win_long_path(cand_res)))
        prefix = root_norm if root_norm.endswith("\\") else root_norm + "\\"
        if cand_norm != root_norm and not cand_norm.startswith(prefix):
            raise RuntimeError(f"Unsafe path escaping extraction root ({label}): {candidate}")
        return Path(os.path.normpath(os.path.abspath(str(cand_res))))
    root_res = root.resolve()
    cand_res = candidate.resolve()
    if cand_res != root_res and not cand_res.is_relative_to(root_res):
        raise RuntimeError(f"Unsafe path escaping extraction root ({label}): {candidate}")
    return cand_res


def extract_host_archive(archive: Path, dest_kn: Path) -> None:
    extract_tmp = dest_kn.parent / f"_host_extract.{os.getpid()}"
    _rmtree_safe(extract_tmp)
    os.makedirs(_win_long_path(extract_tmp), exist_ok=True)
    try:
        if archive.name.endswith(".zip"):
            with zipfile.ZipFile(archive) as zf:
                for info in zf.infolist():
                    norm = info.filename.replace("\\", "/")
                    if norm.startswith("/") or (len(norm) >= 2 and norm[1] == ":") or (os.name == "nt" and ":" in norm):
                        raise RuntimeError(f"Unsafe absolute or ADS zip member: {info.filename!r}")
                    dst = _ensure_within(extract_tmp, extract_tmp / norm, info.filename)
                    dst_lp = _win_long_path(dst)
                    if info.is_dir():
                        os.makedirs(dst_lp, exist_ok=True)
                    else:
                        os.makedirs(_win_long_path(dst.parent), exist_ok=True)
                        with zf.open(info, "r") as src, open(dst_lp, "wb") as out:
                            shutil.copyfileobj(src, out)
                        # Preserve executable mode bits on POSIX hosts
                        if os.name != "nt":
                            mode = (info.external_attr >> 16) & 0o777
                            if mode:
                                os.chmod(dst_lp, mode)
        else:
            with tarfile.open(archive, "r:gz") as tf:
                if sys.version_info >= (3, 12):
                    tf.extractall(extract_tmp, filter="tar")
                else:
                    for member in tf.getmembers():
                        dst_m = _ensure_within(extract_tmp, extract_tmp / member.name, member.name)
                        if member.issym() or member.islnk():
                            ln = member.linkname.replace("\\", "/")
                            if ln.startswith("/") or (len(ln) >= 2 and ln[1] == ":"):
                                raise RuntimeError(f"Unsafe absolute tar link: {member.name} -> {member.linkname}")
                            base_dir = dst_m.parent if member.issym() else extract_tmp
                            _ensure_within(extract_tmp, base_dir / ln, f"{member.name} -> {member.linkname}")
                    tf.extractall(extract_tmp)
        roots = [p for p in extract_tmp.iterdir() if p.is_dir()]
        if len(roots) != 1:
            raise RuntimeError(f"Expected 1 top-level directory in {archive.name}, found {[r.name for r in roots]}")
        _rmtree_safe(dest_kn)
        shutil.move(_win_long_path(roots[0]), _win_long_path(dest_kn))
    finally:
        _rmtree_safe(extract_tmp)


def overlay_darwin_targets_from_tar(darwin_tar: Path, dest_kn: Path, targets: list[str] | tuple[str, ...]) -> None:
    """Selectively extract the 3 target subtrees for all requested Apple targets in a single tar pass."""
    target_list = list(dict.fromkeys(targets))
    if not target_list:
        raise ValueError("overlay_darwin_targets_from_tar requires at least one target")
    prefix_by_target = {
        t: (
            f"konan/targets/{t}/",
            f"klib/platform/{t}/",
            f"klib/common/stdlib/default/targets/{t}/",
        )
        for t in target_list
    }
    dest_root = dest_kn.resolve()
    extracted = {t: 0 for t in target_list}
    deferred_symlinks: list[tuple[Path, str, Path]] = []
    with tarfile.open(darwin_tar, "r|gz") as tf:
        for member in tf:
            tf.members = []
            parts = member.name.lstrip("./").split("/", 1)
            if len(parts) < 2:
                continue
            rel = parts[1].replace("\\", "/")
            matched_target = None
            for t, prefixes in prefix_by_target.items():
                if any(rel == p.rstrip("/") or rel.startswith(p) for p in prefixes):
                    matched_target = t
                    break
            if matched_target is None:
                continue
            dst = dest_root / rel
            _ensure_within(dest_root, dst, member.name)
            dst_lp = _win_long_path(dst)
            parent_lp = _win_long_path(dst.parent)
            if member.isdir():
                os.makedirs(dst_lp, exist_ok=True)
            elif member.isfile():
                os.makedirs(parent_lp, exist_ok=True)
                with tf.extractfile(member) as src, open(dst_lp, "wb") as out:
                    shutil.copyfileobj(src, out)
                extracted[matched_target] += 1
            elif member.issym():
                link_norm = member.linkname.replace("\\", "/")
                if link_norm.startswith("/") or (len(link_norm) >= 2 and link_norm[1] == ":"):
                    continue
                resolved_target = _ensure_within(
                    dest_root, dst.parent / link_norm, f"{member.name} -> {member.linkname}"
                )
                deferred_symlinks.append((dst, member.linkname, resolved_target))

    # Materialize symlinks after all regular files are extracted so Windows copy fallback
    # resolves forward-referenced symlink targets cleanly (e.g. without Developer Mode).
    for dst, linkname, resolved_target in deferred_symlinks:
        dst_lp = _win_long_path(dst)
        parent_lp = _win_long_path(dst.parent)
        os.makedirs(parent_lp, exist_ok=True)
        try:
            if os.path.lexists(dst_lp):
                if os.path.isdir(dst_lp) and not os.path.islink(dst_lp):
                    continue
                os.unlink(dst_lp)
            os.symlink(linkname, dst_lp)
        except OSError:
            target_lp = _win_long_path(resolved_target)
            if os.path.isfile(target_lp):
                shutil.copy2(target_lp, dst_lp)
            elif os.path.isdir(target_lp):
                shutil.copytree(target_lp, dst_lp, symlinks=True)
            else:
                print(
                    f"Warning: could not create symlink or copy target for {dst} -> {linkname}",
                    file=sys.stderr,
                    flush=True,
                )
    for t in target_list:
        if extracted[t] == 0:
            raise RuntimeError(f"Extracted 0 files for target {t} from {darwin_tar.name}")
    summary = ", ".join(f"{t}={extracted[t]}" for t in target_list)
    print(f"Merged Apple target files ({summary}) into {dest_kn}", flush=True)


def overlay_darwin_target_from_tar(darwin_tar: Path, dest_kn: Path, target: str) -> None:
    """Backwards-compatible single-target wrapper around overlay_darwin_targets_from_tar."""
    overlay_darwin_targets_from_tar(darwin_tar, dest_kn, [target])


def build_konan_properties_addition(
    host_key: str,
    apple_tc: Path,
    targets: list[str],
    sdk_roots: dict[str, Path],
    sdk_versions: dict[str, str],
    ios_min: str,
) -> str:
    lines = [
        "",
        f"# darwinkit {host_key} Apple cross-compilation properties (forward slashes for Java .properties)",
        f"additionalToolsDir.{host_key}={prop_path(apple_tc)}",
    ]
    for target in targets:
        lines.extend([
            f"targetSysRoot.{target}={prop_path(sdk_roots[target])}",
            f"targetToolchain.{host_key}-{target}={prop_path(apple_tc)}",
            f"osVersionMin.{target}={ios_min}",
            f"sdkVersion.{target}={sdk_versions[target]}",
        ])
    return "\n".join(lines) + "\n"


def prop_path(p: Path) -> str:
    # Java .properties treats backslashes as escapes; forward slashes work cleanly in File() on Windows & Linux.
    return str(p.resolve()).replace("\\", "/")


def _require_env(key: str) -> str:
    val = (os.environ.get(key) or "").strip()
    if not val:
        sys.exit(f"prepare.py: {key} environment variable must be set and non-empty")
    return val


def main() -> None:
    base = _BASE
    work = Path(_require_env("XTOOL_WORK")).resolve()
    version = _require_env("KOTLIN_VERSION")
    try:
        targets = sdk_mod.parse_targets()
        ios_min = macho_mod.normalize_ios_min(os.environ.get("IOS_MIN"))
    except ValueError as exc:
        sys.exit(str(exc))
    apple_tc = Path(_require_env("APPLE_TOOLCHAIN")).resolve()
    is_win = os.name == "nt"
    host_key = "mingw_x64" if is_win else "linux_x64"

    if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+(-[A-Za-z0-9._-]+)?", version):
        sys.exit(f"Invalid KOTLIN_VERSION: {version}")

    work.mkdir(parents=True, exist_ok=True)
    patched_utils = work / "patched-utils.jar"
    if not patched_utils.is_file():
        sys.exit(
            f"Missing {patched_utils}: run build_fast.py / build-fast.sh first before prepare.py"
        )

    manifest_name = f"kotlin-{version}-windows.sha256" if is_win else f"kotlin-{version}.sha256"
    releases = base / "public-tool-inputs" / manifest_name
    if not releases.is_file():
        sys.exit(f"Missing release manifest: {releases}")

    sdk_roots: dict[str, Path] = {}
    sdk_versions: dict[str, str] = {}
    for target in targets:
        try:
            t_sdk = sdk_mod.resolve_sdk_for_target(target, targets)
            if not t_sdk.is_dir():
                sys.exit(f"Missing required SDK directory for {target}: {t_sdk}")
            t_ver = sdk_mod.validate_sdk(t_sdk, target)
        except ValueError as exc:
            sys.exit(str(exc))
        sdk_roots[target] = t_sdk
        sdk_versions[target] = t_ver

    if not apple_tc.is_dir():
        sys.exit(f"Missing required directory: {apple_tc}")
    ext = ".exe" if is_win else ""
    for tool in ("ld", "libtool", "strip", "dsymutil"):
        tpath = apple_tc / "bin" / f"{tool}{ext}"
        if not tpath.is_file():
            sys.exit(f"Missing Apple toolchain binary: {tpath}")
    if not (apple_tc / "lib/swift/clang/include/stddef.h").is_file():
        sys.exit(f"Missing Apple builtin clang headers under {apple_tc}/lib/swift/clang")

    archive_cache = os.environ.get("KOTLIN_RELEASE_ARCHIVES", "")
    host_archive = None
    darwin_archive = None
    for line in releases.read_text(encoding="utf-8").splitlines():
        if not line.strip():
            continue
        digest, url = line.split()
        name = url.rsplit("/", 1)[-1]
        if archive_cache:
            archive = Path(archive_cache) / name
        else:
            archive = work / name
            if not archive.is_file():
                download_url(url, archive)
        actual = sha256_file(archive)
        if actual != digest:
            sys.exit(f"SHA-256 mismatch for {archive}: expected {digest}, got {actual}")
        if "macos-aarch64" in name:
            darwin_archive = archive
        else:
            host_archive = archive

    if host_archive is None or darwin_archive is None:
        sys.exit(f"Manifest {releases} must specify both host and macos-aarch64 archives")

    kn_dir = work / "kn"
    extract_host_archive(host_archive, kn_dir)
    overlay_darwin_targets_from_tar(darwin_archive, kn_dir, targets)

    # Fetch and SHA-256-verify the two Maven release modules for the local Gradle overlay repository.
    pins = {}
    for line in (base / "release-maven.sha256").read_text(encoding="utf-8").splitlines():
        if line.strip():
            d, n = line.split()
            pins[n] = d

    maven_jars = []
    for component in ("kotlin-native-utils", "kotlin-compiler-embeddable"):
        module = f"org/jetbrains/kotlin/{component}/{version}"
        artifact = f"{component}-{version}"
        mod_dir = work / "maven" / module
        mod_dir.mkdir(parents=True, exist_ok=True)
        for ext_name in ("pom", "jar"):
            fname = f"{artifact}.{ext_name}"
            if fname not in pins:
                sys.exit(f"Missing SHA-256 pin for {fname} in release-maven.sha256")
            dst = mod_dir / fname
            fetch_maven(f"{module}/{fname}", dst, expected_sha256=pins[fname])
            if sha256_file(dst) != pins[fname]:
                sys.exit(f"SHA-256 mismatch for Maven artifact {fname}")
        maven_jars.append(str(mod_dir / f"{artifact}.jar"))

    subprocess.run(
        [sys.executable, str(base / "scripts/overlay.py"), str(work / "patched-utils.jar"), str(kn_dir), *maven_jars],
        check=True,
    )

    props_file = kn_dir / "konan/konan.properties"
    addition = build_konan_properties_addition(
        host_key=host_key,
        apple_tc=apple_tc,
        targets=targets,
        sdk_roots=sdk_roots,
        sdk_versions=sdk_versions,
        ios_min=ios_min,
    )
    with props_file.open("a", encoding="utf-8", newline="\n") as f:
        f.write(addition)

    target_desc = ", ".join(f"{t} (SDK {sdk_versions[t]})" for t in targets)
    print(f"Prepared patched Kotlin/Native ({host_key} -> {target_desc}) at {kn_dir}", flush=True)


if __name__ == "__main__":
    main()
