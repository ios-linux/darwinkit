"""Compile the overlay with a closed, SHA-256 pinned release classpath (Linux + Windows)."""
import hashlib
import os
from pathlib import Path
import subprocess
import tempfile
import time
import urllib.request

MAVEN_REPOS = (
    "https://repo.maven.apache.org/maven2",
    "https://maven-central.storage-download.googleapis.com/maven2",
)


def fetch_maven(artifact: str, dest: Path) -> None:
    """Download a Maven artifact from Central with Google mirror fallback (zero bash dependency)."""
    dest.parent.mkdir(parents=True, exist_ok=True)
    last_err = None
    for repo in MAVEN_REPOS:
        url = f"{repo}/{artifact}"
        for attempt in range(1, 5):
            try:
                req = urllib.request.Request(url, headers={"User-Agent": "darwinkit-kmp/1.0"})
                with urllib.request.urlopen(req, timeout=60) as resp, dest.open("wb") as out:
                    while True:
                        chunk = resp.read(1 << 16)
                        if not chunk:
                            break
                        out.write(chunk)
                return
            except Exception as exc:
                last_err = exc
                if attempt < 4:
                    time.sleep(attempt * 3)
    raise RuntimeError(f"Failed to download Maven artifact {artifact}: {last_err}")


def main() -> None:
    here = Path(__file__).resolve().parent
    work = Path(os.environ["XTOOL_WORK"]).resolve()
    v = os.environ["KOTLIN_VERSION"]
    pins = {}
    for manifest in [here.parent / "release-maven.sha256", here / "dependencies.sha256"]:
        for line in manifest.read_text(encoding="utf-8").splitlines():
            digest, name = line.split()
            if name in pins:
                raise ValueError(f"Duplicate pin: {name}")
            pins[name] = digest

    with tempfile.TemporaryDirectory(dir=work) as temp:
        def fetch(name, version=v, group="org.jetbrains.kotlin"):
            filename = f"{name}-{version}.jar"
            expected = pins[filename]
            path = Path(temp) / filename
            artifact = f"{group.replace('.', '/')}/{name}/{version}/{filename}"
            fetch_maven(artifact, path)
            with path.open("rb") as data:
                digest = hashlib.sha256()
                for chunk in iter(lambda: data.read(1 << 20), b""):
                    digest.update(chunk)
            if digest.hexdigest() != expected:
                raise ValueError(f"Digest mismatch: {filename}")
            return str(path)

        stdlib = fetch("kotlin-stdlib")
        annotations = fetch("annotations", "13.0", "org.jetbrains")
        compiler = [
            fetch("kotlin-compiler-embeddable"),
            fetch("kotlin-build-tools-api"),
            fetch("kotlin-script-runtime"),
            fetch("kotlin-daemon-embeddable"),
            fetch("kotlin-reflect", "1.6.10"),
            fetch("kotlinx-coroutines-core-jvm", "1.8.0", "org.jetbrains.kotlinx"),
            stdlib,
            annotations,
        ]
        friend = fetch("kotlin-native-utils")
        upstream = [friend, fetch("kotlin-util-io"), fetch("kotlin-util-klib"), stdlib, annotations]
        sources = work / "src/native/utils/src/org/jetbrains/kotlin/konan/target"
        subprocess.run(
            [
                "java",
                "-cp",
                os.pathsep.join(compiler),
                "org.jetbrains.kotlin.cli.jvm.K2JVMCompiler",
                "-no-stdlib",
                "-no-reflect",
                "-classpath",
                os.pathsep.join(upstream),
                f"-Xfriend-paths={friend}",
                "-module-name",
                "kotlin-native-utils",
                "-jvm-target",
                "1.8",
                "-Xlambdas=class",
                "-jvm-default",
                "no-compatibility",
                "-d",
                str(work / "patched-utils.jar"),
                str(sources / "Apple.kt"),
                str(sources / "HostManager.kt"),
                str(sources / "ClangArgs.kt"),
            ],
            check=True,
        )


if __name__ == "__main__":
    main()
