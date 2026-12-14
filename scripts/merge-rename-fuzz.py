#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Differential generator for rename merges: git against rgit.

usage: merge-rename-fuzz.py RGIT_BIN [--seeds A:B] [--git /usr/bin/git] [--ref OLD_RGIT] [--keep DIR]

Per seed: a random base tree, then renames, directory renames, edits,
deletions, additions into renamed directories and type changes on two
branches. The same repository is merged by both binaries with
merge-tree --write-tree (plain, --name-only --messages), merge,
cherry-pick, a two-commit rebase and a rebase --onto, and the
outputs, exit codes, index and work tree are compared. NO_TYPECHANGE=1 leaves
out files replaced by symbolic links.
"""
import argparse, hashlib, os, random, shutil, subprocess, sys, tempfile

ENV = {
    "PATH": os.environ["PATH"], "HOME": "/nonexistent", "LC_ALL": "C", "TZ": "UTC",
    "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": "/dev/null",
    "GIT_AUTHOR_NAME": "a", "GIT_AUTHOR_EMAIL": "a@b", "GIT_COMMITTER_NAME": "a",
    "GIT_COMMITTER_EMAIL": "a@b", "GIT_EDITOR": "true", "GIT_PAGER": "cat",
}
DIRS = ["a", "b", "c", "d", "e"]
NAMES = ["f", "g", "h", "i", "j", "k", "l", "m"]


def run(argv, cwd, check=False, env_extra=None):
    env = dict(ENV)
    if env_extra:
        env.update(env_extra)
    p = subprocess.run(argv, cwd=cwd, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    if check and p.returncode:
        raise RuntimeError("%s: %s" % (argv, p.stdout.decode(errors="replace")))
    return p.returncode, p.stdout


def lines(rnd, n):
    return ["line %d %s\n" % (i, "".join(rnd.choice("abcdefgh") for _ in range(24))) for i in range(n)]


class Tree:
    """A model of the files on a branch: path -> list of lines (or ('link', target))."""

    def __init__(self, files=None):
        self.files = dict(files or {})

    def copy(self):
        return Tree({k: list(v) if isinstance(v, list) else v for k, v in self.files.items()})

    def dirs(self):
        out = set()
        for p in self.files:
            parts = p.split("/")[:-1]
            for i in range(1, len(parts) + 1):
                out.add("/".join(parts[:i]))
        return sorted(out)


ALLOWED = None  # when set: the top-level directories a side may change


def rand_path(rnd, depth=None):
    depth = depth if depth is not None else rnd.choice([0, 1, 1, 2, 2, 3, 4])
    name = rnd.choice(NAMES) + rnd.choice(["", ".c", ".h"])
    if ALLOWED is not None:
        depth = max(depth, 1)
        return "/".join([rnd.choice(ALLOWED)] + [rnd.choice(DIRS) for _ in range(depth - 1)] + [name])
    return "/".join([rnd.choice(DIRS) for _ in range(depth)] + [name])


def mutate(rnd, t, ops):
    """Apply `ops` random changes to Tree t."""
    for _ in range(ops):
        files = sorted(t.files)
        if ALLOWED is not None:
            files = [f for f in files if f.split("/")[0] in ALLOWED]
        if not files:
            break
        kind = rnd.choice(["edit", "edit", "del", "rename", "rename", "rename-edit", "dirrename", "dirrename",
                           "add", "add", "add-in-dir", "copy"] + ([] if os.environ.get("NO_TYPECHANGE") else ["typechange"]))
        p = rnd.choice(files)
        v = t.files[p]
        if kind == "edit" and isinstance(v, list):
            v = list(v)
            v[rnd.randrange(len(v))] = "changed %d\n" % rnd.randrange(1000)
            t.files[p] = v
        elif kind == "del":
            del t.files[p]
        elif kind in ("rename", "rename-edit"):
            q = rand_path(rnd)
            if q in t.files or any(f.startswith(q + "/") for f in files) or any(q.startswith(f + "/") for f in files):
                continue
            del t.files[p]
            if kind == "rename-edit" and isinstance(v, list):
                v = list(v)
                v[rnd.randrange(len(v))] = "moved %d\n" % rnd.randrange(1000)
            t.files[q] = v
        elif kind == "dirrename":
            ds = t.dirs()
            if ALLOWED is not None:
                ds = [d for d in ds if d.split("/")[0] in ALLOWED]
            if not ds:
                continue
            d = rnd.choice(ds)
            n = rnd.choice(ALLOWED or DIRS) if "/" not in d or rnd.random() < 0.5 else d.rsplit("/", 1)[0] + "/" + rnd.choice(DIRS)
            if rnd.random() < 0.3:
                n = rand_path(rnd, rnd.choice([1, 2, 3])).rsplit("/", 1)[0] if rnd.random() < 2 else n
            if n == d or n.startswith(d + "/") or d.startswith(n + "/"):
                continue
            moved = {f: x for f, x in t.files.items() if f.startswith(d + "/")}
            if rnd.random() < 0.3 and len(moved) > 1:  # split rename
                keys = sorted(moved)
                moved = {k: moved[k] for k in keys[: len(keys) // 2]}
            clash = any((n + f[len(d):]) in t.files for f in moved)
            if clash:
                continue
            for f in moved:
                del t.files[f]
            for f, x in moved.items():
                t.files[n + f[len(d):]] = x
        elif kind == "add":
            q = rand_path(rnd)
            if q in t.files or any(f.startswith(q + "/") for f in files) or any(q.startswith(f + "/") for f in files):
                continue
            t.files[q] = lines(rnd, rnd.randrange(1, 12))
        elif kind == "add-in-dir":
            ds = t.dirs()
            if ALLOWED is not None:
                ds = [d for d in ds if d.split("/")[0] in ALLOWED]
            if not ds:
                continue
            q = rnd.choice(ds) + "/" + rnd.choice(NAMES) + "x"
            if q in t.files:
                continue
            t.files[q] = lines(rnd, rnd.randrange(1, 8))
        elif kind == "typechange":
            t.files[p] = ("link", "target%d" % rnd.randrange(5))
        elif kind == "copy":
            q = rand_path(rnd)
            if q in t.files or any(f.startswith(q + "/") for f in files) or any(q.startswith(f + "/") for f in files):
                continue
            t.files[q] = v


def write_tree(root, t):
    for dp, dn, fn in os.walk(root):
        if ".git" in dn:
            dn.remove(".git")
        for f in fn:
            os.unlink(os.path.join(dp, f))
    for p in sorted(t.files, key=lambda x: -len(x)):
        pass
    for p, v in t.files.items():
        full = os.path.join(root, p)
        os.makedirs(os.path.dirname(full), exist_ok=True)
        if isinstance(v, tuple):
            os.symlink(v[1], full)
        else:
            with open(full, "w") as f:
                f.writelines(v)
    # remove empty directories
    for dp, dn, fn in sorted(os.walk(root, topdown=False), key=lambda x: -len(x[0])):
        if ".git" in dp.split(os.sep):
            continue
        if dp != root and not os.listdir(dp):
            os.rmdir(dp)


def commit(repo, t, msg, date):
    write_tree(repo, t)
    run(["git", "add", "-A", "--", "."], repo, True)
    run(["git", "commit", "-q", "--allow-empty", "-m", msg], repo, True,
        {"GIT_AUTHOR_DATE": date, "GIT_COMMITTER_DATE": date})


def build(rnd, repo, git, seed=0):
    global ALLOWED
    run([git, "init", "-q", "-b", "main"], repo, True)
    base = Tree()
    for _ in range(rnd.randrange(8, 40)):
        q = rand_path(rnd)
        if q in base.files or any(f.startswith(q + "/") for f in base.files) or any(q.startswith(f + "/") for f in base.files):
            continue
        base.files[q] = lines(rnd, rnd.randrange(3, 14))
    if not base.files:
        base.files["f"] = lines(rnd, 5)
    commit(repo, base, "base", "2020-01-01T00:00:00 +0000")
    run(["git", "branch", "-q", "base"], repo, True)
    cur = base
    # Every other seed: the sides work in different top-level directories
    # (except for some cross-over), so most directories only one side changed.
    disjoint = seed % 2 == 1
    ALLOWED = ["a", "b"] if disjoint else None
    run(["git", "checkout", "-q", "-b", "ours"], repo, True)
    n = rnd.choice([1, 1, 2, 3])
    for i in range(n):
        cur = cur.copy()
        mutate(rnd, cur, rnd.randrange(1, 7))
        commit(repo, cur, "ours%d" % i, "2020-01-0%dT00:00:00 +0000" % (2 + i))
    ALLOWED = ["c", "d", "e"] if disjoint else None
    run(["git", "checkout", "-q", "base"], repo, True)
    run(["git", "checkout", "-q", "-b", "theirs"], repo, True)
    cur = base
    n = rnd.choice([1, 1, 2, 3])
    for i in range(n):
        cur = cur.copy()
        mutate(rnd, cur, rnd.randrange(1, 7))
        commit(repo, cur, "theirs%d" % i, "2020-01-0%dT00:00:00 +0000" % (5 + i))
    ALLOWED = None
    run(["git", "checkout", "-q", "ours"], repo, True)
    return n


def state(repo):
    out = []
    _, o = run(["git", "ls-files", "-s"], repo)
    out.append(o)
    _, o = run(["git", "status", "--porcelain=v1"], repo)
    out.append(o)
    h = hashlib.sha1()
    for dp, dn, fn in os.walk(repo):
        dn.sort()
        if ".git" in dn:
            dn.remove(".git")
        for f in sorted(fn):
            p = os.path.join(dp, f)
            h.update(os.path.relpath(p, repo).encode())
            if os.path.islink(p):
                h.update(b"L" + os.readlink(p).encode())
            else:
                h.update(open(p, "rb").read())
    out.append(h.digest())
    _, o = run(["git", "for-each-ref"], repo)
    out.append(o)
    _, o = run(["git", "log", "--format=%H %T %P %s", "--all"], repo)
    out.append(o)
    return out


SCENARIOS = [
    ("mt", [["merge-tree", "--write-tree", "ours", "theirs"]], False),
    ("mt-msgs", [["merge-tree", "--write-tree", "--name-only", "--messages", "ours", "theirs"]], False),
    ("mt-nodir", [["-c", "merge.directoryRenames=false", "merge-tree", "--write-tree", "ours", "theirs"]], False),
    ("mt-conf", [["-c", "merge.directoryRenames=conflict", "merge-tree", "--write-tree", "ours", "theirs"]], False),
    ("merge", [["merge", "--no-edit", "theirs"]], True),
    ("cp", [["cherry-pick", "theirs"]], True),
    ("cp-range", [["cherry-pick", "base..theirs"]], True),
    ("rebase", [["rebase", "ours", "theirs"]], True),
    ("rebase-onto", [["rebase", "--onto", "ours", "base", "theirs"]], True),
    ("revert", [["revert", "--no-edit", "theirs"]], True),
]


def compare(seed, git, rgit, keep, ref=None):
    rnd = random.Random(seed)
    work = tempfile.mkdtemp(prefix="mrf%d-" % seed, dir=os.environ.get("TMPDIR", "/tmp"))
    try:
        src = os.path.join(work, "src")
        os.mkdir(src)
        build(rnd, src, git, seed)
        bad = []
        for name, cmds, mutates in SCENARIOS:
            res = []
            for tag, binary in (("g", ref or git), ("r", rgit)):
                d = os.path.join(work, tag)
                if os.path.exists(d):
                    shutil.rmtree(d)
                os.system("cp -a '%s' '%s'" % (src, d))
                d2 = os.path.join(work, "root", "r")  # same absolute path for both
                if os.path.exists(d2):
                    shutil.rmtree(d2)
                os.makedirs(os.path.dirname(d2), exist_ok=True)
                shutil.move(d, d2)
                outs = []
                if name in ("rebase", "rebase-onto"):
                    run([git, "checkout", "-q", "theirs"], d2)
                elif name in ("cp", "cp-range", "revert", "merge"):
                    run([git, "checkout", "-q", "ours"], d2)
                for c in cmds:
                    rc, o = run([binary] + c, d2, env_extra={"GIT_AUTHOR_DATE": "2021-01-01T00:00:00 +0000",
                                                             "GIT_COMMITTER_DATE": "2021-01-01T00:00:00 +0000"})
                    outs.append((rc, o))
                st = state(d2) if mutates else []
                res.append((outs, st))
                if tag == "r":
                    pass
            if res[0] != res[1]:
                bad.append(name)
                if keep:
                    dd = os.path.join(keep, "seed%d-%s" % (seed, name))
                    shutil.rmtree(dd, ignore_errors=True)
                    shutil.copytree(src, dd, symlinks=True)
                    with open(dd + ".diff", "w") as f:
                        f.write("git: %r\nrgit: %r\n" % (res[0][0], res[1][0]))
                        for a, b in zip(res[0][1], res[1][1]):
                            if a != b:
                                f.write("state differs:\n%r\n%r\n" % (a, b))
        return bad
    finally:
        shutil.rmtree(work, ignore_errors=True)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("rgit")
    ap.add_argument("--seeds", default="0:50")
    ap.add_argument("--git", default="/usr/bin/git")
    ap.add_argument("--keep")
    ap.add_argument("--ref", help="compare against this binary (an older rgit) instead of git")
    a = ap.parse_args()
    lo, hi = map(int, a.seeds.split(":"))
    if a.keep:
        os.makedirs(a.keep, exist_ok=True)
    nbad = 0
    for s in range(lo, hi):
        bad = compare(s, a.git, os.path.abspath(a.rgit), a.keep, os.path.abspath(a.ref) if a.ref else None)
        if bad:
            nbad += 1
            print("seed", s, "DIFF", " ".join(bad), flush=True)
    print("done: %d of %d seeds differ" % (nbad, hi - lo))
    return 1 if nbad else 0


if __name__ == "__main__":
    sys.exit(main())
