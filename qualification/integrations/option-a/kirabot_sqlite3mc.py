"""Trace SQLite3MC symbols from the pinned archive to the signed simulator host."""

from hashlib import file_digest, sha256
import json
import os
from pathlib import Path
import re
import shutil
import subprocess

from macho import inspect, need

ARCHIVE = Path("core/database/build/sqlite3mc/iosSimulatorArm64/libsqlite3mc.a")
MEMBER = "sqlite3mc.o"
SYMBOLS = ("_sqlite3_open_v2", "_sqlite3mc_version")


def llvm(tool, *args):
    return subprocess.check_output([Path(os.environ["LLVM_HOME"]) / "bin" / tool, *args])


def digest(path):
    with path.open("rb") as stream:
        return file_digest(stream, "sha256").hexdigest()


def archive_member(archive, member):
    members = llvm("llvm-ar", "t", archive).decode().splitlines()
    need(members.count(member) == 1, "Expected one SQLite3MC archive member")
    return llvm("llvm-ar", "p", archive, member)


def require_symbols(binary):
    defined = llvm("llvm-nm", "--defined-only", "--just-symbol-name", binary).decode().splitlines()
    for symbol in SYMBOLS:
        need(defined.count(symbol) == 1, "Expected one Mach-O definition for " + symbol)


def linked_member(link_map, archive, expected_object, framework=None):
    objects = {}
    owners = {symbol: [] for symbol in SYMBOLS}
    section = None
    for line in link_map.read_text().splitlines():
        if line.startswith("#"):
            section = line if line in ("# Object files:", "# Symbols:") else section
            if line.startswith(("# Sections:", "# Dead Stripped Symbols:")):
                section = None
            continue
        if section == "# Object files:":
            if match := re.fullmatch(r"\[\s*(\d+)\]\s+(.+)", line):
                objects[match[1]] = match[2]
        elif section == "# Symbols:":
            if match := re.fullmatch(r"0x[0-9a-fA-F]+\s+0x[0-9a-fA-F]+\s+\[\s*(\d+)\]\s+(\S+)", line):
                if match[2] in owners:
                    owners[match[2]].append(match[1])

    first, second = owners.values()
    need(len(first) == 1 and first == second, "SQLite3MC live symbols must resolve to the same member")
    match = re.fullmatch(r"(.+)\(([^()]+)\)", objects.get(first[0], ""))
    need(match, "SQLite3MC symbols have no archive owner in the link map")
    owner, member = Path(match[1]).resolve(), match[2]
    if owner == archive.resolve():
        need(member == MEMBER, "Wrong SQLite3MC archive member selected")
        return "libsqlite3mc.a"
    # Kotlin/Native can repack native dependencies into the static framework.
    need(framework is not None and owner == framework.resolve() and
         archive_member(owner, member) == expected_object,
         "Framework member is not the SQLite3MC object from the pinned archive")
    return "KiraShared.framework/KiraShared"


def export_sqlite3mc(result, executable, framework, app_sha256, *, archive=ARCHIVE, include_probe=True):
    obj = archive_member(archive, MEMBER)
    require_symbols(executable)
    linked_from = linked_member(Path(".option-a/host-link.map"), archive, obj, framework)
    exported = {}
    if include_probe:
        probe = Path(".option-a/kira-cipher-probe")
        loads, _ = inspect(probe, 2, "17.0")
        need(not any("sqlite" in name.lower() for name in loads), "Cipher probe imports a SQLite dylib")
        require_symbols(probe)
        linked_member(Path(".option-a/cipher-probe.map"), archive, obj)

    link = result / "sqlite3mc-link.json"
    link.write_text(json.dumps({
        "app_sha256": app_sha256,
        "executable_sha256": digest(executable),
        "archive_sha256": digest(archive),
        "archive_member_sha256": sha256(obj).hexdigest(),
        "archive_member": f"{archive.name}({MEMBER})",
        "linked_from": linked_from,
        "defined_symbol": SYMBOLS[0],
        "cipher_symbol": SYMBOLS[1],
    }, indent=2) + "\n")
    exported["sqlite3mcLinkSHA256"] = digest(link)
    if include_probe:
        exported_probe = result / probe.name
        shutil.copyfile(probe, exported_probe)
        exported["sqlite3mcProbeSHA256"] = digest(exported_probe)
    return exported
