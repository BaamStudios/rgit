# Applying a patch to a tree

`Repository::apply_to_tree` (rgit-cove #72) applies a patch to a **tree**
in memory: what `git read-tree <tree>`, `git apply --cached` and `git
write-tree` do together, without an index file, a work tree, a lock or a
reference. It is the engine of [`Repository::apply`](apply.md) (parsing,
hunk matching, whitespace handling, the three-way fallback, git's
messages) run on an index that only exists in memory: the preimages come
from the base tree, the result blobs and trees go to the object database.
A bare repository is enough.

```rust,no_run
# fn main() -> rgit::Result<()> {
use rgit::{ApplyOptions, TreeApplyOutcome};

let repo = rgit::Repository::open(".")?;
let base = repo.rev_parse("HEAD^{tree}")?;
let patch = std::fs::read("fix.patch").unwrap();
match repo.apply_to_tree(Some(&base), &patch, &ApplyOptions::new().three_way(true))? {
    TreeApplyOutcome::Applied { tree, .. } => println!("new tree {tree}"),
    TreeApplyOutcome::Conflicted { conflicts, .. } => {
        for c in &conflicts {
            println!("{}: stages {:?} {:?} {:?}", c.path, c.base, c.ours, c.theirs);
        }
    }
    other => println!("{other:?}"),
}
# Ok(())
# }
```

`base` is a tree id (`None`: the empty tree). The call is synchronous and
`Send`; run it with `spawn_blocking` and stop it with
`ApplyOptions::cancel` (checked before the work and before the result is
written).

## The outcome

| `TreeApplyOutcome` | when | git |
|---|---|---|
| `Applied { tree, files, warnings, .. }` | every file applied (a three-way merge without conflicts counts) | `git apply --cached` exits with 0; `tree` is what `git write-tree` prints |
| `Rejected { tree, rejects, files, .. }` | with `reject(true)`: some hunks did not apply | `git apply --reject`; `rejects` is the content of the `.rej` files per file (`FileRejects { path, hunks }`) |
| `Conflicted { conflicts, files, .. }` | with `three_way(true)`: some file merged with conflicts | `git apply --3way --cached` exits with 1 and leaves index stages 1-3 |
| `Err(Error::Conflict { paths, .. })` | a file does not apply and `reject` is off | exit code 1, nothing written |

- **Atomic like git.** All files are checked before anything is written.
  A patch that does not apply, without `reject`, is an `Error::Conflict`
  with the failing paths and git's messages as diagnostics; no blob or
  tree is written for it.
- **`Rejected` differs from `git apply --cached --reject` on purpose.**
  git exits before it writes the index when a hunk is rejected, so
  `--cached --reject` leaves the index (and so the tree) as it was and
  only writes the `.rej` files. That is useless for a caller that wants
  to know what applied, so `tree` holds everything that did apply, as
  `git apply --reject` leaves the work tree. The tests compare it with
  that.
- **`Conflicted` has no tree.** The index of git holds stages, and `git
  write-tree` refuses it; the call gives the stages instead
  (`ApplyConflict { path, base, ours, theirs }`, each a `ConflictStage {
  mode, id }` of a blob in the object database). Binary files are not
  merged: when ours is neither the preimage nor already the result, the
  file conflicts and `theirs` is the patched blob, as in git.
- **Three-way** needs the preimage blobs named on the `index` lines in
  the object database; without them the patch is applied directly (the
  messages say so in `warnings`).

## Options

`ApplyOptions` is the one of [`Repository::apply`](apply.md). These apply:
`reverse`, `three_way`, `favor`, `reject`, `whitespace`
(`Ignore`, `Warn`, `Fix`, `ErrorFirst` = `error`, `Error` = `error-all`),
`ignore_space_change`, `context` (`-C<n>`), `unidiff_zero`, `recount`,
`strip` (`-p<n>`), `directory`, `include`, `exclude`, `inaccurate_eof`,
`allow_overlap`, `no_add`, `allow_empty`, `cancel`. `target`,
`intent_to_add` and `reject_files` have no meaning and are ignored; `check`,
`stat`, `numstat`, `summary` and `build_fake_ancestor` are refused with
`Error::InvalidArgument` (use `apply`).

The whitespace rules are `core.whitespace` and the `whitespace` attribute
read from the `.gitattributes` files of the base tree.

## Limits

- The whole base tree is read into an in-memory index first (as `git
  read-tree` does), so the cost is that of the tree, not of the patch.
- The input is one patch (several `diff --git` sections are fine; the
  output of `git format-patch` for one commit too); a mailbox of several
  messages is for `am`.

## Tested against git

`crates/rgit-lib/tests/apply_tree.rs` builds repositories with the
reference `git`, makes patches with `git diff` and `git format-patch`
(add, delete, modify, rename, copy, mode change, symlinks, binary patches
with and without data, several files, whitespace errors under every
`--whitespace` mode, patches that do not apply with and without
`--reject`, patches that need `--3way` or conflict in it, `-R`, `-p<n>`,
`--directory`, `-C<n>`, `--unidiff-zero`, `--recount`,
`--ignore-space-change`, the empty base tree), applies each with `git apply
--cached` plus `git write-tree` and with the facade, in SHA-1 and SHA-256
repositories, and compares the tree ids, the failures, the rejected files
and the conflicted paths.
