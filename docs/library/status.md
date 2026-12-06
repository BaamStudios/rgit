# Status

`Repository::status` answers what `git status` answers: what the next
commit would record, what is changed but not staged, what is not tracked,
how the branch relates to its upstream and which operation (merge, rebase,
...) is waiting to be finished. It returns data; rendering (`--short`,
`--porcelain`, the long format, colours) is up to the caller.

The computation is the one `rgit status` runs: `rgit_porcelain::status`
(ADR 0005, step 4, #726). The facade reads the objects and the work tree
for it and turns its result into the types below.

## The entries

```rust,no_run
use rgit::{Change, OpenOptions, State, StatusOptions};

fn main() -> rgit::Result<()> {
    let repo = OpenOptions::new().discover(".")?;
    let status = repo.status(StatusOptions::new())?;
    for entry in &status.entries {
        match entry.state {
            State::Tracked { index, worktree } => {
                // `index`: HEAD against the index (staged),
                // `worktree`: the index against the work tree.
                if index != Change::Unmodified {
                    println!("staged:   {}", entry.path);
                }
                if worktree != Change::Unmodified {
                    println!("unstaged: {}", entry.path);
                }
            }
            State::Conflicted(conflict) => println!("conflict: {} ({conflict:?})", entry.path),
            State::Untracked => println!("new:      {}", entry.path),
            _ => {}
        }
    }
    Ok(())
}
```

`entry.code()` gives the two letters of `git status --short` (`M `, ` M`,
`R `, `UU`, `??`, ...). The entries come in the order of the short format:
tracked and conflicted paths by name, then the untracked ones by name.
Paths are byte strings relative to the top of the work tree.

`StatusOptions::untracked_files` chooses which untracked files are listed
(`UntrackedFiles::No`, `Normal`: a new directory as one entry, `All`).

## Renames

Rename detection compares file contents, so it is off unless asked for:

```rust,no_run
use rgit::{Change, Renames, State, StatusOptions};

fn main() -> rgit::Result<()> {
    let repo = rgit::Repository::open(".")?;
    let status = repo.status(StatusOptions::new().renames(Renames::FromConfig))?;
    for entry in &status.entries {
        if let State::Tracked { index: Change::Renamed, .. } = entry.state {
            let from = entry.source.as_ref().expect("a rename has a source");
            println!("{} -> {} ({}% similar)", from.path, entry.path, from.similarity);
        }
    }
    Ok(())
}
```

- `Renames::Off` (default): a rename is a deletion and an addition, as
  `git status --no-renames` shows it.
- `Renames::FromConfig`: what `git status` does: `status.renames` (else
  `diff.renames`; `copies` also finds copies as `Change::Copied`) and
  `status.renameLimit` (else `diff.renameLimit`).
- `Renames::On`: always, like `git status -M`.

Staged renames and copies are on the index side, the old path in
`entry.source`. A file deleted in the work tree whose content reappears at
a path added with `git add --intent-to-add` is a rename on the work tree
side, the old path in `entry.worktree_source`.

## Branch and upstream

```rust,no_run
use rgit::{AheadBehind, StatusOptions};

fn main() -> rgit::Result<()> {
    let repo = rgit::Repository::open(".")?;
    let status = repo.status(StatusOptions::new())?;
    match status.upstream() {
        Some(up) => match up.ahead_behind {
            AheadBehind::Counts { ahead, behind } => {
                println!("{}: {ahead} ahead, {behind} behind", up.shorthand);
            }
            AheadBehind::Gone => println!("{} is gone", up.shorthand),
            _ => println!("differs from {}", up.shorthand),
        },
        None => println!("no upstream"),
    }
    Ok(())
}
```

The upstream comes from `branch.<name>.remote` and `branch.<name>.merge`,
mapped through the fetch refspecs of the remote. Counting walks the
history; `StatusOptions::ahead_behind(false)` only tells whether the
commits differ (`AheadBehind::Different`), like `--no-ahead-behind`.
`status.branch()` bundles `head` and the upstream.

## Operations in progress

```rust,no_run
use rgit::{InProgress, StatusOptions};

fn main() -> rgit::Result<()> {
    let repo = rgit::Repository::open(".")?;
    let status = repo.status(StatusOptions::new())?;
    for op in status.operations() {
        match op {
            InProgress::Merge => println!("merging"),
            InProgress::Rebase(r) => println!("rebasing onto {:?}, {} left", r.onto, r.todo.len()),
            InProgress::CherryPick { commit } => println!("cherry-picking {commit:?}"),
            InProgress::Revert { commit } => println!("reverting {commit:?}"),
            InProgress::ApplyMailbox { .. } => println!("am session"),
            InProgress::Bisect { start } => println!("bisecting from {start:?}"),
            _ => {}
        }
    }
    Ok(())
}
```

`status.operation()` is the first of them, the one the long `git status`
names first. A bisection can run alongside the others.

## Submodules

For a path whose index entry is a gitlink, `entry.submodule` tells what
changed inside it (`new_commits`, `modified`, `untracked`: the `S<c><m><u>`
field of `git status --porcelain=v2`). The submodule is opened with the
environment of the handle and its own status is taken.
`StatusOptions::ignore_submodules` limits that work like
`--ignore-submodules`: `Untracked`, `Dirty` (only the checked-out commit is
compared, nothing is opened) or `All`. Without it each submodule follows
its own setting, as in `git status`: `submodule.<name>.ignore` from the
configuration, else from `.gitmodules`, else `diff.ignoreSubmodules`.

```rust,no_run
# fn main() -> rgit::Result<()> {
use rgit::{IgnoreSubmodules, StatusOptions};

let repo = rgit::Repository::open(".")?;
// git status --ignore-submodules=dirty
let status = repo.status(StatusOptions::new().ignore_submodules(IgnoreSubmodules::Dirty))?;
for entry in &status.entries {
    if let Some(sub) = entry.submodule {
        println!("{}: new commits {}", entry.path, sub.new_commits);
    }
}
# Ok(())
# }
```

## Cost

- The tree of `HEAD` is compared with the index directory by directory; a
  directory the cache tree of the index records as unchanged is not read,
  and only the paths that differ are collected. A clean path costs a
  comparison, not an allocation.
- The work tree comparison uses the cached file times of the index; only
  files they do not prove unchanged are read.
- Renames cost content comparisons of the added and deleted files only.
- Counting ahead/behind walks the history between the branch and its
  upstream.
- Each submodule costs a status of its own unless `ignore_submodules` says
  otherwise.

## Refreshing the index

By default the index file is only read. `git status` refreshes it as a
side effect: files whose stat data changed but whose contents did not get
their new stat data recorded, so the next comparison need not read them.
`StatusOptions::refresh_index(true)` does the same (under the index lock;
a held lock or a bare repository only skips it), and
`Repository::refresh_index` refreshes without a status:

```rust,no_run
# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open(".")?;
// `true` when the index file was written.
let written = repo.refresh_index()?;
let status = repo.status(rgit::StatusOptions::new().refresh_index(true))?;
# let _ = (written, status);
# Ok(())
# }
```

## Errors

`Error::BareRepository` without a work tree; `Error::Conversion` when a
`required` filter driver fails on a file that has to be read to be
compared; `Error::Config` for a rename setting that does not parse;
`Error::Corrupt` for a damaged index, tree or commit; `Error::Io` when a
tracked file cannot be examined; `Error::Cancelled` when the `Cancel` token
of `StatusOptions::cancel` fires.
