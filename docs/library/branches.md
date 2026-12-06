# Branches, tags, switching and worktrees

How to work with branches, tags, `HEAD` and worktrees through the `rgit`
library (ADR 0005, step 8, #730). Every snippet on this page is compiled
with the doc tests of `crates/rgit-lib`.

The operations write to the repository the way `git` does: through the
same reference transactions (locks, then checks, then all values at
once), with the same reflog messages, and they refuse in the same
situations with git's messages. What git prints before refusing
(`error:` lines) comes back as the diagnostics of the error.

## List branches

`Repository::branches` is an iterator over local, remote-tracking or
all branches, sorted by name; each `Branch` knows its commit, whether
`HEAD` is on it and (for local branches) its upstream.

```rust,no_run
use rgit::{BranchFilter, Repository};

fn main() -> rgit::Result<()> {
    let repo = Repository::open("/path/to/checkout")?;
    for branch in repo.branches(BranchFilter::All)? {
        let mark = if branch.is_head { '*' } else { ' ' };
        let upstream = branch.upstream.as_ref().map(|u| format!(" [{u}]"));
        println!("{mark} {}{}", branch.shorthand(), upstream.unwrap_or_default());
    }
    Ok(())
}
```

Any other part of the reference namespace is listed with
`Repository::references(prefix)`, which is an iterator as well: the
references are made one by one as the loop asks for them, so a loop that
stops early pays for nothing more.

```rust,no_run
# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open("/path/to/checkout")?;
let first_note = repo.references("refs/notes/")?.next();
let all: Vec<rgit::Reference> = repo.references("refs/")?.collect();
# let _ = (first_note, all);
# Ok(())
# }
```

The iterators `references`, `branches` and `tags` read the reference
store as they go: loose references directory by directory, merged with
`packed-refs`, without collecting the list first.

## Create, rename and delete branches

```rust,no_run
# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open("/path/to/checkout")?;

// `git branch topic HEAD~2`: any revision expression as start point.
repo.create_branch("topic", "HEAD~2", false)?;

// `git branch -m topic feature`: reflog, configuration and the HEADs of
// worktrees on it move along.
repo.rename_branch("topic", "feature", false)?;

// `git branch --set-upstream-to=origin/main feature`
for warning in repo.set_upstream("feature", Some("origin/main"))? {
    eprintln!("{warning}");
}

// `git branch -d feature`; `true` for `-D` (also when not merged).
repo.delete_branch("feature", false)?;
# Ok(())
# }
```

`delete_branch` without `force` refuses a branch that is not merged into
its upstream (or into `HEAD` when it has none) with
`Error::Conflict` ("the branch 'feature' is not fully merged"). A branch
that a worktree has checked out is never deleted or force-moved.

Creating and deleting run the code of `git branch`. A start point that
is a remote-tracking branch becomes the upstream of the new branch as
`branch.autoSetupMerge` says (by default it does); `create_branch_with`
chooses the tracking (`--track`, `--track=inherit`, `--no-track`), forces,
creates the reflog and runs hooks, and tells what upstream was set up:

```rust,no_run
use rgit::{BranchOptions, Tracking};

# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open("/path/to/checkout")?;

// `git branch --track fix main`
let made = repo.create_branch_with(
    "fix",
    Some(b"main".as_slice()),
    BranchOptions::new().tracking(Tracking::Direct),
)?;
for up in &made.upstreams {
    println!("branch 'fix' set up to track '{up}'.");
}

// `git branch --no-track scratch` (start point `HEAD`).
repo.create_branch_with("scratch", None, BranchOptions::new().tracking(Tracking::Never))?;
# Ok(())
# }
```

A start point `<a>...<b>` names the merge base of the two. A symbolic
branch (`git symbolic-ref refs/heads/alias refs/heads/main`) is deleted
by `delete_branch` by itself; what it points to stays.

## Tags

```rust,no_run
use rgit::TagOptions;

# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open("/path/to/checkout")?;

// Lightweight (`git tag last-good HEAD~3`) and annotated
// (`git tag -a -m "Release 1.0" v1.0`); the tagger is the committer of
// the configuration and environment.
repo.create_tag("last-good", "HEAD~3", TagOptions::new())?;
repo.create_tag("v1.0", "HEAD", TagOptions::new().message("Release 1.0"))?;

for tag in repo.tags()? {
    println!("{} -> {} (annotated: {})", tag.shorthand(), tag.target, tag.is_annotated());
}

repo.delete_tag("last-good")?;
# Ok(())
# }
```

The message of an annotated tag is cleaned up like `git tag -m` does
(`TagOptions::cleanup`, by default `strip`: comment lines and surplus
blank lines go), and the reflog message is git's
(`tag: tagging <id> (<subject>, <date>)`, written when the tag has a
reflog, see `TagOptions::create_reflog`).

### Signed tags

An annotated tag is signed like `git tag -s`: `sign_with_key(None)` uses
the configured program and key (`gpg.format`, `gpg.program`,
`user.signingKey`, for SSH `gpg.ssh.defaultKeyCommand`), and
`sign_with_key(Some(key))` is `git tag -u <key>`. The signing code is the
command line's (`rgit_porcelain::signing`); the programs run in the top of
the work tree. `config_signing(true)` reads `tag.gpgSign` and
`tag.forceSignAnnotated` as `git tag -a` does; a library call runs no
programs unless asked to. `sign(callback)` signs with code of your own:
it gets the tag object and returns the signature to append.

```rust,no_run
use rgit::TagOptions;

# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open("/path/to/checkout")?;
// `git tag -s -m "Release 1.1" v1.1`
repo.create_tag("v1.1", "HEAD", TagOptions::new().message("Release 1.1").sign_with_key(None))?;
// Signed only when `tag.gpgSign` says so.
repo.create_tag("v1.2", "HEAD", TagOptions::new().message("Release 1.2").config_signing(true))?;
# Ok(())
# }
```

A signature needs a message (`Error::InvalidArgument` without one). When
the program fails the error is `Error::Refused` with git's message
(`unable to sign the tag`) and what the program said in its
diagnostics; a missing SSH key is `Error::Config`. No tag is made then.

## Switch branches

`Repository::switch` does what `git switch` does: a two-way merge of the
index and the work tree from the commit of `HEAD` to the new one, which
keeps local changes to files that are the same in both commits and
refuses to overwrite the others; then `HEAD` and its reflog.

```rust,no_run
use rgit::{Error, SwitchOptions};

# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open("/path/to/checkout")?;

match repo.switch(SwitchOptions::branch("main")) {
    Ok(outcome) => println!("from {:?} to {:?}", outcome.previous, outcome.head),
    Err(Error::Conflict { message, diagnostics, .. }) => {
        // The files that would be overwritten, as git lists them (the
        // bare paths are in `paths`).
        for d in diagnostics {
            eprintln!("{d}");
        }
        eprintln!("{message}");
    }
    Err(e) => return Err(e),
}

// `git switch -c topic origin/main`, `git switch -C topic`,
// `git switch --detach v1.0`, `git switch --discard-changes main`.
repo.switch(SwitchOptions::create("topic", Some(b"origin/main")))?;
repo.switch(SwitchOptions::create("topic", None).reset_existing(true))?;
repo.switch(SwitchOptions::detach("v1.0"))?;
repo.switch(SwitchOptions::branch("main").force(true))?;
# Ok(())
# }
```

Like `git switch`, it refuses while a merge, rebase, cherry-pick, revert
or `am` session is in progress, and it does not check out a branch that
another worktree has checked out (unless
`SwitchOptions::ignore_other_worktrees`). Files are written through the
same conversions as `git switch` (line endings, `ident`,
`working-tree-encoding`, `smudge` and `process` filter drivers); a
`required` driver that fails gives `Error::Conversion`. In a sparse
checkout only the files inside the patterns are written (see
[sparse](sparse.md)).

## Hooks

By default the library runs no hooks. `run_hooks(true)` on
`BranchOptions`, `TagOptions`, `SwitchOptions` and
`ReferenceTransaction` runs the hooks the command runs:
`reference-transaction` for every reference update (a hook that fails in
the `prepared` phase aborts the transaction, `Error::Conflict`) and, for
`switch`, `post-checkout` (a failing `post-checkout` is a warning; the
switch is done). What the hooks write goes to the diagnostics as
`Level::HookOutput` lines:

```rust,no_run
use rgit::{Level, SwitchOptions};

# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open("/path/to/checkout")?;
repo.switch(SwitchOptions::branch("main").run_hooks(true))?;
for d in repo.take_diagnostics() {
    if d.level == Level::HookOutput {
        println!("hook: {}", d.text);
    }
}
# Ok(())
# }
```

Deleting and renaming take options with the same switch:
`delete_branch_with` (`DeleteBranchOptions`, `force` is `-D`),
`rename_branch_with` (`RenameBranchOptions`, `force` is `-M`) and
`delete_tag_with` (`DeleteTagOptions`). The hook sees what git's hook
sees: a deletion with the null id as old value, a rename as the deletion
of the old name (the new name is written without a transaction, as git
does), and for the current branch the update of `HEAD`.
`WorktreeAddOptions::run_hooks` runs `reference-transaction` for the new
branch and the new worktree's `HEAD`, `ORIG_HEAD` and `AUTO_MERGE`, and
`post-checkout` (`<null> <commit> 1`) in the new worktree; their output
goes to the diagnostics of the repository that called `add_worktree`.

```rust,no_run
use rgit::{DeleteBranchOptions, DeleteTagOptions, RenameBranchOptions, WorktreeAddOptions};

# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open("/path/to/checkout")?;
// `git branch -D old-topic`, `git branch -m master main`, `git tag -d v0.9`
repo.delete_branch_with("old-topic", DeleteBranchOptions::new().force(true).run_hooks(true))?;
repo.rename_branch_with("master", "main", RenameBranchOptions::new().run_hooks(true))?;
repo.delete_tag_with("v0.9", DeleteTagOptions::new().run_hooks(true))?;
// `git worktree add -b review ../review`, with `post-checkout`.
repo.add_worktree("../review", WorktreeAddOptions::new().new_branch("review").run_hooks(true))?;
for d in repo.take_diagnostics() {
    println!("{d}");
}
# Ok(())
# }
```

The plain `delete_branch`, `rename_branch` and `delete_tag` run no hooks.

## Reference transactions

Several updates that happen together or not at all, each with the value
the reference must have (`git update-ref --stdin`):

```rust,no_run
use rgit::Expected;

# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open("/path/to/checkout")?;
let old = repo.rev_parse("refs/heads/main")?;
let new = repo.rev_parse("refs/heads/next")?;

repo.transaction()
    .update("refs/heads/main", new, Expected::Value(old))
    .create("refs/heads/previous-main", old)
    .delete("refs/heads/next", Expected::Value(new))
    .symbolic("refs/remotes/origin/HEAD", "refs/remotes/origin/main")
    .message("rotate main")
    .commit()?;
# Ok(())
# }
```

A reference that does not hold the expected value fails the whole
transaction with `Error::Conflict` (git's "cannot lock ref ... is at ...
but expected ..."); a lock another writer holds is `Error::Locked`.

## Worktrees

```rust,no_run
use rgit::WorktreeAddOptions;

# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open("/src/project")?;

// `git worktree add -b hotfix ../project-hotfix v1.0`; a relative path
// counts from the top of the work tree.
let wt = repo.add_worktree(
    "../project-hotfix",
    WorktreeAddOptions::new().new_branch("hotfix").commit("v1.0"),
)?;

for w in repo.worktrees()? {
    println!("{} {:?} locked: {:?}", w.path.display(), w.branch, w.locked);
}

// `git worktree remove`: refused when the worktree has changes, unless
// forced.
repo.remove_worktree(&wt.path, false)?;
# Ok(())
# }
```

The new worktree is set up as `git worktree add` sets it up, also in
these cases:

- Reftable repositories: the worktree gets its own reftable stack for
  `HEAD` and its other per-worktree references.
- Per-worktree configuration (`extensions.worktreeConfig`): the new
  worktree starts with the main worktree's `config.worktree`, without
  `core.bare` and `core.worktree`.
- Sparse checkouts: the new worktree starts with the current patterns
  (cone or not) and only the files inside them are written.
- Relative links: `WorktreeAddOptions::relative_paths(true)`
  (`--relative-paths`), by default `worktree.useRelativePaths`, links the
  worktree and the repository with relative paths and turns on
  `extensions.relativeWorktrees`.

Like git, the checkout leaves `ORIG_HEAD` and a `reset: moving to HEAD`
entry in the new worktree's `HEAD` reflog.

```rust,no_run
use rgit::WorktreeAddOptions;

# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open("/src/project")?;
// A worktree that can move along with the repository.
repo.add_worktree("../project-review", WorktreeAddOptions::new().relative_paths(true))?;
# Ok(())
# }
```

## Reference names are byte strings

git takes any bytes `git check-ref-format` allows as a reference name,
also bytes that are not UTF-8. The library does the same everywhere a
reference name goes in or comes out (#214, #736):

- **In**: every call that takes a name or a revision expression takes
  `impl AsRef<[u8]>` (`&str`, `&[u8]`, `BString`, `&BStr`), so
  `create_branch(b"caf\xe9", "HEAD", false)` and `rev_parse(b"caf\xe9~1")`
  work like their UTF-8 forms. The one exception is
  `set_upstream(branch, Option<&str>)`: `None` would not infer a type
  through a generic, so `set_upstream_bytes(branch, Option<&[u8]>)` takes
  an upstream that is not UTF-8.
- **Out**: names are `BString` / `&BStr` with the raw bytes: `Reference`,
  `Head`, `Branch` (also `symbolic` and `upstream`), `TagReference`,
  `Worktree::branch`, `UpstreamStatus::{name, shorthand}`,
  `RebaseInProgress::branch`, `InProgress::Bisect::start`,
  `Description::name`, and the `spec` of revision errors.
- **As text**: `Display` of `BStr` is lossy (U+FFFD for bytes that are not
  UTF-8); `.to_str()` (trait `bstr::ByteSlice`) gives a `&str` when the
  name is UTF-8. `Description` prints lossily too; `as_bstr()` has git's
  exact bytes. Error messages (`String`) show such names lossily.
- **Written**: what the library writes holds the raw bytes as git does:
  loose reference files and `packed-refs`, reftable records, reflogs,
  `branch.<name>.*` sections of the configuration, the `tag` header of an
  annotated tag, `HEAD` of a new repository (`InitOptions::initial_branch`)
  and the state files of a rebase.
- `find_reference` refuses a name `check-ref-format --allow-onelevel`
  rejects (`InvalidRefName`) instead of looking it up.

```rust,no_run
use bstr::ByteSlice;

fn main() -> rgit::Result<()> {
    let repo = rgit::Repository::open(".")?;
    repo.create_branch(b"caf\xe9", "HEAD", false)?;
    for branch in repo.branches(rgit::BranchFilter::Local)? {
        match branch.shorthand().to_str() {
            Ok(name) => println!("{name}"),
            Err(_) => println!("{:?} (not UTF-8)", branch.shorthand()),
        }
    }
    let id = repo.rev_parse(b"caf\xe9")?;
    println!("{id}");
    Ok(())
}
```

Internally the reference backend carries such names in a `str` with the
bytes that are not UTF-8 escaped (`rgit-bstr`); the library converts at
its edge, and for UTF-8 names the conversion borrows and costs nothing.

## Errors at a glance

| Situation | Error |
|---|---|
| Name that is not a valid branch or reference name | `InvalidRefName` |
| Branch or tag to delete, rename or switch to does not exist | `ReferenceNotFound` |
| Exists already, checked out elsewhere, not merged, local changes in the way, reference not at the expected value | `Conflict` (with diagnostics) |
| A lock file held by another writer | `Locked` |
| Bare repository for `switch` | `BareRepository` |
| A `required` filter driver failed | `Conversion` |
| A `reference-transaction` hook refused (with `run_hooks`) | `Conflict` |
