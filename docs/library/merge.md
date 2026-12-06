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

The library never opens an editor: the messages it commits are the ones
git would put in the editor, with the comment lines stripped, unless a
message callback edits them. It runs hooks only when asked to
(`MergeOptions::run_hooks`).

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
| `custom_strategy(name, callback)` | `-s <name>` with a `git-merge-<name>` program |
| `run_hooks(true)` | the hooks `git merge` runs (`--no-verify` is the default here) |
| `autostash(true)` / `autostash(false)` | `--autostash` / `--no-autostash` (default: `merge.autoStash`) |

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
runs. Hooks, `--autostash` and custom strategies go through its `Host`
too: the command runs programs and the editor, the library calls the
caller's callbacks and git's hooks.

The `merge` attribute of `.gitattributes` applies as with git: `binary`,
`union`, `text`, a configured `merge.<driver>.driver` (run by the shell in
the work tree) and `conflict-marker-size`.

### Custom strategies

git runs `git merge -s mine` with a program `git-merge-mine` from the
`PATH`. The library runs no such program by itself; it calls the
callback given to `MergeOptions::custom_strategy`. The callback gets a
`StrategyRequest` with what git hands the program (the bases, the heads,
the strategy options, the work tree) and merges into the index and the
work tree; it does not commit. Its `StrategyResult` is the program's exit
code: `Clean` (0) lets the library make the merge commit from the index,
`Conflicts` (1) stops the merge as a conflicting built-in strategy does,
`Failed` (2) means the strategy cannot handle these heads
(`Error::Conflict` with git's "Merge with strategy mine failed.").

```rust,no_run
# fn main() -> rgit::Result<()> {
use rgit::{MergeOptions, StrategyResult};
let repo = rgit::Repository::open(".")?;
// Run a real git-merge-<name> program, as git would.
let options = MergeOptions::new().custom_strategy("mine", |request| {
    // `command()`: the program with git's arguments, in the work tree,
    // with the handle's environment (variables, GIT_DIR, GITHEAD_<id>).
    let status = request.command().status();
    StrategyResult::from_exit_code(status.ok().and_then(|s| s.code()))
});
println!("{:?}", repo.merge("topic", &options)?);
# Ok(())
# }
```

### Hooks and autostash

With `run_hooks(true)` a merge runs the hooks `git merge` runs:
`pre-merge-commit` before the merge commit, `prepare-commit-msg` and
`commit-msg` on the message (in `.git/MERGE_MSG`; what they write there
is committed) and `post-merge` afterwards (with `1` for a squash). A hook
that fails stops the merge with `Error::HookFailed` (its output inside).
What the hooks print is kept as `Level::HookOutput` lines in
`take_diagnostics`.

`autostash(true)` stashes local changes before the merge (a stash commit
with the message `autostash`, as git's) and applies them again
afterwards. When the merge stops with conflicts, the stash waits in
`.git/MERGE_AUTOSTASH`; `continue_operation` and `abort_operation` apply
it. When applying it conflicts, the changes stay in the stash list and a
warning is in `take_diagnostics`, as git prints it.

```rust,no_run
# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open(".")?;
let options = rgit::MergeOptions::new().run_hooks(true).autostash(true);
match repo.merge("topic", &options) {
    Err(rgit::Error::HookFailed { hook, output, .. }) => {
        println!("{hook} refused the merge: {output}");
    }
    outcome => println!("{outcome:?}"),
}
for d in repo.take_diagnostics() {
    println!("{}", d.text);
}
# Ok(())
# }
```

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
| `strategy(MergeStrategy::Resolve)` | `--strategy=resolve` (also `Recursive`, `Subtree`; a revert merges with `ort`, as git does) |
| `edit(callback)` | `-e`/`--edit`: the callback edits the message |
| `cleanup(MessageCleanup::Strip)` | `--cleanup=strip` (also `Whitespace`, `Verbatim`; default `commit.cleanup`) |
| `allow_empty_message(true)` | `cherry-pick --allow-empty-message` |
| `sign(callback)` | `-S`: the callback signs the commit |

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

### Editing, cleaning up and signing a pick

git opens the editor for `cherry-pick -e`; the library calls the callback
of `PickOptions::edit` with the message git would show (a
`MessageRequest` of kind `MessageKind::Pick`, `commit` being the picked
or reverted commit). The answer is cleaned up with `PickOptions::cleanup`
(or `commit.cleanup`; an edited message is stripped by default, as git
does) and committed with the picked commit's author. An answer that ends
up empty is refused (`Error::Refused`), even with `allow_empty_message`,
as git's commit refuses it; `None` keeps the message.

`PickOptions::sign` signs each new commit: the callback gets the commit
without its signature and returns the signature (an ASCII-armoured block,
as `gpg --detach-sign --armor` writes it), or an error text that stops
the pick (`Error::Refused`). A sequence remembers `edit`, `cleanup`,
`allow_empty_message` and the strategy in `.git/sequencer/opts`, as git
does; the callbacks themselves cannot be stored, so `continue_operation`
goes on without editing or signing. Give them again with
`continue_operation_with(&PickCallbacks)` (or `skip_operation_with`): the
signer signs the commit of the stopped pick and the picks after it; the
editor is used when the sequence was started with one (`edit` in its
`opts`), as `git cherry-pick --continue` opens one only then, and gets
`MERGE_MSG` with git's conflict comments for the stopped pick.

```rust,no_run
# fn main() -> rgit::Result<()> {
use rgit::{PickCallbacks, PickOptions, SequenceOutcome};
let repo = rgit::Repository::open(".")?;
let picks = [repo.rev_parse("topic~1")?, repo.rev_parse("topic")?];
let note = |request: &rgit::MessageRequest<'_>| {
    let mut text = request.message.to_vec();
    text.extend_from_slice(b"\nBackported.\n");
    Some(text)
};
repo.cherry_pick(&picks, &PickOptions::new().edit(note))?;
// After a conflict: resolve, add, then go on with the same editor.
let callbacks = PickCallbacks::new().edit(note);
if let SequenceOutcome::Conflicts { commit, .. } = repo.continue_operation_with(&callbacks)? {
    println!("{commit} conflicts again");
}
# Ok(())
# }
```

```rust,no_run
# fn main() -> rgit::Result<()> {
use rgit::{MessageCleanup, MergeStrategy, PickOptions};
let repo = rgit::Repository::open(".")?;
let fix = repo.rev_parse("topic")?;
let options = PickOptions::new()
    .strategy(MergeStrategy::Resolve)
    .cleanup(MessageCleanup::Strip)
    .edit(|request| {
        let mut text = request.message.to_vec();
        text.extend_from_slice(b"\nBackported from topic.\n");
        Some(text)
    })
    .sign(|payload| {
        let mut gpg = std::process::Command::new("gpg")
            .args(["--detach-sign", "--armor"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| e.to_string())?;
        use std::io::Write;
        gpg.stdin.take().unwrap().write_all(payload).map_err(|e| e.to_string())?;
        let out = gpg.wait_with_output().map_err(|e| e.to_string())?;
        if out.status.success() { Ok(out.stdout) } else { Err("gpg failed".into()) }
    });
repo.cherry_pick(&[fix], &options)?;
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
the upstream (merge commits and commits whose patch id shows their change
is upstream already left out) are replayed in `.git/rebase-merge` onto the
upstream or `RebaseOptions::onto`. As with git, commits that are empty to
begin with are kept (`keep_empty(false)` is `--no-keep-empty`) and commits
that become empty are dropped (`RebaseOptions::empty` with `RebaseEmpty`
is `--empty=`; a rebase with a `todo` list stops at them, as `git rebase
-i` does). Reflog entries are git's (`rebase (start)`,
`rebase (pick)`, `rebase (finish)`). `RebaseOptions::reapply_cherry_picks`
keeps the commits that are upstream already. When a pick stops (conflicts,
`edit`), `.git/rebase-merge/patch` holds its diff, as git writes it.

### The range: `--root` and `--fork-point`

| `RebaseOptions` | git |
|---|---|
| `upstream_branch()` | `git rebase` (the configured upstream, `@{upstream}`) |
| `root(true)` | `--root`: every commit down to the root; with `onto(..)` those already in the new base are left out, without it they are replayed from a new root |
| `fork_point(true)` / `fork_point(false)` | `--fork-point` / `--no-fork-point`; by default on for `upstream_branch()` unless `rebase.forkPoint` is false |
| `update_refs(true)` / `update_refs(false)` | `--update-refs` / `--no-update-refs` (default: `rebase.updateRefs`) |

With the fork point, the upstream's reflog decides where the branch forked
(`git merge-base --fork-point`): commits the upstream has since dropped
or rewritten are not replayed.

```rust,no_run
# fn main() -> rgit::Result<()> {
use rgit::RebaseOptions;
let repo = rgit::Repository::open(".")?;
// The upstream was force-pushed: replay only our own commits.
repo.rebase(&RebaseOptions::new("origin/main").fork_point(true))?;
// Rebuild the whole history onto another root.
repo.rebase(&RebaseOptions::upstream_branch().root(true).onto("new-base"))?;
# Ok(())
# }
```

### Stacked branches: `--update-refs`

`update_refs(true)` adds an `update-ref` command after each commit of the
range another local branch points to; when the rebase finishes, those
branches move to the rewritten commits (reflog entry `rewritten during
rebase`, as git writes it). Branches checked out in another worktree are left alone.
`rebase_todo` shows the commands, so they can be removed or added before
the rebase:

```rust,no_run
# fn main() -> rgit::Result<()> {
use rgit::{RebaseCommand, RebaseOptions};
let repo = rgit::Repository::open(".")?;
let options = RebaseOptions::new("main").update_refs(true);
let todo = repo.rebase_todo(&options)?;
for command in todo.commands() {
    if let RebaseCommand::UpdateRef(name) = command {
        println!("will move {name}");
    }
}
repo.rebase(&options.todo(todo))?;
# Ok(())
# }
```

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

The library starts no editor, and runs no `exec` line on its own (the
programs it does start, hooks and signing programs, are described under
[options that change the commits](#options-that-change-the-commits)).
Where git opens the editor
(`reword`, the end of a `squash` or `fixup -c` chain, a new `merge` or
`merge -c`) it asks the message callback of `RebaseCallbacks`, with the
text git would show (without its help lines); the answer is cleaned up as
an edited message, and an empty answer stops the rebase as an empty message
does in git. Without a message callback the text is taken as it is. `exec`
runs only through the exec callback; a todo list with `exec` and no such
callback is refused with `Error::Unsupported` before anything runs. A
`merge` of several heads (an octopus, as `rebase_merges` writes it for an
octopus merge) is made by the library's own merge with the original
author; a new octopus `merge` (or `merge -c`) asks the message callback
before it merges.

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

### The apply back end

`RebaseOptions::apply_backend(true)` is `git rebase --apply`: each commit
becomes a patch (as `format-patch --full-index --no-renames` writes it)
and an `am` session in `.git/rebase-apply` replays them, with a
three-way merge from the blobs of the patch where one does not apply
cleanly ([apply](apply.md#mailboxes-am)). The commits keep their
messages and authors; the reflog reads `rebase (pick): <subject>` as
with git.

```rust,no_run
# fn main() -> rgit::Result<()> {
use rgit::{RebaseOptions, RebaseOutcome};

let repo = rgit::Repository::open(".")?;
match repo.rebase(&RebaseOptions::new("main").apply_backend(true))? {
    RebaseOutcome::Conflicts { commit, conflicts } => {
        println!("{commit}: {} conflicts", conflicts.len());
        // Resolve, add, then:
        repo.continue_operation()?;
    }
    outcome => println!("{outcome:?}"),
}
# Ok(())
# }
```

`continue_operation`, `skip_operation` and `abort_operation` go on with a
rebase of either back end, and so does `git rebase --continue`. The apply
back end has no todo list, so it does not go with `todo`,
`rebase_merges`, `autosquash`, `update_refs`, `strategy_option` or `root`
without `onto` (`Error::InvalidArgument`).

### Options that change the commits

The options of `git rebase` that change the replayed commits are options of
`RebaseOptions`, for both back ends unless noted, and they are written to
the state directory as git writes them, so that `continue_operation` and
`git rebase --continue` go on with them:

| Option | git |
|---|---|
| `signoff(true)` | `--signoff` |
| `committer_date_is_author_date(true)` | `--committer-date-is-author-date` |
| `ignore_date(true)` | `--reset-author-date` / `--ignore-date` (the author date is the time of the rebase) |
| `trailer("Key: value")` | `--trailer` (merge back end, `trailer.*` applies) |
| `sign_with_key(None)`, `sign_with_key(Some(key))`, `config_signing(false)` | `-S`, `-S<key>`, `--no-gpg-sign` (by default `commit.gpgSign`) |
| `empty(RebaseEmpty::Keep)`, `keep_empty(false)` | `--empty=`, `--no-keep-empty` (merge back end) |
| `force_rebase(true)` | `--force-rebase` / `--no-ff` |
| `keep_base(true)` | `--keep-base` |
| `autostash(true)` | `--autostash` (by default `rebase.autoStash`) |
| `rerere_autoupdate(true)` | `--rerere-autoupdate` |
| `reschedule_failed_exec(true)` | `--reschedule-failed-exec` (by default `rebase.rescheduleFailedExec`) |
| `ignore_whitespace(true)`, `whitespace(..)`, `context(n)` | `--ignore-whitespace`, `--whitespace=`, `-C<n>` (the last two imply the apply back end) |
| `no_verify(true)` | `--no-verify` (no `pre-rebase` hook) |

`signoff`, `trailer` and the date options replay commits that would fit
as they are, as with git. Signing runs `gpg.program` (or `gpg.format`'s
program) as `git commit -S` does, or the callback of
`RebaseCallbacks::sign`; a signature that cannot be made stops the step
with the message of git. With `RebaseCallbacks::run_hooks(true)` the hooks
of git run: `pre-rebase` with the upstream (and the branch) before
anything changes, refusing with `Error::HookFailed`; `post-checkout` when
the rebase detaches `HEAD`; for each commit `prepare-commit-msg` and
`post-commit`, and for a `reword` or an edited `squash` also `pre-commit`
and `commit-msg`, as `git commit` runs them.

```rust,no_run
# fn main() -> rgit::Result<()> {
use rgit::{RebaseCallbacks, RebaseOptions};

let repo = rgit::Repository::open(".")?;
let callbacks = RebaseCallbacks::new()
    .run_hooks(true)
    .sign(|payload: &[u8]| Ok(sign_somehow(payload)));
let options = RebaseOptions::new("main")
    .signoff(true)
    .committer_date_is_author_date(true)
    .trailer("Reviewed-by: Ada <ada@example.com>")
    .sign_with_key(None)
    .autostash(true)
    .callbacks(callbacks);
println!("{:?}", repo.rebase(&options)?);
# Ok(())
# }
# fn sign_somehow(_: &[u8]) -> Vec<u8> { Vec::new() }
```

### Notes, `post-rewrite` and rerere

When a rebase of either back end finishes, the notes of the rewritten
commits are copied as `notes.rewrite.rebase`, `notes.rewriteRef` and
`notes.rewriteMode` (or `GIT_NOTES_REWRITE_REF`/`GIT_NOTES_REWRITE_MODE`)
say, as `git rebase` copies them (reflog `Notes added by 'git notes
copy'` for the merge back end, `'git rebase'` for the apply back end).
With `RebaseCallbacks::run_hooks(true)` the `post-rewrite` hook runs with
`rebase` and the `<old> <new>` list on its input, and with `amend` after
a `squash` or `fixup` amended a commit; with the apply back end
`applypatch-msg`, `pre-applypatch` and `post-applypatch` run for each
commit as well. A cherry-pick or revert copies no notes and runs no
`post-rewrite`, as with git. Hook output goes to
`Repository::take_diagnostics`.

With rerere on (`rerere.enabled`, or an `rr-cache` directory), a
conflicted merge, cherry-pick, revert, rebase step or `am` mail records
the conflicts in `.git/rr-cache` and replays a resolution recorded
earlier, staging it with `rerere.autoupdate`. `continue_operation` records the
resolutions before it commits; `skip_operation` and `abort_operation` of
a rebase and `am_skip`/`am_abort` forget the conflicts of the current
step, as with git.

```rust,no_run
# fn main() -> rgit::Result<()> {
use rgit::{RebaseCallbacks, RebaseOptions, RebaseOutcome};
let repo = rgit::Repository::open(".")?;
let callbacks = RebaseCallbacks::new().run_hooks(true);
let options = RebaseOptions::new("main").callbacks(callbacks.clone());
if let RebaseOutcome::Conflicts { .. } = repo.rebase(&options)? {
    // A resolution recorded before may already be in the work tree.
    repo.add(["."], rgit::AddOptions::default())?;
    repo.continue_operation_with(&callbacks)?;
}
for diagnostic in repo.take_diagnostics() {
    println!("{}", diagnostic.text);
}
# Ok(())
# }
```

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
line brings the editor, child processes, signing and its messages, the
library its callbacks; both run the hooks, rerere and the notes copy the
same way. The todo list parser
(`rgit_porcelain::sequencer::todo`), the list of `--rebase-merges`
(`rgit_porcelain::sequencer::merges`) and the patch-id parser
(`rgit_porcelain::patch_id`) are shared the same way.

## Going on

| Call | git |
|---|---|
| `operation()` | which of `MERGE_HEAD`, `CHERRY_PICK_HEAD`, `REVERT_HEAD`, `.git/sequencer`, `.git/rebase-merge`, `.git/rebase-apply` is there (`Operation::Am` for a session of `git am`) |
| `continue_operation()` | `git merge --continue`, `git cherry-pick --continue`, `git revert --continue`, `git rebase --continue` (no editor), `git am --continue` |
| `skip_operation()` | `--skip` of cherry-pick, revert, rebase and `am` |
| `continue_operation_with(c)`, `skip_operation_with(c)` | the same with the callbacks of the operation: `&RebaseCallbacks`, `&PickCallbacks` or `&AmOptions` (an `OperationCallbacks`) |
| `abort_operation()` | `--abort` of all four, and `git am --abort` |
| `am_continue()`, `am_skip()`, `am_abort()` | `git am --continue`, `--skip`, `--abort` |

An `am` session that stops again comes back as `SequenceOutcome::Am`
with what `am_continue` or `am_skip` would have returned; one that applied
every mail is `SequenceOutcome::Completed`.

```rust,no_run
# fn main() -> rgit::Result<()> {
use rgit::{AmOptions, SequenceOutcome};
let repo = rgit::Repository::open(".")?;
match repo.continue_operation_with(&AmOptions::new().three_way(true))? {
    SequenceOutcome::Am { outcome } => println!("am stopped: {outcome:?}"),
    outcome => println!("{outcome:?}"),
}
# Ok(())
# }
```

## Not yet

Nothing for the facade; what stays with the command line:

- Rebase: `--edit-todo` and `-i` without a list open an editor (the
  library takes the list as `RebaseOptions::todo` and the editor as
  callbacks); `--show-current-patch`, `--stat`, `-v` and `-q` are output.
