# Stash

How to set local changes aside and bring them back with the `rgit`
library: `git stash push`, `list`, `apply`, `pop` and `drop` as calls on
an open [`Repository`](getting-started.md) (#729).

| Task | `git` | API |
|---|---|---|
| Save the changes | `git stash push` | `Repository::stash_push(StashOptions)` → `Option<ObjectId>` |
| List the entries | `git stash list` | `Repository::stashes()` → `Vec<Stash>` |
| Apply an entry | `git stash apply [--index] stash@{n}` | `Repository::stash_apply(n, StashApplyOptions)` → `StashOutcome` |
| Apply and drop | `git stash pop` | `Repository::stash_pop(n, StashApplyOptions)` |
| Drop an entry | `git stash drop stash@{n}` | `Repository::stash_drop(n)` → `ObjectId` |

## Saving

```rust,no_run
# fn main() -> rgit::Result<()> {
use rgit::StashOptions;

let repo = rgit::Repository::open("/path/to/checkout")?;
match repo.stash_push(StashOptions::new().message("before the upgrade"))? {
    Some(id) => println!("saved as {id}"),
    None => println!("No local changes to save"),
}
# Ok(())
# }
```

The entry is stored as git stores it, so `git stash` and the library
read each other's entries: a commit `W` with the work tree state, whose
parents are `HEAD` (`B`), a commit `I` of the index and, with untracked
files, a commit `U`; the entries are the reflog of `refs/stash`. With
the identity and clock of git the commits get git's ids. Without a
configured identity the commits are made by `git stash <git@stash>`,
as git does.

The options are those of `git stash push`:

| Option | `git` | Effect |
|---|---|---|
| `message(m)` | `-m m` | `On <branch>: m` instead of `WIP on <branch>: <commit> <subject>` |
| `keep_index(true)` | `--keep-index` | the staged changes stay in the index and the work tree |
| `include_untracked(true)` | `--include-untracked` | untracked (not ignored) files are saved and removed |
| `staged(true)` | `--staged` | only the staged changes are saved and removed |
| `paths([...])` | `-- <pathspec>` | only the changes below these paths |

After saving, the saved changes are removed with
[`restore`](index-and-commit.md#restoring-files) from `HEAD` (or, with
`keep_index`, from the saved index), and the saved untracked files are
deleted.

## Applying

```rust,no_run
# fn main() -> rgit::Result<()> {
use rgit::{StashApplyOptions, StashOutcome};

let repo = rgit::Repository::open("/path/to/checkout")?;
match repo.stash_pop(0, StashApplyOptions::new().index(true))? {
    StashOutcome::Applied => println!("back"),
    StashOutcome::Conflicts { conflicts } => {
        for c in conflicts {
            println!("CONFLICT in {} (the entry is kept)", c.path);
        }
    }
    _ => {}
}
# Ok(())
# }
```

The work tree state of the entry is merged into the current one with
the merge of [`merge`](merge.md) (`Updated upstream`, `Stashed changes`
and `Stash base` label the sides of conflicts), then the untracked
files come back. Without `index(true)` the index keeps its entries and
only files the stash added are staged; with it the stashed index is
merged into the current one too, and `Error::Conflict` ("Conflicts in
index. Try without --index.") refuses when that does not merge
cleanly. Conflicts leave the index unmerged and the files with
markers, like `git stash apply`; `stash_pop` then keeps the entry.

## Errors of this area

| Error | When |
|---|---|
| `Refused` | no commit yet; `staged` without staged changes; no stash entries; `refs/stash` cannot be updated |
| `InvalidArgument` | `staged` with `include_untracked`; an invalid pathspec |
| `RevisionNotFound` | `stash@{n}` does not exist |
| `Conflict` | unmerged paths; local changes the application would overwrite; a stashed untracked file exists; `--index` does not merge; `staged` for a path with unstaged changes too |
| `Locked` | another writer holds the index or `refs/stash` |

## How it is shared with the command line

The layout of an entry, its messages, reading (`parts`, `entries`,
`reflog_position`), storing and dropping, and the index after an
application without `--index` (`keep_new`) are `rgit_porcelain::stash`,
used by `rgit stash` and the library alike. `rgit stash` still builds
the trees and the work tree changes by running rgit's own plumbing
commands in child processes; the library does the same steps in its
process.

## Limits of this version

- No `--patch`, `--all` (ignored files), `show`, `branch`, `clear`,
  `create` or `store` calls yet; a stash is shown with the diff calls
  between `Stash::id`'s first parent and `Stash::id`.
- `staged(true)` refuses paths that have unstaged changes as well
  (`git stash --staged` keeps those by applying the reverse diff).
- A stashed untracked file that exists refuses the application before
  anything changes; git applies the tracked changes first and then
  fails.
- `i18n.commitEncoding` is not applied to the stash commits.
- No hooks run (`git stash` runs none of its own either, except
  `reference-transaction`, which the library does not run here).
