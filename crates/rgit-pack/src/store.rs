// SPDX-License-Identifier: MIT

//! All packs of an object directory (`objects/pack/`).

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::SystemTime;

use rgit_hash::{HashKind, ObjectId, Prefix};

use crate::midx::{MidxChain, OpenError};
use crate::{DeltaBaseCache, EntryKind, Error, ExternalBase, Object, ObjectKind, Pack};

/// The packs in one `objects/pack` directory.
///
/// Packs are searched newest first (by `.pack` modification time), so
/// objects from recent fetches are found quickly. When an object is not
/// found and the directory changed since the last scan, it is scanned
/// again, because another process may have repacked meanwhile.
///
/// A pack whose `.idx` cannot be parsed is left out (its error is kept in
/// [`PackSet::scan_errors`]). A pack whose `.pack` cannot be opened is
/// treated as not containing any object; its error is reported.
pub struct PackSet {
    dir: PathBuf,
    kind: HashKind,
    state: RwLock<State>,
    /// The multi-pack index, when one is used (`core.multiPackIndex`).
    midx: Option<MidxChain>,
    /// Position in the pack list of the pack that last had an object that
    /// was looked for: searched first (git moves it to the front of its
    /// list). A set of freshly fetched packs next to a large old one would
    /// otherwise miss in the large index first for every object, and each
    /// miss reads pages of an index that is far larger than the cache.
    hot: AtomicUsize,
}

/// [`State::midx_packs`].
type MidxPacks = Arc<[Vec<Option<usize>>]>;

#[derive(Default)]
struct State {
    /// Shared so that a read takes the list without copying it.
    packs: Arc<[Arc<Pack>]>,
    /// For each MIDX layer and pack id of that layer: the position of the
    /// pack in `packs`, if it is loaded.
    midx_packs: MidxPacks,
    errors: Vec<Error>,
    /// Modification time of the directory at the last scan.
    dir_mtime: Option<SystemTime>,
}

/// Callback for errors that do not stop a lookup: a corrupt copy of an
/// object when another copy may still be found, or a pack that fails to
/// open. git prints these as `error: <message>`.
pub type Report<'a> = &'a mut dyn FnMut(&Error);

impl PackSet {
    /// Scan `dir` (usually `<git-dir>/objects/pack`). A missing directory
    /// gives an empty set.
    pub fn open(dir: impl Into<PathBuf>, kind: HashKind) -> PackSet {
        let set = PackSet {
            dir: dir.into(),
            kind,
            state: RwLock::new(State::default()),
            midx: None,
            hot: AtomicUsize::new(0),
        };
        set.rescan();
        set
    }

    /// [`open`](PackSet::open), also loading the multi-pack index of the
    /// directory. Objects are then looked up in the copy the MIDX selected
    /// first. Problems that make the MIDX unusable are appended to `errors`
    /// (print each as `error: <text>`); `Err` is a problem git dies on.
    pub fn open_with_midx(
        dir: impl Into<PathBuf>,
        kind: HashKind,
        errors: &mut Vec<String>,
    ) -> Result<PackSet, OpenError> {
        let mut set = PackSet::open(dir, kind);
        set.midx = MidxChain::open(&set.dir, kind, errors)?;
        {
            let mut state = set.state.write().expect("lock");
            state.midx_packs = set.midx_packs(&state.packs).into();
        }
        if let Some(chain) = &set.midx {
            // git notices listed packs with a broken index when it looks up
            // an object through the MIDX; this reports them once.
            let packs = set.packs();
            for layer in chain.layers() {
                for name in layer.pack_names() {
                    let idx = rgit_fs::path::join(&set.dir, name);
                    if idx.exists() && !packs.iter().any(|p| p.index().path() == idx) {
                        errors.push(
                            Error::IndexUnavailable {
                                path: idx.with_extension("pack"),
                            }
                            .to_string(),
                        );
                    }
                }
            }
        }
        Ok(set)
    }

    /// The multi-pack index in use, if any.
    pub fn midx(&self) -> Option<&MidxChain> {
        self.midx.as_ref()
    }

    /// The directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Hash algorithm of the repository.
    pub fn hash_kind(&self) -> HashKind {
        self.kind
    }

    /// The packs, newest first.
    pub fn packs(&self) -> Vec<Arc<Pack>> {
        self.state.read().expect("lock").packs.to_vec()
    }

    /// [`PackSet::packs`] without copying the list (for lookups of single
    /// objects).
    pub fn packs_shared_list(&self) -> Arc<[Arc<Pack>]> {
        self.state.read().expect("lock").packs.clone()
    }

    /// The packs in the order git reads all objects in (`cat-file
    /// --batch-all-objects --unordered`, as observed): the packs of the
    /// multi-pack index in its order, then the other packs newest first.
    pub fn packs_in_read_order(&self) -> Vec<Arc<Pack>> {
        let (packs, midx_packs) = self.packs_shared();
        let mut taken = vec![false; packs.len()];
        let mut out = Vec::with_capacity(packs.len());
        for i in midx_packs.iter().flatten().flatten() {
            if !std::mem::replace(&mut taken[*i], true) {
                out.push(packs[*i].clone());
            }
        }
        out.extend(
            packs
                .iter()
                .zip(&taken)
                .filter(|(_, t)| !**t)
                .map(|(p, _)| p.clone()),
        );
        out
    }

    /// The packs, newest first, and [`State::midx_packs`] for them,
    /// without copying either.
    fn packs_shared(&self) -> (Arc<[Arc<Pack>]>, MidxPacks) {
        let state = self.state.read().expect("lock");
        (state.packs.clone(), state.midx_packs.clone())
    }

    /// [`State::midx_packs`] for `packs`.
    fn midx_packs(&self, packs: &[Arc<Pack>]) -> Vec<Vec<Option<usize>>> {
        let Some(chain) = &self.midx else {
            return Vec::new();
        };
        chain
            .layers()
            .iter()
            .map(|layer| {
                layer
                    .pack_names()
                    .iter()
                    .map(|name| {
                        let idx = rgit_fs::path::join(&self.dir, name);
                        packs.iter().position(|p| p.index().path() == idx)
                    })
                    .collect()
            })
            .collect()
    }

    /// Errors of `.idx` files that could not be opened in the last scan.
    pub fn scan_errors(&self) -> Vec<Error> {
        self.state.read().expect("lock").errors.clone()
    }

    /// Scan the directory again: open new packs, forget removed ones, keep
    /// the already opened ones. Returns whether the set changed.
    pub fn rescan(&self) -> bool {
        let dir_mtime = dir_mtime(&self.dir);
        let mut found: Vec<(SystemTime, PathBuf)> = Vec::new();
        if let Ok(rd) = std::fs::read_dir(&self.dir) {
            for e in rd.flatten() {
                let p = rgit_fs::path::to_slash(e.path());
                let name = e.file_name();
                let name = name.to_string_lossy();
                // Like git, any `<name>.idx` next to a `<name>.pack` is a
                // pack, not only `pack-<hash>.idx` (t5300 copies packs as
                // `test-1-<hash>.idx`).
                if !name.ends_with(".idx") {
                    continue;
                }
                let pack = p.with_extension("pack");
                let Ok(meta) = std::fs::metadata(&pack) else {
                    continue;
                };
                let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                found.push((mtime, p));
            }
        }
        // Newest first; ties by name for a stable order.
        found.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

        let mut state = self.state.write().expect("lock");
        let mut old: HashMap<PathBuf, Arc<Pack>> = state
            .packs
            .iter()
            .map(|p| (p.index().path().to_path_buf(), p.clone()))
            .collect();
        let before: BTreeSet<PathBuf> = old.keys().cloned().collect();
        let mut packs = Vec::with_capacity(found.len());
        let mut errors = Vec::new();
        for (_, idx) in found {
            if let Some(p) = old.remove(&idx) {
                packs.push(p);
                continue;
            }
            match Pack::open(&idx, self.kind) {
                Ok(p) => packs.push(Arc::new(p)),
                Err(e) => errors.push(e),
            }
        }
        let after: BTreeSet<PathBuf> = packs
            .iter()
            .map(|p| p.index().path().to_path_buf())
            .collect();
        state.midx_packs = self.midx_packs(&packs).into();
        state.packs = packs.into();
        state.errors = errors;
        state.dir_mtime = dir_mtime;
        before != after
    }

    /// [`rescan`](PackSet::rescan) if the directory's modification time
    /// changed since the last scan (a single `stat` otherwise).
    pub fn rescan_if_changed(&self) -> bool {
        if dir_mtime(&self.dir) == self.state.read().expect("lock").dir_mtime {
            return false;
        }
        self.rescan()
    }

    /// `packs` in the order to look for one object: small packs before
    /// large ones (an index of millions of ids costs cold pages even for an
    /// id it lacks; a small one costs nothing), the pack that had the last
    /// object found first among its size, the others as listed (newest
    /// first). Call [`PackSet::note_hit`] with the position when a pack has
    /// the object.
    pub fn search_order<'a>(
        &self,
        packs: &'a [Arc<Pack>],
    ) -> impl Iterator<Item = (usize, &'a Arc<Pack>)> + use<'a> {
        /// Objects from which a pack's index is "large".
        const LARGE: u32 = 1 << 20;
        let large = |p: &Pack| p.index().len() >= LARGE;
        let hot = self.hot.load(Ordering::Relaxed);
        let hot = if hot < packs.len() { hot } else { 0 };
        let hot_pack = packs.get(hot).map(|p| (hot, p));
        let rest = move |want_large: bool| {
            packs
                .iter()
                .enumerate()
                .filter(move |(i, p)| *i != hot && large(p) == want_large)
        };
        hot_pack
            .filter(|(_, p)| !large(p))
            .into_iter()
            .chain(rest(false))
            .chain(hot_pack.filter(|(_, p)| large(p)))
            .chain(rest(true))
    }

    /// Remember that the pack at `pos` (of the list given to
    /// [`PackSet::search_order`]) had the object looked for.
    pub fn note_hit(&self, pos: usize) {
        if self.hot.load(Ordering::Relaxed) != pos {
            self.hot.store(pos, Ordering::Relaxed);
        }
    }

    /// Whether any pack lists `id` (without reading it).
    pub fn contains(&self, id: &ObjectId) -> bool {
        let packs = self.packs_shared_list();
        for (i, p) in self.search_order(&packs) {
            if p.contains(id) {
                self.note_hit(i);
                return true;
            }
        }
        false
    }

    /// Instead of writing `id` again: if a pack other than a cruft pack
    /// has it, update that `.pack` file's modification time (so that it
    /// counts as recent) and return `true`. A copy in a cruft pack does
    /// not count, because its age is recorded per object in the `.mtimes`
    /// file: the caller writes a loose copy instead, which makes the object
    /// recent (gitformat-pack(5), "cruft packs").
    pub fn freshen(&self, id: &ObjectId) -> bool {
        if !self.contains(id) && !(self.rescan_if_changed() && self.contains(id)) {
            return false;
        }
        for pack in self.packs() {
            if pack.contains(id) && !pack.is_cruft() {
                pack.freshen_file();
                return true;
            }
        }
        false
    }

    /// Read `id` from the first pack that has a readable copy.
    ///
    /// - `Ok(None)`: no pack lists it, also after
    ///   [`rescan_if_changed`](PackSet::rescan_if_changed).
    /// - `Err(Error::Corrupt)`: packs list it but no copy can be read; the
    ///   reasons were passed to `report`. The caller may still find a loose
    ///   copy.
    /// - `Err(Error::MultiPackIndex)`: the multi-pack index is broken in a
    ///   way git dies on (also when a delta base is read); no other copy
    ///   is tried.
    ///
    /// `REF_DELTA` bases missing from a pack are looked up in the other
    /// packs.
    pub fn read(
        &self,
        id: &ObjectId,
        cache: &mut DeltaBaseCache,
        report: Report<'_>,
    ) -> Result<Option<Object>, Error> {
        self.read_with_fallback(id, cache, report, &mut |_| None)
    }

    /// [`read`](PackSet::read), with `fallback` asked for delta bases that
    /// no pack can deliver (e.g. a loose copy of a corrupt packed base).
    pub fn read_with_fallback(
        &self,
        id: &ObjectId,
        cache: &mut DeltaBaseCache,
        report: Report<'_>,
        fallback: ExternalBase<'_>,
    ) -> Result<Option<Object>, Error> {
        match self.read_once(id, cache, report, 0, fallback)? {
            Some(o) => Ok(Some(o)),
            None if self.rescan_if_changed() => self.read_once(id, cache, report, 0, fallback),
            None => Ok(None),
        }
    }

    fn read_once(
        &self,
        id: &ObjectId,
        cache: &mut DeltaBaseCache,
        report: Report<'_>,
        depth: usize,
        fallback: ExternalBase<'_>,
    ) -> Result<Option<Object>, Error> {
        let (packs, midx_packs) = self.packs_shared();
        let mut first_failure: Option<PathBuf> = None;
        // An error git dies on while a delta base is read; it ends the
        // read instead of the base being looked for elsewhere.
        let mut fatal: Option<Error> = None;
        if let Some((pack, offset)) = self.midx_location(id, &packs, &midx_packs, report)? {
            let mut external = |base: &ObjectId| -> Option<Object> {
                if depth >= 64 {
                    return None;
                }
                let mut tmp = DeltaBaseCache::new(0);
                match self.read_once(base, &mut tmp, &mut |_| {}, depth + 1, &mut |_| None) {
                    Ok(Some(o)) => Some(o),
                    Err(e @ Error::MultiPackIndex(_)) => {
                        fatal = Some(e);
                        None
                    }
                    _ => fallback(base),
                }
            };
            let result = pack.read_at(offset, cache, &mut external);
            if let Some(e) = fatal.take() {
                return Err(e);
            }
            match result {
                Ok(o) => return Ok(Some(o)),
                Err(e) => {
                    report(&e);
                    first_failure.get_or_insert_with(|| pack.path().to_path_buf());
                }
            }
        }
        for (at, pack) in self.search_order(&packs) {
            let Some(pos) = pack.index().lookup(id) else {
                continue;
            };
            self.note_hit(at);
            if let Err(e) = pack.data() {
                // An unusable pack hides its objects instead of making them
                // corrupt.
                report(&e);
                continue;
            }
            let result = pack.index().offset_at(pos).and_then(|offset| {
                let mut external = |base: &ObjectId| -> Option<Object> {
                    if depth >= 64 {
                        return None;
                    }
                    let mut tmp = DeltaBaseCache::new(0);
                    match self.read_once(base, &mut tmp, &mut |_| {}, depth + 1, &mut |_| None) {
                        Ok(Some(o)) => Some(o),
                        Err(e @ Error::MultiPackIndex(_)) => {
                            fatal = Some(e);
                            None
                        }
                        _ => fallback(base),
                    }
                };
                pack.read_at(offset, cache, &mut external)
            });
            if let Some(e) = fatal.take() {
                return Err(e);
            }
            match result {
                Ok(o) => return Ok(Some(o)),
                Err(e) => {
                    report(&e);
                    first_failure.get_or_insert_with(|| pack.path().to_path_buf());
                }
            }
        }
        match first_failure {
            Some(path) => Err(Error::Corrupt { id: *id, path }),
            None => Ok(None),
        }
    }

    /// The pack and offset the multi-pack index selected for `id`, if the
    /// MIDX lists it and that pack is loaded. A listed pack whose index
    /// cannot be loaded is reported (`packfile ... index unavailable`).
    /// A large offset outside the MIDX's table is
    /// [`Error::MultiPackIndex`]: git dies there, as nothing else can find
    /// the object in the right pack.
    fn midx_location(
        &self,
        id: &ObjectId,
        packs: &[Arc<Pack>],
        midx_packs: &[Vec<Option<usize>>],
        report: Report<'_>,
    ) -> Result<Option<(Arc<Pack>, u64)>, Error> {
        let Some((layer, pos)) = self.midx.as_ref().and_then(|m| m.lookup(id)) else {
            return Ok(None);
        };
        let Ok(pack_id) = layer.pack_id(pos) else {
            return Ok(None);
        };
        let offset = match layer.offset(pos) {
            Ok(o) => o,
            Err(e) if e == crate::midx::messages::LARGE_OFFSET_OOB => {
                return Err(Error::MultiPackIndex(e));
            }
            Err(_) => return Ok(None),
        };
        let chain = self.midx.as_ref().expect("looked up in it");
        let at = chain
            .layers()
            .iter()
            .position(|l| std::ptr::eq(l, layer))
            .and_then(|l| midx_packs.get(l)?.get(pack_id as usize).copied().flatten());
        if let Some(p) = at.and_then(|i| packs.get(i)) {
            return Ok(Some((p.clone(), offset)));
        }
        let Some(name) = layer.pack_name(pack_id) else {
            return Ok(None);
        };
        let idx = rgit_fs::path::join(&self.dir, name);
        if idx.exists() {
            report(&Error::IndexUnavailable {
                path: idx.with_extension("pack"),
            });
        }
        Ok(None)
    }

    /// All ids starting with `prefix` across all packs, sorted, without
    /// duplicates, at most `limit` of them.
    pub fn lookup_prefix(&self, prefix: &Prefix, limit: usize) -> Vec<ObjectId> {
        let mut out = BTreeSet::new();
        for pack in self.packs() {
            let idx = pack.index();
            for pos in idx.lookup_prefix(prefix) {
                out.insert(idx.id_at(pos));
            }
        }
        out.into_iter().take(limit).collect()
    }

    /// Call `f` for every id starting with `prefix` in the packs known so
    /// far (no rescan), pack by pack: unsorted, an id in several packs
    /// comes several times.
    pub fn for_each_prefix_match(&self, prefix: &Prefix, f: &mut dyn FnMut(ObjectId)) {
        let state = self.state.read().expect("lock");
        for pack in state.packs.iter() {
            let idx = pack.index();
            for pos in idx.lookup_prefix(prefix) {
                f(idx.id_at(pos));
            }
        }
    }

    /// [`PackData::with_head`] for object `id` of type `kind` in the first
    /// pack that has it. `false` without calling `enough` when no pack
    /// has the object or that pack stores it as a delta or as another
    /// type.
    ///
    /// [`PackData::with_head`]: crate::PackData::with_head
    pub fn with_object_head(
        &self,
        id: &ObjectId,
        kind: ObjectKind,
        first: usize,
        enough: &mut dyn FnMut(&[u8], bool) -> bool,
    ) -> bool {
        let packs = self.packs_shared_list();
        for (at, pack) in self.search_order(&packs) {
            let Some(pos) = pack.index().lookup(id) else {
                continue;
            };
            self.note_hit(at);
            let (Ok(data), Ok(offset)) = (pack.data(), pack.index().offset_at(pos)) else {
                return false;
            };
            return match data.entry_header(offset) {
                Ok(h) if h.kind == EntryKind::Base(kind) => data.with_head(&h, first, enough),
                _ => false,
            };
        }
        false
    }

    /// The type, and with `with_data` the content, of object `id` when the
    /// first pack that has it stores it whole and small, from one
    /// positional read ([`PackData::read_sparse`]): for lookups spread
    /// over big packs, such as the tags of a listing. `None` for anything
    /// else (no such object, a delta, a large object, a loose object):
    /// read it the usual way then.
    ///
    /// [`PackData::read_sparse`]: crate::PackData::read_sparse
    pub fn read_sparse(&self, id: &ObjectId, with_data: bool) -> Option<(ObjectKind, Vec<u8>)> {
        let packs = self.packs_shared_list();
        for (at, pack) in self.search_order(&packs) {
            let Some(pos) = pack.index().lookup(id) else {
                continue;
            };
            self.note_hit(at);
            let offset = pack.index().offset_at(pos).ok()?;
            return pack.data().ok()?.read_sparse(offset, with_data);
        }
        None
    }

    /// Every id in every pack, sorted, without duplicates.
    pub fn all_ids(&self) -> Vec<ObjectId> {
        let packs = self.packs();
        let mut out = Vec::with_capacity(packs.iter().map(|p| p.index().len() as usize).sum());
        for pack in &packs {
            out.extend(pack.index().ids());
        }
        // Each index is sorted already: with one pack this is a single
        // pass, with several the stable sort merges the sorted runs.
        if packs.len() > 1 {
            out.sort();
            out.dedup();
        }
        out
    }
}

fn dir_mtime(dir: &Path) -> Option<SystemTime> {
    std::fs::metadata(dir).and_then(|m| m.modified()).ok()
}

impl std::fmt::Debug for PackSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PackSet")
            .field("dir", &self.dir)
            .field("packs", &self.packs().len())
            .finish()
    }
}
