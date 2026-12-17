# Diff

`Repository::diff` compares two sides of a repository the way `git diff`
does and returns the changed paths as data. The hunks of a path are
computed when they are asked for, and `Diff::write_patch` writes exactly
what `git diff` prints (coloured on request). ADR 0005, step 5 (#727).

The machinery is the command line's: `rgit diff`, `diff-files`,
`diff-index` and `diff-tree` collect the changed paths with
`rgit_porcelain::diff::collect`, detect renames through
`rgit_porcelain::diff::core` and write patches with `rgit_diff`, and so
does the library.


## Diff of two buffers

`rgit::diff_text(old, new, &TextDiffOptions::new())` is the line diff of
two byte strings, without a repository: the hunks as `git diff` prints
them (`TextDiff::as_bytes`), as unified text with `---`/`+++` lines
(`TextDiff::unified`), or as data (`TextDiff::hunks`, the same `Hunk` and
`DiffLine` types as `Patch::hunks`). The options are the algorithm
(`DiffAlgorithm`), the context lines, the inter-hunk context, the indent
heuristic and the whitespace rules (`-w`, `-b`, at end of line, CR at end
of line, blank lines).

## Choosing the sides

| Constructor | `git` equivalent |
|---|---|
| `DiffOptions::index_to_work_tree()` | `git diff` |
| `DiffOptions::tree_to_index(tree)` | `git diff --cached <tree>` |
| `DiffOptions::tree_to_work_tree(tree)` | `git diff <tree>` |
| `DiffOptions::tree_to_tree(Some(a), Some(b))` | `git diff <a> <b>` |
| `DiffOptions::tree_to_tree(None, Some(b))` | `git diff <empty tree> <b>` |

A tree may be given as a tree, a commit or a tag of either; use
`Repository::rev_parse` to turn a revision into an id.

## Entries

```rust,no_run
# fn main() -> rgit::Result<()> {
use rgit::{DiffOptions, DiffStatus};

let repo = rgit::Repository::open(".")?;
let head = repo.rev_parse("HEAD")?;
let diff = repo.diff(DiffOptions::tree_to_index(head))?;
for entry in diff.entries() {
    match entry.status() {
        DiffStatus::Renamed | DiffStatus::Copied => println!(
            "{} {}% {} -> {}",
            entry.status().letter() as char,
            entry.similarity().unwrap_or(0),
            entry.old_path(),
            entry.new_path()
        ),
        status => println!("{} {}", status.letter() as char, entry.new_path()),
    }
}
# Ok(())
# }
```

An entry has its status (`A`, `D`, `M`, `T`, `R`, `C`, `U`), both paths,
both modes (`EntryMode`) and both object ids. A work tree side has the id
of its contents in blob form when the file was read while building the
diff (every changed work tree file is), as `git diff` shows it on the
`index` line.

## Hunks, lazily

```rust,no_run
# fn main() -> rgit::Result<()> {
use rgit::{DiffOptions, LineOrigin};

let repo = rgit::Repository::open(".")?;
let diff = repo.diff(DiffOptions::index_to_work_tree().context_lines(1))?;
for entry in diff.entries() {
    // The contents are read and diffed here, one entry at a time.
    let patch = diff.patch(entry)?;
    if patch.is_binary() {
        println!("{}: binary", entry.new_path());
        continue;
    }
    for hunk in patch.hunks() {
        println!(
            "{} @@ -{},{} +{},{} @@ {}",
            entry.new_path(),
            hunk.old_start(),
            hunk.old_lines(),
            hunk.new_start(),
            hunk.new_lines(),
            hunk.heading()
        );
        for line in hunk.lines() {
            let sign = match line.origin {
                LineOrigin::Addition => '+',
                LineOrigin::Deletion => '-',
                _ => ' ',
            };
            println!("{sign}{}", line.content);
        }
    }
}
# Ok(())
# }
```

`Patch::as_bytes` is the text of one file's patch (headers included);
hunks and lines borrow from it.

## The whole patch

```rust,no_run
# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open(".")?;
let a = repo.rev_parse("HEAD~1")?;
let b = repo.rev_parse("HEAD")?;
let diff = repo.diff(rgit::DiffOptions::tree_to_tree(Some(a), Some(b)))?;
diff.write_patch(&mut std::io::stdout().lock())?;
# Ok(())
# }
```

The patch is written one file at a time into the `Write` given; only the
contents of one pair are in memory at once (and the work tree files that
were read while building the diff).

## Statistics

```rust,no_run
# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open(".")?;
let diff = repo.diff(rgit::DiffOptions::index_to_work_tree())?;
for entry in diff.entries() {
    if let Some(s) = diff.file_stats(entry)? {
        if s.binary {
            println!("-\t-\t{}", entry.new_path());
        } else {
            println!("{}\t{}\t{}", s.insertions, s.deletions, entry.new_path());
        }
    }
}
// " 3 files changed, 10 insertions(+), 2 deletions(-)"
println!("{}", diff.stats()?);
# Ok(())
# }
```

`file_stats` gives what `--numstat` counts, `stats` the totals of
`--shortstat` (its `Display` is git's line).

## The other formats

```rust,no_run
# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open(".")?;
let a = repo.rev_parse("HEAD~1")?;
let b = repo.rev_parse("HEAD")?;
let diff = repo.diff(rgit::DiffOptions::tree_to_tree(Some(a), Some(b)))?;
let mut out = std::io::stdout().lock();
// git diff --stat=100
diff.write_stat(&mut out, &rgit::StatOptions { width: 100, ..Default::default() })?;
diff.write_summary(&mut out)?; // --summary
diff.write_numstat(&mut out)?; // --numstat
diff.write_name_only(&mut out)?; // --name-only
diff.write_name_status(&mut out)?; // --name-status
diff.write_raw(&mut out)?; // --raw
# Ok(())
# }
```

Each writer prints what `git diff` prints with that option, byte for
byte (the command line uses the same code in `rgit_porcelain::diff`).
`StatOptions` has git's `--stat` layout parameters; the width defaults to
80 (git takes the terminal's), the name and graph widths to
`diff.statNameWidth` / `diff.statGraphWidth`. `nul_terminated(true)` is
`-z` for the path lists, `abbrev(n)` is `--abbrev=<n>`.

## Dirstat and compact summary

`write_dirstat` prints `git diff --dirstat`: the share of the changes per
directory. `DirstatOptions` takes git's parameters, either from
`diff.dirstat` or as the `--dirstat=<list>` text; `StatOptions` has
`compact_summary` for `--stat --compact-summary`:

```rust,no_run
# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open(".")?;
let diff = repo.diff(rgit::DiffOptions::index_to_work_tree())?;
let mut out = std::io::stdout().lock();
// git diff --dirstat=lines,cumulative,10
let dirstat = rgit::DirstatOptions::from_config(&repo)?.parse("lines,cumulative,10")?;
diff.write_dirstat(&mut out, &dirstat)?;
// git diff --stat --compact-summary
let stat = rgit::StatOptions { compact_summary: true, ..Default::default() };
diff.write_stat(&mut out, &stat)?;
# Ok(())
# }
```

## Colours

`color(true)` makes `write_patch` (also word diffs) and the `write_stat`
graph print what `git diff --color=always` prints: the slots of
`color.diff.<slot>` (git's defaults otherwise) and whitespace errors
(`core.whitespace`, the `whitespace` attribute) highlighted on the lines
`diff.wsErrorHighlight` names. Whether to colour at all (`color.ui`, a
terminal) is the caller's decision. The combined diffs of conflicts are
coloured as git colours them: whole lines, without whitespace errors.

```rust,no_run
# fn main() -> rgit::Result<()> {
use std::io::IsTerminal;

let repo = rgit::Repository::open(".")?;
let tty = std::io::stdout().is_terminal();
let diff = repo.diff(rgit::DiffOptions::index_to_work_tree().color(tty))?;
diff.write_patch(&mut std::io::stdout().lock())?;
# Ok(())
# }
```

### Moved lines

`color_moved(ColorMoved::...)` is `--color-moved=<mode>`: lines removed in
one place and added in another, across all files of `write_patch`, get the
`color.diff.oldMoved*`/`newMoved*` slots. `Plain` marks every such line,
`Blocks` runs of at least 20 alphanumeric characters, `Zebra` (git's
`default`) alternates the colours of adjacent blocks and `DimmedZebra`
dims their inner lines. `color_moved_ws(ColorMovedWs::...)` is
`--color-moved-ws`: the whitespace ignored when lines are compared, or
`allow_indentation_change` for blocks indented differently where they were
added. Both default to `diff.colorMoved` and `diff.colorMovedWS`; a value
git rejects is `Error::Config`, `allow_indentation_change` with another
mode `Error::InvalidArgument`. With moved lines `write_patch` writes
everything at the end, once all patches are known.

```rust,no_run
# fn main() -> rgit::Result<()> {
use rgit::{ColorMoved, ColorMovedWs, DiffOptions};

let repo = rgit::Repository::open(".")?;
let options = DiffOptions::tree_to_index(repo.rev_parse("HEAD")?)
    .color(true)
    .color_moved(ColorMoved::DimmedZebra)
    .color_moved_ws(ColorMovedWs::new().allow_indentation_change(true));
repo.diff(options)?.write_patch(&mut std::io::stdout().lock())?;
# Ok(())
# }
```

## Selecting and ordering pairs

The pickaxe, `--diff-filter`, break detection, `--relative`, `-R` and the
order file run as in `git diff` (the command line's
`rgit_porcelain::diff::core::transform` and `diff::order`):

```rust,no_run
# fn main() -> rgit::Result<()> {
use rgit::DiffOptions;

let repo = rgit::Repository::open(".")?;
let a = repo.rev_parse("HEAD~5")?;
let b = repo.rev_parse("HEAD")?;
let range = || DiffOptions::tree_to_tree(Some(a), Some(b));
// git diff -S'fn parse' HEAD~5 HEAD: pairs where the count changed
let found = repo.diff(range().pickaxe("fn parse"))?;
// git diff -G'unsafe' --pickaxe-all: all pairs when one matches
let all = repo.diff(range().pickaxe_grep("unsafe").pickaxe_all(true))?;
// git diff --diff-filter=AD -B --relative=src -R -O order.txt
let shaped = repo.diff(
    range()
        .diff_filter("AD")
        .break_rewrites(50, 60)
        .relative("src")
        .reverse(true)
        .order_file("order.txt"),
)?;
# let _ = (found, all, shaped);
# Ok(())
# }
```

`find_object(id)` is `--find-object`. Without `order_file`, `diff.orderFile`
applies (`/dev/null` turns it off). A pickaxe that does not compile, an
unknown filter letter, pickaxes that exclude each other and an order file
that cannot be read are `Error::InvalidArgument` from `Repository::diff`.

## Diff drivers and word diff

The `diff` attribute (gitattributes(5)) applies as in `git diff`: `-diff`
and `diff.<driver>.binary` make a file binary, `diff.<driver>.textconv`
filters both sides before the patch is written (`textconv(false)` is
`--no-textconv`; statistics always count the stored contents),
`diff.<driver>.xfuncname` / `funcname` and the built-in drivers choose the
hunk headers, `diff.<driver>.algorithm` the line diff.
`word_diff(WordDiff::Plain)` writes patches as `--word-diff=plain` does,
with `diff.wordRegex`, the driver's `wordRegex` or `word_regex(...)`.

With `diff.<driver>.cachetextconv` the textconv output of blobs is kept in
`refs/notes/textconv/<driver>` as git keeps it: read when the cache was
made by the same command, and every new conversion added (a new commit of
the ref, reflog `update notes cache`). Files above `core.bigFileThreshold`
are binary and not read for patches, unless `text(true)` or
`binary_patch(true)` asks for the contents.

## External diff programs

`external_diff(true)` (`--ext-diff`) lets `write_patch` run the programs
git would run: the `command` of the path's diff driver, else
`GIT_EXTERNAL_DIFF` of the handle's environment, else `diff.external`.
The program gets git's seven arguments (plus the new name and the extended
header of a rename), runs at the top of the work tree, and what it prints
goes into the writer. Like git, a side whose file in the work tree has its
contents (its index entry matches by stat data, in diffs that read the
index) is handed over as that file; other sides are temporary files. The
program runs with the handle's environment (`OpenOptions::environment`).
It is off by default: the library starts no programs unless asked.

```rust,no_run
# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open(".")?;
let options = rgit::DiffOptions::index_to_work_tree().external_diff(true);
let mut out = Vec::new();
repo.diff(options)?.write_patch(&mut out)?;
# Ok(())
# }
```

A program that cannot run or exits with a code other than 0 (1 is fine
with `trustExitCode`) is `Error::Conversion` (`external diff died,
stopping at <path>`).

## Submodules and the index

Submodules are compared as `git diff` compares them: a submodule counts as
modified when another commit is checked out in it, or (unless ignored)
when its work tree has changes or untracked files (`-dirty`).
`ignore_submodules(IgnoreSubmodules::...)` is `--ignore-submodules`;
without it `submodule.<name>.ignore` (configuration, then `.gitmodules`)
and `diff.ignoreSubmodules` apply.

`refresh_index(true)` updates the cached stat data of unchanged files in
the index first, as `git diff` does, so later comparisons need not read
them again; it takes the index lock, and a held lock or a bare repository
only skips the refresh.

## Conflicts

In `index_to_work_tree` an unmerged path is an `Unmerged` entry followed
by "ours" against the work tree. `write_patch` (and `patch` of the
`Unmerged` entry) shows it as `git diff` does: the combined diff of stages
2 and 3 with the work tree file (`diff --cc`), first, when the file
differs from both, with the configured prefixes and coloured with
`color(true)`.

## Options

| Setter | `git diff` option | Default |
|---|---|---|
| `pathspec([...])` | `-- <pathspec>...` (top-relative, with magic) | everything |
| `renames(bool)` | `-M` / `--no-renames` | `diff.renames` (on) |
| `copies(bool)` | `-C` | off |
| `rename_threshold(percent)` | `-M<n>%` | 50 |
| `rename_limit(n)` | `-l<n>` | `diff.renameLimit` (1000) |
| `context_lines(n)` | `-U<n>` | `diff.context` (3) |
| `interhunk_context(n)` | `--inter-hunk-context` | `diff.interHunkContext` (0) |
| `algorithm(DiffAlgorithm::...)` | `--diff-algorithm`, `--minimal` | `diff.algorithm` (Myers) |
| `indent_heuristic(bool)` | `--[no-]indent-heuristic` | `diff.indentHeuristic` (on) |
| `ignore_all_space(bool)` | `-w` | off |
| `ignore_whitespace_change(bool)` | `-b` | off |
| `ignore_space_at_eol(bool)` | `--ignore-space-at-eol` | off |
| `ignore_cr_at_eol(bool)` | `--ignore-cr-at-eol` | off |
| `ignore_blank_lines(bool)` | `--ignore-blank-lines` | off |
| `text(bool)` | `-a` | off |
| `binary_patch(bool)` | `--binary` | off |
| `full_index(bool)` | `--full-index` | `core.abbrev` |
| `prefixes(old, new)` | `--src-prefix`, `--dst-prefix` | `a/`, `b/` (`diff.noprefix`, `diff.srcPrefix`, `diff.dstPrefix`, `diff.mnemonicPrefix`) |
| `textconv(bool)` | `--[no-]textconv` | on |
| `abbrev(n)` | `--abbrev=<n>` | `core.abbrev` |
| `nul_terminated(bool)` | `-z` | off |
| `word_diff(WordDiff::...)` | `--word-diff=<mode>` | off |
| `word_regex(pattern)` | `--word-diff-regex` | `diff.wordRegex` |
| `color(bool)` | `--color=always` | off |
| `color_moved(ColorMoved)` | `--color-moved[=<mode>]` | `diff.colorMoved`, else no |
| `color_moved_ws(ColorMovedWs)` | `--color-moved-ws=<modes>` | `diff.colorMovedWS`, else none |
| `pickaxe(s)`, `pickaxe_regex(re)`, `pickaxe_grep(re)` | `-S`, `-S --pickaxe-regex`, `-G` | none |
| `pickaxe_all(bool)`, `pickaxe_ignore_case(bool)` | `--pickaxe-all`, `-i` (log) | off |
| `find_object(id)` | `--find-object` | none |
| `diff_filter(letters)` | `--diff-filter` | all |
| `break_rewrites(n, m)` | `-B<n>/<m>` | off |
| `relative(dir)` | `--relative=<dir>` | off |
| `reverse(bool)` | `-R` | off |
| `order_file(path)` | `-O<orderfile>` | `diff.orderFile` |
| `ignore_submodules(IgnoreSubmodules::...)` | `--ignore-submodules` | `submodule.<name>.ignore`, `diff.ignoreSubmodules` |
| `external_diff(bool)` | `--ext-diff` | off (git: on) |
| `refresh_index(bool)` | (git refreshes) | off |
| `cancel(Cancel)` | | |

## Not yet

Nothing: everything `git diff` offers for a library is there.
