# Index and commit

How to stage changes, make commits and undo them with the `rgit`
library: the API of step 7 of [ADR 0005](../adr/0005-library-api.md)
(#729). Everything here works on an open
[`Repository`](getting-started.md); the examples use `rgit::Result` and
`?`.

| Task | `git` | API |
|---|---|---|
| Read the index | `git ls-files --stage` | `Repository::index()` → `Index`, `IndexEntry` |
| Change single entries | `git update-index` | `Repository::index_editor()` → `IndexEditor` |
| Stage changes | `git add` | `Repository::add(pathspecs, AddOptions)` → `AddOutcome` |
| Remove files | `git rm` | `Repository::remove(pathspecs, RemoveOptions)` |
| Move or rename | `git mv` | `Repository::rename(src, dst, MoveOptions)` |
| Commit | `git commit -m` | `Repository::commit(CommitOptions)` → `ObjectId` |
| Move `HEAD` back | `git reset` | `Repository::reset(target, ResetMode, pathspecs)`, `reset_with(.., ResetOptions)` |
| Restore files | `git restore` | `Repository::restore(RestoreOptions)` |
| Set changes aside | `git stash` | `Repository::stash_push`, ... (see [Stash](stash.md)) |

A complete program is in `crates/rgit-lib/examples/commit.rs`
(`cargo run -p rgit-lib --example commit -- <dir> <message>`).

## Reading the index

`Repository::index()` reads the index file once and returns a snapshot.
The entries are borrowed from it; iterating copies nothing.

```rust,no_run
# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open("/path/to/checkout")?;
let index = repo.index()?;
println!("{} entries", index.len());
for entry in index.entries() {
    // `git ls-files --stage`
    println!("{} {} {}\t{}", entry.mode(), entry.id(), entry.stage(), entry.path());
}
if index.has_conflicts() {
    println!("a merge is not finished");
}
if let Some(readme) = index.get("README.md") {
    println!("README.md is staged as {}", readme.id());
}
# Ok(())
# }
```

## Staging changes

`add` stages what `git add` stages: new and modified files below the
pathspecs, and removes the entries of deleted files. No pathspecs means
the whole work tree (`git add -A`). Pathspecs count from the top of the
work tree and use git's syntax (`*.rs`, `:(glob)src/**`, `:!vendor`).

```rust,no_run
# fn main() -> rgit::Result<()> {
use rgit::AddOptions;

let repo = rgit::Repository::open("/path/to/checkout")?;
let done = repo.add(["src", "Cargo.toml"], AddOptions::new())?;
for path in &done.added {
    println!("add '{path}'");
}
for path in &done.removed {
    println!("remove '{path}'");
}
// Ignored files a pathspec named are left out and listed; git exits
// with 1 in that case.
if !done.ignored.is_empty() {
    eprintln!("ignored: {:?}", done.ignored);
}

// `git add -u`: tracked files only. `git add -N`: record new files
// without their content. `git add -n`: report only.
repo.add([] as [&str; 0], AddOptions::new().update(true))?;
repo.add(["new.rs"], AddOptions::new().intent_to_add(true))?;
let would = repo.add(["."], AddOptions::new().dry_run(true))?;
# let _ = would;
# Ok(())
# }
```

File content goes through the same conversion as in git (the `clean` or
`process` filter driver, `working-tree-encoding`, line endings, `ident`);
checking files out (`reset --hard`, `restore`) runs the `smudge` side.
A conversion git refuses (a `required` filter driver that fails,
`core.safecrlf=true`) is `Error::Conversion`.

Files above `core.bigFileThreshold` that need no conversion are hashed
and stored as a stream (into a pack of their own), as `git add` does;
the file is never read into memory whole. The command line and the
library make the entry with the same function,
`rgit_porcelain::add::worktree_entry`.

A pathspec that is not valid or matches nothing is
`Error::InvalidArgument` with git's message (`pathspec 'x' did not match
any files`).

## Editing entries directly

For tools that compute content themselves (generators, merge tools), the
`IndexEditor` holds `index.lock` while it works and replaces the index on
`write()`. Dropping it without `write()` changes nothing.

```rust,no_run
# fn main() -> rgit::Result<()> {
use rgit::EntryMode;

let repo = rgit::Repository::open("/path/to/checkout")?;
let blob = repo.write_blob(b"generated\n")?;
let mut editor = repo.index_editor()?;
editor.add_entry("gen/data.txt", EntryMode::BLOB, blob)?; // no work tree file needed
editor.add_path("README.md")?;                            // from the work tree
editor.remove("old.txt");
editor.write()?;
# Ok(())
# }
```

While an editor is open, other writers (another editor, `add`,
`commit`, a `git` process) get `Error::Locked`; the library does not
wait. Retry later or serialise the writers of one repository yourself.

## Removing files

`remove` is `git rm`. Unless `force` is set it refuses, before changing
anything, to lose content: a file that differs from the index, or an
index entry that differs from `HEAD` (`Error::Conflict` with git's
message and the paths).

```rust,no_run
# fn main() -> rgit::Result<()> {
use rgit::{Error, RemoveOptions};

let repo = rgit::Repository::open("/path/to/checkout")?;
match repo.remove(["build/"], RemoveOptions::new().recursive(true)) {
    Ok(removed) => println!("{} files removed", removed.len()),
    Err(Error::Conflict { paths, .. }) => eprintln!("would lose changes in {paths:?}"),
    Err(e) => return Err(e),
}
// Stop tracking a file but keep it: `git rm --cached`.
repo.remove(["secrets.env"], RemoveOptions::new().cached(true))?;
# Ok(())
# }
```

The checks and the removal are `rgit_porcelain::rm`, the same code as
`rgit rm`.

Removing a submodule works as in git: a `.git` directory inside the
submodule is first moved to `.git/modules/<name>` (absorbed, shared code
in `rgit_porcelain::submodule_dirs`), then the directory goes, its
section leaves `.gitmodules` and `.gitmodules` is staged. Unstaged
changes to `.gitmodules` refuse the call (`Error::Refused`, `please
stage your changes to .gitmodules or stash them to proceed`).

```rust,no_run
# fn main() -> rgit::Result<()> {
use rgit::RemoveOptions;

let repo = rgit::Repository::open("/path/to/checkout")?;
repo.remove(["vendor/lib"], RemoveOptions::new())?;
// The history of the submodule is kept in .git/modules/<name>.
assert!(repo.git_dir().join("modules/vendor/lib").is_dir());
# Ok(())
# }
```

In a sparse checkout, paths outside the patterns are left alone and the
call ends with `Error::OutsideSparse` (git's list, exit code 1) after
removing the others, which the error lists in `done`;
`RemoveOptions::sparse(true)` is `git rm --sparse` (see
[sparse](sparse.md#removing-files)).

## Moving and renaming

`rename` is `git mv <src> <dst>`: a file, a symbolic link or a whole
directory moves in the work tree and the index; when `dst` is a
directory, `src` moves into it. It returns the moves, `(source,
destination)`, directories first. The checks are git's, with its texts
(`Error::Refused`: `bad source, source=a, destination=b`,
`destination exists`, `not under version control`, ...); `force(true)`
overwrites, `skip_errors(true)` skips sources that fail their check
(`-k`), `dry_run(true)` only reports.

```rust,no_run
# fn main() -> rgit::Result<()> {
use rgit::MoveOptions;

let repo = rgit::Repository::open("/path/to/checkout")?;
repo.rename("README", "README.md", MoveOptions::new())?;
for (from, to) in repo.rename("src/old", "src/new", MoveOptions::new().dry_run(true))? {
    println!("would move {from} to {to}");
}
# Ok(())
# }
```

A submodule moves like a file: its `.git` file and the `core.worktree`
of its git directory are pointed at the new place, and its `path` in
`.gitmodules` changes and is staged (a submodule without a section gets
a warning in the diagnostics). As with `remove`, unstaged changes to
`.gitmodules` refuse the move.

```rust,no_run
# fn main() -> rgit::Result<()> {
use rgit::MoveOptions;

let repo = rgit::Repository::open("/path/to/checkout")?;
repo.rename("lib", "third_party/lib", MoveOptions::new())?;
for d in repo.take_diagnostics() {
    eprintln!("{d}");
}
# Ok(())
# }
```

The planning and the moves are `rgit_porcelain::mv`, shared with
`rgit mv`. Moving a submodule is `Error::Unsupported` (its
`.gitmodules` entry would have to change too).

## Committing

`commit` records the index on the current branch (or a detached `HEAD`)
and returns the new commit. There is no editor: the message is given.
It is cleaned up like `git commit -m` (`MessageCleanup::Whitespace`;
`Strip` also removes comment lines, `Verbatim` keeps it as it is).

```rust,no_run
# fn main() -> rgit::Result<()> {
use rgit::{CommitOptions, Error};

let repo = rgit::Repository::open("/path/to/checkout")?;
repo.add([] as [&str; 0], rgit::AddOptions::new())?;
match repo.commit(CommitOptions::new().message("Update the docs")) {
    Ok(id) => println!("committed {id:.7}"),
    Err(Error::NothingToCommit) => println!("nothing to commit"),
    Err(e) => return Err(e),
}
# Ok(())
# }
```

**Identity.** Author and committer come from the repository's
configuration (`user.name`, `user.email`, `author.*`, `committer.*`) and
the environment of the handle (`GIT_AUTHOR_NAME`, `GIT_COMMITTER_DATE`,
...; see `OpenOptions::environment`). Without one, `commit` fails with
`Error::Config` and git's message. A server sets them per call:

```rust,no_run
# fn main() -> rgit::Result<()> {
use rgit::{CommitOptions, Signature, Time};

let repo = rgit::OpenOptions::isolated().open("/srv/git/project")?;
let bot = Signature::new("Release Bot", "bot@example.com");
let id = repo.commit(
    CommitOptions::new()
        .message("Release 1.2.0")
        .author(bot.clone())
        .committer(bot)
        .signoff(true),
)?;
# let _ = (id, Time { seconds: 0, offset_minutes: 0 });
# Ok(())
# }
```

A signature without a time is stamped with the current time (or
`GIT_AUTHOR_DATE`/`GIT_COMMITTER_DATE` of the handle's environment), so
commits made with a fixed environment are reproducible: the tests make
the same commit ids as git.

**Amend, merges, parents.** `amend(true)` replaces `HEAD`, keeping its
parents, author and (without `message`) message. A merge in progress
(`MERGE_HEAD`) becomes a merge commit and its state is removed; a
commit during a cherry-pick or revert concludes it (`CHERRY_PICK_HEAD`,
`REVERT_HEAD`, a finished sequencer and `SQUASH_MSG` are removed, the
reflog says `commit (cherry-pick)`), as `git commit` does; it keeps the
author of the picked commit unless `author` is given.
`parents([...])` sets the parents explicitly (an empty list makes a root
commit). `allow_empty(true)` records a commit without changes;
otherwise that is `Error::NothingToCommit` (exit code 1, like git). An
index with conflicts is `Error::Conflict`.

**Hooks.** A library call runs no programs unless asked. With
`run_hooks(true)`, `pre-commit`, `prepare-commit-msg`, `commit-msg`,
`reference-transaction`, `post-commit` and, after `amend`,
`post-rewrite` (input `<old> <new>`) run as in `git commit` (the
message file is
`.git/COMMIT_EDITMSG`, `GIT_EDITOR=:`). Their output never reaches the
standard streams of your process: a failing hook is
`Error::HookFailed { hook, code, output }`, the output of successful
ones goes to the `on_hook_output` callback.

```rust,no_run
# fn main() -> rgit::Result<()> {
use rgit::{CommitOptions, Error};

let repo = rgit::Repository::open("/path/to/checkout")?;
let options = CommitOptions::new()
    .message("Fix the parser")
    .run_hooks(true)
    .on_hook_output(|hook, output| eprint!("[{hook}] {output}"));
match repo.commit(options) {
    Err(Error::HookFailed { hook, output, .. }) => eprintln!("{hook} refused:\n{output}"),
    other => { other?; }
}
# Ok(())
# }
```

**Signing.** There are two ways to sign. `sign(callback)` gets the
commit as it will be stored and returns the signature, which becomes
the `gpgsig` header (`gpgsig-sha256` in a SHA-256 repository); the
library runs nothing itself. A callback that fails is `Error::Refused`
(`failed to write commit object`), and nothing is written.

```rust,no_run
# fn main() -> rgit::Result<()> {
use rgit::CommitOptions;

# fn my_signer(_: &[u8]) -> Result<Vec<u8>, String> { Ok(Vec::new()) }
let repo = rgit::Repository::open("/path/to/checkout")?;
repo.commit(
    CommitOptions::new()
        .message("Signed release")
        .sign(Box::new(|payload: &[u8]| my_signer(payload))),
)?;
# Ok(())
# }
```

Or the library runs the configured program as `git commit -S` does
(shared code: `rgit_porcelain::signing`): `sign_with_key(key)` is
`-S[<key>]`, and `config_signing(true)` reads `commit.gpgSign` and signs
when it is true. `gpg.format` picks `gpg`, `gpgsm` or `ssh-keygen`
(`gpg.program`, `gpg.<format>.program`); the key is the one given, else
`user.signingKey`, else the committer identity (for SSH
`gpg.ssh.defaultKeyCommand`). The programs run at the top of the work
tree. A failure is `Error::Refused` (`failed to write commit object`)
with the program's messages in the diagnostics; a missing SSH key
setting is `Error::Config`.

```rust,no_run
# fn main() -> rgit::Result<()> {
use rgit::{CommitOptions, Error};

let repo = rgit::Repository::open("/path/to/checkout")?;
// Sign if the repository asks for it (commit.gpgSign).
repo.commit(CommitOptions::new().message("Routine").config_signing(true))?;
// Always sign, with a given key.
match repo.commit(CommitOptions::new().message("Release").sign_with_key(Some("0xABCD1234"))) {
    Err(Error::Refused { message, diagnostics }) => {
        for d in &diagnostics {
            eprintln!("{d}");
        }
        eprintln!("fatal: {message}");
    }
    other => {
        other?;
    }
}
# Ok(())
# }
```

**rerere and the automatic maintenance.** With rerere on (`rerere.enabled`, or an
`rr-cache` directory), `commit` records the resolutions of the
conflicts it concludes, as `git commit` does; git's lines (`Recorded
resolution for 'f'.`) arrive as `Level::Info` diagnostics.
`auto_maintenance(true)` runs `git maintenance run --auto` afterwards,
as `git commit` does (`Repository::maintenance_run_auto`; off by
default; `auto_gc` is the deprecated former name). Its failures are not
the commit's: they come back as warnings. With `run_hooks(true)` the
maintenance runs its hooks too (`pre-auto-gc`, `gc.recentObjectsHook`,
with the handle's child environment); without, a configured
`gc.recentObjectsHook` skips the tasks that need it (`gc`,
`geometric-repack`) with a warning rather than run a command unasked.

```rust,no_run
# fn main() -> rgit::Result<()> {
use rgit::CommitOptions;

let repo = rgit::Repository::open("/path/to/checkout")?;
repo.commit(
    CommitOptions::new()
        .message("Merge branch 'side'")
        .auto_maintenance(true)
        .run_hooks(true),
)?;
for d in repo.take_diagnostics() {
    eprintln!("{d}");
}
# Ok(())
# }
```

**Notes on amend.** `amend(true)` copies the notes of the old commit to
the new one as `git commit --amend` does (`notes.rewrite.amend`,
`notes.rewriteRef`, `notes.rewriteMode`, `GIT_NOTES_REWRITE_REF`).

The order of the steps after the commit object (sign, write, update
`HEAD` in one transaction, conclude a merge or pick, then rerere,
`post-commit`, notes, `post-rewrite`, automatic maintenance) is
`rgit_porcelain::commit::{record, after_commit}`, the same code as
`rgit commit`.

## Resetting

`reset` is `git reset`: `ResetMode::Soft` moves `HEAD` only, `Mixed`
also resets the index, `Hard` the index and the work tree. `ORIG_HEAD`
keeps the old position, the reflog gets `reset: moving to <target>`,
and the state of a merge, cherry-pick or revert in progress is
forgotten. With pathspecs only index entries are reset and `HEAD` stays
(only `Mixed`; other modes are `Error::Refused` with git's message).

```rust,no_run
# fn main() -> rgit::Result<()> {
use rgit::ResetMode;

let repo = rgit::Repository::open("/path/to/checkout")?;
repo.reset("HEAD", ResetMode::Mixed, ["src/"])?;               // unstage src/
repo.reset("HEAD~1", ResetMode::Soft, [] as [&str; 0])?;       // undo the last commit, keep its changes staged
repo.reset("origin/main", ResetMode::Hard, [] as [&str; 0])?; // discard everything local
# Ok(())
# }
```

## Restoring files

`restore` is `git restore`: from the index into the work tree (the
default), from `HEAD` or another tree into the index (`staged`), or into
both. Paths the source does not have are removed (git's no-overlay
mode).

```rust,no_run
# fn main() -> rgit::Result<()> {
use rgit::RestoreOptions;

let repo = rgit::Repository::open("/path/to/checkout")?;
repo.restore(RestoreOptions::new(["src/lib.rs"]))?;                             // discard unstaged changes
repo.restore(RestoreOptions::new(["src/lib.rs"]).staged(true).worktree(false))?; // unstage
repo.restore(RestoreOptions::new(["docs/"]).source("v1.0").staged(true))?;       // both, from a tag
# Ok(())
# }
```

Restoring a conflicted path from the index is `Error::Conflict`
(`path 'x' is unmerged`). The command line's `restore` and
`checkout -- <paths>` use the same function,
`rgit_porcelain::restore::checkout_paths`.

### Submodules

`reset_with(.., ResetOptions::new().recurse_submodules(true))` (hard
resets) and `RestoreOptions::recurse_submodules(true)` check out the
active submodules at the commits the superproject records, as `git
reset --hard --recurse-submodules` and `git restore
--recurse-submodules` do; unset, `submodule.recurse` decides (so plain
`reset` follows it too). The library does this in-process: it opens each
submodule, detaches its `HEAD` at the recorded commit and resets it hard,
recursing further. A submodule that goes away has its git directory
absorbed into `.git/modules/<name>` first; one that comes back is
connected to it again. A submodule that cannot be updated makes the call
fail with `Error::Refused` (git's `Submodule '<path>' cannot checkout
new HEAD.`); the reason is in the diagnostics.

```rust,no_run
# fn main() -> rgit::Result<()> {
use rgit::{ResetMode, ResetOptions, RestoreOptions};

let repo = rgit::Repository::open("/path/to/checkout")?;
repo.reset_with(
    "HEAD~1",
    ResetMode::Hard,
    [] as [&str; 0],
    ResetOptions::new().recurse_submodules(true),
)?;
repo.restore(RestoreOptions::new(["vendor/lib"]).recurse_submodules(true))?;
# Ok(())
# }
```

## Errors of this area

| Error | When | `git` exit code |
|---|---|---|
| `Locked` | `index.lock` (or a reference lock) is held by another writer | 128 |
| `InvalidArgument` | invalid pathspec, or one that matches nothing | 128 |
| `Conflict` | unmerged paths; `remove` would lose changes | 128 (`rm`: 1) |
| `NothingToCommit` | the commit would record no change | 1 |
| `HookFailed` | `pre-commit` or `commit-msg` exited with non-zero | 1 |
| `Refused` | empty message, reset mode with paths, soft reset during a merge, a work tree file that cannot be written | 128 |
| `Conversion` | a `required` filter driver failed; `core.safecrlf=true` refuses a conversion | 128 |

## Selecting files by attribute

Every pathspec of `add`, `remove`, `reset`, `restore` and the stash
calls understands `attr:` magic (gitglossary(7)): `:(attr:foo)` selects
the paths whose `.gitattributes` set `foo`, `:(attr:-foo)` those that
unset it, `:(attr:!foo)` those that leave it unspecified and
`:(attr:diff=c)` those with that value; `builtin_objectmode` is the
file's mode. The attributes come from `attr.tree` when it is set, else
from the work tree with the index as fall-back, and are read only when
an item with `attr:` reaches a path (`rgit_porcelain::pathspec_attrs`,
shared with the command line).

```rust,no_run
# fn main() -> rgit::Result<()> {
use rgit::{AddOptions, RestoreOptions};

let repo = rgit::Repository::open("/path/to/checkout")?;
// Stage the generated files only.
repo.add([":(attr:generated)"], AddOptions::new())?;
// Throw away the changes to everything else below src/.
repo.restore(RestoreOptions::new([":(exclude,attr:generated)src/"]))?;
# Ok(())
# }
```

## Trees and commits without an index

A forge or a tool that edits a repository on a server has no work tree and
no index. `Repository::tree_editor` builds trees directly in the object
database and `Repository::commit_tree` writes a commit for one (`git
mktree`, `git update-index --cacheinfo` + `git write-tree`, `git
commit-tree`); the ids are the same as git's. Both work in bare
repositories, for SHA-1 and SHA-256, touch no index, work tree, reference,
hook or configuration, start no program and read no environment variable.

```no_run
use rgit::{EntryMode, NewCommit, Repository, Signature, Time};

# fn main() -> rgit::Result<()> {
let repo = Repository::open("/srv/git/project.git")?;
let base = repo.rev_parse("main^{tree}")?;
let parent = repo.rev_parse("main")?;

let readme = repo.write_blob(b"# Project\n")?;
let mut editor = repo.tree_editor(Some(&base))?;
editor.set("docs/README.md", EntryMode::BLOB, readme)?; // creates `docs/`
editor.rename("old/script.sh", "bin/script.sh")?;        // `old/` goes if it is empty now
editor.remove("obsolete.txt")?;
let tree = editor.write()?;                              // the id of the new root tree

let who = Signature::new("Jo", "jo@example.com")
    .with_time(Time { seconds: 1_700_000_000, offset_minutes: 60 });
let commit = repo.commit_tree(
    NewCommit::new(tree, who.clone(), who, "Edit from the web\n")
        .parent(parent)
        // The host signs the exact bytes; the result becomes the `gpgsig`
        // header (`gpgsig-sha256` in a SHA-256 repository).
        .sign(Box::new(|payload: &[u8]| Ok(sign_somehow(payload)))),
)?;
// Moving a branch to `commit` is a transaction (`Repository::transaction`).
# let _ = commit;
# Ok(())
# }
# fn sign_somehow(_: &[u8]) -> Vec<u8> { Vec::new() }
```

- Paths are bytes with `/`; empty components, `.`, `..`, a `.git`
  component in any capitalisation and NUL are refused with
  `Error::InvalidTreePath`. Entries have one of the five modes (`100644`,
  `100755`, `120000`, `040000`, `160000`); the objects are not read, a
  submodule commit need not exist.
- `insert` fails if the path exists, `replace` if it does not, `set` does
  both; a file where a directory is needed is
  `Error::TreeEditConflict`. A failed edit leaves the editor as it was.
- Directories are created as paths need them and dropped when an edit
  empties them, like in a tree made from an index. A tree inserted with
  `EntryMode::TREE` stays as given (an empty one too) until an edit
  reaches into it. Trees that were not touched are not rewritten.
- `apply` takes a batch of `TreeEdit`s; with `TreeEditor::with_cancel` a
  cancelled token stops it (and `write`) with `Error::Cancelled`.
- `commit_tree` takes the message as it is and ignores a parent that is
  given twice, as `git commit-tree` does. Names with `<`, `>` or a line
  feed, an empty name and a missing date are `Error::InvalidArgument`; a
  failing signing callback is `Error::Refused` with its text. The
  `encoding` header is set, the message is not converted.
- An existing tree that is damaged (a name twice, cut short) is
  `Error::Corrupt`, never a panic.

## Limits of this version

- Sparse checkouts and the sparse index are handled as described in
  [sparse](sparse.md).
- Hooks run with the environment of the handle (see
  [getting started](getting-started.md#programs-the-library-starts))
  plus the identity of the commit.
