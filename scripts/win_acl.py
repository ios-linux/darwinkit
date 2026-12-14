#!/usr/bin/env python3
"""Cross-platform owner-only filesystem ACLs and secure temporary directory cleanup.

On POSIX: sets mode 0o700 (directories) or 0o600 (files).
On Windows: removes inherited NTFS ACLs via `icacls` and grants full control strictly
to the current user's SID (locale-independent, avoiding hardcoded group names).
"""
from __future__ import annotations

import os
import shutil
import stat
import subprocess
from pathlib import Path


def _current_windows_sid() -> str:
    """Resolve current user SID via `whoami /user /fo csv /nh`."""
    res = subprocess.run(
        ["whoami", "/user", "/fo", "csv", "/nh"],
        capture_output=True,
        text=True,
        check=True,
    )
    line = res.stdout.strip().splitlines()[-1]
    parts = [p.strip().strip('"') for p in line.split(",")]
    if len(parts) < 2 or not parts[-1].startswith("S-1-"):
        raise RuntimeError(f"Could not parse current user SID from whoami output: {line!r}")
    return parts[-1]


_CACHED_SID: str | None = None


def lock_owner_only(path: str | Path) -> None:
    """Restrict `path` (file or directory) so only the current user can read/write it."""
    p = Path(path)
    if os.name != "nt":
        mode = 0o700 if p.is_dir() else 0o600
        os.chmod(p, mode)
        return

    global _CACHED_SID
    if _CACHED_SID is None:
        _CACHED_SID = _current_windows_sid()
    grant = f"*{_CACHED_SID}:(OI)(CI)(F)" if p.is_dir() else f"*{_CACHED_SID}:(F)"
    # /reset clears any pre-existing explicit ACEs before stripping inheritance and granting owner-only.
    subprocess.run(
        ["icacls", str(p), "/reset"],
        capture_output=True,
        text=True,
        check=True,
    )
    subprocess.run(
        ["icacls", str(p), "/inheritance:r", "/grant:r", grant],
        capture_output=True,
        text=True,
        check=True,
    )


def _handle_remove_readonly(func, path, _exc_info) -> None:
    try:
        if not os.path.islink(path):
            os.chmod(path, stat.S_IWRITE | stat.S_IREAD)
    except OSError:
        pass
    func(path)


def secure_rmtree(path: str | Path) -> None:
    """Best-effort recursive removal handling Windows read-only attributes and symlinks."""
    p = Path(path)
    if not p.exists() and not p.is_symlink():
        return
    if p.is_symlink() or p.is_file():
        if not p.is_symlink():
            try:
                os.chmod(p, stat.S_IWRITE | stat.S_IREAD)
            except OSError:
                pass
        p.unlink(missing_ok=True)
        return
    shutil.rmtree(p, onerror=_handle_remove_readonly)
