"""Compile the overlay with a closed, SHA-256 pinned release classpath (Linux + Windows)."""
import hashlib
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.request

MAVEN_REPOS = (
    "https://repo.maven.apache.org/maven2",
    "https://maven-central.storage-download.googleapis.com/maven2",
)


def _sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def resolve_maven_cache_dir(env: dict[str, str] | os._Environ[str] | None = None) -> Path | None:
    src = os.environ if env is None else env
    raw = (src.get("KOTLIN_MAVEN_CACHE") or "").strip()
    if raw:
        if raw.lower() in ("0", "none", "false", "off"):
            return None
        return Path(raw).resolve()
    work = (src.get("XTOOL_WORK") or "").strip()
    if work:
        return Path(work).resolve() / ".maven-cache"
    return None


def fetch_maven(
    artifact: str,
    dest: Path,
    *,
    expected_sha256: str | None = None,
    cache_dir: Path | None = None,
) -> None:
    """Download a Maven artifact atomically with SHA-256-verified cache & Google mirror fallback."""
    dest.parent.mkdir(parents=True, exist_ok=True)
    effective_cache = cache_dir if cache_dir is not None else resolve_maven_cache_dir()
    cache_path = (effective_cache / artifact) if (effective_cache is not None and expected_sha256) else None

    if expected_sha256 and dest.is_file():
        if _sha256_file(dest) == expected_sha256:
            return
        try:
            dest.unlink()
        except OSError:
            pass

    if cache_path is not None and cache_path.is_file():
        if _sha256_file(cache_path) == expected_sha256:
            tmp = dest.with_name(f"{dest.name}.{os.getpid()}.part")
            try:
                shutil.copy2(cache_path, tmp)
                os.replace(tmp, dest)
                return
            except Exception:
                try:
                    tmp.unlink(missing_ok=True)
                except OSError:
                    pass
        else:
            try:
                cache_path.unlink(missing_ok=True)
            except OSError:
                pass

    last_err: Exception | None = None
    tmp = dest.with_name(f"{dest.name}.{os.getpid()}.part")
    for repo in MAVEN_REPOS:
        url = f"{repo}/{artifact}"
        for attempt in range(1, 5):
            try:
                req = urllib.request.Request(url, headers={"User-Agent": "darwinkit-kmp/1.0"})
                h = hashlib.sha256()
                with urllib.request.urlopen(req, timeout=60) as resp, tmp.open("wb") as out:
                    while True:
                        chunk = resp.read(1 << 16)
                        if not chunk:
                            break
                        out.write(chunk)
                        if expected_sha256:
                            h.update(chunk)
                if expected_sha256 and h.hexdigest() != expected_sha256:
                    actual = h.hexdigest()
                    try:
                        tmp.unlink(missing_ok=True)
                    except OSError:
                        pass
                    raise ValueError(
                        f"SHA-256 mismatch for {artifact}: expected {expected_sha256}, got {actual}"
                    )
                os.replace(tmp, dest)
                if cache_path is not None:
                    try:
                        cache_path.parent.mkdir(parents=True, exist_ok=True)
                        ctmp = cache_path.with_name(f"{cache_path.name}.{os.getpid()}.part")
                        shutil.copy2(dest, ctmp)
                        os.replace(ctmp, cache_path)
                    except OSError:
                        pass
                return
            except ValueError:
                raise
            except Exception as exc:
                last_err = exc
                try:
                    tmp.unlink(missing_ok=True)
                except OSError:
                    pass
                if attempt < 4:
                    time.sleep(attempt * 3)
    raise RuntimeError(f"Failed to download Maven artifact {artifact}: {last_err}")


def main() -> None:
    here = Path(__file__).resolve().parent
    work_raw = (os.environ.get("XTOOL_WORK") or "").strip()
    if not work_raw:
        sys.exit("compile.py: XTOOL_WORK environment variable must be set and non-empty")
    v = (os.environ.get("KOTLIN_VERSION") or "").strip()
    if not v:
        sys.exit("compile.py: KOTLIN_VERSION environment variable must be set and non-empty")
    work = Path(work_raw).resolve()
    work.mkdir(parents=True, exist_ok=True)
    pins = {}
    for manifest in [here.parent / "release-maven.sha256", here / "dependencies.sha256"]:
        for line in manifest.read_text(encoding="utf-8").splitlines():
            if not line.strip():
                continue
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
            fetch_maven(artifact, path, expected_sha256=expected)
            if _sha256_file(path) != expected:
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
