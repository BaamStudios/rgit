# Merge, cherry-pick, revert and rebase

The facade combines histories with the `ort` strategy of git (step 9,
#731). Every operation leaves the repository in the state git would leave:
the same commits (same ids for the same identities and dates), the same
index, the same files and the same state files below `.git`. So an
operation the library started can be finished with `git` or `rgit`, and the
other way round.

Conflicts are an outcome, not an error. An operation that stops returns the
conflicted paths; the caller resolves them, adds the results to the index
and calls `continue_operation`, or calls `skip_operation` or
`abort_operation`.

The library never opens an editor and runs no hooks: the messages it
commits are the ones git would put in the editor, with the comment lines
stripped.

## In memory: `merge_trees`

```rust,no_run
# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open(".")?;
let base = repo.rev_parse("main~3")?;
let ours = repo.rev_parse("main")?;
let theirs = repo.rev_parse("topic")?;
let merged = repo.merge_trees(base, ours, theirs, &rgit::MergeOptions::new())?;
if merged.is_clean() {
    println!("merged tree {}", merged.tree);
} else {
    for c in &merged.conflicts {
        println!("conflict in {}", c.path);
    }
}
# Ok(())
# }
```

`merge_trees` takes trees or commits (or anything that peels to a tree),
writes the merged tree and the blobs with conflict markers to the object
database and touches nothing else: no index, no work tree, no references.
It is `git merge-tree --write-tree` with an explicit base. The conflict
markers are labelled with `MergeOptions::labels`.

## `merge`

```rust,no_run
# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open(".")?;
match repo.merge("topic", &rgit::MergeOptions::new())? {
    rgit::MergeOutcome::UpToDate => println!("Already up to date."),
    rgit::MergeOutcome::FastForward { to, .. } => println!("now at {to}"),
    rgit::MergeOutcome::Merged { commit } => println!("merge commit {commit}"),
    rgit::MergeOutcome::Conflicts { conflicts } => {
        println!("{} conflicts; resolve, add, continue_operation()", conflicts.len());
    }
    other => println!("{other:?}"),
}
# Ok(())
# }
```

| `MergeOptions` | git |
|---|---|
| `strategy_option("ours")` and the other `ort` options | `-X<option>` |
| `fast_forward(FastForward::Only)` / `Never` | `--ff-only` / `--no-ff` |
| `commit(false)` | `--no-commit` (outcome `Staged`, `MERGE_HEAD` stays) |
| `squash(true)` | `--squash` (outcome `Staged`, `SQUASH_MSG`) |
| `message(..)` | `-m` |
| `allow_unrelated_histories(true)` | `--allow-unrelated-histories` |

The default message is git's ("Merge branch 'topic'", "Merge tag ..",
"Merge commit ..", with "into <branch>" as git adds it). Local changes that
the merge would overwrite stop it before anything changes
(`Error::Conflict` with the paths).

## `cherry_pick` and `revert`

```rust,no_run
# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open(".")?;
let fixes = [repo.rev_parse("topic~1")?, repo.rev_parse("topic")?];
let outcome = repo.cherry_pick(&fixes, &rgit::PickOptions::new().record_origin(true))?;
if let rgit::SequenceOutcome::Conflicts { commit, conflicts } = outcome {
    println!("{commit} stopped with {} conflicts", conflicts.len());
}
# Ok(())
# }
```

One commit writes `CHERRY_PICK_HEAD` / `REVERT_HEAD` and `MERGE_MSG` when it
stops; several commits are a sequence in `.git/sequencer` (`todo`, `head`,
`opts`, `abort-safety`), as with git. `PickOptions` has `mainline` (`-m`),
`commit(false)` (`--no-commit`), `record_origin` (`-x`), `allow_empty` and
`strategy_option`. A change that turns out empty stops with
`SequenceOutcome::Empty` unless `allow_empty` is set.

## `rebase`

```rust,no_run
# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open(".")?;
let outcome = repo.rebase(&rgit::RebaseOptions::new("main"))?;
println!("{outcome:?}");
# Ok(())
# }
```

A non-interactive rebase with the merge back end: the commits of the branch
that are not in the upstream (merge commits and empty commits left out) are
replayed in `.git/rebase-merge` onto the upstream or `RebaseOptions::onto`;
commits that become empty are dropped. Reflog entries are git's
(`rebase (start)`, `rebase (pick)`, `rebase (finish)`).

## Going on

| Call | git |
|---|---|
| `operation()` | which of `MERGE_HEAD`, `CHERRY_PICK_HEAD`, `REVERT_HEAD`, `.git/sequencer`, `.git/rebase-merge` is there |
| `continue_operation()` | `git merge --continue`, `git cherry-pick --continue`, `git revert --continue`, `git rebase --continue` (no editor) |
| `skip_operation()` | `--skip` of cherry-pick, revert and rebase |
| `abort_operation()` | `--abort` of all four |

## Not yet

- `merge` with several heads (octopus), and strategies other than `ort`.
- Merge drivers from `.gitattributes`, `merge.log`, tag messages in the
  default message.
- Rebase: interactive todo lists (only `pick` lines are run), the `apply`
  back end, `--fork-point`, skipping commits whose patch is already
  upstream, `--rebase-merges`, the `patch` file of a stopped pick.
- Sparse checkouts (`Error::Unsupported`).

The command line still runs its own loops for these operations; the pieces
both share (strategy options, conflict index, messages, state files) live
in `rgit-porcelain`.
