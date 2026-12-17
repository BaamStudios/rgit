# History: path limiting, filters, merge bases, describe, blame

This page shows how to ask the history questions beyond a plain log with
the `rgit-lib` facade (ADR 0005, step 6, #728). The plain walk is in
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

## The last commit of every entry of a directory

A file listing (the tree page of a forge) shows next to each entry the
commit that last changed it. `Repository::last_commits` answers for all
entries of a directory in one walk. The result for each entry is the
commit `git log -1 <commit> -- <dir>/<entry>` shows: history simplified
the default way, so at a merge only the first parent the entry is
unchanged from is followed.

```rust,no_run
use std::time::Duration;

fn main() -> rgit::Result<()> {
    let repo = rgit::Repository::open(".")?;
    let head = repo.rev_parse("HEAD")?;

    // "" or "/" is the root; the directory is looked up at `head`.
    let options = rgit::LastCommitOptions::new().time_budget(Duration::from_secs(2));
    let last = repo.last_commits(&head, "src", options)?;
    for entry in &last.entries {
        match entry.commit {
            Some(commit) => println!("{:.7} {}", commit, entry.name),
            None => println!("(not settled in time) {}", entry.name),
        }
    }
    if !last.complete {
        // Ask again with a larger budget, or show what there is.
    }
    Ok(())
}
```

The walk compares the tree of the directory with each parent once for
all entries still waiting for their commit; an equal tree id settles
them all without reading anything. With the changed-path Bloom filters
of the commit-graph (`git commit-graph write --changed-paths`) it skips
commits that did not touch the directory, or, for a few entries left,
the entries themselves, and it ends as soon as every entry has its
commit. When the time budget runs out the call returns what it has:
`complete` is `false` and the entries not found yet have `commit: None`.
A `Cancel` token stops it with `Error::Cancelled`. The call needs no
global state and starts no process, so it can run on a blocking thread
pool.

Names are matched literally (as `git --literal-pathspecs` does). Commits
with the same committer date are visited in the order the walk met them;
with clock skew between a commit and its parents the walk can visit a
commit again for entries that reached it late, which git's per-path walks
do not need. A directory that is not in the commit is
`Error::PathNotFound`.

`LastCommitOptions::names(["README.md", "src"])` restricts the answer to
the entries with these names (names that are not in the directory are
left out). The result has only these entries, in tree order, and the walk
ends as soon as all of them have their commit.

## The objects of a commit range and LFS pointers

`Repository::rev_list_objects(&[new], &[old])` lists what `git rev-list
--objects new ^old` lists: the commits of the range and the trees and
blobs they bring, each once, with the path where it was first met. It is
an iterator that reads trees as it goes. `Repository::lfs_pointers` gives
the blobs among them that are LFS pointer files (at most 1 KiB, the
`version https://git-lfs.github.com/spec/v1` line, `oid sha256:` and
`size`) with their path, blob id, the id of the large file and its size.

```rust,no_run
fn main() -> rgit::Result<()> {
    let repo = rgit::Repository::open(".")?;
    let old = repo.rev_parse("origin/main")?;
    let new = repo.rev_parse("HEAD")?;
    for object in repo.rev_list_objects(&[new], &[old])? {
        let object = object?;
        println!("{} {:?} {}", object.id, object.kind, object.path);
    }
    for pointer in repo.lfs_pointers(&[new], &[old])? {
        let pointer = pointer?;
        println!("{} {} {}", pointer.path, pointer.oid, pointer.size);
    }
    Ok(())
}
```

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
### Contained in, dirty work trees, blobs

`contains(true)` names the commit after a tag that contains it, as
`git describe --contains` does (`v1.3~2`); `tags`, `all`, `matching` and
`exclude` select the names. `dirty(mark)` describes `HEAD` and appends the
mark when the index or the work tree differs from it (the index is
refreshed first, as git does); `broken(mark)` also turns a work tree that
cannot be compared into a mark instead of an error. The mark is in
`Description::mark`. A blob (`rev` naming a blob) is described by the
newest commit whose tree has it, with its path in `Description::path`
(`v1.2-3-gabc1234:src/lib.rs`):

```rust,no_run
fn main() -> rgit::Result<()> {
    let repo = rgit::Repository::open(".")?;
    use rgit::DescribeOptions;

    // git describe --contains HEAD~3
    let after = repo.describe(DescribeOptions::new().rev("HEAD~3").contains(true))?;
    println!("first released in {after}");

    // git describe --tags --dirty --broken
    let build = repo.describe(DescribeOptions::new().tags(true).dirty("-dirty").broken("-broken"))?;
    if build.mark.is_some() {
        println!("{build}: local changes");
    }

    // git describe <blob>
    let blob = repo.rev_parse("HEAD:README.md")?;
    let found = repo.describe(DescribeOptions::new().rev(blob.to_hex()))?;
    println!("{found} ({:?})", found.path);
    Ok(())
}
```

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

By default the committed version (`rev`, default `HEAD`) is blamed.

### The work tree, other contents, reverse blame

`work_tree(true)` blames the file as it is in the work tree (`git blame
<file>`): lines not committed yet belong to the null object id
(`BlameHunk::is_uncommitted`), and merges in progress count their other
heads as parents. `contents(data)` blames given bytes the same way
(`--contents`). `reverse(start)` walks forward from `start` to `rev`
(`--reverse start..rev`) and gives each line the last commit in which it
still existed. `since(seconds)` and `exclude(rev)` make older commits and
the commits reachable from `rev` boundaries (`--since`, `^rev`).

`ignore_revs_file(path)` reads commits to ignore (`--ignore-revs-file`)
after the files of `blame.ignoreRevsFile`; an empty path forgets the files
named before it. The textconv filter of the file's diff driver runs on
each version unless `textconv(false)`.

```rust,no_run
fn main() -> rgit::Result<()> {
    let repo = rgit::Repository::open(".")?;
    use rgit::BlameOptions;

    // git blame --ignore-revs-file .git-blame-ignore-revs src/lib.rs
    let blame = repo.blame(
        "src/lib.rs",
        BlameOptions::new()
            .work_tree(true)
            .ignore_revs_file(".git-blame-ignore-revs"),
    )?;
    let mine = blame.hunks().iter().filter(|h| h.is_uncommitted()).count();
    println!("{mine} hunks not committed yet");

    // git blame --reverse v1.0..HEAD README.md
    let gone = repo.blame("README.md", BlameOptions::new().reverse("v1.0"))?;
    for hunk in gone.hunks() {
        println!("lines from {} lived until {}", hunk.final_start, hunk.commit);
    }
    Ok(())
}
```

## Performance notes

- Path limiting compares the trees of a commit and its parent only in
  the directories the pathspec can match. Root trees are taken from the
  commits the walk has already read. Before the trees are compared, the
  changed-path Bloom filters of the commit-graph are asked whether the
  path can have changed in the commit (`rgit_porcelain::bloom`, the code
  of `rgit log`); a "no" skips the comparison (#953).
- The text filters read the raw commit a second time per commit (it
  usually comes from the object cache). The commit is read once when the
  log parses commits only once.
- `blame` keeps one copy of each version of the file it looks at, as the
  command does. The result owns the final content and one entry per hunk.
