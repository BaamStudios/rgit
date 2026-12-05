# History: path limiting, filters, merge bases, describe, blame

This page shows how to ask the history questions beyond a plain log with
the `rgit` facade (ADR 0005, step 6, #728). The plain walk is in
[Getting started](getting-started.md). Every call takes `&self`, so one
`Repository` can serve several threads.

## The commits that changed a path

`LogOptions::path` limits the log to commits that change a path, like
`git log -- <path>`. Paths are pathspecs relative to the top of the work
tree. git's magic works too, for example `:(glob)src/**/*.rs`. Several
calls add alternatives.

```rust,no_run
fn main() -> rgit::Result<()> {
    let repo = rgit::Repository::open(".")?;
    let options = rgit::LogOptions::new().path("src/lib.rs").path("Cargo.toml");
    for commit in repo.log(options)? {
        let commit = commit?;
        println!("{:.7} {}", commit.id, commit.summary());
    }
    Ok(())
}
```

The history is simplified the way git does it by default: a commit that
leaves the paths as they were in its parent is not shown. At a merge, the
walk follows only a parent the merge took the paths from unchanged, if
there is one. To see every side branch that touched the paths, use
`.full_history(true)` (`--full-history`).

Revision options combine with path limiting as they do on the command
line, for example `.rev("v1.0..main").path("docs")`.

## Searching messages and people

`grep`, `author` and `committer` select commits by text (`--grep`,
`--author`, `--committer`):

```rust,no_run
fn main() -> rgit::Result<()> {
    let repo = rgit::Repository::open(".")?;
    use rgit::{LogOptions, PatternSyntax};

    let fixes = LogOptions::new()
        .grep("^fix")
        .grep("#[0-9]+")
        .all_match(true)                       // both patterns must match
        .author("@example\\.com>")
        .pattern_syntax(PatternSyntax::Extended)
        .ignore_case(true);
    for commit in repo.log(fixes)? {
        println!("{}", commit?.summary());
    }
    Ok(())
}
```

- `grep` matches lines of the message. Several patterns are
  alternatives; with `all_match(true)` every pattern must match.
  `invert_grep(true)` keeps the commits that match none of them.
- `author` and `committer` match the `Name <email>` of the header.
  Several patterns of one kind are alternatives, and each kind given
  must match.
- Patterns are POSIX basic regular expressions by default, like in git.
  `PatternSyntax::Extended`, `Fixed` and `Perl` correspond to `-E`, `-F`
  and `-P`.

A pattern that does not compile gives `Error::InvalidArgument` with
git's message. The text filters apply before `skip` and `max_count`, as
in git.

## Merge bases and ancestry

```rust,no_run
fn main() -> rgit::Result<()> {
    let repo = rgit::Repository::open(".")?;
    let main = repo.rev_parse("main")?;
    let topic = repo.rev_parse("topic")?;

    // git merge-base main topic
    let base = repo.merge_base(&main, &topic)?;          // None: unrelated

    // git merge-base --all main topic other (criss-cross merges have several)
    let other = repo.rev_parse("other")?;
    let bases = repo.merge_bases(&main, &[topic, other])?;

    // git merge-base --is-ancestor topic main
    let merged = repo.is_ancestor(&topic, &main)?;
    Ok(())
}
```

Tags are peeled to their commits. An object that is not a commit gives
`Error::Corrupt`, and a missing one gives `Error::ObjectNotFound`.

## Naming a commit after a tag

`describe` works like `git describe`. Its `Display` prints exactly what
git prints:

```rust,no_run
fn main() -> rgit::Result<()> {
    let repo = rgit::Repository::open(".")?;
    use rgit::DescribeOptions;

    let version = repo.describe(DescribeOptions::new().tags(true).always(true))?;
    println!("built from {version}");             // v1.2-3-gabc1234
    if let Some(tag) = &version.name {
        println!("{} commits after {tag}", version.depth);
    }

    let release = repo.describe(
        DescribeOptions::new()
            .rev("main")
            .matching("v[0-9]*")
            .exclude("*-rc*")
            .abbrev(12),
    )?;
    Ok(())
}
```

When no name fits, you get `Error::NoName` with git's message, for
example `No tags can describe '<id>'.`. A tag whose own name differs from
its reference adds git's warning to `Repository::take_diagnostics`.
`--contains`, `--dirty`, `--broken` and blobs are not part of the
library call yet.

## Blame

```rust,no_run
fn main() -> rgit::Result<()> {
    let repo = rgit::Repository::open(".")?;
    use rgit::BlameOptions;

    let blame = repo.blame("src/lib.rs", BlameOptions::new().lines(10, 40))?;
    for line in blame.lines() {
        let hunk = line.hunk;
        print!(
            "{}{:.8} {}:{} {}",
            if hunk.boundary { "^" } else { " " },
            hunk.commit,
            hunk.orig_path,
            line.orig_line,
            line.text,
        );
    }
    // Or one entry per run of lines from the same commit:
    for hunk in blame.hunks() {
        println!("{} lines from {}", hunk.lines, hunk.commit);
    }
    Ok(())
}
```

The computation is the same as for `rgit blame`: renames are followed,
`detect_moves(true)` and `detect_copies(1..=3)` correspond to `-M` and
`-C`, `ignore_rev(id)` to `--ignore-rev`, `ignore_whitespace(true)` to
`-w`, and `first_parent(true)` to `--first-parent`. Without
`show_root(true)` (or `blame.showRoot`), root commits are boundaries, as
in git. `diff.algorithm` and `diff.indentHeuristic` are read from the
configuration.

The library blames a committed version (`rev`, default `HEAD`). It does
not support the work tree version, textconv filters, `--reverse`,
`--since` or `blame.ignoreRevsFile` yet.

## Performance notes

- Path limiting compares the trees of a commit and its parent only in
  the directories the pathspec can match. Root trees are taken from the
  commits the walk has already read. The changed-path Bloom filters of
  the commit-graph are not used by the library yet. They come with the
  commit-graph support of the facade's log (#723, #953). Until then,
  `rgit log -- <path>` can be faster on repositories with a commit-graph.
- The text filters read the raw commit a second time per commit (it
  usually comes from the object cache). The commit is read once when the
  log parses commits only once.
- `blame` keeps one copy of each version of the file it looks at, as the
  command does. The result owns the final content and one entry per hunk.
