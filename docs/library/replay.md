# Cherry-pick and rebase without a work tree

`cherry_pick_tree` and `replay` apply commits onto another commit as
three-way merges of trees, in memory. They need no work tree and no index
file, run no hooks and touch no reference: the only writes are objects
(merged blobs and trees, and for `replay` the new commits). They work in
bare repositories and are meant for servers that rebase or cherry-pick on
behalf of a user ("rebase this pull request", "backport this commit").
They are `Send`, hold no global state and are usable from `spawn_blocking`.

## One commit: `cherry_pick_tree`

```rust,no_run
# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open("project.git")?;
let commit = repo.rev_parse("topic")?;
let onto = repo.rev_parse("release")?;
let picked = repo.cherry_pick_tree(&commit, &onto, &rgit::PickTreeOptions::new())?;
if picked.is_clean() {
    println!("new tree {}", picked.tree);
} else {
    for c in &picked.conflicts {
        println!("conflict in {}", c.path);
    }
}
# Ok(())
# }
```

The merge is: base the first parent of `commit` (the empty tree for a root
commit), ours the tree of `onto`, theirs the tree of `commit`. For a merge
commit, `PickTreeOptions::mainline(n)` names the parent to use as the base
(`git cherry-pick -m n`); a merge commit without a mainline, a mainline the
commit does not have, and a mainline for a commit that is no merge are
`Error::InvalidArgument`. `strategy_option("theirs")` and the other
options of `MergeOptions::strategy_option` work as `-X` does.

Conflicts are an outcome. The returned tree then holds the conflict markers
exactly as `git cherry-pick` leaves them in the work tree: the labels are
`HEAD`, `<abbrev> (<subject>)` and `parent of <abbrev> (<subject>)`, and
`merge.conflictStyle` of the repository's configuration applies. The
abbreviation is the shortest unique one, at least 7 digits.

## Several commits: `replay`

```rust,no_run
# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open("project.git")?;
let onto = repo.rev_parse("main")?;
let commits: Vec<_> = repo
    .log(rgit::LogOptions::new().rev("main..topic").reverse(true).first_parent(true))?
    .map(|c| c.map(|c| c.id))
    .collect::<rgit::Result<_>>()?;
let committer = rgit::Signature::new("Rebase Bot", "bot@example.com")
    .with_time(rgit::Time { seconds: 1_800_000_000, offset_minutes: 0 });
let outcome = repo.replay(&commits, &onto, &rgit::ReplayOptions::new(committer))?;
match outcome.conflict {
    None => println!("new tip {}", outcome.tip), // move the branch there yourself
    Some(c) => println!("stopped at {}: {} conflicts", c.commit, c.conflicts.len()),
}
# Ok(())
# }
```

`commits` are given oldest first. Each one is picked onto the result of the
previous one and written with its author, author date, encoding and message
of the original, the committer and time of `ReplayOptions::new`, and the
previous result as its only parent. This is what `git rebase` writes, so
with the same identities and dates the commit ids are the same.

* A commit that **becomes** empty (its change is in the target already) is
  dropped, as `git rebase` does by default; `ReplayOptions::keep_empty(true)`
  keeps it (`--empty=keep`). A commit that was empty before is always kept.
* The replay stops at the first conflict. `ReplayOutcome::conflict` says
  which commit it was, with the conflict tree and the conflicts;
  `replayed` lists the commits handled before it (`Replayed::new` is `None`
  for a dropped one) and `tip` is the last commit written. The caller may
  resolve the conflict itself (for example with `tree_editor` and
  `commit_tree`) and replay the rest onto the result.
* No reference is updated. Moving the branch to `tip` (with a transaction
  or a compare-and-swap of the caller's choosing) is the caller's job.
* `ReplayOptions::cancel` is checked before every commit; a cancelled
  replay returns `Error::Cancelled` and leaves only unreferenced objects.

## What is not covered

`replay` is a plain `git rebase` of a linear list of commits. It does not do
`--autosquash`, `exec`, `--rebase-merges` (a merge commit in the list is an
error without a mainline), fork-point detection, rerere, notes copying,
signing, hooks, `--update-refs`, `--signoff` or date options, and it never
reuses an original commit by fast-forward (every commit is rewritten, as
with `git rebase --force-rebase`). It does not skip commits that are
patch-equivalent to commits of the target the way `git rebase` does before
it starts (`--reapply-cherry-picks`); those become empty and are dropped by
the rule above, which gives the same result when the tree matches. The
interactive and conflict-resolving rebase of a work tree is
`Repository::rebase` ([merge](merge.md)).
