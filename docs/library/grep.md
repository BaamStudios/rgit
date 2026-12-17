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
index. Untracked files and submodules are searched on request (below);
symbolic links are not searched.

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

## Caps, a time budget and paging

For a forge that must answer in bounded time, `max_files(n)`,
`max_matches(n)`, `max_bytes(n)` and `time_budget(d)` end the search early.
Files come in path order, so the search can be continued: after the
iterator returned `None`, `GrepMatches::stopped()` says why it ended
(`None`: it went through all files) and `GrepMatches::cursor()` is the path
of the last file searched. Pass it to `resume_after` of the next call with
the same options. The caps are checked between files: the file at hand is
searched whole.

```rust,no_run
use rgit::{GrepOptions, GrepSource};

fn main() -> rgit::Result<()> {
    let repo = rgit::Repository::open(".")?;
    let mut cursor: Option<String> = None;
    loop {
        let mut options = GrepOptions::new()
            .pattern("TODO")
            .source(GrepSource::Tree("HEAD".into()))
            .path("src")
            .max_files(100);
        if let Some(c) = &cursor {
            options = options.resume_after(c);
        }
        let mut matches = repo.grep(options)?;
        for file in matches.by_ref() {
            println!("{}", file?.path());
        }
        match matches.stopped() {
            Some(_) => cursor = matches.cursor().map(|c| c.to_string()),
            None => break,
        }
    }
    Ok(())
}
```

## Untracked files and plain directories

`untracked(true)` adds the untracked files of the work tree (`git grep
--untracked`), in path order among the tracked ones; ignored files stay
out unless `exclude_standard(false)` (`--no-exclude-standard`).
`GrepSource::Directory(dir)` searches the files below a directory without
an index, as `git grep --no-index` run there; attributes do not apply, and
`.gitignore` files only with `exclude_standard(true)`:

```rust,no_run
use rgit::{GrepOptions, GrepSource};

fn main() -> rgit::Result<()> {
    let repo = rgit::Repository::open(".")?;
    for file in repo.grep(GrepOptions::new().pattern("TODO").untracked(true))? {
        println!("{}", file?.path());
    }
    let notes = GrepSource::Directory("/tmp/notes".into());
    for file in repo.grep(GrepOptions::new().pattern("TODO").source(notes))? {
        println!("notes/{}", file?.path());
    }
    Ok(())
}
```

## Submodules, depth, textconv

`recurse_submodules(true)` (default `submodule.recurse`) also searches
the active, checked-out submodules: their work tree, their index with
`GrepSource::Index`, the commits a tree records with `GrepSource::Tree`.
Their paths are below the submodule's path. `max_depth(n)` is
`--max-depth`, and `textconv(true)` searches the output of the file's
`diff.<driver>.textconv` (`--textconv`):

```rust,no_run
use rgit::GrepOptions;

fn main() -> rgit::Result<()> {
    let repo = rgit::Repository::open(".")?;
    // git grep --recurse-submodules --max-depth 1 --textconv -e version -- docs
    let options = GrepOptions::new()
        .pattern("version")
        .recurse_submodules(true)
        .max_depth(1)
        .textconv(true)
        .path("docs");
    for file in repo.grep(options)? {
        println!("{}", file?.path());
    }
    Ok(())
}
```

## Function context

`show_function(true)` (`-p`) adds the function header before each group of
lines, `function_context(true)` (`-W`) the whole function.
`GrepLine::is_function` marks header lines (git's `=` separator). Headers
are recognised by the `funcname`/`xfuncname` of the file's diff driver,
else by git's default rule:

```rust,no_run
use rgit::GrepOptions;

fn main() -> rgit::Result<()> {
    let repo = rgit::Repository::open(".")?;
    for file in repo.grep(GrepOptions::new().pattern("unwrap()").show_function(true))? {
        let file = file?;
        for line in file.lines() {
            let sep = if line.is_function() { '=' } else if line.is_context() { '-' } else { ':' };
            println!("{}{sep}{}{sep}{}", file.path(), line.number(), line.text());
        }
    }
    Ok(())
}
```

## Opening the files (`-O`)

`Repository::grep_open_files` builds the command of `git grep -O[<pager>]`
for the files found: the given pager or the configured one, with a jump to
the pattern for `less` and `vi`. The caller runs it:

```rust,no_run
use rgit::GrepOptions;

fn main() -> rgit::Result<()> {
    let repo = rgit::Repository::open(".")?;
    let files = repo
        .grep(GrepOptions::new().pattern("FIXME").files_with_matches(true))?
        .map(|f| f.map(|f| f.path().to_owned()))
        .collect::<rgit::Result<Vec<_>>>()?;
    if let Some(mut pager) = repo.grep_open_files(Some("less"), &files, Some("FIXME")) {
        pager.status().expect("less runs");
    }
    Ok(())
}
```

## Settings

Without `syntax`, `grep.patternType` (or `grep.extendedRegexp`) chooses
the pattern syntax, as in git. `grep.lineNumber`, `grep.column` and
`grep.fullName` are about printing: the library always gives line numbers,
columns and paths from the top. `grep.threads` does not apply (the search
runs on the caller's thread), nor does `grep.fallbackToNoIndex` (a
`Repository` is always a repository; `GrepSource::Directory` is the
explicit form).
