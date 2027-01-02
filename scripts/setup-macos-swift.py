#!/usr/bin/env python3
"""Install a Linux swiftc that cross-compiles for arm64/x86_64-apple-macosx from Apple CLT pieces.

Inputs come from `fetch-macos-sdk.py --swift-out`: MacOSX.sdk (stdlib and overlay .swiftinterface
files, .tbd stubs, SwiftShims) and the CLT's usr/lib/swift (macosx/ compatibility archives, API
notes) with its clang resource directory. This script adds the swift.org Linux toolchain whose
compiler version matches the SDK's swiftinterface files, checks its PGP signature (or a pinned
SHA-256), and writes:

  <out>/toolchain/usr/bin/swiftc       the Linux compiler (and swift, swift-build, plugins, ...)
  <out>/darwin-clt.artifactbundle      a Swift SDK for `swift build --swift-sdk <triple>`
  <out>/env                            KEY=VALUE lines for GITHUB_ENV

Linking uses ld64.lld (--ld64): swift.org's own lld refuses Mach-O. The macro plugins of the Linux
toolchain run on the host: Observation (@Observable) and the stdlib macros work; Foundation's
#Predicate/#Expression expand to FoundationEssentials symbols that Apple's Foundation does not
export under that module name, and SwiftUI's #Preview has no Linux plugin.
"""
from __future__ import annotations

import argparse
import base64
import hashlib
import http.client
import json
import os
import random
import re
import shlex
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time
import urllib.error
import urllib.request

# Public release-signing keys from https://www.swift.org/keys/all-keys.asc, committed as the trust
# root so verification needs no key download. Refresh the file when swift.org adds a signing key.
KEYS_FILE = os.path.join(os.path.dirname(os.path.abspath(__file__)), "swift-org-keys.asc")
# Primary keys allowed to sign the toolchain release (not the snapshot "Automatic Signing" keys, not
# expired release keys). Swift 6.x Release Signing Key; its current self-signature runs to 2028-10-11.
RELEASE_KEYS = ("52BB7E3DE28A71BE22EC05FFEF80A866B47A981F",)
TRIPLES = ("arm64-apple-macosx", "x86_64-apple-macosx")
RETRYABLE_HTTP_CODES = frozenset({408, 429, 500, 502, 503, 504})


def die(message: str) -> None:
    sys.exit(f"setup-macos-swift: {message}")


def ubuntu_platform() -> tuple[str, str]:
    """swift.org's (directory, file suffix) for this Ubuntu host, e.g. ('ubuntu2404', 'ubuntu24.04')."""
    info = {}
    with open("/etc/os-release") as fp:
        for line in fp:
            key, _, value = line.strip().partition("=")
            info[key] = value.strip('"')
    if info.get("ID") != "ubuntu" or info.get("VERSION_ID") not in ("20.04", "22.04", "24.04"):
        die(f"swift.org publishes Linux toolchains for Ubuntu 20.04/22.04/24.04; this host is "
            f"{info.get('ID')} {info.get('VERSION_ID')}")
    version = info["VERSION_ID"]
    return "ubuntu" + version.replace(".", ""), "ubuntu" + version


def _is_retryable_exc(exc: BaseException) -> bool:
    if isinstance(exc, urllib.error.HTTPError):
        return exc.code in RETRYABLE_HTTP_CODES
    return isinstance(
        exc,
        (
            urllib.error.URLError,
            TimeoutError,
            http.client.IncompleteRead,
            http.client.RemoteDisconnected,
            ConnectionResetError,
            ConnectionAbortedError,
            BrokenPipeError,
        ),
    )


def download(url: str, dest: str) -> str:
    """Download url atomically with 4-attempt exponential backoff and return its SHA-256 hex digest."""
    part = f"{dest}.{os.getpid()}.part"
    last_err: BaseException | None = None
    for attempt in range(1, 5):
        digest = hashlib.sha256()
        try:
            with urllib.request.urlopen(url, timeout=120) as resp, open(part, "wb") as out:
                while True:
                    chunk = resp.read(1 << 20)
                    if not chunk:
                        break
                    out.write(chunk)
                    digest.update(chunk)
            os.replace(part, dest)
            return digest.hexdigest()
        except Exception as exc:
            last_err = exc
            try:
                if os.path.lexists(part):
                    os.unlink(part)
            except OSError:
                pass
            if attempt < 4 and _is_retryable_exc(exc):
                delay = (2 ** attempt) + random.uniform(0.0, 0.5)
                print(
                    f"setup-macos-swift: transient error downloading {url} (attempt {attempt}/4): {exc}; retrying...",
                    file=sys.stderr,
                )
                time.sleep(delay)
                continue
            raise
    raise RuntimeError(f"failed to download {url}: {last_err}")


def sha256(path: str) -> str:
    digest = hashlib.sha256()
    with open(path, "rb") as fp:
        for chunk in iter(lambda: fp.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def crc24(data: bytes) -> int:
    """OpenPGP armor checksum (RFC 4880 section 6.1)."""
    crc = 0xB704CE
    for byte in data:
        crc ^= byte << 16
        for _ in range(8):
            crc <<= 1
            if crc & 0x1000000:
                crc ^= 0x1864CFB
    return crc & 0xFFFFFF


def primary_key_id(block: bytes) -> bytes:
    """Identify a key block by its primary public-key packet (v4 fingerprint, else the packet body)."""
    if not block or not block[0] & 0x80:
        die("swift.org keys file: key block does not start with an OpenPGP packet")
    if block[0] & 0x40:  # new-format header
        tag, first = block[0] & 0x3F, block[1]
        if first < 192:
            start, length = 2, first
        elif first < 224:
            start, length = 3, ((first - 192) << 8) + block[2] + 192
        elif first == 255:
            start, length = 6, int.from_bytes(block[2:6], "big")
        else:
            die("swift.org keys file: partial-length primary key packet")
    else:  # old-format header
        tag, length_type = (block[0] >> 2) & 0x0F, block[0] & 0x03
        if length_type == 3:
            die("swift.org keys file: indeterminate-length primary key packet")
        size = 1 << length_type
        start, length = 1 + size, int.from_bytes(block[1:1 + size], "big")
    body = block[start:start + length]
    if tag != 6 or len(body) != length:
        die("swift.org keys file: key block does not start with a public-key packet")
    if body[0] == 4:
        return hashlib.sha1(b"\x99" + length.to_bytes(2, "big") + body).digest()
    return hashlib.sha256(body).digest()


def dearmor(armored: str) -> bytes:
    """OpenPGP ASCII armor -> binary packets (a gpgv keyring is just key packets).

    swift.org's all-keys.asc appends a refreshed copy of a key when its expiry is extended, and
    gpgv does not merge duplicate key blocks: it uses the first, already-expired copy and reports
    EXPKEYSIG. So only the last block of each primary key is kept."""
    blocks: dict[bytes, bytes] = {}
    lines = iter(armored.splitlines())
    for line in lines:
        if not line.startswith("-----BEGIN PGP PUBLIC KEY BLOCK-----"):
            continue
        for header in lines:  # armor headers end at the first blank line
            if not header.strip():
                break
        body, checksum, ended = [], None, False
        for row in lines:
            if row.startswith("-----END PGP PUBLIC KEY BLOCK-----"):
                ended = True
                break
            if row.startswith("="):  # CRC-24 checksum line
                checksum = row[1:].strip()
            else:
                body.append(row.strip())
        if not ended:
            die("swift.org keys file: unterminated PGP PUBLIC KEY BLOCK")
        block = base64.b64decode("".join(body), validate=True)
        if checksum is not None and base64.b64decode(checksum) != crc24(block).to_bytes(3, "big"):
            die("swift.org keys file: armor CRC-24 mismatch")
        key = primary_key_id(block)
        blocks.pop(key, None)  # keep file order, with the newest copy
        blocks[key] = block
    packets = b"".join(blocks.values())
    if not packets:
        die("no OpenPGP public key block in the swift.org keys file")
    return packets


def check_gpgv_status(status: str, allowed: set[str]) -> str:
    """Accept only a good, unexpired signature by an allowlisted primary key; return its fingerprint.

    gpgv exits 0 for a good signature by an *expired* key, and the keyring also holds snapshot and
    long-expired release keys, so the status lines decide, not the exit code alone."""
    lines = [line.split() for line in status.splitlines() if line.startswith("[GNUPG:] ")]
    keywords = {fields[1] for fields in lines if len(fields) > 1}
    rejected = keywords & {"BADSIG", "ERRSIG", "EXPSIG", "EXPKEYSIG", "REVKEYSIG", "NO_PUBKEY"}
    if rejected:
        raise ValueError(f"gpgv reported {', '.join(sorted(rejected))}")
    if "GOODSIG" not in keywords:
        raise ValueError("gpgv reported no GOODSIG")
    valid = [fields for fields in lines if len(fields) > 2 and fields[1] == "VALIDSIG"]
    if len(valid) != 1:
        raise ValueError(f"expected exactly one VALIDSIG, got {len(valid)}")
    # VALIDSIG <signing-key fpr> <date> <timestamp> <expire> <version> <reserved> <pk algo> <hash algo>
    #          <class> <primary-key fpr>
    primary = valid[0][11] if len(valid[0]) > 11 else valid[0][2]
    if primary.upper() not in allowed:
        raise ValueError(f"signed by {primary}, which is not an allowed release key "
                         f"({', '.join(sorted(allowed))})")
    return primary.upper()


def verify(
    archive: str,
    url: str,
    pinned: str,
    keys: str,
    allowed: set[str],
    tmp: str,
    precomputed_sha: str | None = None,
) -> str:
    if pinned:
        actual = precomputed_sha if precomputed_sha is not None else sha256(archive)
        if actual != pinned.lower():
            die(f"{os.path.basename(archive)} SHA-256 {actual} does not match the pinned {pinned}")
        return f"sha256 {actual} (pinned)"
    if not shutil.which("gpgv"):
        die("gpgv is required to check the swift.org signature (or pass --sha256)")
    keyring = os.path.join(tmp, "swift-keys.gpg")
    download(url + ".sig", archive + ".sig")
    # gpgv checks against a plain binary keyring: no GNUPGHOME, trust database or gpg-agent involved.
    with open(keys, encoding="ascii", errors="replace") as fp, open(keyring, "wb") as out:
        out.write(dearmor(fp.read()))
    result = subprocess.run(["gpgv", "--status-fd", "1", "--keyring", keyring, archive + ".sig", archive],
                            capture_output=True, text=True)
    try:
        if result.returncode != 0:
            raise ValueError(f"gpgv exited {result.returncode}")
        fingerprint = check_gpgv_status(result.stdout, allowed)
    except ValueError as exc:
        die(f"swift.org PGP signature check failed for {url}: {exc} (keys {keys}; if swift.org rotated "
            f"its release key, refresh that file from https://www.swift.org/keys/all-keys.asc and pass "
            f"--key-fingerprint):\n{result.stdout}{result.stderr}")
    actual = precomputed_sha if precomputed_sha is not None else sha256(archive)
    return f"swift.org PGP signature {fingerprint}, sha256 {actual}"


def _validate_tar_rel_path(path: str, label: str) -> str:
    if not path or path.startswith("/") or "\\" in path or "\0" in path:
        die(f"refusing unsafe toolchain archive {label}: {path!r}")
    parts = [p for p in path.split("/") if p not in ("", ".")]
    if not parts or any(p == ".." for p in parts):
        die(f"refusing toolchain archive {label} escaping extraction root: {path!r}")
    return "/".join(parts)


def _strip_leading_dot_slash(path: str) -> str:
    while path.startswith("./"):
        path = path[2:]
    return path


def extract_toolchain_tar_streaming(archive_path: str, staged: str) -> None:
    """Single-pass streaming tar.gz extraction (avoids 2x gzip re-decompression), verifying every entry."""
    names: set[str] = set()
    dir_modes: list[tuple[str, int]] = []
    with tarfile.open(archive_path, "r|gz") as tar:
        for member in tar:
            # Clear tarfile's internal member cache per entry so RAM stays O(1) across ~30k Swift files.
            tar.members = []
            raw_name = _strip_leading_dot_slash(member.name)
            if raw_name.startswith("/") or "\\" in raw_name or "\0" in raw_name:
                die(f"refusing unsafe toolchain archive member: {member.name!r}")
            if ".." in raw_name.split("/"):
                die(f"refusing toolchain archive member escaping root: {member.name!r}")
            parts = raw_name.split("/", 1)
            if len(parts) < 2 or not parts[1] or parts[1].strip("/") == "":
                continue
            rel = _validate_tar_rel_path(parts[1], "member")
            member.name = rel

            if member.islnk():
                raw_link = _strip_leading_dot_slash(member.linkname)
                if raw_link.startswith("/") or "\\" in raw_link or "\0" in raw_link or ".." in raw_link.split("/"):
                    die(f"refusing unsafe toolchain archive hard link: {member.name} -> {member.linkname!r}")
                link_parts = raw_link.split("/", 1)
                if len(link_parts) < 2 or not link_parts[1]:
                    die(f"toolchain archive hard link {member.name} -> {member.linkname} has no top-level prefix")
                link_rel = _validate_tar_rel_path(link_parts[1], "hard link target")
                if link_rel not in names:
                    die(f"toolchain archive hard link {member.name} -> {member.linkname} does not "
                        f"point at an earlier toolchain file")
                member.linkname = link_rel
            elif member.issym():
                if "\0" in member.linkname:
                    die(f"refusing toolchain archive symlink with NUL byte: {member.name!r}")

            if member.isdir():
                orig_mode = member.mode & 0o777
                if (orig_mode & 0o700) != 0o700:
                    dir_modes.append((os.path.join(staged, rel), orig_mode))
                    member.mode = orig_mode | 0o700

            tar.extract(member, staged, filter="tar")
            names.add(rel)

    # Restore deferred read-only directory permissions bottom-up (deepest first, regardless of tar order).
    for dpath, orig_mode in sorted(dir_modes, key=lambda item: (item[0].count(os.sep), len(item[0])), reverse=True):
        if os.path.isdir(dpath) and not os.path.islink(dpath):
            os.chmod(dpath, orig_mode)


def install_toolchain(version: str, dest: str, archive: str | None, pinned: str, keys: str,
                      allowed: set[str]) -> str:
    directory, suffix = ubuntu_platform()
    name = f"swift-{version}-RELEASE"
    url = f"https://download.swift.org/swift-{version}-release/{directory}/{name}/{name}-{suffix}.tar.gz"
    with tempfile.TemporaryDirectory(dir=os.path.dirname(dest), prefix=".swift-toolchain.") as tmp:
        precomputed_sha: str | None = None
        if archive:
            local = archive
            if not pinned:
                die("--archive needs --sha256 (a local archive has no detached signature to check)")
        else:
            local = os.path.join(tmp, os.path.basename(url))
            print(f"setup-macos-swift: downloading {url}", file=sys.stderr)
            try:
                precomputed_sha = download(url, local)
            except OSError as error:
                die(f"no swift.org toolchain for Apple Swift {version} at {url} ({error}). The CLT's "
                    f"swiftinterface files need a compiler of the same version; pass swift_version to "
                    f"choose another release.")
        provenance = verify(local, url, pinned, keys, allowed, tmp, precomputed_sha=precomputed_sha)
        staged = os.path.join(tmp, "toolchain")
        os.mkdir(staged)
        extract_toolchain_tar_streaming(local, staged)
        if os.path.lexists(dest):
            shutil.rmtree(dest)
        os.rename(staged, dest)
    return f"{url} ({provenance})"


def _posix_path(p: str) -> str:
    return p.replace("\\", "/") if os.name == "nt" else p


def _win_long_path(p: str) -> str:
    if os.name != "nt":
        return p
    ap = os.path.abspath(p)
    if ap.startswith("\\\\?\\"):
        return ap
    if ap.startswith("\\\\"):
        return "\\\\?\\UNC\\" + ap[2:]
    return "\\\\?\\" + ap


def _link_or_junction_dir(target: str, link_path: str) -> None:
    if os.name != "nt":
        os.symlink(target, link_path)
        return
    try:
        os.symlink(target, link_path, target_is_directory=True)
        return
    except OSError as exc:
        if getattr(exc, "winerror", None) != 1314:
            raise
    # Use a relocatable copy when Developer Mode is off instead of an NTFS junction (mklink /J),
    # because junctions embed absolute paths that dangle if the bundle is relocated.
    # Prefix with \\?\ so deep MacOSX.sdk trees never hit MAX_PATH (260 chars) when LongPathsEnabled=0.
    shutil.copytree(_win_long_path(target), _win_long_path(link_path), symlinks=False, dirs_exist_ok=True)


def _find_windows_swift_install(version: str) -> tuple[str, str, str] | None:
    local_app = os.environ.get("LOCALAPPDATA", "")
    roots = [
        os.path.join(local_app, "Programs", "Swift") if local_app else "",
        r"C:\Program Files\Swift",
        r"C:\Library\Developer",
    ]
    for root in roots:
        if not root or not os.path.isdir(root):
            continue
        tc = os.path.join(root, "Toolchains", f"{version}+Asserts")
        if os.path.isfile(os.path.join(tc, "usr", "bin", "swiftc.exe")):
            rt = os.path.join(root, "Runtimes", version, "usr", "bin")
            win_sdk = os.path.join(root, "Platforms", version, "Windows.platform", "Developer", "SDKs", "Windows.sdk")
            return tc, (rt if os.path.isdir(rt) else ""), (win_sdk if os.path.isdir(win_sdk) else "")
    return None


def verify_windows_installer(installer_path: str, pinned: str, precomputed_sha: str | None = None) -> str:
    actual = precomputed_sha if precomputed_sha is not None else sha256(installer_path)
    if pinned:
        if actual != pinned.lower():
            die(f"{os.path.basename(installer_path)} SHA-256 {actual} does not match pinned {pinned}")
        return f"sha256 {actual} (pinned)"
    ps = shutil.which("pwsh") or shutil.which("powershell")
    if not ps:
        die("PowerShell is required to verify Windows Swift Authenticode signature (or pass --sha256)")
    cmd = [
        ps,
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        (
            "$s = Get-AuthenticodeSignature -FilePath $env:DK_VERIFY_FILE; "
            "$out = @{ Status = [string]$s.Status; Subject = [string]$s.SignerCertificate.Subject; "
            "Thumbprint = [string]$s.SignerCertificate.Thumbprint }; "
            "$out | ConvertTo-Json -Compress"
        ),
    ]
    env = dict(os.environ)
    env["DK_VERIFY_FILE"] = installer_path
    res = subprocess.run(cmd, capture_output=True, text=True, env=env)
    if res.returncode != 0:
        die(f"Authenticode check failed: {res.stderr}")
    info = json.loads(res.stdout.strip())
    if info.get("Status") != "Valid" or "O=Apple Inc." not in info.get("Subject", ""):
        die(
            f"Windows Swift installer Authenticode check failed: status={info.get('Status')!r} "
            f"subject={info.get('Subject')!r}"
        )
    return f"Authenticode Valid ({info.get('Thumbprint')}), sha256 {actual}"


def install_windows_toolchain(version: str, out: str, archive: str | None, pinned: str) -> tuple[str, str, str, str]:
    existing = _find_windows_swift_install(version)
    if existing and not archive:
        tc, rt, win_sdk = existing
        return tc, rt, win_sdk, f"pre-installed ({tc})"
    name = f"swift-{version}-RELEASE"
    url = f"https://download.swift.org/swift-{version}-release/windows10/{name}/{name}-windows10.exe"
    with tempfile.TemporaryDirectory(dir=out, prefix=".swift-win.") as tmp:
        precomputed_sha: str | None = None
        if archive:
            local = archive
        else:
            local = os.path.join(tmp, f"{name}-windows10.exe")
            print(f"setup-macos-swift: downloading {url}", file=sys.stderr)
            try:
                precomputed_sha = download(url, local)
            except OSError as error:
                die(f"no swift.org Windows toolchain for Swift {version} at {url} ({error})")
        provenance = verify_windows_installer(local, pinned, precomputed_sha=precomputed_sha)
        print(f"setup-macos-swift: installing Swift {version} for Windows (/quiet /norestart)...", file=sys.stderr)
        res = subprocess.run([local, "/quiet", "/norestart"])
        if res.returncode not in (0, 3010):
            die(f"Swift Windows installer exited {res.returncode}")
    installed = _find_windows_swift_install(version)
    if not installed:
        die(f"Swift {version} installer completed but Toolchains\\{version}+Asserts\\usr\\bin\\swiftc.exe was not found")
    tc, rt, win_sdk = installed
    return tc, rt, win_sdk, f"{url} ({provenance})"


def write_bundle(out: str, sdk: str, resource: str, toolchain: str, ld64: str, libtool: str, version: str) -> str:
    bundle = os.path.join(out, "darwin-clt.artifactbundle")
    if os.path.lexists(_win_long_path(bundle)):
        shutil.rmtree(_win_long_path(bundle))
    variant = os.path.join(bundle, "darwin-clt")
    os.makedirs(variant)
    _link_or_junction_dir(sdk, os.path.join(variant, "MacOSX.sdk"))
    _link_or_junction_dir(resource, os.path.join(variant, "swift-resources"))
    with open(os.path.join(bundle, "info.json"), "w", encoding="utf-8") as fp:
        json.dump({"schemaVersion": "1.0", "artifacts": {"darwin-clt": {
            "type": "swiftSDK", "version": version, "variants": [{"path": "darwin-clt"}]}}}, fp, indent=2)
    with open(os.path.join(variant, "swift-sdk.json"), "w", encoding="utf-8") as fp:
        json.dump({"schemaVersion": "4.0", "targetTriples": {t: {
            "sdkRootPath": "MacOSX.sdk", "swiftResourcesPath": "swift-resources",
            "swiftStaticResourcesPath": "swift-resources", "toolsetPaths": ["toolset.json"]} for t in TRIPLES}},
            fp, indent=2)
    sdk_p = _posix_path(sdk)
    ld64_p = _posix_path(ld64)
    libtool_p = _posix_path(libtool)
    root_bin = _posix_path(os.path.join(toolchain, "usr", "bin"))
    with open(os.path.join(variant, "toolset.json"), "w", encoding="utf-8") as fp:
        json.dump({"schemaVersion": "1.0", "rootPath": root_bin,
                   "swiftCompiler": {"extraCLIOptions": link_flags(sdk_p, ld64_p)},
                   # SwiftPM archives Darwin static libraries with a Darwin libtool.
                   "librarian": {"path": libtool_p},
                   "cCompiler": {"extraCLIOptions": ["-isysroot", sdk_p]},
                   "cxxCompiler": {"extraCLIOptions": ["-isysroot", sdk_p]}}, fp, indent=2)
    return bundle


def _find_windows_shim_exe() -> str | None:
    """Locate bundled `darwinkit-shim.exe` so Windows wrappers launch Python via CreateProcessW without cmd.exe."""
    explicit = os.environ.get("DARWINKIT_SHIM_EXE", "").strip()
    if explicit and os.path.isfile(explicit):
        return explicit
    dk_home = os.environ.get("DARWINKIT_HOME", "").strip()
    if dk_home:
        cand = os.path.join(dk_home, "bin", "darwinkit-shim.exe")
        if os.path.isfile(cand):
            return cand
    found = shutil.which("darwinkit-shim.exe")
    if found and os.path.isfile(found):
        return found
    return None


def write_build_wrapper(out: str, toolchain: str, tools: str, runtime_bin: str = "", win_sdk: str = "") -> str:
    """`swift-build-macos <triple> [swift build args]`: SwiftPM against the bundle."""
    if os.name == "nt":
        # Never generate a `.cmd` batch file expanding `%*` (CVE-2024-24576 / BatBadBut):
        # prefer a native PE64 `darwinkit-shim.exe` sidecar (`swift-build-macos.exe` + `.shim`),
        # falling back to a PowerShell `.ps1` launcher that forwards `@args` directly without `cmd.exe`.
        py_path = os.path.join(out, "swift-build-macos.py")
        swift_exe = os.path.join(toolchain, "usr", "bin", "swift.exe")
        tc_bin = os.path.join(toolchain, "usr", "bin")
        extra_path = f"{tools};{tc_bin}" + (f";{runtime_bin}" if runtime_bin else "")
        with open(py_path, "w", encoding="utf-8", newline="\n") as fp:
            fp.write(
                "import os, re, subprocess, sys\n"
                "if len(sys.argv) < 2 or not re.fullmatch(r'[A-Za-z0-9._-]+', sys.argv[1]):\n"
                "    sys.stderr.write('usage: swift-build-macos <arm64-apple-macosx|x86_64-apple-macosx> [swift build args...]\\n')\n"
                "    sys.exit(2)\n"
                "env = os.environ.copy()\n"
                f"env['PATH'] = {extra_path!r} + ';' + env.get('PATH', '')\n"
                + (f"env['SDKROOT'] = {win_sdk!r}\n" if win_sdk else "env.pop('SDKROOT', None)\n")
                + f"cmd = [{swift_exe!r}, 'build', '--build-system', 'native', '--swift-sdks-path', {out!r}, '--swift-sdk', sys.argv[1], *sys.argv[2:]]\n"
                "sys.exit(subprocess.call(cmd, env=env))\n"
            )
        py_exe = sys.executable or shutil.which("python.exe") or shutil.which("python") or "python.exe"
        shim_src = _find_windows_shim_exe()
        if shim_src:
            exe_path = os.path.join(out, "swift-build-macos.exe")
            shim_path = os.path.join(out, "swift-build-macos.shim")
            shutil.copy2(shim_src, exe_path)
            with open(shim_path, "w", encoding="utf-8", newline="\n") as fp:
                fp.write(f"mode=passthrough\ntarget={py_exe}\narg={py_path}\n")
            return exe_path
        ps1_path = os.path.join(out, "swift-build-macos.ps1")
        py_exe_q = py_exe.replace("'", "''")
        py_path_q = py_path.replace("'", "''")
        with open(ps1_path, "w", encoding="utf-8", newline="\r\n") as fp:
            fp.write(
                "$ErrorActionPreference = 'Stop'\n"
                f"& '{py_exe_q}' '{py_path_q}' @args\n"
                "exit $LASTEXITCODE\n"
            )
        return ps1_path

    path = os.path.join(out, "swift-build-macos")
    with open(path, "w") as fp:
        fp.write(f"""#!/usr/bin/env bash
# Usage: swift-build-macos arm64-apple-macosx|x86_64-apple-macosx [swift build arguments...]
# - SDKROOT is unset: SwiftPM compiles Package.swift for the Linux host, and the Linux swiftc honours
#   SDKROOT, which setup-apple-sdk exports (MacOSX.sdk) for clang.
# - --build-system native: SwiftPM 6.4's default Swift Build engine needs Xcode's MacOSX.platform
#   specs, which the Command Line Tools do not ship.
# - {tools} (libtool, dsymutil) goes first on PATH for SwiftPM's Darwin tool lookup.
set -euo pipefail
export PATH={shlex.quote(tools)}:"$PATH"
triple=${{1:?usage: swift-build-macos <arm64-apple-macosx|x86_64-apple-macosx> [swift build args]}}
shift
exec env -u SDKROOT {shlex.quote(os.path.join(toolchain, "usr/bin/swift"))} build --build-system native \\
  --swift-sdks-path {shlex.quote(out)} --swift-sdk "$triple" "$@"
""")
    os.chmod(path, 0o755)
    return path


# Apple ld (ld-prime) options that SwiftPM or swift-driver pass for Darwin and lld 18 rejects; dropping
# them changes no output (they only toggle warnings).
LD64_DROP = ("-no_warn_duplicate_libraries",)


def write_ld64_wrapper(tools: str, real: str) -> str:
    path = os.path.join(tools, "ld64.lld")
    if os.path.lexists(path):
        os.unlink(path)
    drop = " ".join(shlex.quote(flag) for flag in LD64_DROP)
    with open(path, "w") as fp:
        fp.write(f"""#!/usr/bin/env bash
# ld64.lld with the Apple-ld-only warning switches lld 18 rejects removed: {drop}
args=()
for arg in "$@"; do
  case "$arg" in
    {"|".join(shlex.quote(flag) for flag in LD64_DROP)}) ;;
    *) args+=("$arg") ;;
  esac
done
exec {shlex.quote(real)} "${{args[@]}}"
""")
    os.chmod(path, 0o755)
    return path


def link_flags(sdk: str, ld64: str) -> list[str]:
    # swift-driver links Darwin through clang. --ld-path selects ld64.lld; -isysroot lets clang read
    # SDKSettings.json, so LC_BUILD_VERSION records the real SDK version instead of the deployment target.
    return ["-use-ld=lld", "-Xclang-linker", f"--ld-path={ld64}", "-Xclang-linker", "-isysroot",
            "-Xclang-linker", sdk]


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--sdk", required=True, help="MacOSX.sdk from fetch-macos-sdk.py")
    parser.add_argument("--clt-swift", required=True, help="--swift-out directory from fetch-macos-sdk.py")
    parser.add_argument("--out", required=True, help="Output directory (toolchain, bundle, env)")
    parser.add_argument("--ld64", required=True, help="ld64.lld that can parse the SDK's .tbd stubs")
    parser.add_argument("--libtool", default="llvm-libtool-darwin-18", help="Darwin libtool for SwiftPM")
    parser.add_argument("--dsymutil", default="dsymutil-18", help="dsymutil for SwiftPM release builds")
    parser.add_argument("--macos-min", default="13.0", help="Deployment target for the exported flags")
    parser.add_argument("--swift-version", default="auto", help="swift.org release (default: the CLT's)")
    parser.add_argument("--sha256", default="", help="Pin the toolchain archive instead of checking its signature")
    parser.add_argument("--keys", default=KEYS_FILE, help="swift.org public keys (ASCII armor)")
    parser.add_argument("--key-fingerprint", action="append",
                        help="Primary-key fingerprint allowed to sign the toolchain (repeat; default: the "
                             "Swift 6.x Release Signing Key)")
    parser.add_argument("--archive", help="Use this already-downloaded toolchain archive (requires --sha256)")
    args = parser.parse_args()
    if not re.fullmatch(r"\d+\.\d+(\.\d+)?", args.macos_min):
        die(f"--macos-min {args.macos_min!r} is not a macOS version such as 13.0")
    if args.swift_version != "auto" and not re.fullmatch(r"\d+\.\d+(\.\d+)?", args.swift_version):
        die(f"--swift-version {args.swift_version!r} is not a release such as 6.4.2")

    sdk = os.path.realpath(args.sdk)
    clt = os.path.realpath(args.clt_swift)
    resource = os.path.join(clt, "swift")
    with open(os.path.join(clt, "clt-swift.json"), encoding="utf-8") as fp:
        meta = json.load(fp)
    for required in (os.path.join(sdk, "SDKSettings.json"), os.path.join(sdk, "usr", "lib", "swift", "shims"),
                     os.path.join(resource, "macosx"), os.path.join(resource, "clang", "include")):
        if not os.path.exists(required):
            die(f"missing {required}")
    version = meta["swift_version"] if args.swift_version == "auto" else args.swift_version
    out = os.path.realpath(args.out)
    os.makedirs(out, exist_ok=True)
    tools = os.path.join(out, "bin")
    os.makedirs(tools, exist_ok=True)
    runtime_bin = ""
    win_sdk = ""

    if os.name == "nt":
        toolchain, runtime_bin, win_sdk, source = install_windows_toolchain(version, out, args.archive, args.sha256)
        tc_bin = os.path.join(toolchain, "usr", "bin")
        swiftc = os.path.join(tc_bin, "swiftc.exe")
        # IMPORTANT: swift.org's own ld64.lld.exe disables Mach-O linking ("does not support linking
        # for platform macOS"). Always use LLVM's ld64.lld.exe (e.g. C:\Program Files\LLVM\bin\ld64.lld.exe),
        # copying it into space-free <out>/bin/ld64.lld.exe. For dsymutil.exe, Swift's own binary works cleanly.
        ld64_src = shutil.which(args.ld64)
        if not ld64_src or os.path.normcase(os.path.dirname(ld64_src)) == os.path.normcase(tc_bin):
            llvm_cand = r"C:\Program Files\LLVM\bin\ld64.lld.exe"
            ld64_src = llvm_cand if os.path.isfile(llvm_cand) else None
        if not ld64_src or not os.path.isfile(ld64_src):
            die(f"{args.ld64} not found (install LLVM with Mach-O ld64.lld.exe; Swift's bundled ld64.lld.exe cannot link macOS Mach-O)")
        dsym_src = os.path.join(tc_bin, "dsymutil.exe")
        if not os.path.isfile(dsym_src):
            dsym_src = shutil.which(args.dsymutil) or die(f"{args.dsymutil} not found")
        libtool_src = (
            shutil.which(args.libtool)
            or shutil.which("libtool.exe")
            or shutil.which("darwinkit-pkgtools.exe")
            or die(f"{args.libtool} / darwinkit-pkgtools.exe not found (install packaging tools)")
        )
        # Stage space-free copies in <out>/bin so SWIFT_MACOS_*_FLAGS and SwiftPM toolset have no spaces
        ld64 = os.path.join(tools, "ld64.lld.exe")
        libtool_link = os.path.join(tools, "libtool.exe")
        dsym_link = os.path.join(tools, "dsymutil.exe")
        for src_f, dst_f in ((ld64_src, ld64), (libtool_src, libtool_link), (dsym_src, dsym_link)):
            if os.path.lexists(dst_f):
                os.unlink(dst_f)
            shutil.copy2(src_f, dst_f)
    else:
        ld64 = shutil.which(args.ld64) or die(f"{args.ld64} not found")
        libtool = shutil.which(args.libtool) or die(f"{args.libtool} not found")
        dsymutil = shutil.which(args.dsymutil) or die(f"{args.dsymutil} not found")
        toolchain = os.path.join(out, "toolchain")
        allowed = {fpr.upper() for fpr in (args.key_fingerprint or RELEASE_KEYS)}
        source = install_toolchain(version, toolchain, args.archive, args.sha256, os.path.realpath(args.keys), allowed)
        swiftc = os.path.join(toolchain, "usr/bin/swiftc")
        # SwiftPM passes Darwin libtool arguments (-static -o out @filelist) only when the librarian's
        # basename is `libtool`; anything else gets ar-style `crs`, which llvm-libtool-darwin rejects.
        libtool_link = os.path.join(tools, "libtool")
        # Release builds for Darwin also run dsymutil; SwiftPM finds it on PATH (the wrapper prepends tools).
        for name, target in (("libtool", libtool), ("dsymutil", dsymutil)):
            link = os.path.join(tools, name)
            if os.path.lexists(link):
                os.unlink(link)
            os.symlink(target, link)
        ld64 = write_ld64_wrapper(tools, ld64)

    swiftc_env = dict(os.environ)
    if os.name == "nt" and runtime_bin:
        swiftc_env["PATH"] = f"{runtime_bin};{os.path.join(toolchain, 'usr', 'bin')};{swiftc_env.get('PATH', '')}"
    banner = subprocess.run([swiftc, "--version"], capture_output=True, text=True, check=True, env=swiftc_env).stdout.strip()
    m_ver = re.search(r"Swift version (\d+\.\d+(?:\.\d+)?)", banner)
    actual_ver = m_ver.group(1) if m_ver else ""
    if actual_ver != version:
        exp_mm = ".".join(version.split(".")[:2])
        act_mm = ".".join(actual_ver.split(".")[:2]) if actual_ver else ""
        if actual_ver and act_mm == exp_mm:
            print(
                f"setup-macos-swift: warning: {swiftc} reports Swift {actual_ver} while expected {version} "
                f"(same {exp_mm}.x series; proceeding)",
                file=sys.stderr,
            )
            version = actual_ver
        else:
            die(f"{swiftc} reports {banner!r}, expected Swift {version}")
    if version != meta["swift_version"]:
        print(f"setup-macos-swift: warning: Swift {version} differs from the CLT's {meta['swift_version']} "
              f"({meta['swiftlang']}); SDK swiftinterface files may not build", file=sys.stderr)

    bundle = write_bundle(out, sdk, resource, toolchain, ld64, libtool_link, version)
    build_wrapper = write_build_wrapper(out, toolchain, tools, runtime_bin=runtime_bin, win_sdk=win_sdk)
    sdk_p = _posix_path(sdk)
    resource_p = _posix_path(resource)
    ld64_p = _posix_path(ld64)
    for path in (sdk_p, resource_p, ld64_p):
        # The FLAGS values are space-separated for `swiftc $SWIFT_MACOS_ARM64_FLAGS`; a path with
        # whitespace would split into separate arguments.
        if re.search(r"\s", path):
            die(f"{path} contains whitespace; use a work directory without spaces")
    common = ["-sdk", sdk_p, "-resource-dir", resource_p, *link_flags(sdk_p, ld64_p)]
    env = {
        "SWIFTC": swiftc,
        "SWIFT_TOOLCHAIN_DIR": toolchain,
        "SWIFT_RUNTIME_BIN_DIR": runtime_bin,
        "SWIFT_VERSION_MACOS": version,
        "SWIFT_RESOURCE_DIR_MACOS": resource,
        "SWIFT_SDK_BUNDLE_MACOS": bundle,
        "SWIFT_SDKS_PATH_MACOS": out,
        "SWIFT_BUILD_MACOS": build_wrapper,
        "SWIFT_MACOS_ARM64_FLAGS": " ".join(["-target", f"arm64-apple-macos{args.macos_min}", *common]),
        "SWIFT_MACOS_X86_64_FLAGS": " ".join(["-target", f"x86_64-apple-macos{args.macos_min}", *common]),
    }
    with open(os.path.join(out, "env"), "w", encoding="utf-8") as fp:
        for key, value in env.items():
            if not value and key == "SWIFT_RUNTIME_BIN_DIR":
                continue
            if "\n" in value or "\r" in value:
                die(f"{key} contains a line break; refusing to write it to the env file")
            fp.write(f"{key}={value}\n")
    print(f"setup-macos-swift: {banner.splitlines()[0]}", file=sys.stderr)
    print(f"setup-macos-swift: toolchain {source}", file=sys.stderr)
    print(f"setup-macos-swift: CLT {meta['clt_product']} {meta['swiftlang']}, {meta['sdk']}", file=sys.stderr)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
