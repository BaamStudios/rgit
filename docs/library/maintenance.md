# Maintenance: counting, packing, pruning, gc and fsck

This page shows how to keep a repository in shape with the `rgit-lib` facade
(ADR 0005, step 11, #733): count its objects, pack its references and
objects, drop unreachable objects, write the commit-graph and the
multi-pack index, run `gc` and the tasks of `git maintenance`, and check
it with `fsck`. Everything runs in the calling process; nothing is
printed and no background process is started.

Every long operation takes progress meters and a [`Cancel`] token in its
options (`maintenance_run` through `maintenance_run_with`). The defaults are hidden meters
and no token.

## How big is the repository?

`count_objects` answers like `git count-objects -v`. Files that do not
belong in the object directory are counted as garbage and come back as
warnings.

```rust,no_run
fn main() -> rgit::Result<()> {
    let repo = rgit::Repository::open(".")?;
    let counts = repo.count_objects()?;
    println!(
        "{} loose objects ({} KiB), {} objects in {} packs ({} KiB)",
        counts.loose,
        counts.loose_size / 1024,
        counts.in_pack,
        counts.packs,
        counts.pack_size / 1024
    );
    for warning in repo.take_diagnostics() {
        eprintln!("{warning}");
    }
    Ok(())
}
```

## Clean up: gc

`gc` does what `git gc` does with the settings of the repository, in
git's order: it packs the references (`gc.packRefs`), expires the
reflogs (`gc.reflogExpire`, `gc.reflogExpireUnreachable`), prunes stale
work trees (`gc.worktreePruneExpire`, three months) and old `rerere`
records (`gc.rerereResolved`, `gc.rerereUnresolved`), repacks everything
reachable into one pack, puts the unreachable objects younger than the
prune date (`gc.pruneExpire`, two weeks) into a cruft pack and drops the
older ones, and writes the commit-graph (`gc.writeCommitGraph`). With
`gc.cruftPacks=false` the unreachable objects stay loose instead. A
`gc.pid` file keeps two runs apart, also with a `git gc` of another
process. The steps run in this process; the selections are shared with
`rgit gc` and its sub-commands (`rgit_porcelain::maintenance::gc`,
`cruft`, `store::write_cruft_pack`, `rgit_porcelain::worktrees::prune`).

```rust,no_run
fn main() -> rgit::Result<()> {
    let repo = rgit::Repository::open(".")?;

    // `git gc --auto`: only when there are many loose objects or packs.
    let report = repo.gc(&rgit::GcOptions::new().auto(true))?;
    if !report.ran {
        println!("nothing to do");
    }

    // `git gc --aggressive --prune=now`.
    let now = std::time::SystemTime::now();
    let report = repo.gc(&rgit::GcOptions::new().aggressive(true).prune_before(now))?;
    println!(
        "{} packs written, {} objects pruned, commit-graph of {} commits",
        report.repack.packs.len(),
        report.prune.objects,
        report.commit_graph.commits
    );
    println!(
        "{} reflog entries expired, stale work trees pruned: {:?}",
        report.reflogs.pruned, report.worktrees
    );

    // An automatic run that asks the `pre-auto-gc` hook first.
    repo.gc(&rgit::GcOptions::new().auto(true).run_hooks(true))?;
    Ok(())
}
```

Hooks run only with `run_hooks(true)` (a library call starts no
programs unless asked to), with the handle's child environment:

- `pre-auto-gc`: when it fails, the automatic run does nothing (`ran` is
  false).
- `gc.recentObjectsHook`: the objects its commands print count as
  recent, whatever their age, in the cruft pack and in `prune`. With the
  hook configured but `run_hooks` off, `gc` (and `repack` with a cruft
  expiration, and `prune`) fail with `Error::Unsupported` rather than
  drop what the hook would keep. What a hook prints to standard error
  becomes a warning in `take_diagnostics`.

`gc.maxCruftSize` splits the cruft pack, and `gc.repackFilter` with
`gc.repackFilterTo` moves the filtered-out objects into a pack of their
own (see `RepackOptions::filter` below).

There is no detached background run (`gc.autoDetach`, `gc.log`): the
library never forks. A caller that wants gc off its main path runs it
on a thread of its own, with a handle opened there, and can stop it
with `GcOptions::cancel`:

```rust,no_run
fn main() -> rgit::Result<()> {
    let cancel = rgit::Cancel::new();
    let stop = cancel.clone();
    let worker = std::thread::spawn(move || -> rgit::Result<rgit::GcReport> {
        let repo = rgit::Repository::open(".")?;
        repo.gc(&rgit::GcOptions::new().auto(true).cancel(stop))
    });
    // ... the program carries on; on shutdown:
    cancel.cancel();
    match worker.join().expect("gc thread panicked") {
        Ok(report) => println!("gc ran: {}", report.ran),
        Err(rgit::Error::Cancelled) => println!("gc stopped"),
        Err(e) => return Err(e),
    }
    Ok(())
}
```

## Packing: repack

`repack` takes the options of `git repack`. Without options the
reachable loose objects that no pack has go into a new pack; `all`
packs everything reachable into one pack, and `delete` removes what the
new pack makes redundant. `loosen_unreachable` keeps the unreachable
objects of the replaced packs as loose objects (`-A`); `cruft` puts
them and the unreachable loose objects into one cruft pack (`--cruft`,
with a `.mtimes` file), dropping those older than `cruft_expiration`.

```rust,no_run
fn main() -> rgit::Result<()> {
    let repo = rgit::Repository::open(".")?;
    let options = rgit::RepackOptions::new()
        .all(true)
        .delete(true)
        .local(true)
        .write_midx(true);
    let report = repo.repack(&options)?;
    println!("{} new packs, {} deleted", report.packs.len(), report.deleted_packs);
    Ok(())
}
```

```rust,no_run
fn main() -> rgit::Result<()> {
    let repo = rgit::Repository::open(".")?;
    // `git repack -d -l --cruft --cruft-expiration=2.weeks.ago`.
    let two_weeks = std::time::Duration::from_secs(14 * 24 * 3600);
    let options = rgit::RepackOptions::new()
        .cruft(true)
        .cruft_expiration(std::time::SystemTime::now() - two_weeks)
        .delete(true)
        .local(true);
    repo.repack(&options)?;
    Ok(())
}
```

More of `git repack`:

- `geometric(factor)` (`--geometric`): the packs that break a geometric
  progression of object counts are rolled up, with the loose objects,
  into one new pack; with `write_midx` a multi-pack index prefers the
  largest pack. It cannot be combined with `all`, `loosen_unreachable`
  or `cruft`.
- `max_cruft_size` (`--max-cruft-size`, `gc.maxCruftSize`) splits the
  cruft pack; `combine_cruft_below_size` leaves existing cruft packs of
  at least that size alone.
- `filter(spec)` (`--filter`; several combine) leaves the objects the
  filter drops out of the new pack and writes them, with the rest of
  the replaced packs, into a pack of their own; `filter_to(prefix)`
  (`--filter-to`) puts that pack elsewhere (the objects are then gone
  from the repository unless that directory is made an alternate). The
  blobs of the index are always kept, and when nothing is left out the
  second pack is empty, both as in git; `sparse:oid=` filters are
  refused.
- `run_hooks` runs `gc.recentObjectsHook` for an expiring cruft repack.

```rust,no_run
fn main() -> rgit::Result<()> {
    let repo = rgit::Repository::open(".")?;
    // `git repack --geometric=2 -d --write-midx`.
    repo.repack(&rgit::RepackOptions::new().geometric(2).delete(true).write_midx(true))?;
    // `git repack -a -d --filter=blob:limit=1m --filter-to=/srv/blobs/pack`.
    repo.repack(
        &rgit::RepackOptions::new()
            .all(true)
            .delete(true)
            .filter("blob:limit=1m")
            .filter_to("/srv/blobs/pack"),
    )?;
    Ok(())
}
```

Reachability bitmaps are left to the `rgit` command.

## Dropping unreachable objects: prune

`prune` deletes loose objects that nothing reaches and that are older
than the expiry (all of them by default, like `git prune`). Reflogs,
indexes and `HEAD` of every work tree count as reaching. `prune_each`
hands over what goes, before it goes; with `dry_run` nothing is deleted.

```rust,no_run
fn main() -> rgit::Result<()> {
    let repo = rgit::Repository::open(".")?;
    let week = std::time::Duration::from_secs(7 * 24 * 3600);
    let options = rgit::PruneOptions::new()
        .expire(std::time::SystemTime::now() - week)
        .dry_run(true);
    repo.prune_each(&options, |pruned| {
        if let rgit::Pruned::Object(id) = pruned {
            println!("would remove {id}");
        }
    })?;
    Ok(())
}
```

A repository with `extensions.preciousObjects` refuses `prune` and a
deleting `repack`.

## References, commit-graph and multi-pack index

```rust,no_run
fn main() -> rgit::Result<()> {
    let repo = rgit::Repository::open(".")?;
    // `git pack-refs --all`.
    repo.pack_refs(&rgit::PackRefsOptions::new().all(true))?;
    // `git commit-graph write --reachable --split`.
    let graph = repo.commit_graph_write(&rgit::CommitGraphOptions::new().split(true))?;
    println!("commit-graph of {} commits", graph.commits);
    // `git multi-pack-index write`.
    if let Some(checksum) = repo.multi_pack_index_write(&rgit::MultiPackIndexOptions::new())? {
        println!("multi-pack index {checksum}");
    }
    Ok(())
}
```

## Automatic maintenance

`maintenance_run_auto` is `git maintenance run --auto`, the step git
runs after `commit`, `merge`, `fetch` and others (and the library's
`commit` with `CommitOptions::auto_maintenance`). It does nothing when
`maintenance.auto` (else `gc.auto=0`) switches it off or another run
holds `objects/maintenance.lock`. Otherwise it takes the tasks
`maintenance.strategy` and `maintenance.<task>.enabled` select (without
a strategy, as in git 2.56: `pack-refs`, `reflog-expire`,
`geometric-repack`, `commit-graph`, `worktree-prune`, `rerere-gc`;
`gc` with the `gc` and `incremental` strategies) and runs those whose
`maintenance.<task>.auto` threshold is reached (`gc.auto` and
`gc.autoPackLimit` for `gc`). The selection and the thresholds are the
code of `rgit maintenance run` (`rgit_porcelain::maintenance::auto`).

With `run_hooks(true)` the `pre-auto-gc` hook is asked first and
`gc.recentObjectsHook` runs for `gc` and `geometric-repack`; without it,
those two tasks are skipped with a warning when the hook is configured.
A failing task does not stop the others: `failed` lists it and the error
is a warning. There is no detached run; run it on a thread of its own
as shown for `gc`.

```rust,no_run
fn main() -> rgit::Result<()> {
    let repo = rgit::Repository::open(".")?;
    let options = rgit::MaintenanceAutoOptions::new().run_hooks(true);
    let report = repo.maintenance_run_auto(&options)?;
    for task in &report.ran {
        println!("ran {}", task.name());
    }
    for d in repo.take_diagnostics() {
        eprintln!("{d}");
    }
    Ok(())
}
```

## Scheduled maintenance

`maintenance_run` runs tasks of `git maintenance run` in the order
given, in this process:

- `Gc`: `gc` as above.
- `CommitGraph`: a new split layer of the commit-graph (skipped with
  `core.commitGraph=false`).
- `PackRefs`: `pack_refs` with `--all --auto`.
- `Prefetch`: fetch every remote (not `remote.<name>.skipFetchAll`) into
  `refs/prefetch/`, pruning, without tags and `FETCH_HEAD`
  (`FetchOptions::prefetch`); the remote-tracking branches stay.
- `LooseObjects`: delete the loose objects a pack has, then pack up to
  `maintenance.loose-objects.batchSize` (50000) loose objects into a
  `loose-*.pack`.
- `ReflogExpire`, `WorktreePrune`, `RerereGc`: the gc steps of the same
  names.

- `IncrementalRepack`: write the multi-pack index, delete the packs it
  takes no object from (`multi-pack-index expire`), and roll the small
  packs into one (`multi-pack-index repack`, batch size one more than
  the second-largest pack); skipped with `core.multiPackIndex=false`.
- `GeometricRepack`: a geometric repack with
  `maintenance.geometric-repack.splitFactor` (2) and a multi-pack index;
  when every pack would be rolled up, a cruft repack expiring at
  `gc.pruneExpire` (two weeks) instead.

The command line and the library share these steps
(`rgit_porcelain::maintenance::{midx, geometric}`). Scheduling
(`maintenance start`, `register`) is the command's business.

```rust,no_run
fn main() -> rgit::Result<()> {
    use rgit::MaintenanceTask;
    let repo = rgit::Repository::open(".")?;
    repo.maintenance_run(&[
        MaintenanceTask::Prefetch,
        MaintenanceTask::LooseObjects,
        MaintenanceTask::PackRefs,
        MaintenanceTask::CommitGraph,
    ])?;
    Ok(())
}
```

## Checking: fsck

`fsck_each` runs the checker of `rgit fsck` (`rgit_porcelain::fsck`):
it checks the reference files, reads every object once, checks its hash
and its content (the checks of fsck-msgids, with `fsck.<msg-id>`,
`fsck.skipList` and `strict`; `.gitmodules` and `.gitattributes` blobs
too), marks what the refs, reflogs and indexes (with their cache trees)
reach, verifies the pack, reverse index, bitmap, multi-pack index and
commit-graph files and reports what it finds as typed values, in the
order `git fsck` prints them; `fsck` only counts. Problems of the
repository are findings, not errors; `FsckReport::exit_code` is the exit
code `git fsck` would end with.

```rust,no_run
fn main() -> rgit::Result<()> {
    use rgit::FsckFinding;
    let repo = rgit::Repository::open(".")?;
    let report = repo.fsck_each(&rgit::FsckOptions::new().strict(true), |finding| match finding {
        FsckFinding::Object { id, message_id, detail, .. } => {
            println!("object {id}: {message_id}: {detail}")
        }
        FsckFinding::BrokenLink { from, id, kind } => println!("broken link from {from} to {kind} {id}"),
        FsckFinding::Missing { id, kind } => println!("missing {kind} {id}"),
        FsckFinding::Reference { name, message_id, detail, .. } => {
            println!("{name}: {message_id}: {detail}")
        }
        FsckFinding::Dangling { id, kind } => println!("dangling {kind} {id}"),
        other => println!("{other:?}"),
    })?;
    println!("{} objects, {} errors", report.objects, report.errors);
    Ok(())
}
```

`FsckOptions` also takes `root` and `tags` (report root commits and tags),
`dangling`, `unreachable`, `reflogs`, `full` (alternates),
`references`, `connectivity_only` and `lost_found` (write the dangling
objects to `lost-found` in the git directory), as `git fsck` does.

Not checked by the library: a reftable stack (the command line checks it
with `rgit refs verify`'s code); `HEAD` of every worktree is checked in
both backends.

## Progress and cancelling

Options of `repack`, `gc`, `commit_graph_write`, `multi_pack_index_write`
and `fsck` take `Meters`; hidden meters are the default. Drawing them
needs a receiver of their text, `rgit::Sink`:

```rust,no_run
use std::sync::Arc;

struct Stderr;
impl rgit::Messages for Stderr {
    fn message(&self, _level: rgit::MessageLevel, text: &str) {
        eprint!("{text}");
    }
}

# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open("/srv/git/project.git")?;
let meters = rgit::Meters::new(rgit::Sink::new(Arc::new(Stderr)), 80);
repo.gc(&rgit::GcOptions::new().meters(meters))?;
# Ok(())
# }
```

A `Cancel` token stops `prune`, `repack`, `gc`, `commit_graph_write` and
`fsck` with `Error::Cancelled` between steps; `multi_pack_index_write`
checks it before it starts, `maintenance_run_with` and
`maintenance_run_auto` before each task (tasks done stay done). A cancelled `repack` never
deletes anything before its new pack is complete.

```rust,no_run
fn main() -> rgit::Result<()> {
    let repo = rgit::Repository::open(".")?;
    let cancel = rgit::Cancel::new();
    let stopper = cancel.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(60));
        stopper.cancel();
    });
    match repo.gc(&rgit::GcOptions::new().cancel(cancel)) {
        Err(rgit::Error::Cancelled) => println!("stopped after a minute"),
        other => {
            other?;
        }
    }
    Ok(())
}
```

[`Cancel`]: https://docs.rs/rgit/latest/rgit/struct.Cancel.html
