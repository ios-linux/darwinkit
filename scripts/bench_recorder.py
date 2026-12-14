#!/usr/bin/env python3
"""Cross-platform timing, disk-size, and HTTP download-size recorder for Dual-OS E2E benchmarks."""
from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
import time
import urllib.request
from pathlib import Path


def _load(path: Path) -> dict:
    if path.is_file():
        try:
            return json.loads(path.read_text(encoding="utf-8"))
        except Exception:
            pass
    return {"timings_s": {}, "sizes_bytes": {}, "metrics": {}, "domains": {}}


def _save(path: Path, data: dict) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(path.suffix + ".tmp")
    tmp.write_text(json.dumps(data, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    tmp.replace(path)


def _tree_bytes(target: Path) -> int:
    if not target.exists():
        return 0
    if target.is_file() or target.is_symlink():
        try:
            return target.lstat().st_size
        except OSError:
            return 0
    total = 0
    for root, _dirs, files in os.walk(target, followlinks=False):
        rp = Path(root)
        for name in files:
            fp = rp / name
            try:
                if not fp.is_symlink():
                    total += fp.lstat().st_size
            except OSError:
                pass
    return total


def _parse_val(raw: str):
    if raw.lower() in ("true", "false"):
        return raw.lower() == "true"
    try:
        return int(raw)
    except ValueError:
        pass
    try:
        return float(raw)
    except ValueError:
        pass
    if raw.startswith("{") or raw.startswith("["):
        try:
            return json.loads(raw)
        except Exception:
            pass
    return raw


def cmd_record(args: argparse.Namespace) -> int:
    out = Path(args.out)
    data = _load(out)
    sec = data.setdefault(args.section, {})
    val = _parse_val(args.value)
    sec[args.key] = val
    _save(out, data)
    print(f"[BENCH:{args.section}] {args.key} = {val}", flush=True)
    return 0


def cmd_dirsize(args: argparse.Namespace) -> int:
    out = Path(args.out)
    p = Path(args.path)
    nbytes = _tree_bytes(p)
    data = _load(out)
    data.setdefault("sizes_bytes", {})[args.key] = nbytes
    _save(out, data)
    mib = nbytes / (1024 * 1024)
    print(f"[SIZE] {args.key}: {nbytes:,} B ({mib:.2f} MiB) [{p}]", flush=True)
    return 0


def cmd_head(args: argparse.Namespace) -> int:
    out = Path(args.out)
    req = urllib.request.Request(
        args.url,
        method="HEAD",
        headers={"User-Agent": "darwinkit-bench/1.0"},
    )
    nbytes = -1
    final_url = args.url
    try:
        with urllib.request.urlopen(req, timeout=60) as resp:
            final_url = resp.geturl()
            cl = resp.headers.get("Content-Length")
            if cl and cl.isdigit():
                nbytes = int(cl)
    except Exception as exc:
        # Fallback: GET with Range: bytes=0-0 (some CDNs omit Content-Length on HEAD)
        try:
            req2 = urllib.request.Request(
                args.url,
                headers={"User-Agent": "darwinkit-bench/1.0", "Range": "bytes=0-0"},
            )
            with urllib.request.urlopen(req2, timeout=60) as resp2:
                final_url = resp2.geturl()
                cr = resp2.headers.get("Content-Range", "")
                if "/" in cr and cr.rsplit("/", 1)[1].isdigit():
                    nbytes = int(cr.rsplit("/", 1)[1])
                else:
                    cl2 = resp2.headers.get("Content-Length")
                    if cl2 and cl2.isdigit():
                        nbytes = int(cl2)
        except Exception as exc2:
            print(f"[HEAD-ERR] {args.key}: {exc} / {exc2}", file=sys.stderr, flush=True)
            if args.strict:
                return 1
    data = _load(out)
    data.setdefault("sizes_bytes", {})[args.key] = nbytes
    data.setdefault("metrics", {})[f"{args.key}_url"] = final_url
    _save(out, data)
    mib = nbytes / (1024 * 1024) if nbytes >= 0 else -1.0
    print(f"[HEAD] {args.key}: {nbytes:,} B ({mib:.2f} MiB) <- {final_url}", flush=True)
    return 0


def cmd_run(args: argparse.Namespace) -> int:
    cmd = args.cmd
    if cmd and cmd[0] == "--":
        cmd = cmd[1:]
    if not cmd:
        print("bench_recorder run: missing command", file=sys.stderr)
        return 2
    t0 = time.perf_counter()
    res = subprocess.run(cmd)
    elapsed = round(time.perf_counter() - t0, 3)
    out = Path(args.out)
    data = _load(out)
    data.setdefault("timings_s", {})[args.key] = elapsed
    if res.returncode != 0:
        data.setdefault("metrics", {})[f"{args.key}_rc"] = res.returncode
    _save(out, data)
    print(f"[TIMING] {args.key}: {elapsed:.3f}s (rc={res.returncode})", flush=True)
    return res.returncode


def main() -> int:
    ap = argparse.ArgumentParser(description="Dual-OS E2E benchmark recorder")
    sub = ap.add_subparsers(dest="sub", required=True)

    p_rec = sub.add_parser("record")
    p_rec.add_argument("--out", required=True)
    p_rec.add_argument("--section", default="metrics", choices=["timings_s", "sizes_bytes", "metrics", "domains"])
    p_rec.add_argument("--key", required=True)
    p_rec.add_argument("--value", required=True)
    p_rec.set_defaults(func=cmd_record)

    p_sz = sub.add_parser("dirsize")
    p_sz.add_argument("--out", required=True)
    p_sz.add_argument("--key", required=True)
    p_sz.add_argument("--path", required=True)
    p_sz.set_defaults(func=cmd_dirsize)

    p_hd = sub.add_parser("head")
    p_hd.add_argument("--out", required=True)
    p_hd.add_argument("--key", required=True)
    p_hd.add_argument("--url", required=True)
    p_hd.add_argument("--strict", action="store_true")
    p_hd.set_defaults(func=cmd_head)

    p_run = sub.add_parser("run")
    p_run.add_argument("--out", required=True)
    p_run.add_argument("--key", required=True)
    p_run.add_argument("cmd", nargs=argparse.REMAINDER)
    p_run.set_defaults(func=cmd_run)

    args = ap.parse_args()
    return args.func(args)


if __name__ == "__main__":
    raise SystemExit(main())
