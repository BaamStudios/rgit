# Searching file contents (grep)

This page shows how to search the files of a repository with the `rgit`
facade, like `git grep` (ADR 0005, step 6, #728). The command line runs
the same search code (`rgit_porcelain::grep`); only the printing is its
own.

## Search the work tree

`Repository::grep` takes a `GrepOptions` and returns an iterator of the
files with matches, in the order git prints them. Each `GrepFile` has its
path (relative to the top of the work tree) and its selected lines with
their numbers. Files are read and searched one at a time as the iterator
is advanced; nothing is collected up front.

```rust,no_run
fn main() -> rgit::Result<()> {
    let repo = rgit::Repository::open(".")?;
    for file in repo.grep(rgit::GrepOptions::new().pattern("TODO"))? {
        let file = file?;
        for line in file.lines() {
            println!("{}:{}:{}", file.path(), line.number(), line.text());
        }
    }
    Ok(())
}
```

By default the tracked files of the work tree are searched as they are on
disk; files marked assume-unchanged or skip-worktree are read from the
index. Untracked files, symbolic links and submodules are not searched.

## Other sources and paths

`GrepSource::Index` searches the staged blobs (`git grep --cached`),
`GrepSource::Tree(rev)` the files of a commit, tag or tree
(`git grep <rev>`; paths come without git's `<rev>:` prefix). `path`
limits the search to pathspecs, with git's magic:

```rust,no_run
use rgit::{GrepOptions, GrepSource};

fn main() -> rgit::Result<()> {
    let repo = rgit::Repository::open(".")?;
    let options = GrepOptions::new()
        .pattern("unsafe")
        .source(GrepSource::Tree("v1.0".into()))
        .path("src")
        .path(":(exclude)src/vendor");
    let files: Vec<_> = repo
        .grep(options.files_with_matches(true))?
        .map(|f| f.map(|f| f.path().to_owned()))
        .collect::<rgit::Result<_>>()?;
    println!("{files:?}");
    Ok(())
}
```

## Patterns

Patterns are POSIX basic regular expressions by default, as in git;
`syntax` switches to extended (`-E`), fixed strings (`-F`) or Perl-like
expressions (`-P`). `ignore_case` (`-i`), `word` (`-w`) and `invert`
(`-v`) work as on the command line. Several patterns are alternatives;
`and`, `negate` (`--not`), `group_start` and `group_end` build git's boolean
expressions, and `all_match` asks that every alternative matches
somewhere in the file:

```rust,no_run
use rgit::{GrepOptions, PatternSyntax};

fn main() -> rgit::Result<()> {
    let repo = rgit::Repository::open(".")?;
    // git grep -E -e 'fn [a-z_]+' --and --not -e '^\s*//'
    let options = GrepOptions::new()
        .syntax(PatternSyntax::Extended)
        .pattern("fn [a-z_]+")
        .and()
        .negate()
        .pattern(r"^\s*//");
    let count: usize = repo
        .grep(options)?
        .map(|f| f.map(|f| f.match_count()))
        .sum::<rgit::Result<usize>>()?;
    println!("{count} lines");
    Ok(())
}
```

A pattern that does not compile, or an incomplete expression, is an
`Error::InvalidArgument` with git's message (`command line, '(': ...`).
Patterns match bytes unless the locale of the repository's environment
(`LC_ALL`, `LC_CTYPE`, `LANG`) is UTF-8, as in git.

## Context, columns, counts

`context`, `before_context` and `after_context` add lines around the
selected ones (`-C`, `-B`, `-A`); `GrepLine::is_context` tells them
apart. `GrepLine::column` is the byte column of the first match
(`--column`). `max_count` limits the selected lines per file (`-m`),
`GrepFile::match_count` is what `git grep -c` prints, and
`files_with_matches` stops each file at its first match (`-l`).

A binary file (a NUL in its first 8000 bytes, or as its `diff` attribute
says) is handed out with `is_binary()` and no lines, where git prints
`Binary file <path> matches`; `text(true)` treats every file as text
(`-a`).

## Cancelling

`cancel` takes a `rgit::Cancel`; the iterator then returns
`Error::Cancelled` before the next file and ends.

## Not in the library yet

The command line also has `--untracked`, `--no-index`,
`--recurse-submodules`, `--textconv`, function context (`-p`, `-W`),
`--max-depth`, `-O` and the `grep.*` settings. The search code for them is
shared already (`rgit_porcelain::grep`); the facade does not offer them
yet.
