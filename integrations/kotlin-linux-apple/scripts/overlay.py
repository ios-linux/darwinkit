"""Install the patched class families into fresh copies of release JARs."""
from pathlib import Path
from zipfile import ZipFile, ZIP_DEFLATED
import os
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

def api(path, name):
    output = subprocess.check_output(["javap", "-classpath", str(path), "-protected", "-s",
                                      (prefix + name).replace("/", ".")], text=True)
    # A signature and its JVM descriptor occupy adjacent lines of javap output.
    lines = output.splitlines()
    return {(lines[i-1].strip(), line.strip()) for i, line in enumerate(lines)
            if line.strip().startswith("descriptor:")}

def overlay(path):
    temp = path.with_suffix(".xtool.tmp")
    with ZipFile(path) as original:
        names = original.namelist()
        if prefix + "HostManager.class" not in names:
            return False
        assert prefix + "AppleConfigurablesImpl.class" in names
        if any(n.startswith("META-INF/") and n.endswith((".RSA", ".SF", ".DSA")) for n in names):
            raise ValueError(f"Signed input requires a source build: {path.name}")
        for name in sorted(families | {"HostManager$Companion"}):
            missing = api(path, name) - api(patched, name)
            if missing:
                raise ValueError(f"Upstream JVM ABI mismatch in {path.name} {name}: {missing}")
        with ZipFile(temp, "x", compression=ZIP_DEFLATED) as result:
            for info in original.infolist():
                if not family(info.filename):
                    result.writestr(info, original.read(info))
            for name, data in classes.items():
                result.writestr(name, data)
    os.replace(temp, path)
    return True

for jar in maven_jars:
    if not overlay(jar):
        raise ValueError(f"Unexpected Maven artifact: {jar.name}")
changed = [p.name for p in distribution.glob("konan/lib/*.jar") if overlay(p)]
if not changed:
    raise ValueError("Native compiler distribution has no matching class families")
print("Patched compiler artifacts", *changed)
