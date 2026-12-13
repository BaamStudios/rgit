#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Symbol order for the linker from the raw profiles of scripts/pgo-build.sh.

usage: pgo-order.py LLVM_PROFDATA OUT_FILE PROFRAW...

Every raw profile is one training process (`<pid>-<sig>+<command>.profraw`).
Functions are grouped by which of the short commands in SHORT ran them
(those run by `version` first, i.e. the start every command shares, then
the combinations with the next commands), then by the number of processes
that ran them, most first, then by name: a short command touches few
pages of the text segment. Profiles of build scripts and proc macros are left out.
"""
import collections
import multiprocessing
import os
import re
import subprocess
import sys


SHORT = ["version", "rev-parse", "status", "log", "diff", "ls-files", "add"]


def executed(profdata, raw, tmp):
    subprocess.check_call([profdata, "merge", "-o", tmp, raw])
    text = subprocess.check_output(
        [profdata, "show", "--all-functions", "--counts", tmp]
    ).decode(errors="replace")
    names, name = set(), None
    for line in text.splitlines():
        if line.startswith("  ") and not line.startswith("    ") and line.endswith(":"):
            name = line.strip()[:-1].split(";", 1)[-1]
        elif name and line.strip().startswith("Block counts:"):
            if any(int(n) > 0 for n in re.findall(r"\d+", line)):
                names.add(name)
    return names


def job(args):
    profdata, raw, tmp = args
    try:
        return raw, executed(profdata, raw, tmp)
    except subprocess.CalledProcessError:
        return raw, None
    finally:
        if os.path.exists(tmp):
            os.remove(tmp)


def command_of(raw):
    match = re.search(r"\+([^+/]*)\.profraw$", raw)
    return match.group(1) if match else ""


def main():
    profdata, out, raws = sys.argv[1], sys.argv[2], sys.argv[3:]
    count = collections.Counter()
    ran = collections.defaultdict(set)
    used = 0
    jobs = [(profdata, raw, f"{out}.{i}.tmp") for i, raw in enumerate(raws)]
    with multiprocessing.Pool(os.cpu_count() or 4) as pool:
        for raw, names in pool.imap_unordered(job, jobs, chunksize=4):
            if names is None or any("build_script" in n for n in names):
                continue
            used += 1
            count.update(names)
            command = command_of(raw)
            if command in SHORT:
                for n in names:
                    ran[n].add(command)

    def key(item):
        name, processes = item
        return (tuple(c not in ran[name] for c in SHORT), -processes, name)

    with open(out, "w") as f:
        for name, _ in sorted(count.items(), key=key):
            f.write(name + "\n")
    print(f"{len(count)} functions from {used} processes")


if __name__ == "__main__":
    main()
