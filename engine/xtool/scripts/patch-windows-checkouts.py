#!/usr/bin/env python3
"""Patch third-party SwiftPM checkouts for Windows builds without modifying upstream repos.

Idempotently patches:
  1. xtool-core/Sources/Superutils/SharedExtensions.swift (add `&& !os(Windows)` to `#if !os(Linux) && !os(Android)`)
  2. PathKit/Sources/PathKit.swift (WinSDK import, Windows drive-letter isAbsolute, pure-Swift glob/match)
  3. XcodeProj/Sources/XcodeProj/Extensions/Path+Extras.swift (delegate Windows glob to PathKit)
  4. swift-combine-schedulers / OpenCombine lock shims for Windows
  5. Git symlinks / symlink text stubs across checkouts (e.g. swift-issue-reporting, swift-docc-plugin, swift-openapi-generator)

Run after `swift package resolve` with `--scratch-path <dir>`.
"""
from __future__ import annotations

import os
import shutil
import stat
import sys
from pathlib import Path


def _write_text_rw(path: Path, text: str) -> None:
    try:
        os.chmod(path, stat.S_IWRITE | stat.S_IREAD)
    except OSError:
        pass
    path.write_text(text, encoding="utf-8", newline="\n")


def patch_xtool_core(checkouts: Path) -> None:
    target = checkouts / "xtool-core" / "Sources" / "Superutils" / "SharedExtensions.swift"
    if not target.is_file():
        return
    txt = target.read_text(encoding="utf-8")
    old = "#if !os(Linux) && !os(Android)"
    new = "#if !os(Linux) && !os(Android) && !os(Windows)"
    if new in txt:
        return
    if old not in txt:
        raise RuntimeError(f"Expected guard not found in {target}")
    _write_text_rw(target, txt.replace(old, new))
    print(f"[patch-windows-checkouts] Patched {target}")


def patch_pathkit(checkouts: Path) -> None:
    target = checkouts / "PathKit" / "Sources" / "PathKit.swift"
    if not target.is_file():
        return
    txt = target.read_text(encoding="utf-8").replace("\r\n", "\n")
    if "/* DARWINKIT_WINDOWS_PATCH */" in txt:
        return

    # 1. Top import block
    old_imports = (
        "#if os(Linux)\n"
        "import Glibc\n"
        "\n"
        "let system_glob = Glibc.glob\n"
        "#else\n"
        "import Darwin\n"
        "\n"
        "let system_glob = Darwin.glob\n"
        "#endif"
    )
    new_imports = (
        "/* DARWINKIT_WINDOWS_PATCH */\n"
        "#if os(Windows)\n"
        "import WinSDK\n"
        "#elseif os(Linux)\n"
        "import Glibc\n"
        "\n"
        "let system_glob = Glibc.glob\n"
        "#else\n"
        "import Darwin\n"
        "\n"
        "let system_glob = Darwin.glob\n"
        "#endif"
    )
    if old_imports not in txt:
        raise RuntimeError(f"Expected import block not found in {target}")
    txt = txt.replace(old_imports, new_imports, 1)

    # 2. isAbsolute for Windows drive paths and backslashes (Swift 4.2 compatible)
    old_abs = (
        "  public var isAbsolute: Bool {\n"
        "    return path.hasPrefix(Path.separator)\n"
        "  }"
    )
    new_abs = (
        "  public var isAbsolute: Bool {\n"
        "    #if os(Windows)\n"
        "    if path.hasPrefix(\"/\") || path.hasPrefix(\"\\\\\") { return true }\n"
        "    let cs = Array(path)\n"
        "    if cs.count >= 2 && cs[1] == \":\" && ((cs[0] >= \"a\" && cs[0] <= \"z\") || (cs[0] >= \"A\" && cs[0] <= \"Z\")) {\n"
        "      return true\n"
        "    }\n"
        "    return false\n"
        "    #else\n"
        "    return path.hasPrefix(Path.separator)\n"
        "    #endif\n"
        "  }"
    )
    if old_abs not in txt:
        raise RuntimeError(f"Expected isAbsolute not found in {target}")
    txt = txt.replace(old_abs, new_abs, 1)

    # 3. Case sensitivity check on Windows
    old_cs = (
        "  func isFSCaseSensitiveAt(path: Path) -> Bool {\n"
        "    #if os(Linux)"
    )
    new_cs = (
        "  func isFSCaseSensitiveAt(path: Path) -> Bool {\n"
        "    #if os(Windows)\n"
        "      return false\n"
        "    #elseif os(Linux)"
    )
    if old_cs not in txt:
        raise RuntimeError(f"Expected isFSCaseSensitiveAt not found in {target}")
    txt = txt.replace(old_cs, new_cs, 1)

    # 4. Windows pure-Swift glob + match (replacing POSIX glob_t & fnmatch)
    old_glob_start = "extension Path {\n  public static func glob(_ pattern: String) -> [Path] {"
    old_glob_end = "    return fnmatch(cPattern, cPath, 0) == 0\n  }\n}"
    s_idx = txt.find(old_glob_start)
    e_idx = txt.find(old_glob_end, s_idx)
    if s_idx < 0 or e_idx < 0:
        raise RuntimeError(f"Expected glob/match extension not found in {target}")
    e_idx += len(old_glob_end)
    orig_block = txt[s_idx:e_idx]
    win_block = """#if os(Windows)
private func _winWildcardMatch(_ pattern: String, _ text: String) -> Bool {
  let p = Array(pattern)
  let t = Array(text)
  var pi = 0
  var ti = 0
  var starIdx = -1
  var matchIdx = 0
  while ti < t.count {
    if pi < p.count && (p[pi] == "?" || p[pi] == t[ti]) {
      pi += 1
      ti += 1
    } else if pi < p.count && p[pi] == "*" {
      starIdx = pi
      matchIdx = ti
      pi += 1
    } else if starIdx != -1 {
      pi = starIdx + 1
      matchIdx += 1
      ti = matchIdx
    } else {
      return false
    }
  }
  while pi < p.count && p[pi] == "*" {
    pi += 1
  }
  return pi == p.count
}

extension Path {
  public static func glob(_ pattern: String) -> [Path] {
    let norm = pattern.replacingOccurrences(of: "\\\\", with: "/")
    let ns = NSString(string: norm)
    let dir = ns.deletingLastPathComponent
    let filePat = ns.lastPathComponent
    let searchDir = dir.isEmpty ? "." : dir
    guard let entries = try? Path.fileManager.contentsOfDirectory(atPath: searchDir) else {
      return []
    }
    return entries.sorted().compactMap { name in
      if _winWildcardMatch(filePat, name) {
        return Path(searchDir) + Path(name)
      }
      return nil
    }
  }

  public func glob(_ pattern: String) -> [Path] {
    return Path.glob((self + pattern).description)
  }

  public func match(_ pattern: String) -> Bool {
    return _winWildcardMatch(pattern, path)
  }
}
#else
""" + orig_block + "\n#endif"

    txt = txt[:s_idx] + win_block + txt[e_idx:]
    _write_text_rw(target, txt)
    print(f"[patch-windows-checkouts] Patched {target}")


def patch_xcodeproj(checkouts: Path) -> None:
    target = checkouts / "XcodeProj" / "Sources" / "XcodeProj" / "Extensions" / "Path+Extras.swift"
    if not target.is_file():
        return
    txt = target.read_text(encoding="utf-8").replace("\r\n", "\n")
    if "/* DARWINKIT_WINDOWS_PATCH */" in txt:
        return

    old_fn = (
        "func systemGlob(_ pattern: UnsafePointer<CChar>!, _ flags: Int32, _ errfunc: (@convention(c) (UnsafePointer<CChar>?, Int32) -> Int32)!, _ vector_ptr: UnsafeMutablePointer<glob_t>!) -> Int32 {\n"
        "    #if os(macOS) || os(iOS)\n"
        "        return Darwin.glob(pattern, flags, errfunc, vector_ptr)\n"
        "    #elseif os(Linux) && canImport(Musl)\n"
        "        return Musl.glob(pattern, flags, errfunc, vector_ptr)\n"
        "    #else\n"
        "        return Glibc.glob(pattern, flags, errfunc, vector_ptr)\n"
        "    #endif\n"
        "}"
    )
    new_fn = "/* DARWINKIT_WINDOWS_PATCH */\n#if !os(Windows)\n" + old_fn + "\n#endif"
    if old_fn not in txt:
        raise RuntimeError(f"Expected systemGlob not found in {target}")
    txt = txt.replace(old_fn, new_fn, 1)

    old_glob = "    func glob(_ pattern: String) -> [Path] {\n        var gt = glob_t()"
    new_glob = (
        "    func glob(_ pattern: String) -> [Path] {\n"
        "        #if os(Windows)\n"
        "            return Path.glob((self + pattern).string)\n"
        "        #else\n"
        "        var gt = glob_t()"
    )
    old_end = "        return []\n    }\n\n    func relative(to path: Path) -> Path {"
    new_end = "        return []\n        #endif\n    }\n\n    func relative(to path: Path) -> Path {"
    if old_glob not in txt or old_end not in txt:
        raise RuntimeError(f"Expected Path.glob not found in {target}")
    txt = txt.replace(old_glob, new_glob, 1).replace(old_end, new_end, 1)
    _write_text_rw(target, txt)
    print(f"[patch-windows-checkouts] Patched {target}")


def patch_combine_schedulers(checkouts: Path) -> None:
    target = checkouts / "combine-schedulers" / "Sources" / "CombineSchedulers" / "Internal" / "Lock.swift"
    if not target.is_file():
        return
    txt = target.read_text(encoding="utf-8").replace("\r\n", "\n")
    if "/* DARWINKIT_WINDOWS_PATCH */" in txt:
        return
    old = "#else\n  import Foundation\n  #if canImport(CoreFoundation)"
    new = (
        "/* DARWINKIT_WINDOWS_PATCH */\n"
        "#elseif os(Windows)\n"
        "  import Foundation\n"
        "\n"
        "  final class os_unfair_lock_s: @unchecked Sendable {\n"
        "    private let _lock = NSLock()\n"
        "    init() {}\n"
        "    func lock() { _lock.lock() }\n"
        "    func tryLock() -> Bool { _lock.try() }\n"
        "    func unlock() { _lock.unlock() }\n"
        "    func cleanupLock() {}\n"
        "  }\n"
        "\n"
        "  typealias Lock = os_unfair_lock_s\n"
        "#else\n"
        "  import Foundation\n"
        "  #if canImport(CoreFoundation)"
    )
    if old not in txt:
        raise RuntimeError(f"Expected #else pthread block not found in {target}")
    txt = txt.replace(old, new, 1)
    _write_text_rw(target, txt)
    print(f"[patch-windows-checkouts] Patched {target}")


def _is_contained_in(target: Path, root: Path) -> bool:
    try:
        target.relative_to(root)
        return True
    except ValueError:
        return False


def _materialize_symlink_entry(
    entry: Path,
    repo_resolved: Path,
    allow_text_stub: bool,
    only_kind: str | None = None,
) -> bool:
    raw = None
    is_real_link = os.path.islink(entry)
    if is_real_link:
        raw = os.readlink(entry).strip()
    elif allow_text_stub:
        try:
            lst = os.lstat(entry)
        except OSError:
            return False
        if stat.S_ISREG(lst.st_mode) and 0 < lst.st_size < 512:
            txt = entry.read_text(encoding="utf-8", errors="ignore").strip()
            # Git text symlink stubs inside `Symbolic Links/` or `Plugins/` are single-line
            # relative paths (typically `../...` or `dir/...`), never source code or bare names.
            if (
                txt
                and not txt.startswith(("/", "\\"))
                and not any(ch in txt for ch in ("\n", "\r", "\0", ";", "{", "}", "(", ")"))
                and ("/" in txt or "\\" in txt)
            ):
                raw = txt
    if not raw:
        return False
    target = (entry.parent / raw.replace("\\", "/")).resolve()
    if not _is_contained_in(target, repo_resolved):
        return False
    parent_resolved = entry.parent.resolve()
    entry_resolved = parent_resolved / entry.name
    # Reject self-links and any self-ancestor directory symlink (e.g. a/b/link -> ../..)
    # so shutil.copytree(target, entry) can never enter an infinite recursive copy loop.
    if target == entry_resolved or target == parent_resolved or _is_contained_in(parent_resolved, target):
        return False
    if target.is_dir():
        if only_kind == "file":
            return False
        try:
            os.chmod(entry, stat.S_IWRITE | stat.S_IREAD)
        except OSError:
            pass
        try:
            os.unlink(entry)
        except OSError:
            os.rmdir(entry)
        shutil.copytree(target, entry, symlinks=False)
        print(f"[patch-windows-checkouts] Materialized dir symlink {entry} -> {target}")
        return True
    if target.is_file():
        if only_kind == "dir":
            return False
        try:
            os.chmod(entry, stat.S_IWRITE | stat.S_IREAD)
        except OSError:
            pass
        os.unlink(entry)
        shutil.copy2(target, entry)
        print(f"[patch-windows-checkouts] Materialized file symlink {entry} -> {target}")
        return True
    return False


def patch_checkout_symlinks(checkouts: Path) -> None:
    """Materialize git symlinks and symlink text stubs across all SwiftPM checkouts on Windows.

    Covers packages using `Symbolic Links/` (e.g. swift-issue-reporting, swift-docc-plugin) as well
    as packages placing symlinks directly under `Plugins/*/` or elsewhere in the checkout (e.g.
    swift-openapi-generator's `Plugins/OpenAPIGenerator/PluginsShared`). On Windows, git checks out
    directory symlinks either as plain text stubs or as file-typed NTFS symlinks; materializing
    targets strictly contained inside each checkout repo works reliably on every Windows 10/11 PC.
    """
    for repo in sorted(checkouts.iterdir()):
        if not repo.is_dir():
            continue
        repo_resolved = repo.resolve()
        for _ in range(4):
            candidates: list[tuple[Path, bool]] = []
            for dirpath, dirnames, filenames in os.walk(repo, topdown=True, followlinks=False):
                dirnames[:] = [d for d in sorted(dirnames) if d != ".git"]
                cur_dir = Path(dirpath)
                rel_parts = cur_dir.relative_to(repo).parts
                in_sym_links = "Symbolic Links" in rel_parts
                in_plugins = "Plugins" in rel_parts

                kept_dirs = []
                for d in dirnames:
                    entry = cur_dir / d
                    if os.path.islink(entry):
                        candidates.append((entry, False))
                        continue
                    kept_dirs.append(d)
                dirnames[:] = kept_dirs

                for f in sorted(filenames):
                    entry = cur_dir / f
                    allow_stub = in_sym_links or (in_plugins and entry.suffix == "")
                    if os.path.islink(entry) or allow_stub:
                        candidates.append((entry, allow_stub))

            made_progress = False
            # Materialize file symlinks before dir symlinks so relative file symlinks inside
            # target directories resolve at their original path before copytree runs.
            for kind in ("file", "dir"):
                for entry, allow_stub in candidates:
                    if not os.path.lexists(entry):
                        continue
                    if _materialize_symlink_entry(entry, repo_resolved, allow_stub, only_kind=kind):
                        made_progress = True
            if not made_progress:
                break


def main() -> int:
    if len(sys.argv) != 2:
        print("usage: patch-windows-checkouts.py <swiftpm-scratch-dir>", file=sys.stderr)
        return 2
    checkouts = Path(sys.argv[1]) / "checkouts"
    if not checkouts.is_dir():
        raise RuntimeError(f"Checkouts dir not found: {checkouts}")
    patch_xtool_core(checkouts)
    patch_pathkit(checkouts)
    patch_xcodeproj(checkouts)
    patch_combine_schedulers(checkouts)
    patch_checkout_symlinks(checkouts)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
