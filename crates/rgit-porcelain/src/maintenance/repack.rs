// SPDX-License-Identifier: MIT
//! The steps of `git repack` (Documentation/git-repack.adoc) that decide
//! what goes into the new pack and clean up after it: [`select`] walks
//! what is reachable and chooses the objects (writing the promisor pack
//! of a partial clone on the way), [`loosen_unreachable`] turns the
//! unreachable objects of the replaced packs into loose objects (`-A`),
//! and [`delete_replaced`] removes the replaced packs (`-d`).
//!
//! The command line runs these steps with the features that are its own
//! around them (`--geometric`, `--filter`, cruft packs, bitmaps); the
//! facade `rgit-lib` runs them for its `repack` and `gc`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use rgit_hash::ObjectId;
use rgit_object::ObjectKind;
use rgit_odb::ObjectDatabase;
use rgit_pack::write::ListedObject;
use rgit_progress::callback::Sink;

use super::reach::{self, BadRef, Sources, Walk};
use super::store::{self, LocalPack, PackOptions};
use crate::Error;

/// How [`select`] chooses.
#[derive(Debug, Clone, Copy)]
pub struct SelectOptions<'a> {
    /// Objects left out of the promisor pack (`--drop-filtered`).
    pub dropped: &'a HashSet<ObjectId>,
    /// Pack the objects of kept packs too (`--pack-kept-objects`).
    pub pack_kept: bool,
    /// Leave out objects borrowed from alternates (`-l`).
    pub local: bool,
    /// Everything reachable goes into the new pack (`-a`, `-A`,
    /// `--cruft`); else only the reachable loose objects no pack has.
    pub pack_everything: bool,
    /// The unreachable objects of the replaced packs and the unreachable
    /// loose objects go into the new pack as well (`-k`).
    pub keep_unreachable: bool,
    /// The repository has a promisor remote: promisor objects go into one
    /// promisor pack, the walk stops at them.
    pub partial: bool,
    /// A bitmap is to be written in a partial clone: every object the
    /// chosen ones refer to must be chosen as well.
    pub check_closure: bool,
}

/// What [`select`] chose.
pub struct Selection<'a> {
    /// The local packs before the repack (`.keep` and kept ones marked).
    pub packs: Vec<LocalPack>,
    /// The loose objects before the repack: id, file, modification time.
    pub loose: Vec<(ObjectId, PathBuf, u64)>,
    /// Their ids.
    pub loose_ids: HashSet<ObjectId>,
    /// The walk of what is reachable.
    pub walk: Walk<'a>,
    /// What the references under `refs/tags/` point to (peeled too), for
    /// [`rgit_pack::write::pack_order_tagged`].
    pub tagged: rgit_hash::OidSet,
    /// The objects of the new pack, in walk order; `None`: all of
    /// `walk.listed` (not copied).
    chosen: Option<Vec<ListedObject>>,
    /// The promisor pack written (`pack-<hash>.pack`).
    pub promisor_pack: Option<String>,
}

impl Selection<'_> {
    /// The objects of the new pack, in walk order.
    pub fn chosen(&self) -> &[ListedObject] {
        self.chosen.as_deref().unwrap_or(&self.walk.listed)
    }

    /// What the annotated tags of [`Selection::chosen`] point to (for
    /// [`rgit_pack::write::pack_order`]): as the walk found them, and
    /// read from `odb` for tags added outside the walk.
    pub fn tag_targets(&self, odb: &ObjectDatabase) -> rgit_hash::OidMap<ObjectId> {
        let mut out = self.walk.tag_targets.clone();
        if self.chosen.is_some() {
            let extra: Vec<ListedObject> = self
                .chosen()
                .iter()
                .filter(|o| o.kind == rgit_object::ObjectKind::Tag && !out.contains_key(&o.id))
                .copied()
                .collect();
            out.extend(rgit_pack::write::tag_targets(odb, &extra));
        }
        out
    }

    /// Whether a kept pack holds `id`.
    pub fn in_kept(&self, id: &ObjectId) -> bool {
        self.packs.iter().any(|p| p.keep && p.pack.contains(id))
    }
}

/// Walk what is reachable and choose the objects of the new pack from
/// the local `packs` ([`store::local_packs`], kept ones marked) and the
/// loose objects. In a
/// partial clone with [`SelectOptions::pack_everything`] the objects of
/// the promisor packs are written into one new promisor pack here.
/// Reflogs that name pruned objects are reported to `sink` as warnings.
///
/// # Errors
/// A broken reference (`bad object <name>`), an object missing on the way
/// from a reference, a pack that cannot be written, or (with
/// [`SelectOptions::check_closure`]) an object the chosen ones refer to
/// that is not chosen.
pub fn select<'a>(
    sources: &Sources<'_>,
    odb: &'a ObjectDatabase,
    objects_dir: &Path,
    packs: Vec<LocalPack>,
    pack_options: &PackOptions,
    options: &SelectOptions<'_>,
    sink: &Sink,
) -> Result<Selection<'a>, Error> {
    let kind = sources.kind;
    let pack_dir = objects_dir.join("pack");
    let loose: Vec<(ObjectId, PathBuf, u64)> = store::loose_objects(objects_dir, kind);
    let loose_ids: HashSet<ObjectId> = loose.iter().map(|(id, _, _)| *id).collect();
    let in_kept = |id: &ObjectId| packs.iter().any(|p| p.keep && p.pack.contains(id));
    let in_local_pack = |id: &ObjectId| packs.iter().any(|p| p.pack.contains(id));
    let is_local = |id: &ObjectId| loose_ids.contains(id) || in_local_pack(id);
    let pack_everything = options.pack_everything;

    // What is reachable. Promisor objects are left to the promisor packs.
    let mut walk = Walk::new(odb, reach::shallow_commits(&sources.common, kind));
    if options.partial {
        // The walk stops at the objects of promisor packs and passes over
        // missing objects they refer to; an object they refer to that is
        // here outside the promisor packs (a blob in the index, say) is
        // still packed when reachable.
        let in_packs = odb.promisor_pack_objects();
        walk.names_inexact();
        walk.seen.extend(
            odb.promisor_objects()
                .iter()
                .filter(|id| in_packs.contains(id) || !odb.contains(id))
                .copied(),
        );
    }
    let needs_walk = pack_everything || !loose_ids.is_empty();
    if needs_walk {
        let roots = reach::roots(sources, odb).map_err(|e| match e {
            BadRef::Unparsable(n) | BadRef::Missing(n) => {
                Error::fatal(super::messages::bad_object(&n))
            }
        })?;
        for name in reach::pruned_reflogs(sources, odb) {
            sink.warning(&super::messages::reflog_references_pruned(&name));
        }
        // Missing reflog entries are skipped, but not a missing parent of
        // a commit only a reflog reaches.
        walk.strict_parents = true;
        // One walk from all the tips, so that commits of the same date
        // come out in the order git's single queue gives them.
        let mut tips: Vec<ObjectId> = roots.refs.iter().map(|(_, id)| *id).collect();
        // Trees and blobs the index and reflogs name come after the
        // commits, as the pending objects of git's walk do.
        let (commits, others): (Vec<ObjectId>, Vec<ObjectId>) =
            roots.weak.iter().filter(|id| odb.contains(id)).partition(
                |id| matches!(odb.header(id), Ok(Some(h)) if h.kind == ObjectKind::Commit),
            );
        tips.extend(commits);
        walk.walk(&tips, false)?;
        walk.walk(&others, true)?;
    }

    // What goes into the new pack: a copy of the walk's list only when
    // objects are left out or added.
    let take = |o: &ListedObject| {
        (options.pack_kept || !in_kept(&o.id))
            && (!options.local || is_local(&o.id))
            && (pack_everything || (loose_ids.contains(&o.id) && !in_local_pack(&o.id)))
    };
    let mut chosen: Option<Vec<ListedObject>> = if walk.listed.iter().all(take) {
        None
    } else {
        Some(walk.listed.iter().filter(|o| take(o)).copied().collect())
    };
    if pack_everything && options.keep_unreachable {
        let mut extra: Vec<ObjectId> = Vec::new();
        for p in packs.iter().filter(|p| !p.keep) {
            extra.extend(p.pack.index().ids().filter(|id| !walk.seen.contains(id)));
        }
        extra.extend(loose_ids.iter().filter(|id| !walk.seen.contains(id)));
        extra.sort();
        extra.dedup();
        let described = rgit_pack::write::describe(odb, kind, &extra)
            .map_err(|e| Error::fatal(e.to_string()))?;
        if !described.is_empty() {
            chosen.get_or_insert_with(|| walk.listed.clone()).extend(
                described
                    .into_iter()
                    .filter(|o| options.pack_kept || !in_kept(&o.id)),
            );
        }
    }
    // The objects of the promisor packs go into one promisor pack.
    let mut promisor_pack = None;
    if options.partial && pack_everything {
        let mut ids: Vec<ObjectId> = packs
            .iter()
            .filter(|p| !p.keep && p.pack.is_promisor())
            .flat_map(|p| p.pack.index().ids().collect::<Vec<_>>())
            .filter(|id| !options.dropped.contains(id))
            .collect();
        ids.sort();
        ids.dedup();
        if !ids.is_empty() {
            let described = rgit_pack::write::describe(odb, kind, &ids)
                .map_err(|e| Error::fatal(e.to_string()))?;
            let ordered = super::reach::git_pack_order(odb, &described);
            if let Some(c) = store::write_pack(odb, &pack_dir, &ordered, pack_options)? {
                let name = format!("pack-{}", c.to_hex());
                let marker = pack_dir.join(format!("{name}.promisor"));
                if !marker.exists() {
                    std::fs::write(&marker, b"")
                        .map_err(|e| Error::fatal(format!("{}: {e}", marker.display())))?;
                }
                promisor_pack = Some(format!("{name}.pack"));
            }
        }
    }
    if options.check_closure {
        check_closure(odb, chosen.as_deref().unwrap_or(&walk.listed), sink)?;
    }
    let tagged = reach::tagged_objects(sources, odb);
    Ok(Selection {
        packs,
        loose,
        loose_ids,
        walk,
        tagged,
        chosen,
        promisor_pack,
    })
}

/// `-b` in a partial clone: a bitmap needs every object the pack refers
/// to in the pack, which fails when promisor objects are left out.
fn check_closure(odb: &ObjectDatabase, chosen: &[ListedObject], sink: &Sink) -> Result<(), Error> {
    let ids: HashSet<ObjectId> = chosen.iter().map(|o| o.id).collect();
    for o in chosen {
        let Ok(Some(raw)) = odb.read(&o.id) else {
            continue;
        };
        let mut refs = HashSet::new();
        rgit_odb::referenced_ids(odb.hash_kind(), raw.kind, &raw.data, &mut refs);
        let mut refs: Vec<ObjectId> = refs.into_iter().filter(|r| !ids.contains(r)).collect();
        refs.sort();
        if let Some(missing) = refs.first() {
            sink.warning(&super::messages::bitmap_no_closure(&missing.to_hex()));
            return Err(Error::fatal(super::messages::FAILED_TO_WRITE_BITMAP));
        }
    }
    Ok(())
}

/// What [`loosen_unreachable`] works on.
pub struct Loosen<'a> {
    /// The packs being replaced.
    pub replaced: &'a [&'a LocalPack],
    /// The objects of the new packs.
    pub new_ids: &'a HashSet<ObjectId>,
    /// Objects older than this (seconds) are dropped instead
    /// (`--unpack-unreachable`); `None` keeps them all.
    pub expire: Option<u64>,
    /// Objects that count as recent whatever their age
    /// (`gc.recentObjectsHook`).
    pub recent: &'a [ObjectId],
    /// The common directory (for `shallow`).
    pub common: &'a Path,
}

/// `-A`: write the unreachable objects of the replaced packs as loose
/// objects carrying the pack's modification time (the recorded one for
/// objects of a cruft pack), unless older than [`Loosen::expire`]; what
/// recent unreachable objects reach is loosened whatever its age. Returns
/// how many objects were loosened.
///
/// # Errors
/// An object that cannot be read or written.
pub fn loosen_unreachable(
    odb: &ObjectDatabase,
    selection: &Selection<'_>,
    loosen: &Loosen<'_>,
) -> Result<usize, Error> {
    let walk = &selection.walk;
    let rescued = rescue_recent(
        odb,
        walk,
        &selection.packs,
        &selection.loose,
        loosen.expire,
        loosen.recent,
        loosen.common,
    )?;
    let mut loosened = 0usize;
    for p in loosen.replaced {
        let old_pack = loosen.expire.is_some_and(|t| p.mtime < t);
        let cruft_pack = p.pack.is_cruft();
        for id in p.pack.index().ids() {
            let mtime = if cruft_pack {
                p.pack.object_mtime(&id).map_or(p.mtime, u64::from)
            } else {
                p.mtime
            };
            let old = if cruft_pack {
                loosen.expire.is_some_and(|t| mtime < t)
            } else {
                old_pack
            };
            if old && !rescued.contains(&id) {
                continue;
            }
            if walk.seen.contains(&id)
                || loosen.new_ids.contains(&id)
                || selection.in_kept(&id)
                || selection.loose_ids.contains(&id)
                || in_alternate(odb, &id)
            {
                continue;
            }
            store::loosen(odb, &id, mtime)?;
            loosened += 1;
        }
    }
    Ok(loosened)
}

/// The unreachable objects (not in `walk`) that `--unpack-unreachable`
/// must keep: those reachable from unreachable but recent ones (loose
/// objects, or objects of packs, newer than the date). They are loosened
/// whatever the age of their pack, so that a recent object being written
/// by another process (a new tree naming an old blob) stays complete;
/// `prune` keeps them for the same reason.
fn rescue_recent(
    odb: &ObjectDatabase,
    walk: &Walk<'_>,
    packs: &[LocalPack],
    loose: &[(ObjectId, PathBuf, u64)],
    expire: Option<u64>,
    hooked: &[ObjectId],
    common: &Path,
) -> Result<HashSet<ObjectId>, Error> {
    let Some(expire) = expire else {
        return Ok(HashSet::new());
    };
    let mut recent: Vec<ObjectId> = hooked.to_vec();
    recent.extend(
        loose
            .iter()
            .filter(|(id, _, mtime)| *mtime > expire && !walk.seen.contains(id))
            .map(|(id, _, _)| *id),
    );
    recent.extend(store::recent_packed(packs, expire).filter(|id| !walk.seen.contains(id)));
    if recent.is_empty() {
        return Ok(HashSet::new());
    }
    let kind = odb.hash_kind();
    let mut extra = Walk::new(odb, reach::shallow_commits(common, kind));
    extra.seen = walk.seen.clone();
    extra.walk(&recent, true)?;
    Ok(extra
        .seen
        .into_iter()
        .filter(|id| !walk.seen.contains(id))
        .collect())
}

/// The object is available from an alternate object database.
pub fn in_alternate(odb: &ObjectDatabase, id: &ObjectId) -> bool {
    // The first two stores are the repository's own loose objects and
    // packs; the rest belong to alternates.
    odb.stores().iter().skip(2).any(|s| s.contains(id))
}

/// `-d` after `-a`/`-A`: remove the replaced packs (and the multi-pack
/// index when it lists one of them), then `.tmp-*` files that interrupted
/// runs of other processes left in `pack_dir`.
pub fn delete_replaced(pack_dir: &Path, kind: rgit_hash::HashKind, replaced: &[&LocalPack]) {
    // The MIDX goes when it lists a pack that is deleted.
    let mut midx_errors = Vec::new();
    let midx_lists_old = rgit_pack::midx::MidxChain::open(pack_dir, kind, &mut midx_errors)
        .ok()
        .flatten()
        .is_none_or(|m| replaced.iter().any(|p| m.contains_pack(&p.file_name)));
    if !replaced.is_empty() && midx_lists_old {
        store::remove_multi_pack_index(pack_dir);
    }
    for p in replaced {
        store::delete_pack(&p.base());
    }
    remove_stale_tmp_packs(pack_dir);
}

/// Remove `.tmp-*` files left in `objects/pack` by interrupted runs of
/// other processes.
fn remove_stale_tmp_packs(pack_dir: &Path) {
    let own = format!(".tmp-{}-", std::process::id());
    let Ok(rd) = std::fs::read_dir(pack_dir) else {
        return;
    };
    for e in rd.flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(".tmp-") && !name.starts_with(&own) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// After the new packs are written: a pack written again under its old
/// name keeps only the files this run writes, so a `.bitmap` (unless one
/// was written) or a `.rev` (unless `.rev` files are written) from before
/// goes.
pub fn drop_stale_companions(
    pack_dir: &Path,
    new_packs: &[ObjectId],
    bitmap_written: bool,
    rev: bool,
) {
    for sum in new_packs {
        let base = pack_dir.join(format!("pack-{}", sum.to_hex()));
        if !bitmap_written {
            let _ = std::fs::remove_file(base.with_extension("bitmap"));
        }
        if !rev {
            let _ = std::fs::remove_file(base.with_extension("rev"));
        }
    }
}
