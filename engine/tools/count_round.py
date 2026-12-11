#!/usr/bin/env python3
"""Line count of a port round: Rust added (code, comments, tests; net against BASE) against the Python and shell
code it replaced (removed net against BASE, test files left out), on the working tree.

Code that lived outside the diff (a submodule the round removed: git sees only its gitlink) is added with --also DIR,
a checkout of it at the round's base, narrowed by --only / --skip globs (relative to DIR).

Usage: tools/count_round.py BASE [--repo DIR] [--also DIR [--only GLOB ...] [--skip GLOB ...]] [-v]
  e.g. round 7: tools/count_round.py 56f9e9cf --also OAD-CHECKOUT --only 'tools/*' 'ship.sh' ... --skip '*/tests/*'
Rust: a tests.rs file, a file under tests/ and everything from #[cfg(test)] on count as tests; // lines as comments.
Python: docstrings, comments and blank lines are not code; shell: comments and blank lines.
"""
import argparse
import collections
import fnmatch
import io
import os
import subprocess
import tokenize


def lang(path, text):
    if path.endswith(".py"):
        return "py"
    if path.endswith(".sh"):
        return "sh"
    head = text.split("\n", 1)[0]
    if os.path.splitext(path)[1] in ("", ".in") and head.startswith("#!"):
        return "py" if "python" in head else "sh" if head.rsplit("/", 1)[-1].split()[0] in ("sh", "bash") or "env bash" in head else None
    return None


def py_code(src):
    code, doc, prev = set(), set(), None
    try:
        toks = list(tokenize.generate_tokens(io.StringIO(src).readline))
    except (tokenize.TokenError, SyntaxError):
        return sum(1 for l in src.splitlines() if l.strip() and not l.strip().startswith("#"))
    skip = (tokenize.COMMENT, tokenize.NL, tokenize.NEWLINE, tokenize.INDENT, tokenize.DEDENT, tokenize.ENDMARKER)
    for t in toks:
        if t.type == tokenize.STRING and (prev is None or prev.type in (tokenize.INDENT, tokenize.DEDENT, tokenize.NEWLINE, tokenize.NL)):
            doc.update(range(t.start[0], t.end[0] + 1))
        elif t.type not in skip:
            code.update(range(t.start[0], t.end[0] + 1))
        if t.type not in (tokenize.COMMENT, tokenize.NL):
            prev = t
    return len(code - doc)


def sh_code(src):
    return sum(1 for l in src.splitlines() if l.strip() and not l.strip().startswith("#"))


def code(path, text):
    k = lang(path, text)
    return k, 0 if k is None else py_code(text) if k == "py" else sh_code(text)


def rust(text, path):
    """(code, comments, tests)"""
    n = [0, 0, 0]
    test = os.path.basename(path) == "tests.rs" or "/tests/" in path
    for l in text.splitlines():
        s = l.strip()
        test = test or s.startswith("#[cfg(test)]")
        if s:
            n[2 if test else 1 if s.startswith("//") else 0] += 1
    return n


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("base")
    ap.add_argument("--repo", default=os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
    ap.add_argument("--also", help="a checkout of replaced code outside the diff")
    ap.add_argument("--only", nargs="*", default=["*"])
    ap.add_argument("--skip", nargs="*", default=[])
    ap.add_argument("-v", action="store_true", help="per area")
    a = ap.parse_args()

    def show(rev, p):
        if rev is None:
            f = os.path.join(a.repo, p)
            return open(f, "rb").read().decode("utf-8", "replace") if os.path.isfile(f) and not os.path.islink(f) else ""
        return subprocess.run(["git", "-C", a.repo, "show", f"{rev}:{p}"], capture_output=True).stdout.decode("utf-8", "replace")

    replaced, added, areas = collections.Counter(), [0, 0, 0], collections.Counter()
    for p in subprocess.run(["git", "-C", a.repo, "diff", "--name-only", "--no-renames", a.base], capture_output=True, text=True, check=True).stdout.splitlines():
        old, new = show(a.base, p), show(None, p)
        if p.endswith(".rs"):
            d = [x - y for x, y in zip(rust(new, p), rust(old, p))]
            added = [x + y for x, y in zip(added, d)]
            areas["/".join(p.split("/")[:-1][-2:])] += d[0]
        elif not p.startswith("tests/") and "/tests/" not in p:
            k, o = code(p, old)
            _, n = code(p, new)
            if k:
                replaced[f"own {k}"] += o - n
    if a.also:
        for root, dirs, files in os.walk(a.also):
            dirs[:] = [d for d in dirs if d != ".git"]
            for f in files:
                p = os.path.join(root, f)
                rel = os.path.relpath(p, a.also)
                if os.path.islink(p) or not any(fnmatch.fnmatch(rel, g) for g in a.only) or any(fnmatch.fnmatch(rel, g) for g in a.skip):
                    continue
                k, n = code(p, open(p, encoding="utf-8", errors="replace").read())
                if k:
                    replaced[f"also {k}"] += n
                    areas[f"(also) {rel.split('/')[0]}"] -= n
    total = sum(replaced.values())
    print("replaced (code lines): " + ", ".join(f"{k} {v}" for k, v in sorted(replaced.items())) + f"; total {total}")
    print(f"Rust net added: code {added[0]}, comments {added[1]}, tests {added[2]}")
    if total:
        print(f"ratio (Rust code / replaced): {added[0] / total:.3f}")
    if a.v:
        for k, v in sorted(areas.items(), key=lambda x: -abs(x[1]))[:40]:
            print(f"  {v:7d} {k}")


if __name__ == "__main__":
    main()
