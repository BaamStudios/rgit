# Diff

`Repository::diff` compares two sides of a repository the way `git diff`
does and returns the changed paths as data. The hunks of a path are
computed when they are asked for, and `Diff::write_patch` writes exactly
what `git diff` prints (without colours). ADR 0005, step 5 (#727).

The machinery is the command line's: `rgit diff`, `diff-files`,
`diff-index` and `diff-tree` collect the changed paths with
`rgit_porcelain::diff::collect`, detect renames through
`rgit_porcelain::diff::core` and write patches with `rgit_diff`, and so
does the library.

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

## Diff drivers and word diff

The `diff` attribute (gitattributes(5)) applies as in `git diff`: `-diff`
and `diff.<driver>.binary` make a file binary, `diff.<driver>.textconv`
filters both sides before the patch is written (`textconv(false)` is
`--no-textconv`; statistics always count the stored contents),
`diff.<driver>.xfuncname` / `funcname` and the built-in drivers choose the
hunk headers, `diff.<driver>.algorithm` the line diff.
`word_diff(WordDiff::Plain)` writes patches as `--word-diff=plain` does,
with `diff.wordRegex`, the driver's `wordRegex` or `word_regex(...)`.

## Conflicts

In `index_to_work_tree` an unmerged path is an `Unmerged` entry followed
by "ours" against the work tree. `write_patch` (and `patch` of the
`Unmerged` entry) shows it as `git diff` does: the combined diff of stages
2 and 3 with the work tree file (`diff --cc`), first, when the file
differs from both.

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
| `cancel(Cancel)` | | |

## Not yet

- The textconv cache (`diff.<driver>.cachetextconv`, notes under
  `refs/notes/textconv/`) is neither read nor written; external diff
  programs (`diff.external`, `diff.<driver>.command`) are not run.
- `diff.ignoreSubmodules`/`submodule.<name>.ignore`, and modified or
  untracked content inside a submodule: a submodule counts as changed
  when another commit is checked out in it.
- Files above `core.bigFileThreshold` are read like other files.
- `--dirstat`, `--compact-summary`, colours, `-S`/`-G`,
  `--diff-filter`, `-B`, `--relative`, `-R` and orderfiles are command
  line features that still live in `rgit-cli`.
- The index is not refreshed (`git diff` writes refreshed stat data back).
