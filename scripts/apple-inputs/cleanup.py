#!/usr/bin/env python3
"""Cross-platform cleanup of staged Apple inputs and temporary xtool SDK directories (`if: always()`)."""
from __future__ import annotations

import os
import sys
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(SCRIPTS_DIR))

from win_acl import secure_rmtree  # noqa: E402


def main(argv: list[str] | None = None) -> int:
    extra = list(sys.argv[1:] if argv is None else argv)
    targets: list[Path] = [Path(p) for p in extra if p and not p.startswith("-")]
    home = Path.home()
    xdg_cfg = Path(os.environ.get("XDG_CONFIG_HOME") or (home / ".config"))
    xdg_cache = Path(os.environ.get("XDG_CACHE_HOME") or (home / ".cache"))

    if os.name == "nt":
        targets.extend([
            Path(r"D:\dk\Xcode.app"),
            Path(r"D:\dk\inputs"),
        ])
        for env_key in ("RUNNER_TEMP", "TEMP"):
            val = os.environ.get(env_key)
            if val:
                targets.append(Path(val) / "darwinkit")
                targets.append(Path(val) / "ios-on-linux-sdks")
        local_app = os.environ.get("LOCALAPPDATA")
        if local_app:
            la = Path(local_app)
            targets.extend([
                la / "xtool",
                la / "swiftpm" / "swift-sdks" / "darwin.artifactbundle",
                la / "swiftpm" / "swift-sdks" / "darwin.artifactbundle.tmp",
            ])
    else:
        targets.append(Path("/mnt/darwinkit"))

    for explicit in ("XCODE_APP", "DARWINKIT_INPUTS_DIR"):
        v = os.environ.get(explicit)
        if v:
            targets.append(Path(v))

    targets.extend([
        home / ".swiftpm" / "swift-sdks" / "darwin.artifactbundle",
        home / ".swiftpm" / "swift-sdks" / "darwin.artifactbundle.tmp",
        xdg_cfg / "swiftpm" / "swift-sdks" / "darwin.artifactbundle",
        xdg_cfg / "swiftpm" / "swift-sdks" / "darwin.artifactbundle.tmp",
        home / ".config" / "swiftpm" / "swift-sdks" / "darwin.artifactbundle",
        home / ".config" / "swiftpm" / "swift-sdks" / "darwin.artifactbundle.tmp",
        xdg_cfg / "xtool",
        home / ".config" / "xtool",
        xdg_cache / "xtool",
        home / ".cache" / "xtool",
    ])

    failures: list[str] = []
    for t in targets:
        try:
            secure_rmtree(t)
        except Exception as exc:
            msg = f"cleanup.py: failed to remove {t}: {exc}"
            print(msg, file=sys.stderr)
            failures.append(msg)
            continue
        if t.exists() or t.is_symlink():
            msg = f"cleanup.py: target still exists after removal attempt: {t}"
            print(msg, file=sys.stderr)
            failures.append(msg)
    if failures:
        print(
            f"cleanup.py: refusing to exit 0; {len(failures)} Apple input/SDK path(s) could not be scrubbed",
            file=sys.stderr,
        )
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
