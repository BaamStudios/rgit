#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Builds the rgit project website (rgit-scm.org) as plain static files.

    python3 site/build.py              draft build into site/dist
    python3 site/build.py --serve      draft build, then serve it on localhost
    python3 site/build.py --release    what the Pages workflow runs

Every number on the page comes from the repository at build time:

    docs/compat/compat.json   conformance totals and the per-command table
    site/data/bench.json      benchmark results (format of bench/results/*.json)
    site/data/site.json       links, operator details, claims to confirm
    crates/                   source statistics (files, lines, unsafe)
    Cargo.toml                rgit's version
    docs/**/*.md              the documentation pages under docs/ (site/docs.py)

--release refuses to build while something on the page is not backed by
facts yet: placeholder benchmark numbers, an empty legal notice, or a claim
in site.json the owner has not confirmed. A draft build marks those places
with a visible tag instead. Python 3.9+, standard library only.
"""

from __future__ import annotations

import argparse
import functools
import html
import http.server
import json
import math
import re
import shutil
import sys
from datetime import date
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import docs  # noqa: E402  (site/docs.py)

SITE = Path(__file__).resolve().parent
ROOT = SITE.parent
SRC = SITE / "src"


def esc(text) -> str:
    return html.escape(str(text), quote=True)


def num(n: int) -> str:
    return f"{n:,}"


def long_date(d: date) -> str:
    return f"{d.day} {d.strftime('%B')} {d.year}"


# ------------------------------------------------------------------ inputs


def load_json(path: Path):
    with path.open(encoding="utf-8") as f:
        return json.load(f)


def cargo_version() -> str:
    text = (ROOT / "Cargo.toml").read_text(encoding="utf-8")
    m = re.search(r'^\[workspace\.package\].*?^version\s*=\s*"([^"]+)"', text, re.S | re.M)
    if not m:
        raise SystemExit("build.py: no [workspace.package] version in Cargo.toml")
    return m.group(1)


UNSAFE = re.compile(r"\bunsafe\s*(\{|fn\b|impl\b|extern\b)")


def source_stats() -> dict:
    """Counts over crates/**/*.rs. Test files count as files and lines, but a
    crate is 'free of unsafe' only by its non-test sources."""
    crates = sorted(p.parent.name for p in (ROOT / "crates").glob("*/Cargo.toml"))
    files = lines = unsafe_files = 0
    crates_with_unsafe = set()
    for path in (ROOT / "crates").rglob("*.rs"):
        rel = path.relative_to(ROOT / "crates")
        if "target" in rel.parts:
            continue
        text = path.read_text(encoding="utf-8", errors="replace")
        files += 1
        lines += text.count("\n")
        if "tests" in rel.parts:
            continue
        if UNSAFE.search(text):
            unsafe_files += 1
            crates_with_unsafe.add(rel.parts[0])
    return {
        "crates": len(crates),
        "files": files,
        "lines": lines,
        "unsafe_files": unsafe_files,
        "crates_without_unsafe": len(crates) - len(crates_with_unsafe),
    }


# ------------------------------------------------------------------ compat

CATEGORIES = [
    ("mainporcelain", "Main porcelain", "the commands you type every day"),
    ("ancillarymanipulators", "Ancillary manipulators", "config, repack, reflog and friends"),
    ("ancillaryinterrogators", "Ancillary interrogators", "blame, fsck, help, …"),
    ("foreignscminterface", "Interacting with others", "e-mail workflows and foreign version control systems"),
    ("plumbingmanipulators", "Plumbing: manipulators", "the low-level commands scripts are built from"),
    ("plumbinginterrogators", "Plumbing: interrogators", "rev-parse, cat-file, ls-files, …"),
    ("synchingrepositories", "Syncing repositories", "the server side of fetch and push"),
    ("synchelpers", "Sync helpers", "upload-pack, receive-pack, …"),
    ("purehelpers", "Internal helpers", "what git itself calls behind the scenes"),
    ("alias", "Aliases", ""),
]

# Commands whose name is not "git <name>".
BARE_NAMES = {"gitk", "gitweb", "scalar"}


def display_name(cmd: str) -> str:
    return cmd if cmd in BARE_NAMES else cmd


def cmd_state(c: dict) -> tuple[str, str]:
    """(css class, tooltip) for one command chip."""
    valid, strict = c.get("valid") or 0, c.get("strict") or 0
    if c["rgit"] == "handoff":
        tip = "routed to the original program"
        if valid:
            tip += f"; {num(strict)} of {num(valid)} of git's test cases pass that way"
        return "routed", tip
    if c["rgit"] != "native":
        return "missing", "not implemented yet"
    if not valid:
        return "native", "native; git's suite has no ported cases for it"
    if strict == valid:
        return "native", f"native; {num(strict)} of {num(valid)} of git's test cases pass"
    return "partial", f"native; {num(strict)} of {num(valid)} of git's test cases pass"


def render_command_grid(compat: dict) -> str:
    by_cat: dict[str, list] = {}
    for c in compat["commands"]:
        by_cat.setdefault(c["category"], []).append(c)
    out = []
    for key, title, hint in CATEGORIES:
        cmds = sorted(by_cat.get(key, []), key=lambda c: c["name"])
        if not cmds:
            continue
        chips = []
        for c in cmds:
            cls, tip = cmd_state(c)
            mark = '<span aria-hidden="true">↪</span>' if cls == "routed" else ""
            chips.append(
                f'<li class="cmd cmd-{cls}" title="git {esc(c["name"])}: {esc(tip)}">'
                f'{mark}{esc(display_name(c["name"]))}<span class="sr"> ({esc(tip)})</span></li>'
            )
        hint_html = f'<span class="cmd-hint">{esc(hint)}</span>' if hint else ""
        out.append(
            f'<div class="cmd-group"><h4>{esc(title)} <span class="count">{len(cmds)}</span>{hint_html}</h4>'
            f'<ul class="cmds">{"".join(chips)}</ul></div>'
        )
    return "\n".join(out)


def render_compat_table(compat: dict) -> str:
    rows = []
    cats = CATEGORIES + [("extra", "Built-ins and helpers outside git's command list", "")]
    by_cat: dict[str, list] = {}
    for c in compat["commands"]:
        by_cat.setdefault(c["category"], []).append(c)
    for key, title, _ in cats:
        cmds = sorted(by_cat.get(key, []), key=lambda c: c["name"])
        if not cmds:
            continue
        rows.append(f'<tr class="group"><th colspan="5" scope="colgroup">{esc(title)}</th></tr>')
        for c in cmds:
            valid, strict = c.get("valid") or 0, c.get("strict") or 0
            state = {"native": "native", "handoff": "routed"}.get(c["rgit"], "not yet")
            pct = f"{100 * strict / valid:.1f} %" if valid else "–"
            tests = num(valid) if valid else "no ported tests"
            passed = num(strict) if valid else "–"
            rows.append(
                f'<tr><th scope="row"><code>{esc(c["name"])}</code></th><td>{state}</td>'
                f'<td class="n">{tests}</td><td class="n">{passed}</td><td class="n">{pct}</td></tr>'
            )
    fam = compat.get("no_command") or []
    if fam:
        rows.append('<tr class="group"><th colspan="5" scope="colgroup">Test cases that call no git command</th></tr>')
        for f in fam:
            valid, strict = f["valid"], f["strict"]
            pct = f"{100 * strict / valid:.1f} %" if valid else "–"
            rows.append(
                f'<tr><th scope="row"><code>{esc(f["family"])}</code> <span class="dim">{esc(f["description"])}</span></th>'
                f'<td>–</td><td class="n">{num(valid)}</td><td class="n">{num(strict)}</td><td class="n">{pct}</td></tr>'
            )
    return "\n".join(rows)


SECURITY_SCRIPTS = [
    ("t0033-safe-directory.sh", "repository ownership (safe.directory)"),
    ("t0035-safe-bare-repository.sh", "embedded bare repositories"),
    ("t7450-bad-git-dotfiles.sh", "hostile .gitmodules and .git paths"),
    ("t7416-submodule-dash-url.sh", "option injection through submodule URLs"),
    ("t1014-read-tree-confusing.sh", "confusing .git names in trees"),
    ("t5619-clone-local-ambiguous-transport.sh", "ambiguous transports in local clones"),
    ("t5812-proto-disable-http.sh", "protocol allow-lists"),
    ("t1450-fsck.sh", "object and connectivity checks (fsck)"),
    ("t5534-push-signed.sh", "signed pushes"),
    ("t0013-sha1dc.sh", "SHA-1 collision detection"),
    ("t7510-signed-commit.sh", "signed commits"),
    ("t0300-credentials.sh", "credential handling"),
]


def render_security_scripts(compat: dict) -> str:
    known = set()
    for c in compat["commands"]:
        known.update(c.get("scripts") or [])
    for f in compat.get("no_command") or []:
        known.update(f.get("scripts") or [])
    items = []
    for script, what in SECURITY_SCRIPTS:
        if script not in known:
            print(f"build.py: note: {script} is not in compat.json, left out of the security list", file=sys.stderr)
            continue
        items.append(f'<li><code>{esc(script.removesuffix(".sh"))}</code><span>{esc(what)}</span></li>')
    return "\n".join(items)


# ------------------------------------------------------------------ bench

SCENARIOS = {
    "status-clean": ("git status", "clean work tree"),
    "status-dirty": ("git status", "1,000 modified and 1,000 untracked files"),
    "add-A": ("git add -A", "1,000 modified files"),
    "commit": ("git commit", "1,000 staged files"),
    "checkout-switch": ("git checkout", "switch between two releases"),
    "fetch-noop": ("git fetch", "nothing new on the remote"),
    "clone-local": ("git clone", "local clone"),
    "checkout-full": ("git checkout -f", "fresh work tree"),
    "log-oneline": ("git log --oneline", "the whole history"),
    "log-p-200": ("git log -p -n 200", "200 commits with patches"),
    "log-L": ("git log -L", "line history of one file"),
    "blame": ("git blame", "a file with a long history"),
    "diff-stat": ("git diff --stat", "between two releases"),
    "grep": ("git grep", "fixed string, whole tree"),
    "rev-list-objects": ("git rev-list --all --objects", "every reachable object"),
    "cat-file-batch-check": ("git cat-file --batch-check", "header of every object"),
    "index-pack": ("git index-pack", "the repository's largest pack"),
    "pack-objects": ("git pack-objects", "all objects to stdout"),
    "repack-ad": ("git repack -a -d", "full repack"),
    "gc": ("git gc", "full garbage collection"),
}
GROUPS = [
    ("Everyday", ["status-clean", "status-dirty", "add-A", "commit", "checkout-switch", "fetch-noop", "clone-local", "checkout-full"]),
    ("History and search", ["log-oneline", "log-p-200", "log-L", "blame", "diff-stat", "grep", "rev-list-objects", "cat-file-batch-check"]),
    ("Packs and maintenance", ["index-pack", "pack-objects", "repack-ad", "gc"]),
]
REPOS = [
    ("linux", "Linux kernel", "torvalds/linux"),
    ("git", "Git", "git/git"),
    ("gitea", "Gitea", "go-gitea/gitea"),
]
HERO_CANDIDATES = ["status-clean", "fetch-noop", "clone-local", "log-p-200", "commit", "checkout-switch", "grep", "add-A", "diff-stat"]


def fmt_time(s: float) -> str:
    if s < 0.0995:
        return f"{s * 1000:.0f} ms" if s >= 0.00995 else f"{s * 1000:.1f} ms"
    if s < 0.9995:
        return f"{s * 1000:.0f} ms"
    if s < 99.95:
        return f"{s:.2f} s" if s < 9.995 else f"{s:.1f} s"
    if s < 600:
        return f"{s:.0f} s"
    return f"{s / 60:.1f} min"


def fmt_mem(kb) -> str:
    if not kb:
        return "–"
    mb = kb / 1024
    if mb < 1000:
        return f"{mb:.0f} MB"
    return f"{mb / 1024:.1f} GB"


def fmt_factor(ratio: float) -> tuple[str, str, str]:
    """(number, word, css class) for a ratio rgit/git."""
    if ratio < 0.995:
        f = 1 / ratio
        return (f"{f:.1f}×" if f < 9.95 else f"{f:.0f}×", "faster", "win")
    if ratio <= 1.005:
        return ("1.0×", "on par", "even")
    return (f"{ratio:.1f}×" if ratio < 9.95 else f"{ratio:.0f}×", "slower", "loss")


class Bench:
    def __init__(self, data: dict):
        self.data = data
        self.placeholder = bool(data.get("placeholder"))
        self.rows = {}
        for s in data["scenarios"]:
            g, r = s.get("git") or {}, s.get("rgit") or {}
            if not (g.get("median_s") and r.get("median_s")):
                continue
            self.rows[(s["scenario"], s["repo"])] = s
        self.repos = [r for r in REPOS if any(k[1] == r[0] for k in self.rows)]
        if not self.rows:
            raise SystemExit("build.py: the benchmark file has no timed scenarios")

    def ratio(self, row) -> float:
        return row["rgit"]["median_s"] / row["git"]["median_s"]

    def wins(self) -> tuple[int, int]:
        return sum(1 for r in self.rows.values() if self.ratio(r) < 0.995), len(self.rows)

    def geomean_speedup(self) -> float:
        logs = [math.log(1 / self.ratio(r)) for r in self.rows.values()]
        return math.exp(sum(logs) / len(logs))

    def mem_ok(self) -> tuple[int, int]:
        rows = [r for r in self.rows.values() if r["git"].get("max_rss_kb") and r["rgit"].get("max_rss_kb")]
        return sum(1 for r in rows if r["rgit"]["max_rss_kb"] <= r["git"]["max_rss_kb"]), len(rows)


def bar(tool: str, label: str, value: str, share: float, extra: str = "") -> str:
    width = max(1.5, min(100.0, share * 100))
    return (
        f'<div class="bar bar-{tool}{extra}" style="--w:{width:.2f}%">'
        f'<span class="bar-tool">{label}</span><span class="bar-fill" aria-hidden="true"></span>'
        f'<span class="bar-val">{esc(value)}</span></div>'
    )


def render_bench_row(b: Bench, scenario: str, repo: str) -> str:
    row = b.rows.get((scenario, repo))
    if not row:
        return ""
    cmd, what = SCENARIOS.get(scenario, (scenario, ""))
    g, r = row["git"], row["rgit"]
    tmax = max(g["median_s"], r["median_s"])
    number, word, cls = fmt_factor(b.ratio(row))
    time_bars = bar("rgit", "rgit", fmt_time(r["median_s"]), r["median_s"] / tmax) + bar(
        "git", "git", fmt_time(g["median_s"]), g["median_s"] / tmax
    )
    mem_bars = mem_chip = ""
    if g.get("max_rss_kb") and r.get("max_rss_kb"):
        mmax = max(g["max_rss_kb"], r["max_rss_kb"])
        mem_bars = bar("rgit", "rgit", fmt_mem(r["max_rss_kb"]), r["max_rss_kb"] / mmax) + bar(
            "git", "git", fmt_mem(g["max_rss_kb"]), g["max_rss_kb"] / mmax
        )
        mratio = r["max_rss_kb"] / g["max_rss_kb"]
        if mratio < 0.995:
            mem_chip = f'<span class="chip chip-win"><b>{(1 - mratio) * 100:.0f} %</b> less</span>'
        elif mratio <= 1.005:
            mem_chip = '<span class="chip chip-even"><b>same</b></span>'
        else:
            mem_chip = f'<span class="chip chip-loss"><b>{(mratio - 1) * 100:.0f} %</b> more</span>'
    return (
        f'<div class="bench-row" data-scenario="{esc(scenario)}">'
        f'<div class="bench-label"><code>{esc(cmd)}</code><span>{esc(what)}</span></div>'
        f'<div class="bench-bars m-time">{time_bars}</div>'
        f'<div class="bench-bars m-mem">{mem_bars}</div>'
        f'<div class="bench-x m-time"><span class="chip chip-{cls}"><b>{number}</b> {word}</span></div>'
        f'<div class="bench-x m-mem">{mem_chip}</div>'
        f"</div>"
    )


def render_bench_panels(b: Bench) -> str:
    tabs, panels = [], []
    for i, (key, name, slug) in enumerate(b.repos):
        sel = "true" if i == 0 else "false"
        tabs.append(
            f'<button class="tab" role="tab" id="bench-tab-{key}" aria-controls="bench-panel-{key}" '
            f'aria-selected="{sel}" tabindex="{0 if i == 0 else -1}">{esc(name)}'
            f'<span class="tab-sub">{esc(slug)}</span></button>'
        )
        groups = []
        for title, names in GROUPS:
            rows = "".join(render_bench_row(b, n, key) for n in names)
            if rows:
                groups.append(f'<div class="bench-group"><h4>{esc(title)}</h4>{rows}</div>')
        hidden = "" if i == 0 else " hidden"
        panels.append(
            f'<div class="tabpanel" role="tabpanel" id="bench-panel-{key}" aria-labelledby="bench-tab-{key}"{hidden}>'
            f'{"".join(groups)}</div>'
        )
    return (
        f'<div class="tabs" data-tabs><div class="tablist" role="tablist" aria-label="Repository">{"".join(tabs)}</div>'
        f'{"".join(panels)}</div>'
    )


def render_hero_chart(b: Bench) -> str:
    repo = b.repos[0]
    picks = []
    for name in HERO_CANDIDATES:
        row = b.rows.get((name, repo[0]))
        if row and b.ratio(row) < 0.995:
            picks.append((b.ratio(row), name, row))
    picks = sorted(picks)[:4]
    if len(picks) < 2:
        return ""
    # Keep the suite's order in the tab strip, fastest first is the default tab.
    best = picks[0][1]
    picks.sort(key=lambda p: HERO_CANDIDATES.index(p[1]))
    tabs, panels = [], []
    for _, name, row in picks:
        cmd, what = SCENARIOS[name]
        sel = name == best
        g, r = row["git"], row["rgit"]
        tmax = max(g["median_s"], r["median_s"])
        number, word, cls = fmt_factor(b.ratio(row))
        tabs.append(
            f'<button class="tab" role="tab" id="hero-tab-{name}" aria-controls="hero-panel-{name}" '
            f'aria-selected="{"true" if sel else "false"}" tabindex="{0 if sel else -1}">{esc(cmd.removeprefix("git "))}</button>'
        )
        panels.append(
            f'<div class="tabpanel" role="tabpanel" id="hero-panel-{name}" aria-labelledby="hero-tab-{name}"{"" if sel else " hidden"}>'
            f'<p class="chart-title"><code>{esc(cmd)}</code> on the {esc(repo[1])} repository'
            f'<span>{esc(what)} · wall time, lower is better</span></p>'
            f'<div class="hero-bars">'
            f'{bar("rgit", "rgit", fmt_time(r["median_s"]), r["median_s"] / tmax, " big")}'
            f'{bar("git", "git", fmt_time(g["median_s"]), g["median_s"] / tmax, " big")}'
            f"</div>"
            f'<p class="chart-result"><b class="grad">{number}</b> {word} than git</p>'
            f"</div>"
        )
    return (
        f'<div class="tabs" data-tabs><div class="tablist" role="tablist" aria-label="Benchmark">{"".join(tabs)}</div>'
        f'{"".join(panels)}</div>'
    )


def render_bench_table(b: Bench) -> str:
    rows = []
    order = [n for _, names in GROUPS for n in names]
    for key, name, _ in b.repos:
        rows.append(f'<tr class="group"><th colspan="7" scope="colgroup">{esc(name)}</th></tr>')
        for scenario in order:
            row = b.rows.get((scenario, key))
            if not row:
                continue
            g, r = row["git"], row["rgit"]
            cmd, what = SCENARIOS.get(scenario, (scenario, ""))
            rows.append(
                f'<tr><th scope="row"><code>{esc(cmd)}</code> <span class="dim">{esc(what)}</span></th>'
                f'<td class="n">{fmt_time(g["median_s"])}</td><td class="n">{fmt_time(r["median_s"])}</td>'
                f'<td class="n">{b.ratio(row):.2f}×</td>'
                f'<td class="n">{fmt_mem(g.get("max_rss_kb"))}</td><td class="n">{fmt_mem(r.get("max_rss_kb"))}</td>'
                f'<td class="n">{row.get("runs") or r.get("runs") or "–"}</td></tr>'
            )
    return "\n".join(rows)


def render_bench_losses(b: Bench) -> str:
    """Scenarios where git is still ahead; empty when there are none."""
    worst: dict[str, float] = {}
    for (scenario, _), row in b.rows.items():
        ratio = b.ratio(row)
        if ratio > 1.005:
            worst[scenario] = max(worst.get(scenario, 0), ratio)
    if not worst:
        return ""
    items = "".join(
        f'<li><code>{esc(SCENARIOS.get(s, (s, ""))[0])}</code> <span class="dim">{esc(SCENARIOS.get(s, (s, ""))[1])}</span>'
        f'<span class="chip chip-loss">up to <b>{fmt_factor(r)[0]}</b> slower</span></li>'
        for s, r in sorted(worst.items(), key=lambda kv: -kv[1])
    )
    return (
        '<div class="callout"><h3>Where git is still ahead</h3>'
        "<p>rgit was built to match git case by case before it was tuned. These operations are not there yet; "
        "the goal is to be faster than git in every one of them without using more memory.</p>"
        f'<ul class="losses">{items}</ul></div>'
    )


def bench_texts(b: Bench, site: dict, reference: str) -> dict:
    wins, total = b.wins()
    mem_ok, mem_total = b.mem_ok()
    d = b.data
    repo_url = site["repo_url"]
    if b.placeholder:
        badge = (
            '<span class="draft-tag" title="These numbers are invented for the draft. '
            'A real benchmark run replaces them before the page is published.">'
            "Placeholder numbers · not measured</span>"
        )
        summary = (
            "The charts show the layout with <strong>placeholder numbers</strong>. They are not measurements. "
            "Real results from the benchmark suite replace them before this page goes live."
        )
        foot = (
            "Placeholder data for the draft of this page, not measured. The real numbers come from "
            f'<a href="{esc(repo_url)}/tree/main/bench"><code>bench/run.sh</code></a>: hyperfine, warm cache, '
            "10 runs after 2 warm-ups, wall-clock medians, peak memory from <code>/usr/bin/time -v</code>, "
            f"both tools in the same isolated environment against the reference git {esc(reference)}."
        )
        faq = (
            "The benchmark numbers on this page are placeholders while the suite is re-measured, so there is no "
            "honest answer here yet. The goal is to be faster than git in every benchmark scenario without using "
            "more memory, and the page will show every scenario, including the ones where git wins."
        )
    else:
        badge = ""
        m = d.get("machine") or {}
        when = (d.get("finished") or d.get("started") or "")[:10]
        commit = d.get("rgit_commit") or ""
        commit_html = (
            f'rgit <a href="{esc(repo_url)}/commit/{esc(commit)}"><code>{esc(commit[:12])}</code></a>' if commit else "rgit"
        )
        cpu = m.get("cpu") or "unknown CPU"
        summary = (
            f"rgit is faster than git in <strong>{wins} of {total}</strong> measurements"
            + (f" and uses no more memory in <strong>{mem_ok} of {mem_total}</strong>" if mem_total else "")
            + ". Every scenario is listed, including the ones where git wins."
        )
        foot = (
            f"Measured {esc(when)} with {commit_html} against the reference git {esc(reference)} on "
            f"{esc(cpu)} ({esc(m.get('cpus') or '?')} CPUs, Linux {esc(m.get('kernel') or '?')}). "
            f"{esc((d.get('tools') or {}).get('hyperfine') or 'hyperfine')}, warm cache, "
            f"{esc((d.get('settings') or {}).get('runs') or 10)} runs after "
            f"{esc((d.get('settings') or {}).get('warmup') or 2)} warm-ups (fewer for runs over a minute), wall-clock medians; "
            "peak memory from <code>/usr/bin/time -v</code>. Both tools run in the same isolated environment. "
            f'Reproduce it with <a href="{esc(repo_url)}/tree/main/bench"><code>bench/run.sh</code></a>. '
            "Your numbers will differ with hardware, file system and repository."
        )
        if wins == total:
            faq = (
                f"In the benchmark suite on this page, yes: rgit is ahead in all {total} measurements. "
                "Benchmarks are not your workload, so run the suite on your own repositories before you rely on it."
            )
        else:
            faq = (
                f"In {wins} of {total} measurements of the benchmark suite, yes; in the rest git is still ahead, and the "
                "page lists them. rgit was built for correctness first. The goal is to be faster than git in every "
                "scenario without using more memory."
            )
    return {"bench_badge": badge, "bench_summary": summary, "bench_foot": foot, "faq_speed": faq}


# ------------------------------------------------------------------ page


def draft_tag(text: str, release: bool) -> str:
    return "" if release else f'<span class="draft-tag">{esc(text)}</span>'


def render_template(name: str, values: dict) -> str:
    text = (SRC / name).read_text(encoding="utf-8")
    missing = set()

    def sub(m):
        key = m.group(1)
        if key not in values:
            missing.add(key)
            return m.group(0)
        return str(values[key])

    out = re.sub(r"\{\{\s*([a-z0-9_]+)\s*\}\}", sub, text)
    if missing:
        raise SystemExit(f"build.py: {name}: no value for {', '.join(sorted(missing))}")
    return out


def imprint_html(site: dict, release: bool) -> tuple[str, bool]:
    imp = site.get("imprint") or {}
    required = ["operator", "street", "city", "country", "email"]
    complete = all((imp.get(k) or "").strip() for k in required)
    if not complete:
        if release:
            return "", False
        return (
            '<p><span class="draft-tag">Draft: operator details missing</span></p>'
            "<p>The name, postal address and e-mail address of the person or company responsible for this "
            "website go here (<code>site/data/site.json</code>, key <code>imprint</code>). "
            "A release build refuses to run until they are filled in.</p>",
            False,
        )
    lines = [imp["operator"], imp.get("represented_by", ""), imp["street"], imp["city"], imp["country"]]
    body = "<br>".join(esc(x) for x in lines if x.strip())
    extra = ""
    if (imp.get("register") or "").strip():
        extra += f"<p>{esc(imp['register'])}</p>"
    if (imp.get("vat_id") or "").strip():
        extra += f"<p>VAT ID: {esc(imp['vat_id'])}</p>"
    mail = esc(imp["email"])
    return f'<address>{body}</address><p>E-mail: <a href="mailto:{mail}">{mail}</a></p>{extra}', True


# ------------------------------------------------------------------ documentation


def render_sidebar(pages: list, current: str) -> str:
    parts = []
    for key, name, _ in docs.GROUPS:
        items = [d for d in pages if d.group == key]
        if not items:
            continue
        links = "".join(
            f'<li><a href="{esc(docs.page_url(current, d.out))}"'
            f'{" aria-current=\"page\"" if d.out == current else ""}>{esc(d.short)}</a></li>'
            for d in items
        )
        parts.append(f'<div class="side-group"><h2>{esc(name)}</h2><ul>{links}</ul></div>')
    home = "docs/index.html"
    top = (
        f'<a class="side-home" href="{esc(docs.page_url(current, home))}"'
        f'{" aria-current=\"page\"" if current == home else ""}>All documentation</a>'
    )
    return f'<nav class="side-nav">{top}{"".join(parts)}</nav>'


def render_toc(doc) -> str:
    items = [(lvl, hid, text) for lvl, hid, text in doc.toc]
    if len(items) < 2:
        return ""
    lis = "".join(f'<li class="toc-{lvl}"><a href="#{hid}">{text}</a></li>' for lvl, hid, text in items)
    return f'<nav class="docs-toc" aria-label="On this page"><h2>On this page</h2><ul>{lis}</ul></nav>'


def render_pager(pages: list, i: int) -> str:
    cur = pages[i]
    cells = []
    if i > 0:
        p = pages[i - 1]
        cells.append(f'<a class="pager-prev" href="{esc(docs.page_url(cur.out, p.out))}"><span>Previous</span>{esc(p.short)}</a>')
    else:
        cells.append("<span></span>")
    if i + 1 < len(pages):
        n = pages[i + 1]
        cells.append(f'<a class="pager-next" href="{esc(docs.page_url(cur.out, n.out))}"><span>Next</span>{esc(n.short)}</a>')
    return f'<nav class="pager" aria-label="Pages">{"".join(cells)}</nav>'


GROUP_ICONS = {
    "use": '<svg viewBox="0 0 24 24"><path d="M4 6h10M4 12h16M4 18h7"/><circle cx="17" cy="6" r="2.2"/><circle cx="14" cy="18" r="2.2"/></svg>',
    "library": '<svg viewBox="0 0 24 24"><path d="M8 7l-5 5 5 5M16 7l5 5-5 5M13.5 4l-3 16"/></svg>',
    "design": '<svg viewBox="0 0 24 24"><path d="M12 3l8 4.5v9L12 21l-8-4.5v-9z"/><path d="M12 12l8-4.5M12 12v9M12 12L4 7.5"/></svg>',
}


def render_docs_landing(pages: list, site: dict, n_examples: int) -> str:
    current = "docs/index.html"
    groups = []
    for key, name, intro in docs.GROUPS:
        items = [d for d in pages if d.group == key]
        lis = "".join(
            f'<li><a href="{esc(docs.page_url(current, d.out))}"><b>{esc(d.short)}</b>'
            f'<span>{esc(d.description)}</span></a></li>'
            for d in items
        )
        groups.append(
            f'<section class="docs-group" id="{key}"><div class="docs-group-head"><span class="ico">{GROUP_ICONS[key]}</span>'
            f'<div><h2>{esc(name)}</h2><p>{esc(intro)}</p></div></div><ul class="doc-list">{lis}</ul></section>'
        )
    n_guides = sum(1 for d in pages if d.group == "library")
    return f"""<div class="docs-landing">
  <p class="eyebrow">Documentation</p>
  <h1>The rgit docs</h1>
  <p class="lead">rgit behaves like git, so git's own manual is the manual for the <code>rgit</code> command. These pages document what is rgit's own: the settings git does not have, the platforms and protocols, the Rust library, and the decisions behind the design.</p>
  <div class="docs-quick">
    <a class="card docs-quick-card" href="library/getting-started.html"><span class="eyebrow">Start here</span><b>Getting started with the library</b><span>Open a repository, walk history, read the status, cancel from another thread. {n_guides} pages, {n_examples} example programs.</span></a>
    <a class="card docs-quick-card" href="modes/"><span class="eyebrow">Only in rgit</span><b>Correctness and performance modes</b><span><code>rgit.correctness=strict</code> and the <code>fast</code> and <code>max</code> profiles. Off by default.</span></a>
    <a class="card docs-quick-card" href="adr/0005-library-api.html"><span class="eyebrow">Why</span><b>Design decisions</b><span>Conformance through Git's test suite, no gitoxide, one crate per subsystem, the server and the library.</span></a>
  </div>
  {"".join(groups)}
  <p class="docs-note">The pages are generated from <a href="{esc(site['repo_url'])}/tree/main/docs" rel="noopener"><code>docs/</code> in the repository</a> each time the site is built. The API reference is the rustdoc of the library: <code>cargo doc -p rgit-lib --open</code>.</p>
</div>"""


def build_docs(out: Path, values: dict, site: dict, release: bool) -> list[str]:
    pages, _ = docs.load(ROOT, site["repo_url"])
    examples = ROOT / "crates" / "rgit-lib" / "examples"
    n_examples = len(list(examples.glob("*.rs"))) if examples.is_dir() else 0
    group_name = {k: n for k, n, _ in docs.GROUPS}
    written = ["docs/"]

    def page(doc_out: str, title: str, short: str, description: str, content: str, toc: str, pager: str, source: str, wide: bool):
        v = dict(values)
        v.update({
            "base": docs.depth_prefix(doc_out),
            "doc_title": esc(title),
            "doc_short": esc(short),
            "doc_description": esc(description),
            "doc_path": esc(doc_out[: -len("index.html")] if doc_out.endswith("index.html") else doc_out),
            "docs_current": "page" if doc_out == "docs/index.html" else "true",
            "sidebar": render_sidebar(pages, doc_out),
            "content": content,
            "toc": toc,
            "pager": pager,
            "layout_class": "" if toc else " no-toc",
            "source_note": source,
        })
        target = out / doc_out
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(render_template("doc.html", v), encoding="utf-8")

    page(
        "docs/index.html", "Documentation", "Overview",
        "Documentation of rgit: rgit-only settings, platforms, hooks, HTTP, the Rust library and the design decisions.",
        render_docs_landing(pages, site, n_examples), "", "",
        "rgit's documentation is generated from the repository. For the commands themselves, git's own manual applies.",
        True,
    )
    for i, d in enumerate(pages):
        src_url = f"{site['repo_url']}/blob/main/{d.src}"
        content = f'<article class="prose"><p class="eyebrow">{esc(group_name[d.group])}</p>{d.body}</article>'
        source = (
            f'This page is <a href="{esc(src_url)}" rel="noopener"><code>{esc(d.src)}</code></a> of the repository, '
            f"rendered when the site was built ({values['build_date']}). Corrections go there."
        )
        page(d.out, d.title, d.short, d.description, content, render_toc(d), render_pager(pages, i), source, False)
        written.append(d.out[: -len("index.html")] if d.out.endswith("index.html") else d.out)
    return written


def build(out: Path, release: bool, bench_path: Path) -> int:
    site = load_json(SITE / "data" / "site.json")
    compat = load_json(ROOT / "docs" / "compat" / "compat.json")
    bench = Bench(load_json(bench_path))
    stats = source_stats()
    version = cargo_version()
    totals = compat["totals"]
    reference = compat["reference"]
    claims = site.get("claims") or {}

    problems = []
    if bench.placeholder:
        problems.append(f"{bench_path.relative_to(ROOT)} holds placeholder benchmark numbers")
    imprint, imprint_ok = imprint_html(site, release)
    if not imprint_ok:
        problems.append("site/data/site.json: the imprint (operator, street, city, country, email) is incomplete")
    if not claims.get("upstream_daily_routine"):
        problems.append(
            "site/data/site.json: claims.upstream_daily_routine is not confirmed "
            "(the page says a daily routine tracks upstream git)"
        )
    if not claims.get("security_reporting"):
        problems.append(
            "site/data/site.json: claims.security_reporting is not confirmed (the page sends vulnerability "
            "reports to the repository's security tab; enable private vulnerability reporting first)"
        )
    if release and problems:
        print("build.py: not publishable yet:", file=sys.stderr)
        for p in problems:
            print(f"  - {p}", file=sys.stderr)
        return 1

    valid, strict = totals["valid"], totals["strict"]
    full = strict == valid
    pct = "100" if full else f"{math.floor(1000 * strict / valid) / 10:.1f}"
    covered = totals["native"] + totals["handoff"]
    compat_date = date.fromisoformat(compat["source"]["date"][:10])
    started = date.fromisoformat(site["project_started"])
    if full:
        pass_sentence = f"rgit passes all {num(valid)} valid cases."
        pass_short = "every valid case passes"
    else:
        pass_sentence = f"rgit passes {num(strict)} of the {num(valid)} valid cases ({pct} %)."
        pass_short = f"{num(strict)} of {num(valid)} valid cases pass"
    if totals["missing"]:
        cover_sentence = (
            f"{totals['native']} are implemented natively in Rust, {totals['handoff']} are routed to the original "
            f"programs and {totals['missing']} are still open."
        )
    else:
        cover_sentence = (
            f"{totals['native']} are implemented natively in Rust. The other {totals['handoff']} are legacy bridges "
            "and GUIs that rgit routes to the original programs, which then use rgit for every repository operation."
        )

    values = {
        "version": esc(version),
        "reference": esc(reference),
        "reference_plain": esc(reference.lstrip("v")),
        "version_line": esc(f"git version {reference.lstrip('v')}.rgit.{version}"),
        "repo_url": esc(site["repo_url"]),
        "conformance_url": esc(site["conformance_url"]),
        "site_url": esc(site["site_url"]),
        # The 404 page is served at any depth, so it needs absolute URLs once published.
        "asset_base": esc(site["site_url"]) if release else "",
        "year": compat_date.year,
        "build_date": date.today().isoformat(),
        "strict": num(strict),
        "valid": num(valid),
        "pct": pct,
        "scripts": num(totals["scripts"]),
        "commands": totals["commands"],
        "covered": covered,
        "native": totals["native"],
        "handoff": totals["handoff"],
        "pass_sentence": pass_sentence,
        "pass_short": pass_short,
        "cover_sentence": cover_sentence,
        "compat_date": long_date(compat_date),
        "compat_run_url": esc(compat["source"].get("url") or site["repo_url"]),
        "compat_commit": esc(compat["source"]["commit"][:12]),
        "compat_commit_url": esc(f"{site['repo_url']}/commit/{compat['source']['commit']}"),
        "days_to_full": (compat_date - started).days,
        "started": long_date(started),
        "loc": num(round(stats["lines"], -3)),
        "crates": stats["crates"],
        "rs_files": num(stats["files"]),
        "unsafe_files": stats["unsafe_files"],
        "crates_without_unsafe": stats["crates_without_unsafe"],
        "command_grid": render_command_grid(compat),
        "compat_table": render_compat_table(compat),
        "security_scripts": render_security_scripts(compat),
        "hero_chart": render_hero_chart(bench),
        "bench_panels": render_bench_panels(bench),
        "bench_table": render_bench_table(bench),
        "bench_losses": render_bench_losses(bench),
        "imprint": imprint,
        "draft_upstream": "" if claims.get("upstream_daily_routine") else draft_tag("Draft: confirm before publishing", release),
        "draft_security": "" if claims.get("security_reporting") else draft_tag("Draft: reporting channel not set up", release),
        "draft_banner": ""
        if release
        else '<div class="draft-banner" role="note"><strong>Draft build.</strong> Places marked with a dashed tag '
        "are not final. <code>site/build.py --release</code> refuses to build until they are.</div>",
        "robots": "index,follow" if release else "noindex,nofollow",
        "docs_example": docs.code_block(ROOT, "docs/library/getting-started.md", "History"),
    }
    values.update(bench_texts(bench, site, reference))

    if out.exists():
        shutil.rmtree(out)
    out.mkdir(parents=True)
    for page in ("index.html", "legal.html", "404.html"):
        (out / page).write_text(render_template(page, values), encoding="utf-8")
    for name in ("styles.css", "app.js"):
        shutil.copy2(SRC / name, out / name)
    shutil.copytree(SRC / "assets", out / "assets")
    doc_pages = build_docs(out, values, site, release)
    (out / ".nojekyll").write_text("")
    (out / "robots.txt").write_text(
        f"User-agent: *\nAllow: /\nSitemap: {site['site_url']}sitemap.xml\n" if release else "User-agent: *\nDisallow: /\n"
    )
    (out / "sitemap.xml").write_text(
        '<?xml version="1.0" encoding="UTF-8"?>\n<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">\n'
        + "".join(
            f"  <url><loc>{esc(site['site_url'])}{p}</loc><lastmod>{date.today().isoformat()}</lastmod></url>\n"
            for p in ("", "legal.html", *doc_pages)
        )
        + "</urlset>\n"
    )

    print(f"build.py: wrote {out.relative_to(ROOT) if out.is_relative_to(ROOT) else out}"
          f" ({'release' if release else 'draft'}; conformance {num(strict)}/{num(valid)}, "
          f"{stats['crates']} crates, {num(stats['lines'])} lines)")
    if problems:
        print("build.py: open before publishing:", file=sys.stderr)
        for p in problems:
            print(f"  - {p}", file=sys.stderr)
    return 0


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--out", type=Path, default=SITE / "dist", help="output directory (default: site/dist)")
    ap.add_argument("--bench", type=Path, default=SITE / "data" / "bench.json", help="benchmark result JSON")
    ap.add_argument("--release", action="store_true", help="fail unless every claim on the page is backed")
    ap.add_argument("--serve", action="store_true", help="serve the result on http://127.0.0.1:PORT afterwards")
    ap.add_argument("--port", type=int, default=4173)
    args = ap.parse_args()
    out = args.out.resolve()
    rc = build(out, args.release, args.bench.resolve())
    if rc or not args.serve:
        return rc
    handler = functools.partial(http.server.SimpleHTTPRequestHandler, directory=str(out))
    with http.server.ThreadingHTTPServer(("127.0.0.1", args.port), handler) as srv:
        print(f"build.py: serving http://127.0.0.1:{args.port}/ (Ctrl-C stops)")
        try:
            srv.serve_forever()
        except KeyboardInterrupt:
            pass
    return 0


if __name__ == "__main__":
    sys.exit(main())
