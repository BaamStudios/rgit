#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Purity check for the library crates (issue #734, ADR 0005 section 5).

Library code must not touch state of the process it did not get handed:
it does not print to the standard streams, does not end the process, does
not read the process environment or the current directory, installs no
signal handlers or exit hooks, and keeps no mutable process-wide state.
This script scans the non-test source of the library crates for those
things and compares what it finds with `ci/lib-purity-allow.txt`:

  - a finding that is not in the allowlist         -> error (exit 1)
  - an allowlist entry that matches nothing (more) -> notice

Scanned: `crates/*/src/**/*.rs` of every crate except the binaries and
test tools (EXCLUDED_CRATES), without `src/main.rs`, `src/bin/`, items
under `#[cfg(test)]` / `#[test]` (including module files loaded by
`#[cfg(test)] mod name;`), comments and string literals. `tests/`,
`examples/` and `benches/` lie outside `src/` and are not scanned.

The scanner is a small Rust tokenizer, not a compiler: it resolves the
first segment of a path through the file's `use` declarations (so
`use std::env; env::var(..)` and `use std::env::var; var(..)` are both
`std::env::var`), which is exact for the ways the code base imports these
items. Rules and their pattern names are listed in RULES below and in
docs/library/purity.md.

Allowlist format, one occurrence per line (a file with three allowed
`eprintln!` lists the line three times):

    crates/rgit-odb/src/lib.rs:std::env::var  #724 GIT_OBJECT_DIRECTORY

Every entry needs an issue reference (`#<number>`) after the pattern.

Usage:
  scripts/check-lib-purity.py             check (CI)
  scripts/check-lib-purity.py --update    rewrite the allowlist from the
                                          current findings; reasons of
                                          entries that still match are kept,
                                          new entries get `--issue` (#724)
  scripts/check-lib-purity.py --list      print every finding with its line
"""

import argparse
import os
import re
import sys
from bisect import bisect_right
from collections import Counter, defaultdict

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ALLOWLIST = os.path.join("ci", "lib-purity-allow.txt")

# Crates that are programs or test tools, not library code.
EXCLUDED_CRATES = {"rgit-cli", "rgit-difftest", "rgit-simcheck", "rgit-test-tool"}

# Rule name -> what it stands for (used for reasons and the --list output).
RULES = {
    "print": "prints to the standard streams",
    "exit": "ends the process",
    "env": "reads or changes the process environment",
    "cwd": "uses the current directory",
    "signal": "installs a signal handler or exit hook",
    "static": "mutable process-wide state",
    "spawn": "starts a child process on the serving path (no allowlist)",
}

# The serving path (docs/serving.md) starts no child process: pack
# ingestion, pack generation, the library receive-pack backend and the
# facade's `serve` module. A `spawn` finding is only reported below these
# paths, and cannot be allowed. (`upload_pack/pack.rs` keeps the optional
# `pack-objects` child of git's process model and is not in the list.)
SPAWN_FREE = (
    "crates/rgit-ingest/src/",
    "crates/rgit-server/src/pack_gen/",
    "crates/rgit-server/src/receive_pack/library.rs",
    "crates/rgit-server/src/receive_pack/ingest.rs",
    "crates/rgit-server/src/receive_pack/refs.rs",
    "crates/rgit-lib/src/serve.rs",
)

PRINT_MACROS = {"print", "println", "eprint", "eprintln", "dbg"}

# Fully resolved paths -> rule.
STD_PATHS = {
    "std::io::stdout": "print",
    "std::io::stderr": "print",
    "std::process::exit": "exit",
    "std::process::abort": "exit",
    "std::env::var": "env",
    "std::env::var_os": "env",
    "std::env::vars": "env",
    "std::env::vars_os": "env",
    "std::env::args": "env",
    "std::env::args_os": "env",
    "std::env::set_var": "env",
    "std::env::remove_var": "env",
    "std::env::temp_dir": "env",
    "std::env::home_dir": "env",
    "std::env::current_exe": "env",
    "std::env::current_dir": "cwd",
    "std::env::set_current_dir": "cwd",
    "std::path::absolute": "cwd",
}

# Modules whose glob import (`use std::env::*`) hides the paths above.
GLOB_MODULES = {"std::env", "std::process"}

# Functions that install signal handlers or exit hooks, when called.
SIGNAL_FUNCS = {"signal", "sigaction", "atexit", "at_quick_exit", "SetConsoleCtrlHandler"}
# Called without a path (declared in an `extern` block of the file).
BARE_SIGNAL_FUNCS = {"atexit", "at_quick_exit", "SetConsoleCtrlHandler"}
SIGNAL_ROOTS = {"libc", "nix", "windows_sys", "winapi", "windows"}
SIGNAL_CRATES = {"signal_hook", "signal_hook_registry", "ctrlc"}

# A `static` whose type mentions one of these holds mutable state.
STATEFUL_TYPES = re.compile(
    r"^(Mutex|RwLock|OnceLock|OnceCell|LazyLock|LazyCell|Lazy|Once|Cell|RefCell|"
    r"UnsafeCell|Condvar|Atomic[A-Za-z0-9]*)$"
)

TOKEN = re.compile(
    r"""
    (?P<ws>\s+)
  | (?P<lc>//[^\n]*)
  | (?P<bc>/\*)
  | (?P<raw>b?r\#*")
  | (?P<str>b?"(?:[^"\\]|\\.)*")
  | (?P<chr>b?'(?:[^'\\\n]|\\(?:x[0-9a-fA-F]{2}|u\{[0-9a-fA-F_]*\}|.))')
  | (?P<life>'[A-Za-z_][A-Za-z0-9_]*)
  | (?P<ident>[A-Za-z_][A-Za-z0-9_]*)
  | (?P<num>[0-9][0-9A-Za-z_]*)
  | (?P<p>::|.)
    """,
    re.VERBOSE | re.DOTALL,
)
BLOCK = re.compile(r"/\*|\*/")


def tokenize(src):
    """Returns [(kind, text, offset)] without whitespace, comments and literals."""
    out = []
    pos, n = 0, len(src)
    match = TOKEN.match
    while pos < n:
        m = match(src, pos)
        kind = m.lastgroup
        if kind == "bc":
            depth, p = 1, m.end()
            while depth:
                b = BLOCK.search(src, p)
                if not b:
                    p = n
                    break
                depth += 1 if b.group() == "/*" else -1
                p = b.end()
            pos = p
            continue
        if kind == "raw":
            hashes = m.group().count("#")
            end = src.find('"' + "#" * hashes, m.end())
            pos = n if end < 0 else end + 1 + hashes
            out.append(("lit", "", m.start()))
            continue
        pos = m.end()
        if kind in ("ws", "lc"):
            continue
        if kind in ("str", "chr", "num"):
            out.append(("lit", "", m.start()))
            continue
        out.append((kind, m.group(), m.start()))
    return out


def matching(toks, i):
    """Index of the bracket closing the one at toks[i]."""
    pairs = {"(": ")", "[": "]", "{": "}"}
    opener = toks[i][1]
    closer = pairs[opener]
    depth = 0
    for j in range(i, len(toks)):
        t = toks[j][1]
        if toks[j][0] != "p":
            continue
        if t == opener:
            depth += 1
        elif t == closer:
            depth -= 1
            if depth == 0:
                return j
    return len(toks) - 1


def is_test_cfg(attr):
    """attr: token texts inside `#[...]`. True for `test`, `cfg(test)`, `cfg(all(.., test, ..))`."""
    if attr == ["test"]:
        return True
    if len(attr) < 4 or attr[0] != "cfg" or attr[1] != "(":
        return False
    inner = attr[2:-1]
    if inner == ["test"]:
        return True
    if inner[:2] == ["all", "("]:
        depth = 0
        for k, t in enumerate(inner[2:-1]):
            if t in "([{":
                depth += 1
            elif t in ")]}":
                depth -= 1
            elif t == "test" and depth == 0:
                return True
    return False


def item_end(toks, i):
    """Index of the last token of the item starting at toks[i]."""
    j = i
    while j < len(toks):
        kind, t, _ = toks[j]
        if kind == "p":
            if t in "([":
                j = matching(toks, j)
            elif t == "{":
                return matching(toks, j)
            elif t == ";":
                return j
        j += 1
    return len(toks) - 1


def parse_use(toks, i):
    """Parses the use declaration starting after `use` at toks[i].

    Returns (end index of `;`, [(alias, full path)], [glob prefixes])."""
    aliases, globs = [], []
    end = i
    while end < len(toks) and toks[end][1] != ";":
        end += 1

    def tree(j, prefix):
        # one use tree starting at j; returns index after it
        path = list(prefix)
        if toks[j][1] == "::":
            j += 1
        while j < end:
            kind, t, _ = toks[j]
            if t == "{":
                close = matching(toks, j)
                k = j + 1
                while k < close:
                    k = tree(k, path)
                    if toks[k][1] == ",":
                        k += 1
                return close + 1
            if t == "*":
                globs.append("::".join(path))
                return j + 1
            if kind == "ident":
                if t == "self" and path:
                    aliases.append((path[-1], "::".join(path)))
                    j += 1
                    continue
                path.append(t)
                j += 1
                if j < end and toks[j][1] == "::":
                    j += 1
                    continue
                if j + 1 < end and toks[j][1] == "as":
                    aliases.append((toks[j + 1][1], "::".join(path)))
                    return j + 2
                aliases.append((t, "::".join(path)))
                return j
            return j + 1
        return j

    j = i
    while j < end:
        j = tree(j, [])
        if j < end and toks[j][1] == ",":
            j += 1
    return end, aliases, globs


def child_module_dir(path):
    """Directory where the child modules of the module file `path` live."""
    base = os.path.basename(path)
    d = os.path.dirname(path)
    if base in ("lib.rs", "main.rs", "mod.rs"):
        return d
    return os.path.join(d, base[:-3])


def scan_file(path, src):
    """Returns ([(rule, pattern, offset)], [test module files to skip])."""
    toks = tokenize(src)
    findings, test_files = [], []

    # Pass 1: aliases from `use` declarations (file-wide; scoping is ignored).
    alias = {}
    uses = []  # (start, end) of use declarations, skipped in pass 2
    for i, (kind, t, off) in enumerate(toks):
        if kind == "ident" and t == "use" and i + 1 < len(toks) and toks[i + 1][1] != "<":
            end, pairs, globs = parse_use(toks, i + 1)
            uses.append((i, end))
            for a, full in pairs:
                if a != "_":
                    alias[a] = full
            for g in globs:
                if g in GLOB_MODULES:
                    findings.append(("env" if g == "std::env" else "exit", g + "::*", off))

    def resolve(segs):
        if segs[0] in alias and segs[0] not in ("crate", "self", "super"):
            return alias[segs[0]].split("::") + segs[1:]
        return segs

    use_at = dict(uses)
    n = len(toks)
    i = 0
    in_thread_local = -1  # index of the closing token of a thread_local! body
    while i < n:
        kind, t, off = toks[i]
        if i in use_at:
            i = use_at[i] + 1
            continue
        if kind == "p" and t == "#":
            j = i + 1
            inner = j < n and toks[j][1] == "!"
            if inner:
                j += 1
            if j < n and toks[j][1] == "[":
                close = matching(toks, j)
                attr = [x[1] for x in toks[j + 1 : close]]
                if is_test_cfg(attr):
                    if inner:
                        return [], []  # whole file is test code
                    k = close + 1
                    # further attributes on the same item
                    pathattr = None
                    while k + 1 < n and toks[k][1] == "#" and toks[k + 1][1] == "[":
                        c2 = matching(toks, k + 1)
                        a2 = toks[k + 2 : c2]
                        if a2 and a2[0][1] == "path":
                            pathattr = src[a2[-1][2] : toks[c2][2]].strip().strip('"')
                        k = c2 + 1
                    end = item_end(toks, k)
                    texts = [x[1] for x in toks[k : end + 1]]
                    if "mod" in texts and texts[-1] == ";":
                        name = texts[texts.index("mod") + 1]
                        d = child_module_dir(path)
                        if pathattr:
                            test_files.append(os.path.normpath(os.path.join(os.path.dirname(path), pathattr)))
                        else:
                            test_files.append(os.path.join(d, name + ".rs"))
                            test_files.append(os.path.join(d, name, "mod.rs"))
                    i = end + 1
                    continue
                i = close + 1
                continue
        if kind == "ident":
            nxt = toks[i + 1][1] if i + 1 < n else ""
            prev = toks[i - 1][1] if i > 0 else ""
            # macros
            if nxt == "!" and prev not in (".", "fn"):
                if t in PRINT_MACROS:
                    findings.append(("print", t + "!", off))
                elif t == "thread_local" and i + 2 < n and toks[i + 2][1] in "({[":
                    close = matching(toks, i + 2)
                    names = [
                        toks[k + 1][1]
                        for k in range(i + 3, close)
                        if toks[k][1] == "static" and toks[k + 1][0] == "ident"
                    ]
                    for name in names or ["?"]:
                        findings.append(("static", "thread_local! " + name, off))
                    i = close + 1
                    continue
                i += 2
                continue
            # statics
            if t == "static" and i + 1 < n and toks[i + 1][0] == "ident":
                if toks[i + 1][1] == "mut" and i + 2 < n:
                    findings.append(("static", "static mut " + toks[i + 2][1], off))
                    i += 3
                    continue
                name = toks[i + 1][1]
                k = i + 2
                stateful = False
                while k < n and toks[k][1] not in ("=", ";"):
                    if toks[k][0] == "ident" and STATEFUL_TYPES.match(toks[k][1]):
                        stateful = True
                    k += 1
                if stateful:
                    findings.append(("static", "static " + name, off))
                i = k
                continue
            # paths: ident (:: ident)*
            # (`.name` is a field or method; `::` after `>` is a turbofish tail)
            if prev == "." or (prev == "::" and i >= 2 and toks[i - 2][1] == ">"):
                i += 1
                continue
            segs = [t]
            j = i + 1
            while j + 1 < n and toks[j][1] == "::" and toks[j + 1][0] == "ident":
                segs.append(toks[j + 1][1])
                j += 2
            full = resolve(segs)
            if full[0] == "core":
                full = ["std"] + full[1:]
            called = j < n and toks[j][1] == "("
            key = "::".join(full)
            rule = STD_PATHS.get(key)
            if rule is None and (
                key.startswith(("std::process::Command", "std::process::Child"))
                or key.startswith("rgit_fs::spawn::")
                or key.startswith("rgit_hook::")
            ):
                rule = "spawn"
            if rule:
                findings.append((rule, key, off))
            elif full[0] in SIGNAL_CRATES:
                findings.append(("signal", key, off))
            elif called and full[-1] in SIGNAL_FUNCS and full[0] in SIGNAL_ROOTS:
                findings.append(("signal", key, off))
            elif called and len(full) == 1 and t in BARE_SIGNAL_FUNCS and prev != "fn":
                findings.append(("signal", key, off))
            i = j
            continue
        i += 1
    return findings, test_files


def library_files():
    crates_dir = os.path.join(ROOT, "crates")
    for crate in sorted(os.listdir(crates_dir)):
        if crate in EXCLUDED_CRATES:
            continue
        src = os.path.join(crates_dir, crate, "src")
        if not os.path.isdir(src):
            continue
        for dirpath, dirnames, filenames in os.walk(src):
            dirnames.sort()
            if os.path.relpath(dirpath, src).split(os.sep)[0] == "bin":
                continue
            for f in sorted(filenames):
                if f.endswith(".rs") and not (dirpath == src and f == "main.rs"):
                    yield os.path.join(dirpath, f)


def scan():
    """Returns [(relative path, line, rule, pattern)] sorted by path and line."""
    results, skip = [], set()
    per_file = []
    for path in library_files():
        with open(path, encoding="utf-8") as f:
            src = f.read()
        found, tests = scan_file(path, src)
        skip.update(os.path.normpath(t) for t in tests)
        per_file.append((path, src, found))
    for path, src, found in per_file:
        if os.path.normpath(path) in skip or not found:
            continue
        lines = [0]
        lines += [m.end() for m in re.finditer("\n", src)]
        rel = os.path.relpath(path, ROOT).replace(os.sep, "/")
        for rule, pattern, off in found:
            if rule == "spawn" and not rel.startswith(SPAWN_FREE):
                continue
            results.append((rel, bisect_right(lines, off), rule, pattern))
    results.sort()
    return results


def read_allowlist(path):
    """Returns ([(path, pattern, comment)], errors)."""
    entries, bad = [], []
    if not os.path.exists(path):
        return entries, bad
    with open(path, encoding="utf-8") as f:
        for no, raw in enumerate(f, 1):
            line = raw.strip()
            if not line or line.startswith("#"):
                continue
            entry, _, comment = line.partition("#")
            entry = entry.strip()
            file, sep, pattern = entry.partition(":")
            if not sep or not pattern.strip() or not re.match(r"\d+", comment):
                bad.append(f"{no}: {line}")
                continue
            entries.append((file.strip(), " ".join(pattern.split()), "#" + comment.strip()))
    return entries, bad


HEADER = """\
# Allowlist of scripts/check-lib-purity.py (issue #734, docs/library/purity.md).
#
# Findings in the library crates that are known and tolerated until the issue
# named in the comment removes them. One line per occurrence:
#
#     <path>:<pattern>  #<issue> <reason>
#
# The check fails on findings that are not listed and prints a notice for
# entries that no longer match. `scripts/check-lib-purity.py --update`
# rewrites this file from the current findings and keeps the reasons of the
# entries that still match.

"""


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--update", action="store_true", help="rewrite the allowlist")
    ap.add_argument("--issue", default="724", help="issue for new entries with --update (default 724)")
    ap.add_argument("--list", action="store_true", help="print all findings")
    args = ap.parse_args()

    findings = scan()
    allow_path = os.path.join(ROOT, ALLOWLIST)
    entries, bad = read_allowlist(allow_path)
    if bad and not args.update:
        for line in bad:
            print(f"::error::{ALLOWLIST}:{line}: expected `<path>:<pattern>  #<issue> <reason>`")
        return 2

    if args.list:
        for rel, line, rule, pattern in findings:
            print(f"{rel}:{line}: {pattern} ({RULES[rule]})")

    if args.update:
        reasons = defaultdict(list)
        for file, pattern, comment in entries:
            reasons[(file, pattern)].append(comment)
        out = [HEADER]
        for rel, _line, rule, pattern in findings:
            kept = reasons.get((rel, pattern))
            comment = kept.pop(0) if kept else f"#{args.issue.lstrip('#')} {RULES[rule]}"
            out.append(f"{rel}:{pattern}  {comment}\n")
        with open(allow_path, "w", encoding="utf-8") as f:
            f.writelines(out)
        print(f"wrote {ALLOWLIST}: {len(findings)} entries")
        return 0

    allowed = Counter((file, pattern) for file, pattern, _ in entries)
    seen = Counter()
    errors = 0
    for rel, line, rule, pattern in findings:
        seen[(rel, pattern)] += 1
        if seen[(rel, pattern)] > allowed[(rel, pattern)]:
            errors += 1
            print(f"::error file={rel},line={line}::{rel}:{line}: {pattern} ({RULES[rule]}) in library code")
    for key, count in sorted(allowed.items()):
        stale = count - seen[key]
        if stale > 0:
            more = f" ({stale} of {count} entries)" if count > 1 else ""
            print(f"::notice::{key[0]}:{key[1]} no longer occurs{more}, remove it from {ALLOWLIST}")
    if errors:
        print(
            f"\n{errors} finding(s) in library code. Remove them (docs/library/purity.md), "
            f"or, if they must stay for now, list them in {ALLOWLIST} with an issue reference."
        )
        return 1
    print(f"ok: {len(findings)} findings, all in {ALLOWLIST}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
