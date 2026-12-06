# Stash

How to set local changes aside and bring them back with the `rgit`
library: `git stash push`, `list`, `show`, `apply`, `pop`, `drop`,
`branch`, `clear`, `create` and `store` as calls on an open
[`Repository`](getting-started.md) (#729).

| Task | `git` | API |
|---|---|---|
| Save the changes | `git stash push` | `Repository::stash_push(StashOptions)` → `Option<ObjectId>` |
| List the entries | `git stash list` | `Repository::stashes()` → `Vec<Stash>` |
| Apply an entry | `git stash apply [--index] stash@{n}` | `Repository::stash_apply(n, StashApplyOptions)` → `StashOutcome` |
| Apply and drop | `git stash pop` | `Repository::stash_pop(n, StashApplyOptions)` |
| Drop an entry | `git stash drop stash@{n}` | `Repository::stash_drop(n)` → `ObjectId` |
| Show an entry | `git stash show [-u \| --only-untracked]` | `Repository::stash_show(n, StashShow)` → `Diff`; `write_stash_show(n, out)` |
| Branch from an entry | `git stash branch <name> stash@{n}` | `Repository::stash_branch(name, n)` → `StashOutcome` |
| Drop all entries | `git stash clear` | `Repository::stash_clear()` |
| Record without storing | `git stash create` | `Repository::stash_create(StashOptions)` → `Option<ObjectId>` |
| Store a recorded entry | `git stash store [-m m] <commit>` | `Repository::stash_store(id, Option<&str>)` |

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
as git does. `i18n.commitEncoding` names the encoding of the commits,
as with `git stash`.

The options are those of `git stash push`:

| Option | `git` | Effect |
|---|---|---|
| `message(m)` | `-m m` | `On <branch>: m` instead of `WIP on <branch>: <commit> <subject>` |
| `keep_index(true)` | `--keep-index` | the staged changes stay in the index and the work tree |
| `include_untracked(true)` | `--include-untracked` | untracked (not ignored) files are saved and removed |
| `include_ignored(true)` | `--all` | untracked files including the ignored ones are saved and removed |
| `staged(true)` | `--staged` | only the staged changes are saved and removed |
| `paths([...])` | `-- <pathspec>` | only the changes below these paths (`attr:` magic included) |
| `patch(select)` | `--patch` | only the hunks `select` picks |
| `run_hooks(true)` | | the `reference-transaction` hook runs for `refs/stash` |

After saving, the saved changes are removed as `git stash` removes
them: without paths with a hard [`reset`](index-and-commit.md) to
`HEAD` (then, with `keep_index`, the saved index is checked out again),
with paths with [`restore`](index-and-commit.md#restoring-files) of the
paths from `HEAD` (or the saved index); saved untracked files are
deleted. With `staged(true)` the staged changes are applied in reverse
to the work tree, so later changes to the same files stay; when they
overlap, the entry is stored but `Error::Conflict` ("Cannot remove
worktree changes") reports that the work tree is unchanged, as git
does.

### Picking hunks

`git stash -p` asks which hunks to stash. The library asks a callback:
`patch(select)` calls `select` for every hunk of the changes between
`HEAD` and the work tree of the tracked files, in path order;
`StashHunk::text` is the hunk from its `@@` line on (three lines of
context), `StashHunk::is_deletion` marks a deleted file. The entry's work
tree state is `HEAD` with the picked hunks; the picked hunks leave the
work tree and the rest stays. As with `--patch`, the index stays
(`keep_index(false)` resets it). Nothing picked is `Error::Refused` (`No
changes selected`) and changes nothing. Binary files and mode changes
are not offered. The hunks are `rgit_porcelain::stash::file_hunks` and
`apply_selected`.

```rust,no_run
# fn main() -> rgit::Result<()> {
use rgit::StashOptions;

let repo = rgit::Repository::open("/path/to/checkout")?;
// Set aside the debugging output, keep the rest of the work.
let options = StashOptions::new()
    .message("debug prints")
    .patch(|hunk| hunk.text().windows(5).any(|w| w == b"+dbg!"));
repo.stash_push(options)?;
# Ok(())
# }
```

`stash_create` records the same commits without storing the entry or
removing anything; `stash_store` stores such a commit (it must have at
least two parents, as a stash commit has).

## Showing

`stash_show` returns the [`Diff`](diff.md) of the commit `HEAD` was at
against the stashed work tree; with `StashShow::IncludeUntracked` the
untracked files of the entry count as added, with
`StashShow::OnlyUntracked` only they are shown:

```rust,no_run
# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open("/path/to/checkout")?;
let diff = repo.stash_show(0, rgit::StashShow::IncludeUntracked)?;
diff.write_stat(&mut std::io::stdout(), &Default::default())?;
# Ok(())
# }
```

The `diff.*` settings of the repository apply (`diff.context`,
`diff.algorithm`, `diff.renames`, ...). What `git stash show` prints
without options depends on `stash.showStat` (default true),
`stash.showPatch` (default false) and `stash.showIncludeUntracked`:
`stash_show_settings` reads them, and `write_stash_show` writes the entry
as git would (the summary, an empty line, the patch).

```rust,no_run
# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open("/path/to/checkout")?;
// Exactly what `git stash show` prints.
repo.write_stash_show(0, &mut std::io::stdout())?;
// Or choose the format yourself, with the configured files.
let settings = repo.stash_show_settings();
let diff = repo.stash_show(0, settings.show)?;
diff.write_name_only(&mut std::io::stdout())?;
# Ok(())
# }
```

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
markers, like `git stash apply`; `stash_pop` then keeps the entry. A
stashed untracked file that exists again does not stop the merge: the
tracked changes are applied, then `Error::Conflict` ("could not restore
untracked files from stash") names the files in the way, and the entry
stays. With rerere on (`rerere.enabled`), a conflicted application
records the preimages as `git stash` does (`Recorded preimage for
'<path>'` in the diagnostics, `Level::Info`). `stash_branch` creates the branch at the commit the entry was
made on, switches to it and pops the entry with its index.

## Errors of this area

| Error | When |
|---|---|
| `Refused` | no commit yet; `staged` without staged changes; no stash entries; `refs/stash` cannot be updated |
| `InvalidArgument` | `staged` with `include_untracked`/`include_ignored`; an invalid pathspec or one that matches no tracked file (without untracked files); `stash_store` of a commit that is not a stash |
| `RevisionNotFound` | `stash@{n}` does not exist |
| `Conflict` | unmerged paths; local changes the application would overwrite; a stashed untracked file exists; `--index` does not merge; `staged` changes that do not come out of the work tree |
| `Locked` | another writer holds the index or `refs/stash` |

## How it is shared with the command line

`rgit_porcelain::stash` holds the whole of `git stash push`, `create`
and `apply` as step sequences (`push`, `create`, `apply`) over the
traits `PushSteps` and `ApplySteps`, plus the layout of an entry, its
messages, reading (`parts`, `entries`, `reflog_position`), storing,
dropping, the reverse application of `--staged` (`unapply_staged`) and
the index after an application without `--index` (`keep_new`).
`rgit stash` implements the steps with its in-process commands and
prints what the steps say; the library implements them with its own
status, reset, restore and merge and turns what they say into errors
and diagnostics. Both run the steps in the same order.

## Limits of this version

- Only the update of `refs/stash` runs hooks (`reference-transaction`);
  `git stash` runs none of its own either.
