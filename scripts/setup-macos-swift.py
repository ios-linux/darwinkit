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
import json
import os
import re
import shlex
import shutil
import subprocess
import sys
import tarfile
import tempfile
import urllib.request

# Public release-signing keys from https://www.swift.org/keys/all-keys.asc, committed as the trust
# root so verification needs no key download. Refresh the file when swift.org adds a signing key.
KEYS_FILE = os.path.join(os.path.dirname(os.path.abspath(__file__)), "swift-org-keys.asc")
# Primary keys allowed to sign the toolchain release (not the snapshot "Automatic Signing" keys, not
# expired release keys). Swift 6.x Release Signing Key; its current self-signature runs to 2028-10-11.
RELEASE_KEYS = ("52BB7E3DE28A71BE22EC05FFEF80A866B47A981F",)
TRIPLES = ("arm64-apple-macosx", "x86_64-apple-macosx")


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


def download(url: str, dest: str) -> None:
    with urllib.request.urlopen(url, timeout=120) as resp, open(dest, "wb") as out:
        shutil.copyfileobj(resp, out, 1 << 20)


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


def verify(archive: str, url: str, pinned: str, keys: str, allowed: set[str], tmp: str) -> str:
    if pinned:
        actual = sha256(archive)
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
    return f"swift.org PGP signature {fingerprint}, sha256 {sha256(archive)}"


def install_toolchain(version: str, dest: str, archive: str | None, pinned: str, keys: str,
                      allowed: set[str]) -> str:
    directory, suffix = ubuntu_platform()
    name = f"swift-{version}-RELEASE"
    url = f"https://download.swift.org/swift-{version}-release/{directory}/{name}/{name}-{suffix}.tar.gz"
    with tempfile.TemporaryDirectory(dir=os.path.dirname(dest), prefix=".swift-toolchain.") as tmp:
        if archive:
            local = archive
            if not pinned:
                die("--archive needs --sha256 (a local archive has no detached signature to check)")
        else:
            local = os.path.join(tmp, os.path.basename(url))
            print(f"setup-macos-swift: downloading {url}", file=sys.stderr)
            try:
                download(url, local)
            except OSError as error:
                die(f"no swift.org toolchain for Apple Swift {version} at {url} ({error}). The CLT's "
                    f"swiftinterface files need a compiler of the same version; pass swift_version to "
                    f"choose another release.")
        provenance = verify(local, url, pinned, keys, allowed, tmp)
        staged = os.path.join(tmp, "toolchain")
        os.mkdir(staged)
        with tarfile.open(local) as tar:
            members = []
            names: set[str] = set()
            for member in tar.getmembers():
                parts = member.name.split("/", 1)
                if len(parts) < 2 or not parts[1]:
                    continue
                member.name = parts[1]
                if member.islnk():
                    # Hard-link targets are archive paths too: strip the same top-level directory, and
                    # accept only a link to a member already extracted (tar always stores it first).
                    link = member.linkname.split("/", 1)
                    if len(link) < 2 or link[1] not in names:
                        die(f"toolchain archive hard link {member.name} -> {member.linkname} does not "
                            f"point at an earlier toolchain file")
                    member.linkname = link[1]
                members.append(member)
                names.add(member.name)
            tar.extractall(staged, members=members, filter="tar")
        if os.path.lexists(dest):
            shutil.rmtree(dest)
        os.rename(staged, dest)
    return f"{url} ({provenance})"


def write_bundle(out: str, sdk: str, resource: str, toolchain: str, ld64: str, libtool: str, version: str) -> str:
    bundle = os.path.join(out, "darwin-clt.artifactbundle")
    if os.path.lexists(bundle):
        shutil.rmtree(bundle)
    variant = os.path.join(bundle, "darwin-clt")
    os.makedirs(variant)
    os.symlink(sdk, os.path.join(variant, "MacOSX.sdk"))
    os.symlink(resource, os.path.join(variant, "swift-resources"))
    with open(os.path.join(bundle, "info.json"), "w") as fp:
        json.dump({"schemaVersion": "1.0", "artifacts": {"darwin-clt": {
            "type": "swiftSDK", "version": version, "variants": [{"path": "darwin-clt"}]}}}, fp, indent=2)
    with open(os.path.join(variant, "swift-sdk.json"), "w") as fp:
        json.dump({"schemaVersion": "4.0", "targetTriples": {t: {
            "sdkRootPath": "MacOSX.sdk", "swiftResourcesPath": "swift-resources",
            "swiftStaticResourcesPath": "swift-resources", "toolsetPaths": ["toolset.json"]} for t in TRIPLES}},
            fp, indent=2)
    with open(os.path.join(variant, "toolset.json"), "w") as fp:
        json.dump({"schemaVersion": "1.0", "rootPath": os.path.join(toolchain, "usr/bin"),
                   "swiftCompiler": {"extraCLIOptions": link_flags(sdk, ld64)},
                   # SwiftPM archives Darwin static libraries with a Darwin libtool.
                   "librarian": {"path": libtool},
                   "cCompiler": {"extraCLIOptions": ["-isysroot", sdk]},
                   "cxxCompiler": {"extraCLIOptions": ["-isysroot", sdk]}}, fp, indent=2)
    return bundle


def write_build_wrapper(out: str, toolchain: str, tools: str) -> str:
    """`swift-build-macos <triple> [swift build args]`: SwiftPM against the bundle, with the two Linux-host fixes."""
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
    ld64 = shutil.which(args.ld64) or die(f"{args.ld64} not found")
    libtool = shutil.which(args.libtool) or die(f"{args.libtool} not found")
    dsymutil = shutil.which(args.dsymutil) or die(f"{args.dsymutil} not found")
    with open(os.path.join(clt, "clt-swift.json")) as fp:
        meta = json.load(fp)
    for required in (os.path.join(sdk, "SDKSettings.json"), os.path.join(sdk, "usr/lib/swift/shims"),
                     os.path.join(resource, "macosx"), os.path.join(resource, "clang/include")):
        if not os.path.exists(required):
            die(f"missing {required}")
    version = meta["swift_version"] if args.swift_version == "auto" else args.swift_version
    out = os.path.realpath(args.out)
    os.makedirs(out, exist_ok=True)
    toolchain = os.path.join(out, "toolchain")
    allowed = {fpr.upper() for fpr in (args.key_fingerprint or RELEASE_KEYS)}
    source = install_toolchain(version, toolchain, args.archive, args.sha256, os.path.realpath(args.keys), allowed)
    swiftc = os.path.join(toolchain, "usr/bin/swiftc")
    banner = subprocess.run([swiftc, "--version"], capture_output=True, text=True, check=True).stdout.strip()
    if f"Swift version {version}" not in banner:
        die(f"{swiftc} reports {banner!r}, expected Swift {version}")
    if version != meta["swift_version"]:
        print(f"setup-macos-swift: warning: Swift {version} differs from the CLT's {meta['swift_version']} "
              f"({meta['swiftlang']}); SDK swiftinterface files may not build", file=sys.stderr)
    # SwiftPM passes Darwin libtool arguments (-static -o out @filelist) only when the librarian's
    # basename is `libtool`; anything else gets ar-style `crs`, which llvm-libtool-darwin rejects.
    tools = os.path.join(out, "bin")
    os.makedirs(tools, exist_ok=True)
    libtool_link = os.path.join(tools, "libtool")
    # Release builds for Darwin also run dsymutil; SwiftPM finds it on PATH (the wrapper prepends tools).
    for name, target in (("libtool", libtool), ("dsymutil", dsymutil)):
        link = os.path.join(tools, name)
        if os.path.lexists(link):
            os.unlink(link)
        os.symlink(target, link)
    ld64 = write_ld64_wrapper(tools, ld64)
    bundle = write_bundle(out, sdk, resource, toolchain, ld64, libtool_link, version)
    build_wrapper = write_build_wrapper(out, toolchain, tools)
    for path in (sdk, resource, ld64):
        # The FLAGS values are space-separated for `swiftc $SWIFT_MACOS_ARM64_FLAGS`; a path with
        # whitespace would split into separate arguments.
        if re.search(r"\s", path):
            die(f"{path} contains whitespace; use a work directory without spaces")
    common = ["-sdk", sdk, "-resource-dir", resource, *link_flags(sdk, ld64)]
    env = {
        "SWIFTC": swiftc,
        "SWIFT_TOOLCHAIN_DIR": toolchain,
        "SWIFT_VERSION_MACOS": version,
        "SWIFT_RESOURCE_DIR_MACOS": resource,
        "SWIFT_SDK_BUNDLE_MACOS": bundle,
        "SWIFT_SDKS_PATH_MACOS": out,
        "SWIFT_BUILD_MACOS": build_wrapper,
        "SWIFT_MACOS_ARM64_FLAGS": " ".join(["-target", f"arm64-apple-macos{args.macos_min}", *common]),
        "SWIFT_MACOS_X86_64_FLAGS": " ".join(["-target", f"x86_64-apple-macos{args.macos_min}", *common]),
    }
    with open(os.path.join(out, "env"), "w") as fp:
        for key, value in env.items():
            if "\n" in value or "\r" in value:
                die(f"{key} contains a line break; refusing to write it to the env file")
            fp.write(f"{key}={value}\n")
    print(f"setup-macos-swift: {banner.splitlines()[0]}", file=sys.stderr)
    print(f"setup-macos-swift: toolchain {source}", file=sys.stderr)
    print(f"setup-macos-swift: CLT {meta['clt_product']} {meta['swiftlang']}, {meta['sdk']}", file=sys.stderr)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
