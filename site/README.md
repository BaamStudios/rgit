# rgit website

The project homepage for rgit: a static site for GitHub Pages that shows what
rgit is, how completely it replaces git, how it compares with git in
benchmarks, and how it is built. `build.py` generates the pages from data that
already lives in this repository, so the numbers on the site cannot drift away
from the conformance and benchmark results.

**Status: draft.** The site lives on the `website` branch and is not published.
The benchmark numbers are placeholders. See [Before publishing](#before-publishing).

| Path | Contents |
|---|---|
| `build.py` | Generator, Python standard library only: reads the data, fills the templates in `src/`, writes `dist/` |
| `src/index.html`, `src/legal.html`, `src/404.html` | Page templates with `{{placeholders}}` |
| `src/styles.css`, `src/app.js` | Styles, and the script for tabs, copy buttons and the bar animation (no dependencies) |
| `src/assets/` | Logo, favicons, social card |
| `art/og-card.svg` | Source of the social card `src/assets/og.png` |
| `art/hero-rings.py` | Writes `src/assets/hero-rings.svg`, the twisted-nut rings behind the hero chart |
| `data/site.json` | Links, imprint data, and claims that need the owner's confirmation |
| `data/bench.json` | The benchmark numbers the site shows (currently placeholders) |
| `dist/` | Build output, not committed |

## Build and preview

```sh
python3 site/build.py            # draft build into site/dist
python3 site/build.py --serve    # the same, then serve it on http://127.0.0.1:4173/
python3 site/build.py --release  # what GitHub Pages runs; fails while anything is unfinished
```

The script needs Python 3.9 or newer and nothing else.

## Where the numbers come from

| On the page | Source |
|---|---|
| Passing cases, scripts, command grid, per-command table | `docs/compat/compat.json`, written by the conformance run |
| Version | `Cargo.toml` |
| Lines of Rust, crates, files with `unsafe` | counted in `crates/` at build time |
| Benchmark charts, table and the sentences around them | `site/data/bench.json`, or the file given with `--bench` |
| Links, imprint | `site/data/site.json` |

Nothing is typed into the HTML by hand that one of these sources can provide.

## Draft and release builds

A draft build always succeeds. It marks every place that is not final with a
dashed tag, shows a banner at the top and tells search engines not to index the
page.

A release build (`--release`) removes those marks and refuses to build, with
exit code 1 and a list of reasons, while one of these holds:

- `data/bench.json` contains placeholder numbers,
- the imprint in `data/site.json` is incomplete,
- `claims.upstream_daily_routine` in `data/site.json` is not `true`,
- `claims.security_reporting` in `data/site.json` is not `true`.

So an unfinished page cannot be published by accident.

## Benchmarks: placeholders for now

The numbers in `data/bench.json` are **invented** so that the layout can be
judged. The file says so (`"placeholder": true`), and the page labels every
chart built from it "Placeholder numbers · not measured". The real run comes
later (owner decision of 3 December 2026).

To put real numbers on the page:

1. Run the benchmark suite as described in [`bench/README.md`](../bench/README.md).
   It writes a result JSON, for example `bench/results/v0.1.0.json`.
2. Copy that file to `site/data/bench.json`. A result file has no
   `placeholder` key, which is what lifts the block.
3. Build. The summary sentences, the factors and the list "Where git is still
   ahead" are computed from the file. Scenarios in which git is faster are
   shown as such; the page does not hide them.

`python3 site/build.py --bench bench/results/<file>.json --out /tmp/preview`
previews the page with any result file without replacing the data.

## Before publishing

- [ ] Real benchmark numbers in `data/bench.json` (see above).
- [ ] The page says that a daily routine follows upstream Git ("Stays current
      with Git, automatically", and one FAQ answer). Confirm that this routine
      exists and does what the text says, then set
      `claims.upstream_daily_routine` to `true`. Otherwise change the text.
- [ ] The page asks for vulnerability reports through the repository's
      security tab. Enable private vulnerability reporting in the repository
      settings (it is off today), or add a `SECURITY.md` with a contact and
      change the sentence. Then set `claims.security_reporting` to `true`.
- [ ] Fill in the imprint in `data/site.json`. The address and e-mail become
      public, so choose them deliberately.
- [ ] Decide the trademark question below.
- [ ] Bring the repository README in line: it currently says that performance
      "is being measured but is not claimed".
- [ ] Enable GitHub Pages: repository settings, Pages, source "GitHub Actions".
      Then run the `pages` workflow by hand once. To deploy on every push to
      `main` that touches the site, set the repository variable
      `SITE_PUBLISH` to `true`.
- [ ] If the site gets its own domain, change `site_url` in `data/site.json`.
- [ ] Enter the site's address as the repository's homepage on GitHub.

## Legal notes

These notes describe what the site does. They are not legal advice.

- **Not Git.** Every page says at the top that rgit is an independent project
  and not the official Git. The notice block, the footer and `legal.html`
  repeat it with the trademark attribution the Git project asks for. "Git" is
  used only to describe what rgit is compatible with.
- **The name.** Git's trademark policy does not allow "Git" as part of a
  combined word that names somebody else's product without permission. "rgit"
  may fall under that rule. Whether the name is acceptable is a question for
  the Git project (trademark@sfconservancy.org) or a lawyer, and it should be
  settled before the site goes public.
- **The logo.** Original artwork: a lowercase r drawn as a commit branch with
  a hex nut at its tip. It uses neither the Git logo's shape or colour nor the
  Rust gear.
- **Claims.** Compatibility numbers come from the named conformance run and
  say so. Benchmark numbers name the reference version, the method and the way
  to repeat them. Comparative statements are limited to what the data shows.
- **Privacy.** The site sets no cookies, loads nothing from other servers and
  uses no analytics. A Content-Security-Policy in each page enforces that.
  `legal.html` names GitHub Pages as the host.

## Changing the logo, the hero rings or the social card

The logo files in `src/assets/` are hand-written SVG. After changing
`art/og-card.svg`, render the card again:

```sh
rsvg-convert -w 1200 site/art/og-card.svg -o site/src/assets/og.png
```

The hero rings come from a small script; change its constants (number of
rings, twist, drift, colours) and run it again:

```sh
python3 site/art/hero-rings.py
```

The text in the card is set in whatever sans-serif font the rendering machine
has, so check the result by eye.
