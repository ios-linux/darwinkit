"""Shared pieces of the dev toolchain's offline tests (ship_e2e, flutter_e2e, device_e2e, setup_rig): a private HOME
that refuses to point into the user's real one, a guard that fails when the user's real dev installs changed, runs
with a timeout and stall detection, checks, and small fixtures (PNG, Mach-O-free plists)."""
import os
import shutil
import signal
import stat
import struct
import subprocess
import sys
import tempfile
import threading
import time
import zlib

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
X86SIM = os.path.join(ROOT, "tools/launcher/target/release/x86sim")
FIXTURES = os.path.join(ROOT, "tests/dev/fixtures")
REAL_HOME = os.path.expanduser("~")
REAL = {
    "HOME": REAL_HOME,
    "XDG_CONFIG_HOME": os.environ.get("XDG_CONFIG_HOME") or os.path.join(REAL_HOME, ".config"),
    "XDG_DATA_HOME": os.environ.get("XDG_DATA_HOME") or os.path.join(REAL_HOME, ".local/share"),
    "XDG_CACHE_HOME": os.environ.get("XDG_CACHE_HOME") or os.path.join(REAL_HOME, ".cache"),
}
# what a dev test must never change: the SDK bundle, the tool wrappers on PATH, the dev toolchain's data (the
# CocoaPods `pod` wrapper is in it)
PROTECTED = [os.path.join(REAL["XDG_CONFIG_HOME"], "swiftpm/swift-sdks/darwin.artifactbundle"), os.path.join(REAL_HOME, ".local/bin"),
             os.path.join(REAL["XDG_DATA_HOME"], "omarchy-apple-dev"), os.path.join(REAL["XDG_DATA_HOME"], "x86sim-dev")]


def real(p):
    return os.path.realpath(os.path.expanduser(p))


def inside(p, root):
    p, root = real(p), real(root)
    return p == root or p.startswith(root + os.sep)


def scratch(prefix):
    """A new work dir on disk (not tmpfs /tmp: SDK-sized trees), under $X86SIM_TEST_TMP or /var/tmp"""
    base = os.environ.get("X86SIM_TEST_TMP") or "/var/tmp"
    return tempfile.mkdtemp(prefix=prefix, dir=base)


def private_env(home, path=None, **extra):
    """A clean environment whose HOME / XDG_* all live in HOME. Exits when one of them resolves to the real home or
    into the real XDG dirs or protected installs."""
    env = {"HOME": home, "XDG_CONFIG_HOME": f"{home}/.config", "XDG_DATA_HOME": f"{home}/.local/share", "XDG_CACHE_HOME": f"{home}/.cache",
           "X86SIM_SCRATCH": f"{home}/scr", "X86SIM_DEV_HOME": f"{home}/devhome", "PATH": path or f"{home}/.local/bin:/usr/local/bin:/usr/bin:/bin",
           "LANG": "C.UTF-8", "LC_ALL": "C.UTF-8", "TERM": "dumb"}
    for k in ("RUSTUP_HOME", "CARGO_HOME", "XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"):
        if os.environ.get(k):
            env[k] = os.environ[k]
    env.update(extra)
    refuse(env)
    os.makedirs(home, exist_ok=True)
    return env


def refuse(env):
    for k in ("HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "X86SIM_DEV_HOME"):
        v = env.get(k)
        if not v:
            sys.exit(f"refusing: {k} is not set")
        if real(v) == real(REAL_HOME):
            sys.exit(f"refusing: {k}={v} is the real home")
        for r in list(REAL.values())[1:] + PROTECTED:
            if inside(v, r) or inside(r, v):
                sys.exit(f"refusing: {k}={v} resolves into {r}")


def links_into_real(home):
    """Symlinks under HOME that lead into the protected installs or the real XDG config/data dirs (writes through them
    would land in the user's installs)"""
    bad = []
    for d, dirs, files in os.walk(home):
        for n in dirs + files:
            p = os.path.join(d, n)
            if os.path.islink(p) and any(inside(p, r) for r in PROTECTED + [REAL["XDG_CONFIG_HOME"], REAL["XDG_DATA_HOME"]]):
                bad.append(p)
    return bad


class Guard:
    """lstat of every entry under the protected installs (type, mode, size, mtime, link target); changed() lists what
    differs since construction"""

    def __init__(self):
        self.before = self.snap()

    @staticmethod
    def snap():
        out = {}
        for r in PROTECTED:
            for d, dirs, files in os.walk(r):
                for n in dirs + files:
                    p = os.path.join(d, n)
                    try:
                        s = os.lstat(p)
                    except OSError:
                        continue
                    link = os.readlink(p) if stat.S_ISLNK(s.st_mode) else None
                    out[p] = (s.st_mode, s.st_size if not stat.S_ISDIR(s.st_mode) else 0, s.st_mtime_ns if not stat.S_ISDIR(s.st_mode) else 0, link)
        return out

    def changed(self):
        now = self.snap()
        return sorted(k for k in set(self.before) | set(now) if self.before.get(k) != now.get(k))


class Checks:
    def __init__(self):
        self.fails = []

    def check(self, name, ok, detail=""):
        print("%s %s %s" % ("PASS" if ok else "FAIL", name, detail if not ok or os.environ.get("V") else ""), flush=True)
        if not ok:
            self.fails.append(name)
        return ok

    def finish(self, guard=None):
        if guard:
            ch = guard.changed()
            self.check("the real dev installs are unchanged", not ch, "\n  " + "\n  ".join(ch[:20]))
        print("%d failed%s" % (len(self.fails), (": " + ", ".join(self.fails)) if self.fails else ""))
        sys.exit(min(len(self.fails), 100))


def run(cmd, env, cwd=None, timeout=300, stall=90, log=None, stdin=subprocess.DEVNULL):
    """Runs CMD in its own process group; killed (by its pgid) after TIMEOUT s, or after STALL s with no output.
    Returns (rc, output); rc is -9 after a kill, and the output ends with the reason."""
    p = subprocess.Popen(cmd, env=env, cwd=cwd, stdin=stdin, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, start_new_session=True)
    out, last, why = [], [time.monotonic()], []

    def read():
        for line in iter(p.stdout.readline, b""):
            last[0] = time.monotonic()
            out.append(line)
            if log:
                log.write(line.decode(errors="replace"))
                log.flush()

    t = threading.Thread(target=read, daemon=True)
    t.start()
    t0 = time.monotonic()
    while p.poll() is None:
        time.sleep(0.2)
        now = time.monotonic()
        if now - t0 > timeout or now - last[0] > stall:
            why.append(f"killed: {'timeout %d s' % timeout if now - t0 > timeout else 'no output for %d s' % stall}")
            os.killpg(p.pid, signal.SIGKILL)
            p.wait()
    t.join(5)
    text = b"".join(out).decode(errors="replace")
    return (p.returncode if not why else -9), text + ("\n" + why[0] if why else "")


def png(n, alpha=False):
    """An N x N RGBA gradient PNG (opaque unless ALPHA)"""
    raw = b"".join(b"\0" + b"".join(bytes((x * 255 // n, y * 255 // n, 128, (x * 255 // n) if alpha else 255)) for x in range(n)) for y in range(n))
    chunk = lambda t, d: struct.pack(">I", len(d)) + t + d + struct.pack(">I", zlib.crc32(t + d) & 0xFFFFFFFF)
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", n, n, 8, 6, 0, 0, 0)) + chunk(b"IDAT", zlib.compress(raw)) + chunk(b"IEND", b"")


def write(path, data, mode=None):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "wb" if isinstance(data, bytes) else "w") as f:
        f.write(data)
    if mode:
        os.chmod(path, mode)


def remove(d):
    """rm -rf, read-only parts too (SwiftPM's outputs are)"""
    if os.path.lexists(d):
        subprocess.run(["chmod", "-R", "u+w", d], stderr=subprocess.DEVNULL)
        shutil.rmtree(d, ignore_errors=True)


def need(*tools):
    miss = [t for t in tools if not (os.path.exists(t) if os.sep in t else shutil.which(t))]
    if miss:
        sys.exit("missing: " + ", ".join(miss))


def cryptography_python():
    """A Python with the cryptography package (the fake App Store Connect needs it): this one, else the dev
    toolchain's pymobiledevice3 venv"""
    for py in (sys.executable, os.path.join(REAL_HOME, "pymobile3-venv/bin/python")):
        if os.path.exists(py) and subprocess.run([py, "-c", "import cryptography"], capture_output=True).returncode == 0:
            return py
    sys.exit("no Python with the cryptography package (x86sim dev setup toolchain makes ~/pymobile3-venv)")
