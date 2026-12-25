"""Install the patched class families into fresh copies of release JARs."""
from pathlib import Path
from zipfile import ZipFile, ZIP_DEFLATED
import os
import re
import sys
import subprocess

patched, distribution, *maven_jars = map(Path, sys.argv[1:])
prefix = "org/jetbrains/kotlin/konan/target/"
families = {"HostManager", "AppleConfigurablesImpl", "ClangArgs"}
def family(name):
    return name.startswith(prefix) and name.endswith(".class") and name[len(prefix):-6].split("$")[0] in families

with ZipFile(patched) as source:
    classes = {n: source.read(n) for n in source.namelist() if family(n)}
assert prefix + "AppleConfigurablesImpl$XcodePartsProvider$Xtool.class" in classes

CHECK_NAMES = sorted(families | {"HostManager$Companion"})
FQ_TO_NAME = {(prefix + name).replace("/", "."): name for name in CHECK_NAMES}
CLASS_HDR_RE = re.compile(r"\b(?:class|interface|enum)\s+([^\s<{]+)")

def api_all(path):
    fq_names = [(prefix + name).replace("/", ".") for name in CHECK_NAMES]
    output = subprocess.check_output(
        ["javap", "-classpath", str(path), "-protected", "-s", *fq_names],
        text=True,
    )
    # Split javap output into per-class descriptor sets by exact declared class name.
    per_class = {name: set() for name in CHECK_NAMES}
    seen = set()
    cur = None
    lines = output.splitlines()
    for i, line in enumerate(lines):
        s = line.strip()
        if s.endswith("{"):
            m = CLASS_HDR_RE.search(s)
            if m and m.group(1) in FQ_TO_NAME:
                cur = FQ_TO_NAME[m.group(1)]
                seen.add(cur)
        elif cur is not None and s.startswith("descriptor:") and i > 0:
            per_class[cur].add((lines[i - 1].strip(), s))
    missing_classes = set(CHECK_NAMES) - seen
    if missing_classes:
        raise ValueError(f"javap output for {path.name} missing classes: {sorted(missing_classes)}")
    return per_class

PATCHED_API = api_all(patched)

def overlay(path):
    temp = path.with_suffix(f".xtool.{os.getpid()}.tmp")
    with ZipFile(path) as original:
        names = original.namelist()
        if prefix + "HostManager.class" not in names:
            return False
        assert prefix + "AppleConfigurablesImpl.class" in names
        if any(n.startswith("META-INF/") and n.endswith((".RSA", ".SF", ".DSA")) for n in names):
            raise ValueError(f"Signed input requires a source build: {path.name}")
        orig_api = api_all(path)
        for name in CHECK_NAMES:
            missing = orig_api[name] - PATCHED_API[name]
            if missing:
                raise ValueError(f"Upstream JVM ABI mismatch in {path.name} {name}: {missing}")
        try:
            with ZipFile(temp, "w", compression=ZIP_DEFLATED, compresslevel=1) as result:
                for info in original.infolist():
                    if not family(info.filename):
                        result.writestr(info, original.read(info))
                for name, data in classes.items():
                    result.writestr(name, data)
        except Exception:
            if temp.exists():
                temp.unlink()
            raise
    os.replace(temp, path)
    return True

for jar in maven_jars:
    if not overlay(jar):
        raise ValueError(f"Unexpected Maven artifact: {jar.name}")
changed = [p.name for p in distribution.glob("konan/lib/*.jar") if overlay(p)]
if not changed:
    raise ValueError("Native compiler distribution has no matching class families")
print("Patched compiler artifacts", *changed)
