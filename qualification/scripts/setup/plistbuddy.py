#!/usr/bin/env python3
"""General Linux PlistBuddy shim implementing Apple /usr/libexec/PlistBuddy semantics.

Supports -c <cmd> (repeatable), -x (XML Print output), -h, and standard commands:
Print, Set, Add, Delete, Clear, Copy, Merge, Save, Exit.
"""
from __future__ import annotations

import base64
import copy
import datetime
import os
import plistlib
import sys
from typing import Any


def parse_tokens(cmd: str) -> list[str]:
    """Tokenize a PlistBuddy command honoring single/double quotes and backslash escapes."""
    tokens: list[str] = []
    buf: list[str] = []
    in_quote: str | None = None
    i = 0
    n = len(cmd)
    while i < n:
        ch = cmd[i]
        if in_quote:
            if ch == "\\" and in_quote == '"' and i + 1 < n:
                buf.append(cmd[i + 1])
                i += 2
                continue
            if ch == in_quote:
                in_quote = None
                i += 1
                continue
            buf.append(ch)
            i += 1
        else:
            if ch in ("'", '"'):
                in_quote = ch
                i += 1
            elif ch == "\\" and i + 1 < n:
                # Preserve \: for split_entry; unescape spaces and other chars.
                nxt = cmd[i + 1]
                if nxt == ":":
                    buf.append("\\:")
                else:
                    buf.append(nxt)
                i += 2
            elif ch.isspace():
                if buf:
                    tokens.append("".join(buf))
                    buf = []
                i += 1
            else:
                buf.append(ch)
                i += 1
    if buf or in_quote is not None:
        tokens.append("".join(buf))
    return tokens


def split_entry(entry: str) -> list[str]:
    """Split a colon-delimited PlistBuddy entry path, respecting \\: escapes."""
    if not entry or entry == ":":
        return []
    s = entry[1:] if entry.startswith(":") else entry
    parts: list[str] = []
    buf: list[str] = []
    i = 0
    n = len(s)
    while i < n:
        ch = s[i]
        if ch == "\\" and i + 1 < n and s[i + 1] == ":":
            buf.append(":")
            i += 2
        elif ch == ":":
            parts.append("".join(buf))
            buf = []
            i += 1
        else:
            buf.append(ch)
            i += 1
    parts.append("".join(buf))
    return parts


def parse_bool(raw: str) -> bool:
    low = raw.strip().lower()
    if low in ("true", "yes", "1"):
        return True
    if low in ("false", "no", "0"):
        return False
    raise ValueError(f"Unrecognized boolean value: {raw!r}")


def coerce_value(type_name: str, raw: str | None) -> Any:
    t = type_name.strip().lower()
    if t == "string":
        return "" if raw is None else raw
    if t == "array":
        return []
    if t == "dict":
        return {}
    if t == "bool":
        return False if raw is None else parse_bool(raw)
    if t == "integer":
        return 0 if raw is None else int(raw, 0)
    if t == "real":
        return 0.0 if raw is None else float(raw)
    if t == "data":
        if raw is None:
            return b""
        try:
            return base64.b64decode(raw)
        except Exception:
            return raw.encode("utf-8")
    if t == "date":
        if raw is None:
            return datetime.datetime.now(datetime.timezone.utc).replace(tzinfo=None)
        for fmt in (
            "%Y-%m-%dT%H:%M:%SZ",
            "%a %b %d %H:%M:%S %Z %Y",
            "%Y-%m-%d %H:%M:%S",
            "%Y-%m-%d",
        ):
            try:
                return datetime.datetime.strptime(raw, fmt)
            except ValueError:
                pass
        return datetime.datetime.fromisoformat(raw.replace("Z", "+00:00")).replace(tzinfo=None)
    raise ValueError(f"Unrecognized type: {type_name!r}")


def coerce_like_existing(existing: Any, raw: str) -> Any:
    if isinstance(existing, bool):
        return parse_bool(raw)
    if isinstance(existing, int):
        return int(raw, 0)
    if isinstance(existing, float):
        return float(raw)
    if isinstance(existing, bytes):
        try:
            return base64.b64decode(raw)
        except Exception:
            return raw.encode("utf-8")
    if isinstance(existing, datetime.datetime):
        return coerce_value("date", raw)
    return raw


def traverse(root: Any, parts: list[str]) -> tuple[Any, Any, str | int]:
    """Return (parent, value, key_or_index) for a non-empty path."""
    cur = root
    for seg in parts[:-1]:
        if isinstance(cur, dict):
            if seg not in cur:
                raise KeyError(seg)
            cur = cur[seg]
        elif isinstance(cur, list):
            idx = int(seg)
            cur = cur[idx]
        else:
            raise KeyError(seg)
    last = parts[-1]
    if isinstance(cur, dict):
        if last not in cur:
            raise KeyError(last)
        return cur, cur[last], last
    if isinstance(cur, list):
        idx = int(last)
        return cur, cur[idx], idx
    raise KeyError(last)


def resolve_parent(root: Any, parts: list[str]) -> tuple[Any, str]:
    cur = root
    for seg in parts[:-1]:
        if isinstance(cur, dict):
            if seg not in cur:
                raise KeyError(seg)
            cur = cur[seg]
        elif isinstance(cur, list):
            idx = int(seg)
            cur = cur[idx]
        else:
            raise KeyError(seg)
    return cur, parts[-1]


def format_plain(val: Any, indent: int = 0) -> str:
    pad = " " * indent
    if isinstance(val, dict):
        lines = ["Dict {"]
        for k, v in val.items():
            sub = format_plain(v, indent + 4)
            lines.append(f"{pad}    {k} = {sub}")
        lines.append(f"{pad}}}")
        return "\n".join(lines)
    if isinstance(val, list):
        lines = ["Array {"]
        for v in val:
            sub = format_plain(v, indent + 4)
            lines.append(f"{pad}    {sub}")
        lines.append(f"{pad}}}")
        return "\n".join(lines)
    if isinstance(val, bool):
        return "true" if val else "false"
    if isinstance(val, bytes):
        return val.decode("utf-8", errors="replace")
    return str(val)


def load_plist_file(path: str) -> tuple[Any, plistlib.PlistFormat, bool]:
    if not os.path.exists(path) or os.path.getsize(path) == 0:
        return {}, plistlib.FMT_XML, False
    with open(path, "rb") as f:
        raw = f.read()
    fmt = plistlib.FMT_BINARY if raw.startswith(b"bplist00") else plistlib.FMT_XML
    return plistlib.loads(raw), fmt, True


def save_plist_file(path: str, data: Any, fmt: plistlib.PlistFormat) -> None:
    parent = os.path.dirname(os.path.abspath(path))
    if parent:
        os.makedirs(parent, exist_ok=True)
    with open(path, "wb") as f:
        plistlib.dump(data, f, fmt=fmt, sort_keys=False)


def main(argv: list[str]) -> int:
    commands: list[str] = []
    xml_out = False
    file_path: str | None = None

    i = 0
    while i < len(argv):
        arg = argv[i]
        if arg == "-c":
            if i + 1 >= len(argv):
                print("PlistBuddy: -c requires an argument", file=sys.stderr)
                return 1
            commands.append(argv[i + 1])
            i += 2
        elif arg == "-x":
            xml_out = True
            i += 1
        elif arg in ("-h", "--help"):
            print("Usage: PlistBuddy [-x] [-h] [-c command]... file.plist")
            return 0
        elif arg.startswith("-") and len(arg) > 1 and file_path is None:
            # Handle combined flags like -xc
            if "x" in arg:
                xml_out = True
            if "c" in arg and i + 1 < len(argv):
                commands.append(argv[i + 1])
                i += 2
                continue
            i += 1
        else:
            file_path = arg
            i += 1

    if not file_path:
        print("Usage: PlistBuddy [-x] [-h] [-c command]... file.plist", file=sys.stderr)
        return 1

    try:
        root, fmt, existed = load_plist_file(file_path)
    except Exception as exc:
        print(f"PlistBuddy: Failed to read {file_path}: {exc}", file=sys.stderr)
        return 1

    dirty = False
    if not existed:
        print(f"File Doesn't Exist, Will Create: {file_path}", file=sys.stderr)

    for raw_cmd in commands:
        tokens = parse_tokens(raw_cmd.strip())
        if not tokens:
            continue
        verb = tokens[0].lower()

        if verb == "exit":
            break
        if verb == "save":
            save_plist_file(file_path, root, fmt)
            dirty = False
            continue
        if verb == "clear":
            t = tokens[1] if len(tokens) > 1 else "dict"
            root = coerce_value(t, None)
            dirty = True
            continue
        if verb == "print":
            entry = tokens[1] if len(tokens) > 1 else ""
            parts = split_entry(entry)
            try:
                val = root if not parts else traverse(root, parts)[1]
            except (KeyError, IndexError, ValueError):
                print(f'Print: Entry, "{entry}", Does Not Exist', file=sys.stderr)
                return 1
            if xml_out:
                sys.stdout.buffer.write(plistlib.dumps(val, fmt=plistlib.FMT_XML, sort_keys=False))
                sys.stdout.buffer.flush()
            else:
                print(format_plain(val))
            continue
        if verb == "add":
            if len(tokens) < 3:
                print("Add: missing arguments", file=sys.stderr)
                return 1
            entry, type_name = tokens[1], tokens[2]
            raw_val = " ".join(tokens[3:]) if len(tokens) > 3 else None
            parts = split_entry(entry)
            if not parts:
                root = coerce_value(type_name, raw_val)
                dirty = True
                continue
            try:
                parent, last = resolve_parent(root, parts)
                new_val = coerce_value(type_name, raw_val)
            except Exception as exc:
                print(f'Add: "{entry}" failed: {exc}', file=sys.stderr)
                return 1
            if isinstance(parent, dict):
                if last in parent:
                    print(f'Add: "{entry}" Entry Already Exists', file=sys.stderr)
                    return 1
                parent[last] = new_val
            elif isinstance(parent, list):
                if last == "":
                    parent.append(new_val)
                else:
                    try:
                        idx = int(last)
                    except ValueError:
                        print(f'Add: "{entry}" invalid array index', file=sys.stderr)
                        return 1
                    if idx < 0:
                        idx = 0
                    if idx >= len(parent):
                        parent.append(new_val)
                    else:
                        parent.insert(idx, new_val)
            else:
                print(f'Add: "{entry}" parent is not a container', file=sys.stderr)
                return 1
            dirty = True
            continue
        if verb == "set":
            if len(tokens) < 2:
                print("Set: missing arguments", file=sys.stderr)
                return 1
            entry = tokens[1]
            raw_val = " ".join(tokens[2:]) if len(tokens) > 2 else ""
            parts = split_entry(entry)
            if not parts:
                root = coerce_like_existing(root, raw_val)
                dirty = True
                continue
            try:
                parent, existing, key = traverse(root, parts)
                parent[key] = coerce_like_existing(existing, raw_val)
            except (KeyError, IndexError, ValueError):
                print(f'Set: Entry, "{entry}", Does Not Exist', file=sys.stderr)
                return 1
            dirty = True
            continue
        if verb == "delete":
            if len(tokens) < 2:
                print("Delete: missing entry", file=sys.stderr)
                return 1
            entry = tokens[1]
            parts = split_entry(entry)
            if not parts:
                root = {}
                dirty = True
                continue
            try:
                parent, _, key = traverse(root, parts)
                del parent[key]
            except (KeyError, IndexError, ValueError):
                print(f'Delete: Entry, "{entry}", Does Not Exist', file=sys.stderr)
                return 1
            dirty = True
            continue
        if verb == "copy":
            if len(tokens) < 3:
                print("Copy: missing arguments", file=sys.stderr)
                return 1
            src_entry, dst_entry = tokens[1], tokens[2]
            src_parts = split_entry(src_entry)
            dst_parts = split_entry(dst_entry)
            try:
                src_val = root if not src_parts else traverse(root, src_parts)[1]
            except (KeyError, IndexError, ValueError):
                print(f'Copy: Entry, "{src_entry}", Does Not Exist', file=sys.stderr)
                return 1
            val_copy = copy.deepcopy(src_val)
            if not dst_parts:
                root = val_copy
                dirty = True
                continue
            try:
                parent, last = resolve_parent(root, dst_parts)
            except (KeyError, IndexError, ValueError):
                print(f'Copy: Destination "{dst_entry}" parent Does Not Exist', file=sys.stderr)
                return 1
            if isinstance(parent, dict):
                if last in parent:
                    print(f'Copy: "{dst_entry}" Entry Already Exists', file=sys.stderr)
                    return 1
                parent[last] = val_copy
            elif isinstance(parent, list):
                if last == "" or int(last) >= len(parent):
                    parent.append(val_copy)
                else:
                    parent.insert(max(0, int(last)), val_copy)
            else:
                print(f'Copy: "{dst_entry}" parent is not a container', file=sys.stderr)
                return 1
            dirty = True
            continue
        if verb == "merge":
            if len(tokens) < 2:
                print("Merge: missing source file", file=sys.stderr)
                return 1
            src_file = tokens[1]
            dst_entry = tokens[2] if len(tokens) > 2 else ""
            try:
                src_data, _, src_exists = load_plist_file(src_file)
                if not src_exists:
                    raise FileNotFoundError(src_file)
            except Exception as exc:
                print(f"Merge: failed to read {src_file}: {exc}", file=sys.stderr)
                return 1
            dst_parts = split_entry(dst_entry)
            try:
                target = root if not dst_parts else traverse(root, dst_parts)[1]
            except (KeyError, IndexError, ValueError):
                print(f'Merge: Entry, "{dst_entry}", Does Not Exist', file=sys.stderr)
                return 1
            if isinstance(target, dict) and isinstance(src_data, dict):
                for k, v in src_data.items():
                    if k in target:
                        print(f"Skipping duplicate key: {k}", file=sys.stderr)
                    else:
                        target[k] = copy.deepcopy(v)
            elif isinstance(target, list):
                if isinstance(src_data, list):
                    target.extend(copy.deepcopy(src_data))
                else:
                    target.append(copy.deepcopy(src_data))
            else:
                print(f'Merge: cannot merge into "{dst_entry}"', file=sys.stderr)
                return 1
            dirty = True
            continue

        print(f"Unrecognized command: {tokens[0]}", file=sys.stderr)
        return 1

    if dirty or not existed:
        save_plist_file(file_path, root, fmt)
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
