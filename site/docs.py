# SPDX-License-Identifier: MIT
"""Renders the repository's Markdown documentation (docs/) as pages of the website.

Used by build.py. Only the Python standard library. The Markdown subset is the
one docs/ uses: ATX headings, paragraphs, nested lists, tables with alignment,
fenced code, block quotes, inline code, links (inline, reference and <url>),
emphasis and a literal <br> in table cells.

Pages keep their place in the tree (docs/library/diff.md becomes
docs/library/diff.html, a README.md becomes index.html), so relative links
between documents only change their extension. Links to anything else in the
repository go to GitHub.
"""

from __future__ import annotations

import html
import posixpath
import re
from dataclasses import dataclass, field
from pathlib import Path


def esc(text) -> str:
    return html.escape(str(text), quote=True)


# ------------------------------------------------------------------ the page set

# Groups of the sidebar. A document not named here lands in the group of its
# folder (library/, modes/, adr/) or in "Using rgit", so a new file shows up
# without touching this list.
GROUPS = [
    ("use", "Using rgit", "Settings of its own, platforms, hooks, HTTP and running Gitea on rgit."),
    ("library", "rgit as a library", "Link rgit into your program: the Rust API, one guide per area."),
    ("design", "Design decisions", "Why rgit is built the way it is: the architecture decision records."),
]
ORDER_USE = [
    "docs/modes/README.md",
    "docs/modes/correctness.md",
    "docs/modes/performance.md",
    "docs/platforms.md",
    "docs/hooks.md",
    "docs/http-config.md",
    "docs/gitea-command-inventory.md",
]
SKIP = {"docs/README.md"}  # replaced by the docs landing page

# Short titles for the sidebar where the heading of the document is long.
SHORT = {
    "docs/modes/README.md": "rgit-only modes",
    "docs/modes/correctness.md": "rgit.correctness",
    "docs/modes/performance.md": "rgit.performance",
    "docs/http-config.md": "HTTP configuration",
    "docs/gitea-command-inventory.md": "Gitea on rgit",
    "docs/library/README.md": "Overview",
    "docs/m2-deviations.md": "M2: known deviations",
}

# One line for the landing page where the first sentence of the document does not do.
BLURB = {
    "docs/modes/README.md": "Two settings git does not have: stricter than git where git's own tests say it is wrong, and faster profiles.",
    "docs/platforms.md": "Linux, Windows and macOS: what rgit does on each and what CI checks.",
    "docs/hooks.md": "How rgit finds and runs hooks, configured hooks and parallel jobs.",
    "docs/http-config.md": "Every http.* variable of git and whether rgit implements it.",
    "docs/gitea-command-inventory.md": "Every git command Gitea runs, and its state in rgit.",
    "docs/modes/correctness.md": "Behave as Git's own tests say git should, where git has known breakages.",
    "docs/modes/performance.md": "Profiles that trade re-checking and durability for speed, and their knobs.",
    "docs/adr/0001-conformance-strategy.md": "Git's own shell test suite, run against rgit, is the acceptance test.",
    "docs/adr/0002-own-implementation.md": "rgit implements every subsystem itself: no gitoxide, no libgit2.",
    "docs/adr/0003-architecture.md": "One crate per subsystem, one error type, the I/O model.",
    "docs/adr/0004-server-architecture.md": "upload-pack, receive-pack and http-backend for Gitea, GitLab, sshd and CGI.",
    "docs/adr/0005-library-api.md": "rgit becomes a Rust library: the facade crate and the porcelain behind it.",
    "docs/m2-deviations.md": "Milestone M2: where rgit still differed from git, and the acceptance test.",
}


@dataclass
class Doc:
    src: str  # repository path, docs/...
    out: str  # output path, docs/....html
    title: str = ""
    short: str = ""
    group: str = "use"
    description: str = ""
    body: str = ""
    toc: list = field(default_factory=list)  # (level, id, text html)


def out_path(src: str) -> str:
    stem = src[: -len(".md")]
    if stem.endswith("/README"):
        stem = stem[: -len("README")] + "index"
    return stem + ".html"


def page_url(from_out: str, to_out: str) -> str:
    """Relative URL from one output page to another; index.html becomes its folder."""
    rel = posixpath.relpath(to_out, posixpath.dirname(from_out) or ".")
    if rel == "index.html":
        return "./"
    if rel.endswith("/index.html"):
        return rel[: -len("index.html")]
    return rel


def depth_prefix(out: str) -> str:
    return "../" * out.count("/")


# ------------------------------------------------------------------ inline Markdown

CODE_SPAN = re.compile(r"(`+)(.+?)(?<!`)\1(?!`)", re.S)
AUTOLINK = re.compile(r"<(https?://[^>\s]+)>")
LINK = re.compile(r"\[((?:[^\[\]]|\[[^\]]*\])+)\]\(([^)\s]+)(?:\s+\"[^\"]*\")?\)")
BOLD = re.compile(r"\*\*(?=\S)(.+?)(?<=\S)\*\*")
ITALIC_STAR = re.compile(r"(?<![\w*])\*(?=[^\s*])(.+?)(?<=[^\s*])\*(?![\w*])")
ITALIC_UNDER = re.compile(r"(?<![\w_])_(?=[^\s_])(.+?)(?<=[^\s_])_(?![\w_])")
ISSUE = re.compile(r"(?<![\w&#/\x00-\x02])#(\d{1,5})\b")


class Inline:
    def __init__(self, ctx: "Context"):
        self.ctx = ctx

    def __call__(self, text: str, links: bool = True) -> str:
        slots: list[str] = []

        def keep(markup: str) -> str:
            slots.append(markup)
            return f"\x01{len(slots) - 1}\x02"

        # Reference links: [label] with a definition becomes an inline link first.
        if self.ctx.refs:
            def ref(m):
                label = m.group(1)
                url = self.ctx.refs.get(label.lower())
                return f"[{label}]({url})" if url else m.group(0)
            text = re.sub(r"(?<!\])\[([^\[\]]+)\](?![(\[:])", ref, text)

        text = text.replace("\\|", "\x03")
        if links:
            # Link texts are rendered on their own, so their code spans stay inside.
            def link(m):
                return keep(f'<a href="{esc(self.ctx.href(m.group(2)))}"{self.ctx.rel(m.group(2))}>'
                            f"{self(m.group(1), links=False)}</a>")
            text = LINK.sub(link, text)
            text = AUTOLINK.sub(lambda m: keep(f'<a href="{esc(m.group(1))}" rel="noopener">{esc(m.group(1))}</a>'), text)

        text = CODE_SPAN.sub(lambda m: keep(f"<code>{esc(m.group(2).strip() if m.group(2).strip() else m.group(2))}</code>"), text)
        text = re.sub(r"<br\s*/?>", lambda m: keep("<br>"), text)
        text = esc(text).replace("&#x27;", "'").replace("&quot;", '"')
        text = BOLD.sub(r"<strong>\1</strong>", text)
        text = ITALIC_STAR.sub(r"<em>\1</em>", text)
        text = ITALIC_UNDER.sub(r"<em>\1</em>", text)
        if links:
            text = ISSUE.sub(lambda m: f'<a href="{esc(self.ctx.repo_url)}/issues/{m.group(1)}" rel="noopener">#{m.group(1)}</a>', text)
        text = text.replace("\x03", "|")
        while "\x01" in text:
            text = re.sub(r"\x01(\d+)\x02", lambda m: slots[int(m.group(1))], text)
        return text


def plain(text: str) -> str:
    """Markdown inline text without markup, for titles, slugs and descriptions."""
    text = LINK.sub(r"\1", text)
    text = AUTOLINK.sub(r"\1", text)
    text = CODE_SPAN.sub(lambda m: m.group(2).strip(), text)
    text = BOLD.sub(r"\1", text)
    text = ITALIC_STAR.sub(r"\1", text)
    text = ITALIC_UNDER.sub(r"\1", text)
    return re.sub(r"\s+", " ", text).strip()


def slugify(text: str) -> str:
    """GitHub's heading anchors, so links like guide.md#some-heading keep working."""
    s = plain(text).lower()
    s = re.sub(r"[^\w\- ]", "", s)
    return s.replace(" ", "-")


# ------------------------------------------------------------------ code highlighting

RUST_KEYWORDS = (
    "as async await break const continue crate dyn else enum extern false fn for if impl in let loop match mod move "
    "mut pub ref return self Self static struct super trait true type unsafe use where while"
).split()
RUST_TOKEN = re.compile(
    r"(?P<c>//[^\n]*|/\*.*?\*/)"
    r"|(?P<s>b?r(?P<h>#*)\".*?\"(?P=h)|b?\"(?:\\.|[^\"\\])*\"|b?'(?:\\.|[^'\\])')"
    r"|(?P<l>'[a-z_]\w*\b)"
    r"|(?P<a>#!?\[[^\]\n]*\])"
    r"|(?P<m>\b[a-z_]\w*!)"
    r"|(?P<k>\b(?:" + "|".join(RUST_KEYWORDS) + r")\b)"
    r"|(?P<t>\b[A-Z]\w*\b)"
    r"|(?P<n>\b\d[\d_]*(?:\.\d+)?(?:[iu](?:8|16|32|64|128|size)|f32|f64)?\b)",
    re.S,
)
TOML_TOKEN = re.compile(r"(?P<c>#[^\n]*)|(?P<s>\"(?:\\.|[^\"\\])*\")|(?P<a>^\[[^\]\n]+\])|(?P<k>^[\w.-]+(?=\s*=))", re.M)
SH_TOKEN = re.compile(r"(?P<c>(?:^|(?<=\s))#[^\n]*)|(?P<s>\"(?:\\.|[^\"\\])*\"|'[^'\n]*')|(?P<p>^\$(?= ))", re.M)


def highlight(code: str, lang: str) -> str:
    pattern = {"rust": RUST_TOKEN, "toml": TOML_TOKEN, "sh": SH_TOKEN, "shell": SH_TOKEN, "bash": SH_TOKEN}.get(lang)
    if not pattern:
        return esc(code)
    out, pos = [], 0
    for m in pattern.finditer(code):
        kind = next(k for k, v in m.groupdict().items() if v is not None and k != "h")
        out.append(esc(code[pos:m.start()]))
        out.append(f'<span class="hl-{kind}">{esc(m.group(0))}</span>')
        pos = m.end()
    out.append(esc(code[pos:]))
    return "".join(out)


# ------------------------------------------------------------------ block Markdown

FENCE = re.compile(r"^(\s*)(`{3,}|~{3,})\s*([^`\s]*)\s*$")
HEADING = re.compile(r"^(#{1,6})\s+(.*?)\s*#*\s*$")
LIST_ITEM = re.compile(r"^(\s*)([-*+]|\d{1,9}[.)])(\s+|$)")
TABLE_SEP = re.compile(r"^\s*\|?\s*:?-{2,}:?\s*(\|\s*:?-{2,}:?\s*)*\|?\s*$")
HR = re.compile(r"^\s{0,3}([-*_])(\s*\1){2,}\s*$")
REF_DEF = re.compile(r"^\s{0,3}\[([^\]]+)\]:\s+(\S+)\s*$")


def indent_of(line: str) -> int:
    return len(line) - len(line.lstrip(" "))


def split_row(line: str) -> list[str]:
    s = line.strip()
    if s.startswith("|"):
        s = s[1:]
    if s.endswith("|") and not s.endswith("\\|"):
        s = s[:-1]
    cells, cur, tick, i = [], [], 0, 0
    while i < len(s):
        ch = s[i]
        if ch == "\\" and i + 1 < len(s) and s[i + 1] == "|":
            cur.append("\\|")
            i += 2
            continue
        if ch == "`":
            j = i
            while j < len(s) and s[j] == "`":
                j += 1
            run = j - i
            tick = 0 if tick == run else (run if tick == 0 else tick)
            cur.append(s[i:j])
            i = j
            continue
        if ch == "|" and not tick:
            cells.append("".join(cur).strip())
            cur = []
        else:
            cur.append(ch)
        i += 1
    cells.append("".join(cur).strip())
    return cells


class Context:
    def __init__(self, doc: Doc, docs: dict, root: Path, repo_url: str):
        self.doc, self.docs, self.root, self.repo_url = doc, docs, root, repo_url
        self.refs: dict[str, str] = {}
        self.ids: dict[str, int] = {}
        self.inline = Inline(self)

    def href(self, url: str) -> str:
        if re.match(r"^[a-z][a-z0-9+.-]*:", url) or url.startswith("#"):
            return url
        path, _, anchor = url.partition("#")
        target = posixpath.normpath(posixpath.join(posixpath.dirname(self.doc.src), path)) if path else self.doc.src
        if path.endswith("/") or (self.root / target).is_dir():
            readme = posixpath.join(target, "README.md")
            if readme in self.docs:
                target = readme
        suffix = f"#{anchor}" if anchor else ""
        if target in self.docs:
            return page_url(self.doc.out, self.docs[target].out) + suffix
        kind = "tree" if (self.root / target).is_dir() else "blob"
        return f"{self.repo_url}/{kind}/main/{target.lstrip('./')}{suffix}"

    def rel(self, url: str) -> str:
        return ' rel="noopener"' if self.href(url).startswith("http") else ""

    def anchor(self, text: str) -> str:
        base = slugify(text) or "section"
        n = self.ids.get(base, 0)
        self.ids[base] = n + 1
        return base if n == 0 else f"{base}-{n}"


def render_blocks(lines: list[str], ctx: Context, tight: bool = False) -> str:
    out: list[str] = []
    i = 0
    n = len(lines)
    while i < n:
        line = lines[i]
        if not line.strip():
            i += 1
            continue

        m = FENCE.match(line)
        if m:
            ind, mark, info = len(m.group(1)), m.group(2), m.group(3)
            body = []
            i += 1
            while i < n and not re.match(r"^\s*" + re.escape(mark[0]) + "{" + str(len(mark)) + r",}\s*$", lines[i]):
                body.append(lines[i][ind:] if lines[i][:ind].strip() == "" else lines[i])
                i += 1
            i += 1
            lang = info.split(",")[0].lower()
            if lang == "rust":
                # rustdoc hides lines that start with "# " in doc tests; "##" stands for a literal "#".
                body = [b for b in body if not re.match(r"^\s*#(\s|$)", b)]
                body = [re.sub(r"^(\s*)##", r"\1#", b) for b in body]
            code = "\n".join(body).rstrip("\n")
            label = {"rust": "Rust", "toml": "TOML", "sh": "Shell", "text": "", "": ""}.get(lang, lang)
            tag = f'<span class="code-lang">{esc(label)}</span>' if label else ""
            out.append(f'<div class="code">{tag}<pre data-copy="raw"><code>{highlight(code, lang)}</code></pre></div>')
            continue

        m = HEADING.match(line)
        if m:
            level, text = len(m.group(1)), m.group(2)
            hid = ctx.anchor(text)
            inner = ctx.inline(text)
            if level == 1:
                out.append(f'<h1 id="{hid}">{inner}</h1>')
            else:
                if level in (2, 3):
                    ctx.doc.toc.append((level, hid, ctx.inline(text, links=False)))
                out.append(f'<h{level} id="{hid}">{inner}<a class="anchor" href="#{hid}" aria-label="Link to this section">#</a></h{level}>')
            i += 1
            continue

        if HR.match(line) and not LIST_ITEM.match(line):
            out.append("<hr>")
            i += 1
            continue

        if line.lstrip().startswith("|") and i + 1 < n and TABLE_SEP.match(lines[i + 1]):
            head = split_row(line)
            aligns = []
            for cell in split_row(lines[i + 1]):
                c = cell.strip()
                aligns.append("right" if c.endswith(":") and not c.startswith(":") else "center" if c.startswith(":") and c.endswith(":") else "")
            i += 2
            rows = []
            while i < n and lines[i].strip().startswith("|"):
                rows.append(split_row(lines[i]))
                i += 1

            def cell(tag, text, k):
                a = aligns[k] if k < len(aligns) else ""
                style = f' class="a-{a}"' if a else ""
                return f"<{tag}{style}>{ctx.inline(text)}</{tag}>"

            thead = "".join(cell("th", t, k) for k, t in enumerate(head))
            tbody = "".join("<tr>" + "".join(cell("td", t, k) for k, t in enumerate(r[: len(head)])) + "</tr>" for r in rows)
            out.append(f'<div class="doc-table"><table><thead><tr>{thead}</tr></thead><tbody>{tbody}</tbody></table></div>')
            continue

        if line.lstrip().startswith(">"):
            quote = []
            while i < n and lines[i].strip() and lines[i].lstrip().startswith(">"):
                quote.append(re.sub(r"^\s*>\s?", "", lines[i]))
                i += 1
            out.append(f"<blockquote>{render_blocks(quote, ctx)}</blockquote>")
            continue

        m = LIST_ITEM.match(line)
        if m:
            i, markup = render_list(lines, i, ctx)
            out.append(markup)
            continue

        para = [line.strip()]
        i += 1
        while i < n and lines[i].strip():
            nxt = lines[i]
            if FENCE.match(nxt) or HEADING.match(nxt) or nxt.lstrip().startswith(">"):
                break
            if LIST_ITEM.match(nxt) and indent_of(nxt) < 4:
                break
            if nxt.lstrip().startswith("|") and i + 1 < n and TABLE_SEP.match(lines[i + 1]):
                break
            para.append(nxt.strip())
            i += 1
        text = ctx.inline("\n".join(para))
        out.append(text if tight else f"<p>{text}</p>")
    return "\n".join(out)


def render_list(lines: list[str], i: int, ctx: Context) -> tuple[int, str]:
    first = LIST_ITEM.match(lines[i])
    base = len(first.group(1))
    ordered = first.group(2)[0].isdigit()
    start = int(first.group(2)[:-1]) if ordered else 1
    items: list[list[str]] = []
    loose = False
    n = len(lines)
    while i < n:
        m = LIST_ITEM.match(lines[i])
        if not m or len(m.group(1)) != base or m.group(2)[0].isdigit() != ordered:
            break
        content = base + len(m.group(2)) + (len(m.group(3)) if m.group(3) else 1)
        item = [lines[i][content:] if len(lines[i]) > content else lines[i][base + len(m.group(2)):].strip()]
        i += 1
        while i < n:
            ln = lines[i]
            if not ln.strip():
                # A blank line continues the item only if indented content follows.
                j = i
                while j < n and not lines[j].strip():
                    j += 1
                if j < n and indent_of(lines[j]) >= content:
                    item.extend([""] * (j - i))
                    loose = True
                    i = j
                    continue
                if j < n:
                    nm = LIST_ITEM.match(lines[j])
                    if nm and len(nm.group(1)) == base and nm.group(2)[0].isdigit() == ordered:
                        loose = True
                i = j
                break
            if indent_of(ln) >= content:
                item.append(ln[content:])
            elif LIST_ITEM.match(ln) or FENCE.match(ln) or HEADING.match(ln):
                break
            else:
                item.append(ln.strip())  # lazy continuation of the paragraph
            i += 1
        items.append(item)
        if i < n and not LIST_ITEM.match(lines[i]):
            break
        if i < n:
            m2 = LIST_ITEM.match(lines[i])
            if len(m2.group(1)) < base:
                break
    tag = "ol" if ordered else "ul"
    start_attr = f' start="{start}"' if ordered and start != 1 else ""
    body = "".join(f"<li>{render_blocks(it, ctx, tight=not loose)}</li>" for it in items)
    return i, f"<{tag}{start_attr}>{body}</{tag}>"


# ------------------------------------------------------------------ loading

def first_sentence(text: str, limit: int = 170) -> str:
    text = plain(text)
    m = re.match(r"(.+?[.!?])(\s|$)", text)
    s = m.group(1) if m else text
    if len(s) > limit:
        s = s[: limit - 1].rsplit(" ", 1)[0] + "…"
    return s


def lead_paragraph(md: str) -> str:
    para, started = [], False
    for line in md.splitlines():
        if not started:
            if not line.strip() or line.startswith("#") or line.startswith("|") or line.startswith("-") or line.startswith("```"):
                continue
            started = True
        if started:
            if not line.strip():
                break
            para.append(line.strip())
    return " ".join(para)


def library_order(root: Path) -> tuple[list[str], dict[str, str]]:
    """The library pages in the order its README lists them, with the README's description."""
    readme = root / "docs/library/README.md"
    order, blurbs = ["docs/library/README.md"], {}
    for line in readme.read_text(encoding="utf-8").splitlines():
        m = re.match(r"^\|\s*\[([^\]]+)\]\(([^)#]+\.md)\)\s*\|\s*(.+?)\s*\|\s*$", line)
        if m:
            src = posixpath.normpath(posixpath.join("docs/library", m.group(2)))
            if src.startswith("docs/library/") and src not in order:
                order.append(src)
                blurbs[src] = m.group(3)
    return order, blurbs


def load(root: Path, repo_url: str) -> tuple[list[Doc], dict[str, Doc]]:
    found = sorted(p.relative_to(root).as_posix() for p in (root / "docs").rglob("*.md"))
    found = [s for s in found if s not in SKIP]
    lib_order, lib_blurbs = library_order(root)

    def group_of(src: str) -> str:
        if src.startswith("docs/library/"):
            return "library"
        if src.startswith("docs/adr/") or src == "docs/m2-deviations.md":
            return "design"
        return "use"

    def rank(src: str):
        g = group_of(src)
        gi = [k for k, _, _ in GROUPS].index(g)
        seq = ORDER_USE if g == "use" else lib_order if g == "library" else []
        return (gi, seq.index(src) if src in seq else len(seq), src)

    found.sort(key=rank)
    docs = {s: Doc(src=s, out=out_path(s), group=group_of(s)) for s in found}
    for d in docs.values():
        md = (root / d.src).read_text(encoding="utf-8")
        h1 = re.search(r"^#\s+(.+?)\s*$", md, re.M)
        d.title = plain(h1.group(1)) if h1 else Path(d.src).stem
        d.short = SHORT.get(d.src) or re.sub(r"^ADR (\d+): ", r"\1 · ", d.title).split(" — ")[0]
        if d.group == "library" and d.src not in SHORT:
            d.short = d.short.split(": ")[0]
        lead = lead_paragraph(md)
        d.description = BLURB.get(d.src) or (plain(lib_blurbs[d.src]) if d.src in lib_blurbs else first_sentence(lead))
    for d in docs.values():
        ctx = Context(d, docs, root, repo_url)
        lines = (root / d.src).read_text(encoding="utf-8").splitlines()
        kept = []
        for line in lines:
            m = REF_DEF.match(line)
            if m:
                ctx.refs[m.group(1).lower()] = m.group(2)
            else:
                kept.append(line)
        d.body = render_blocks(kept, ctx)
    return list(docs.values()), docs


def code_block(root: Path, src: str, heading: str) -> str:
    """The first Rust example below a heading of a document, as the docs page shows it."""
    md = (root / src).read_text(encoding="utf-8").splitlines()
    try:
        start = next(k for k, line in enumerate(md) if re.match(r"^#+\s+" + re.escape(heading) + r"\s*$", line))
    except StopIteration:
        raise SystemExit(f"build.py: {src}: no heading {heading!r} for the home page example")
    for k in range(start + 1, len(md)):
        if md[k].startswith("```rust"):
            end = next(j for j in range(k + 1, len(md)) if md[j].startswith("```"))
            body = [b for b in md[k + 1:end] if not re.match(r"^\s*#(\s|$)", b)]
            return highlight("\n".join(body), "rust")
    raise SystemExit(f"build.py: {src}: no Rust example below {heading!r}")
