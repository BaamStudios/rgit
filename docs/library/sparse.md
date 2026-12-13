# Sparse checkout and the sparse index

A sparse checkout keeps only part of the tracked files in the work tree
(git-sparse-checkout(1)): `core.sparseCheckout` is on and
`$GIT_DIR/info/sparse-checkout` holds the patterns, in cone mode
(`core.sparseCheckoutCone`, whole directories) or as gitignore-style
patterns. Index entries outside the patterns carry the skip-worktree bit.
With `index.sparse` and cone mode, the index file stores a directory
outside the cone as one *sparse directory entry* (the tree id) instead of
its files: the sparse index.

The library honours both; nothing has to be switched on.

## What the facade does

| Operation | In a sparse checkout |
| --- | --- |
| `Repository::status`, `Repository::diff`, `Repository::index` | read the index with sparse directories expanded; skip-worktree files are not reported as deleted; a skip-worktree file present in the work tree loses the bit (unless `sparse.expectFilesOutsideOfPatterns`) |
| `Repository::add` | leaves files outside the patterns and skip-worktree entries alone and lists them in `AddOutcome::outside_sparse` (git exits with 1); `AddOptions::sparse(true)` is `git add --sparse` |
| `Repository::reset`, `Repository::restore` | new entries outside the patterns get the skip-worktree bit; `--hard` and `restore --worktree` write no file outside the patterns |
| `Repository::add_worktree` | the new worktree starts with the current patterns (in its own `info/sparse-checkout`) and writes only the files inside them, as `git worktree add` does |
| `Repository::switch`, `Repository::merge` (and cherry-pick, revert, rebase) | update only the files inside the patterns; files the update could not bring in line are warnings in the diagnostics |
| every index write | a sparse index is written sparse again, as git would (new directories outside the cone collapsed, directories listed file by file kept so) |

```rust,no_run
use rgit::{AddOptions, OpenOptions, SwitchOptions};

fn main() -> rgit::Result<()> {
    let repo = OpenOptions::new().discover(".")?;
    let done = repo.add(["."], AddOptions::new())?;
    for path in &done.outside_sparse {
        eprintln!("outside of the sparse checkout, not added: {path}");
    }
    repo.switch(SwitchOptions::branch("topic"))?;
    for d in repo.take_diagnostics() {
        eprintln!("{d}");
    }
    Ok(())
}
```

## Removing files

`Repository::remove` leaves paths outside the patterns alone, as
`git rm` does: the paths inside are removed and the call ends with
`Error::OutsideSparse`, whose `paths` are what git lists (`The following
paths and/or pathspecs matched paths that exist outside of your
sparse-checkout definition, ...`) and whose `done` are the paths
removed; its exit code is 1. `RemoveOptions::sparse(true)` (`--sparse`)
removes them too, `ignore_unmatch(true)` keeps quiet about them.

```rust,no_run
use rgit::{Error, OpenOptions, RemoveOptions};

fn main() -> rgit::Result<()> {
    let repo = OpenOptions::new().discover(".")?;
    match repo.remove(["docs/", "src/old.rs"], RemoveOptions::new().recursive(true)) {
        Ok(removed) => println!("{} removed", removed.len()),
        Err(Error::OutsideSparse { paths, done }) => {
            println!("{} removed; outside the sparse checkout: {paths:?}", done.len());
        }
        Err(e) => return Err(e),
    }
    Ok(())
}
```

## The building blocks (`rgit_porcelain::sparse`)

The command line and the facade share the code in
`rgit_porcelain::sparse`. Everything is a value of one operation; nothing
is kept per process:

- `load`, `clear_present`, `Outside`: the patterns, the skip-worktree
  bits of files that are present after all, and what `add`/`rm`/`mv`
  leave alone.
- `SparseIndex` (from `SparseSettings::of`): git's notion of a "sparse"
  or "expanded" in-memory index and the layout read. It is told what
  happens to the index (`after_read`, `ensure_full`, `expand_for_path`,
  `expand_for_pathspec`, `unpacked`) and collapses it when written
  (`transform`). What git traces or advises on the way arrives as
  `SparseEvent`s at the callback given to `set_events` (the command line
  turns them into trace2 regions and `advice.sparseIndexExpanded`).
- `IndexIo`: the hooks of one index read or write: the tree reader that
  expands sparse directory entries, the `SparseIndex` and an observer
  told the path of every index file written.
- `IndexWatch`: the bookkeeping of the `post-index-change` hook (which
  index file, what changed besides the entries).

```rust,no_run
use rgit_porcelain::sparse::{IndexIo, SparseIndex, SparseSettings, tree_reader};

fn stage(repo: &rgit_porcelain::Repo) -> Result<(), Box<dyn std::error::Error>> {
    let env = rgit_config::SystemEnv::default();
    let mut sparse = SparseIndex::new(SparseSettings::of(repo, &env), repo.odb.clone());
    let path = repo.setup.cwd.join(repo.index_path());
    let reader = tree_reader(&repo.odb);
    let mut index = IndexIo::new()
        .tree_reader(&reader)
        .read(&path, repo.hash, &rgit_index::ReadOptions::default(), None)?;
    sparse.after_read(&mut index);
    // ... change `index` ...
    IndexIo::new().sparse(&sparse).write(
        &index,
        &path,
        &rgit_fs::LockOptions::outside_repository(),
        &rgit_index::WriteOptions::default(),
    )?;
    Ok(())
}
```

## Performance

Reading expands the sparse directory entries once per operation; the
per-path work (pattern checks in `add`, the reset and unpack callbacks)
borrows the patterns and allocates nothing per path. The command line
additionally keeps sparse directory entries in memory on its hot paths
(`read_index_sparse`); the facade does not do that yet, so its work is
O(files in HEAD) rather than O(files checked out).

## Changing the patterns

`git sparse-checkout set`, `add`, `reapply`, `disable` and `list` are
methods of `Repository`:

| git | Library |
|---|---|
| `git sparse-checkout set [--[no-]cone] [--[no-]sparse-index] [--skip-checks] <patterns>` | `sparse_checkout_set(patterns, SparseCheckoutOptions)` |
| `git sparse-checkout add [--skip-checks] <patterns>` | `sparse_checkout_add(patterns, SparseCheckoutOptions)` |
| `git sparse-checkout reapply [--[no-]cone] [--[no-]sparse-index]` | `sparse_checkout_reapply(SparseCheckoutOptions)` |
| `git sparse-checkout disable` | `sparse_checkout_disable()`, `sparse_checkout_disable_with(SparseCheckoutOptions)` (only its `cancel`) |
| `git sparse-checkout list` | `sparse_checkout_list()` → `SparsePatterns` |

```rust,no_run
use rgit::{SparseCheckoutOptions, SparsePatterns};

# fn main() -> rgit::Result<()> {
// Cone mode: only `src/` and `docs/` (and the files at the top).
let repo = rgit::Repository::open("/path/to/checkout")?;
repo.sparse_checkout_set(["src", "docs"], SparseCheckoutOptions::new().sparse_index(true))?;
for d in repo.take_diagnostics() {
    // Files left behind because of local changes, directories outside
    // the cone with untracked files.
    eprintln!("{d}");
}

// A handle keeps the configuration it was opened with: open the
// repository again to work with the new settings.
let repo = rgit::Repository::open("/path/to/checkout")?;
repo.sparse_checkout_add(["tests"], SparseCheckoutOptions::new())?;

let repo = rgit::Repository::open("/path/to/checkout")?;
if let SparsePatterns::Cone(dirs) = repo.sparse_checkout_list()? {
    assert!(dirs.iter().any(|d| d == "tests"));
}
# Ok(())
# }
```

The work tree is updated first, the pattern file
(`$GIT_DIR/info/sparse-checkout`, through its lock) afterwards, so a
failed update leaves the old patterns. The settings
(`core.sparseCheckout`, `core.sparseCheckoutCone`, `index.sparse`) go to
the worktree's `config.worktree`; `extensions.worktreeConfig` is turned
on first, as git does. A file with local changes or a conflict is not
removed: it stays, with a warning in the diagnostics, until a later
`sparse_checkout_reapply`. In cone mode a directory outside the cone that
holds only ignored files is removed; one with other untracked files
stays, with git's warning.

`SparseCheckoutOptions::cancel` takes a `Cancel` token. It is checked
when the call starts and once more after the new patterns are worked out,
before the first write; a cancelled call returns `Error::Cancelled` and
changes nothing. Once writing has begun the call completes, so the
settings, the pattern file, the index and the work tree agree.

Non-cone patterns are lines of a gitignore-style file (no patterns at
all is `/*` and `!/*/`, the files at the top). A pattern without a
leading `/` that names tracked paths gets git's warning about a leading
slash (`skip_checks(true)` turns that off, and in cone mode allows a
directory that is a file in the index).

| Situation | Error |
|---|---|
| `add`, `reapply` or `list` without a sparse checkout | `Refused` (git's message) |
| `add` in cone mode to patterns that are not in cone form | `Refused` |
| A cone directory that is a file in the index | `InvalidArgument` |
| The configuration cannot be written | `Config` |
| The index or the pattern file is locked | `Locked` |
| Bare repository | `BareRepository` |

The building blocks (the new pattern file, the listing, the settings, the
cone-mode cleanup) are `rgit_porcelain::sparse_checkout`, which
`rgit sparse-checkout` uses too.
