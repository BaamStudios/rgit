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
| `strategy(MergeStrategy::Resolve)` | `-s resolve` (also `Ort`, `Recursive`, `Subtree`, `Ours`, `Octopus`) |
| `log(n)` | `--log=<n>` (default: `merge.log`) |

The default message is git's ("Merge branch 'topic'", "Merge tag ..",
"Merge commit ..", with "into <branch>" as git adds it), followed by the
message of an annotated tag that was named and the shortlog of
`merge.log`. The signature of a signed tag is checked (gpg runs, as
with git) and the result shown as comments; the merge commit gets git's
`mergetag` header. Without a strategy, `pull.twohead` (one head) and
`pull.octopus` (several heads) choose the strategies; several are tried
in turn, as git does.

The decisions (fast-forward, squash, the state files `MERGE_HEAD`,
`MERGE_MSG`, `MERGE_MODE`, `AUTO_MERGE`, the message, the commit) are
`rgit_porcelain::merge::session`, the same code the `rgit merge` command
runs; the command adds hooks, the editor, `--autostash` and custom
strategies through its `Host`.

The `merge` attribute of `.gitattributes` applies as with git: `binary`,
`union`, `text`, a configured `merge.<driver>.driver` (run by the shell in
the work tree) and `conflict-marker-size`.

### Several heads

```rust,no_run
# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open(".")?;
let outcome = repo.merge_heads(&["topic-a", "topic-b", "topic-c"], &rgit::MergeOptions::new())?;
println!("{outcome:?}");
# Ok(())
# }
```

`merge_heads` is `git merge a b c`: heads already contained in `HEAD` or
in another head are dropped; what is left is merged with the `octopus`
strategy (one head after the other, fast-forwarding while nothing was
merged yet; only the last head may leave conflicts) or with `ours`. A
conflict before the last head fails with `Error::Conflict` and leaves the
index and the work tree untouched. Local changes that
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
`opts`, `abort-safety`), as with git, so `git cherry-pick --continue` can
take over a sequence the library started and the other way round.

| `PickOptions` | git |
|---|---|
| `mainline(n)` | `-m <n>`: a merge commit against its parent `n` (a revert says `reversing changes made to <parent>`) |
| `commit(false)` | `-n`/`--no-commit`: index and work tree only, `MERGE_MSG` for the commit (and `REVERT_HEAD` for a revert) |
| `fast_forward(true)` | `--ff`: move `HEAD` to the commit when `HEAD` is its parent |
| `record_origin(true)` | `-x`: `(cherry picked from commit <id>)`, without an empty line after a trailer block |
| `signoff(true)` | `-s`: the committer's `Signed-off-by` trailer |
| `reference(true)` | `revert --reference`; by default `revert.reference` decides |
| `allow_empty(true)` | `--allow-empty`: keep a commit that is empty itself |
| `empty(PickEmpty::Drop / Keep / Stop)` | `--empty=drop/keep/stop` for a commit whose change is already there |
| `strategy_option(x)` | `-X<x>` of the `ort` strategy |

A pick that turns out empty stops with `SequenceOutcome::Empty` (and
`CHERRY_PICK_HEAD`, as git leaves it) unless one of the empty options lets
it through; `skip_operation` drops it.

```rust,no_run
# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open(".")?;
let merge = repo.rev_parse("HEAD")?;
// git revert -m 1 HEAD
repo.revert(&[merge], &rgit::PickOptions::new().mainline(1))?;
// git cherry-pick -x -s --empty=drop topic
let topic = repo.rev_parse("topic")?;
let options = rgit::PickOptions::new()
    .record_origin(true)
    .signoff(true)
    .empty(rgit::PickEmpty::Drop);
repo.cherry_pick(&[topic], &options)?;
# Ok(())
# }
```

## `rebase`

```rust,no_run
# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open(".")?;
let outcome = repo.rebase(&rgit::RebaseOptions::new("main"))?;
println!("{outcome:?}");
# Ok(())
# }
```

A rebase with the merge back end: the commits of the branch that are not in
the upstream (merge commits, empty commits and commits whose patch id shows
their change is upstream already left out) are replayed in
`.git/rebase-merge` onto the upstream or `RebaseOptions::onto`; commits
that become empty are dropped. Reflog entries are git's (`rebase (start)`,
`rebase (pick)`, `rebase (finish)`). `RebaseOptions::reapply_cherry_picks`
keeps the commits that are upstream already.

### Todo lists

`rebase_todo` returns the list a rebase would work through, as
`git rebase -i` shows it in the editor; change it and pass it back with
`RebaseOptions::todo`:

```rust,no_run
# fn main() -> rgit::Result<()> {
use rgit::{RebaseCommand, RebaseOptions, RebaseOutcome};
let repo = rgit::Repository::open(".")?;
let options = RebaseOptions::new("main");
let mut todo = repo.rebase_todo(&options)?;
println!("already upstream: {:?}", todo.skipped());
// Stop after the first commit, drop the last one.
let commands = todo.commands_mut();
if let Some(&RebaseCommand::Pick(first)) = commands.first() {
    commands[0] = RebaseCommand::Edit(first);
}
if let Some(last) = commands.last_mut()
    && let RebaseCommand::Pick(id) = *last
{
    *last = RebaseCommand::Drop(id);
}
if let RebaseOutcome::Stopped { head, .. } = repo.rebase(&options.todo(todo))? {
    // Amend: stage changes, then go on (they are folded into `head`).
    println!("stopped at {head}");
    repo.continue_operation()?;
}
# Ok(())
# }
```

The commands are git's: `Pick`, `Reword`, `Edit`, `Squash`, `Fixup` (with
`FixupMessage::Use` for `fixup -C` and `FixupMessage::Edit` for `fixup -c`),
`Drop`, `Exec`, `Break`, `Label`, `Reset`, `Merge` (with `-C`/`-c`) and
`UpdateRef`. An `edit` or `break` ends with `RebaseOutcome::Stopped`
(`SequenceOutcome::Stopped` from `continue_operation`), a failing `exec`
with `RebaseOutcome::ExecFailed`. The state is git's, so `git rebase
--continue` can take over, and the library goes on with a list git wrote.

`RebaseOptions::rebase_merges` builds the list of `--rebase-merges`
(`label`, `reset`, `merge -C`; `rebase_merges(true)` is
`--rebase-merges=rebase-cousins`), `RebaseOptions::autosquash` moves
`fixup!`, `amend!` and `squash!` commits behind their targets as
`--autosquash` does.

### Callbacks: the editor and `exec`

The library starts no editor and no programs. Where git opens the editor
(`reword`, the end of a `squash` or `fixup -c` chain, a new `merge` or
`merge -c`) it asks the message callback of `RebaseCallbacks`, with the
text git would show (without its help lines); the answer is cleaned up as
an edited message, and an empty answer stops the rebase as an empty message
does in git. Without a message callback the text is taken as it is. `exec`
runs only through the exec callback; a todo list with `exec` and no such
callback is refused with `Error::Unsupported` before anything runs, as is a
`merge` of several heads (an octopus).

```rust,no_run
# fn main() -> rgit::Result<()> {
use rgit::{RebaseCallbacks, RebaseOptions, RebaseOutcome};
let repo = rgit::Repository::open(".")?;
let callbacks = RebaseCallbacks::new()
    .message(|request| Some(request.message.to_ascii_uppercase()))
    .exec(|command, work_dir| {
        std::process::Command::new("sh")
            .arg("-c")
            .arg(command)
            .current_dir(work_dir)
            .status()
            .is_ok_and(|s| s.success())
    });
let options = RebaseOptions::new("main")
    .autosquash(true)
    .callbacks(callbacks.clone());
if let RebaseOutcome::ExecFailed { command, .. } = repo.rebase(&options)? {
    println!("{command} failed");
    repo.continue_operation_with(&callbacks)?;
}
# Ok(())
# }
```

`continue_operation_with` and `skip_operation_with` take the callbacks for
the rest of the list; `continue_operation` and `skip_operation` go on
without them.

### One loop for the library and the command line

`cherry-pick`, `revert` and `rebase` run through the same loop in
`rgit_porcelain::sequencer::engine` whether the `rgit` command or the
library starts them: it writes the todo list, `done`, `msgnum`, `end` and
`abort-safety` and decides when a run stops. The steps are the caller's
(`PickSteps`, `TodoSteps`). One cherry-pick or revert step is shared as
well (`rgit_porcelain::sequencer::pick`): the checks, `--ff`, the merge
with git's labels, the messages (`-x`, `-s`, `Revert "..."`,
`--reference`), the state a conflict or `--no-commit` leaves, the empty
cases and the commit, with a `PickHost` for the index and work tree,
the strategy, hooks, signing, `git commit` for an edited or empty result
and the messages. The steps of a rebase are shared too
(`rgit_porcelain::sequencer::steps`): picking, melding `squash`/`fixup`
chains and their messages, `merge`, `reset`, `label`, `update-ref` and
`exec` run the same code, with a `StepHost` for what differs: the command
line brings the editor, hooks, child processes, signing, rerere and its
messages, the library its callbacks and nothing else. The todo list parser
(`rgit_porcelain::sequencer::todo`), the list of `--rebase-merges`
(`rgit_porcelain::sequencer::merges`) and the patch-id parser
(`rgit_porcelain::patch_id`) are shared the same way.

## Going on

| Call | git |
|---|---|
| `operation()` | which of `MERGE_HEAD`, `CHERRY_PICK_HEAD`, `REVERT_HEAD`, `.git/sequencer`, `.git/rebase-merge` is there |
| `continue_operation()` | `git merge --continue`, `git cherry-pick --continue`, `git revert --continue`, `git rebase --continue` (no editor) |
| `skip_operation()` | `--skip` of cherry-pick, revert and rebase |
| `abort_operation()` | `--abort` of all four |

## Not yet

- Custom merge strategies (`git-merge-<name>` programs give
  `Error::Unsupported`), `--autostash`, hooks.
- Rebase: octopus `merge` commands in a todo list, the `apply` back end,
  `--fork-point`, `--root`, `--update-refs` for the branches in the range
  (`update-ref` commands work), the `patch` file of a stopped pick.
- Cherry-pick and revert: `-e` (no editor callback yet), `--cleanup`,
  `--allow-empty-message`, `-S`, strategies other than `ort`.
