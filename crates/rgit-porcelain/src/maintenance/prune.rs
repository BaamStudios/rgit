// SPDX-License-Identifier: MIT
//! Deleting unreachable loose objects (`git prune`,
//! Documentation/git-prune.adoc), then the loose copies of packed objects
//! (`prune-packed`), stale `tmp_*` files and unreachable entries of
//! `.git/shallow`.
//!
//! Reachable means reachable from the starting points of [`super::reach`]
//! or from one of [`PruneOptions::heads`]. With an expiry, unreachable
//! objects newer than the date are kept, and so is everything reachable
//! from them (an old blob of a recent tree); for objects of a cruft pack
//! the time recorded in its `.mtimes` file counts.

use std::path::{Path, PathBuf};

use rgit_hash::ObjectId;
use rgit_odb::ObjectDatabase;
use rgit_progress::callback::Cancel;

use super::reach::{self, BadRef, Sources, Walk};
use super::store;
use crate::Error;

/// Objects that count as recent whatever their age, computed when
/// [`prune`] needs them (after the walk from the references).
pub type RecentObjects<'a> = &'a dyn Fn() -> Result<Vec<ObjectId>, Error>;

/// How [`prune`] works.
#[derive(Clone, Copy)]
pub struct PruneOptions<'a> {
    /// Objects and files modified at or before this time (seconds since
    /// the epoch) go; `u64::MAX` (the default) removes every
    /// unreachable one.
    pub expire: u64,
    /// Only report, remove nothing (`--dry-run`).
    pub dry_run: bool,
    /// More starting points (`git prune <head>...`).
    pub heads: &'a [ObjectId],
    /// The repository has a promisor remote: the walk stops at promisor
    /// objects, which may refer to objects that are not here.
    pub promisor: bool,
    /// Objects that count as recent whatever their age
    /// (`gc.recentObjectsHook`), and what they reach.
    pub recent: Option<RecentObjects<'a>>,
    /// Checked between the fan-out directories.
    pub cancel: Option<&'a Cancel>,
}

impl Default for PruneOptions<'_> {
    fn default() -> Self {
        PruneOptions {
            expire: u64::MAX,
            dry_run: false,
            heads: &[],
            promisor: false,
            recent: None,
            cancel: None,
        }
    }
}

/// One thing [`prune`] removes (or would remove, with
/// [`PruneOptions::dry_run`]), in the order git reports them.
#[derive(Debug, Clone, Copy)]
pub enum Pruned<'a> {
    /// An unreachable loose object (git prints `<id> <type>`). Reported
    /// before its file is removed, so it can still be read.
    Object {
        /// The object.
        id: ObjectId,
    },
    /// The loose copy of an object a pack holds (only reported with
    /// [`PruneOptions::dry_run`]; git prints `rm -f <path>`).
    Packed {
        /// The file, below the objects directory.
        path: &'a Path,
    },
    /// A stale temporary file (git prints `Removing stale temporary file
    /// <path>`).
    Stale {
        /// The file, below the objects directory.
        path: &'a Path,
    },
}

/// Prune the loose objects of the object directory `objects`.
/// `report` is told about every removal as it happens.
///
/// # Errors
/// Cancelled through [`PruneOptions::cancel`] (between the steps, nothing
/// half done), or a reference that cannot be read (`unable to parse object: <name>`) or
/// an object missing on the way from a reference: deleting objects with an
/// incomplete picture of what is reachable would lose data.
pub fn prune(
    sources: &Sources<'_>,
    odb: &ObjectDatabase,
    objects: &Path,
    options: &PruneOptions<'_>,
    report: &mut dyn FnMut(Pruned<'_>),
) -> Result<(), Error> {
    let expire = options.expire;
    let dry_run = options.dry_run;
    let kind = sources.kind;
    let check = || match options.cancel {
        Some(c) => c
            .check()
            .map_err(|_| Error::fatal(super::messages::CANCELLED)),
        None => Ok(()),
    };
    let roots = reach::roots(sources, odb).map_err(|e| match e {
        BadRef::Unparsable(n) | BadRef::Missing(n) => {
            Error::fatal(super::messages::unable_to_parse(&n))
        }
    })?;
    let mut walk = Walk::new(odb, reach::shallow_commits(&sources.common, kind));
    // Only loose objects are pruned: without any (as after `gc`'s
    // repack), what is reachable need not be walked. An object that shows
    // up later on is kept.
    let no_loose = (0..=255u8).all(|fan| {
        store::fan_entries(objects, fan, kind)
            .iter()
            .all(|e| e.id.is_none())
    });
    if no_loose {
        return finish(
            objects, kind, odb, sources, dry_run, expire, None, report, check,
        );
    }
    if options.promisor {
        walk.seen.extend(odb.promisor_objects().iter().copied());
    }
    let strict: Vec<ObjectId> = roots
        .refs
        .iter()
        .map(|(_, id)| *id)
        .chain(options.heads.iter().copied())
        .collect();
    walk.walk(&strict, false)?;
    walk.set_tip_names(roots.names.clone());
    walk.walk(&roots.weak, true)?;
    check()?;

    let loose = store::loose_objects(objects, kind);
    let packs = store::local_packs(odb, &[]);
    if let Some(recent) = options.recent {
        let recent = recent()?;
        if !recent.is_empty() {
            walk.walk(&recent, true)?;
        }
    }
    if expire != u64::MAX {
        // Unreachable but recent objects, and what they reach, stay.
        let mut recent: Vec<ObjectId> = loose
            .iter()
            .filter(|(id, _, mtime)| *mtime > expire && !walk.seen.contains(id))
            .map(|(id, _, _)| *id)
            .collect();
        // Packed objects count by their pack's time, or for a cruft pack
        // by their own recorded time.
        recent.extend(store::recent_packed(&packs, expire).filter(|id| !walk.seen.contains(id)));
        walk.walk(&recent, true)?;
    }
    drop(loose);
    finish(
        objects,
        kind,
        odb,
        sources,
        dry_run,
        expire,
        Some(&walk.seen),
        report,
        check,
    )
}

/// Remove the unreachable loose objects older than `expire` (none when
/// `seen`, the reachable objects, is not known), the loose copies of
/// packed objects and stale temporary files.
#[allow(clippy::too_many_arguments)]
fn finish(
    objects: &Path,
    kind: rgit_hash::HashKind,
    odb: &ObjectDatabase,
    sources: &Sources<'_>,
    dry_run: bool,
    expire: u64,
    seen: Option<&rgit_hash::OidSet>,
    report: &mut dyn FnMut(Pruned<'_>),
    check: impl Fn() -> Result<(), Error>,
) -> Result<(), Error> {
    let packs = store::local_packs(odb, &[]);
    for fan in 0..=255u8 {
        check()?;
        let entries = store::fan_entries(objects, fan, kind);
        if entries.is_empty() {
            continue;
        }
        for e in entries {
            if let Some(id) = e.id {
                if seen.is_none_or(|s| s.contains(&id)) || e.mtime > expire {
                    continue;
                }
                report(Pruned::Object { id });
                if !dry_run {
                    let _ = std::fs::remove_file(&e.path);
                }
            } else if e.temporary && e.mtime <= expire {
                remove_stale(objects, &e.path, dry_run, report);
            }
        }
        if !dry_run {
            let _ = std::fs::remove_dir(objects.join(format!("{fan:02x}")));
        }
    }

    store::prune_packed(objects, objects, kind, &packs, dry_run, &mut |path| {
        report(Pruned::Packed { path });
    })?;

    for dir in [objects.to_path_buf(), objects.join("pack")] {
        for (path, mtime) in store::temporary_files(&dir) {
            if mtime <= expire {
                remove_stale(objects, &path, dry_run, report);
            }
        }
    }

    if !dry_run {
        reach::prune_shallow(odb, &sources.common, kind);
    }
    Ok(())
}

/// Report and remove a stale temporary file.
fn remove_stale(objects: &Path, path: &Path, dry_run: bool, report: &mut dyn FnMut(Pruned<'_>)) {
    // Shown below the objects directory as the caller named it.
    let shown: PathBuf = path
        .strip_prefix(objects)
        .map(|rel| objects.join(rel))
        .unwrap_or_else(|_| path.to_path_buf());
    let shown = rgit_fs::path::to_slash(shown);
    report(Pruned::Stale { path: &shown });
    if !dry_run {
        let _ = std::fs::remove_file(path);
    }
}
