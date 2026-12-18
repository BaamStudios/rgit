// SPDX-License-Identifier: MIT

//! The object database: an ordered list of stores plus the loose store
//! that new objects are written to.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use rgit_hash::{HashKind, ObjectId, Prefix};
use rgit_object::{Object, ObjectHeader, ObjectKind};

use rgit_config::ConfigSet;

use crate::alternates;
use crate::bulk::{Bulk, BulkOptions};
use crate::dirs::ObjectDirs;
use crate::lazy::LazyFetch;
use crate::packed::PackStore;
use crate::store::{ObjectStore, RawObject};
use crate::stream::{DEFAULT_BIG_FILE_THRESHOLD, ObjectReader};
use crate::{Error, LooseOptions, LooseStore, ZLIB_DEFAULT_COMPRESSION, messages};

/// Result of looking up an abbreviated id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrefixMatch {
    /// No object starts with the prefix.
    None,
    /// Exactly one object does.
    Unique(ObjectId),
    /// Several do (sorted).
    Ambiguous(Vec<ObjectId>),
}

type ErrorSink = Box<dyn Fn(&Error) + Send + Sync>;

/// How large objects are handled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LargeObjectOptions {
    /// `core.bigFileThreshold`: blobs above this size are streamed and,
    /// when added, stored deflated in a pack without delta compression.
    pub big_file_threshold: u64,
    /// zlib level for those packs (`pack.compression`, else
    /// `core.compression`; `-1` is zlib's default).
    pub pack_compression: u32,
    /// `pack.packSizeLimit` (0: none).
    pub pack_size_limit: u64,
}

impl Default for LargeObjectOptions {
    fn default() -> LargeObjectOptions {
        LargeObjectOptions {
            big_file_threshold: DEFAULT_BIG_FILE_THRESHOLD,
            pack_compression: ZLIB_DEFAULT_COMPRESSION,
            pack_size_limit: 0,
        }
    }
}

impl LargeObjectOptions {
    /// Read the settings from `config`. A malformed value is an
    /// [`Error::Config`] (git dies).
    pub fn from_config(config: &ConfigSet) -> Result<LargeObjectOptions, Error> {
        let cfg = |e: rgit_config::ValueError| Error::Config(e.to_string());
        let mut o = LargeObjectOptions::default();
        if let Some(v) = config.ulong("core.bigFileThreshold").map_err(cfg)? {
            o.big_file_threshold = v;
        }
        let _ = apply_pack_window_config(config).map_err(cfg)?;
        for key in ["pack.compression", "core.compression"] {
            if let Some(v) = config.int(key).map_err(cfg)? {
                o.pack_compression = match v {
                    -1 => ZLIB_DEFAULT_COMPRESSION,
                    0..=9 => v as u32,
                    _ => return Err(Error::Config(messages::bad_compression_level(v))),
                };
                break;
            }
        }
        if let Some(v) = config.ulong("pack.packSizeLimit").map_err(cfg)? {
            o.pack_size_limit = v;
        }
        Ok(o)
    }
}

/// Apply `core.packedGitWindowSize` and `core.packedGitLimit` of `config`
/// to the packs this process maps (see [`rgit_pack::set_window_policy`]).
/// Whether one of them is set.
pub fn apply_pack_window_config(config: &ConfigSet) -> Result<bool, rgit_config::ValueError> {
    let window = config.ulong("core.packedGitWindowSize")?;
    let limit = config.ulong("core.packedGitLimit")?;
    if window.is_some() || limit.is_some() {
        rgit_pack::set_window_policy(window.unwrap_or(0), limit.unwrap_or(0));
    }
    Ok(window.is_some() || limit.is_some())
}

/// Reads objects from a list of stores and writes new ones as loose objects.
///
/// Lookups ask the stores in order. When a store has an object but cannot
/// deliver it intact (a corrupt loose file, say), the next store is tried.
/// If one delivers it, [`ObjectDatabase::read`] passes the errors of the
/// skipped copies to the error sink (git prints them and goes on); if none
/// does, the first error is returned instead and the caller reports it.
/// Broken copies inside a set of packs are passed to the sink as they are
/// skipped. The database prints nothing: without a sink
/// ([`ObjectDatabase::set_error_sink`]) these errors are dropped. The
/// command line installs a sink that prints every line of
/// [`Error::skipped_copy_lines`] as `error: <line>`, as git does.
///
/// Missing objects are fetched from a promisor remote only through a
/// [`LazyFetch`] handed over with [`ObjectDatabase::set_lazy_fetch`].
///
/// Commands open the database of a repository with
/// [`ObjectDatabase::open_for_repo`] (loose objects, packs and alternates).
///
/// Object replacement (`git-replace(1)`) is off until
/// [`ObjectDatabase::set_replacements`] installs the replace refs; then
/// [`ObjectDatabase::read`] and [`ObjectDatabase::header`] answer for the
/// replacement of an object (the `_unreplaced` variants do not).
pub struct ObjectDatabase {
    hash: HashKind,
    loose: Arc<LooseStore>,
    packs: Option<Arc<PackStore>>,
    stores: Vec<Arc<dyn ObjectStore>>,
    sink: Option<ErrorSink>,
    /// The directories the database was opened with (alternates from the
    /// caller, `GIT_OBJECT_DIRECTORY`).
    dirs: ObjectDirs,
    /// Fetches missing objects (partial clone); `None`: never.
    lazy: Option<Arc<LazyFetch>>,
    large: LargeObjectOptions,
    /// The pack large objects are being written to (see `bulk.rs`).
    bulk: Mutex<Option<Bulk>>,
    /// Whether `bulk` holds objects that are not readable yet.
    bulk_pending: AtomicBool,
    /// Packs of alternates (for [`ObjectDatabase::promisor_objects`]).
    alternate_packs: Vec<Arc<PackStore>>,
    promisor: std::sync::OnceLock<HashSet<ObjectId>>,
    replace: Option<Replacements>,
    /// Small trees and commits read lately (a run that picks many
    /// commits reads the same few trees again and again).
    small: Mutex<SmallCache>,
}

/// Objects of at most this many bytes (trees and commits) are kept for
/// reading again.
const SMALL_OBJECT_MAX: usize = 32 * 1024;
/// The cache of [`SMALL_OBJECT_MAX`] objects holds at most this many bytes.
const SMALL_CACHE_MAX: usize = 1024 * 1024;

/// A first-in first-out cache of small objects.
#[derive(Default)]
struct SmallCache {
    map: HashMap<ObjectId, RawObject>,
    order: std::collections::VecDeque<ObjectId>,
    bytes: usize,
}

impl SmallCache {
    fn get(&self, oid: &ObjectId) -> Option<RawObject> {
        self.map.get(oid).cloned()
    }

    fn put(&mut self, oid: &ObjectId, raw: &RawObject) {
        if raw.data.len() > SMALL_OBJECT_MAX
            || !matches!(raw.kind, ObjectKind::Tree | ObjectKind::Commit)
            || self.map.contains_key(oid)
        {
            return;
        }
        while self.bytes + raw.data.len() > SMALL_CACHE_MAX {
            let Some(old) = self.order.pop_front() else {
                break;
            };
            if let Some(gone) = self.map.remove(&old) {
                self.bytes -= gone.data.len();
            }
        }
        self.bytes += raw.data.len();
        self.order.push_back(*oid);
        self.map.insert(*oid, raw.clone());
    }
}

/// Replacements are followed at most this many times; an object whose
/// chain is longer (or loops) cannot be read.
pub const MAX_REPLACE_DEPTH: usize = 5;

/// Loads the replace refs as `original -> replacement`.
pub type ReplaceLoader = Box<dyn Fn() -> HashMap<ObjectId, ObjectId> + Send + Sync>;

/// Replace refs, loaded on first use.
struct Replacements {
    load: ReplaceLoader,
    map: OnceLock<HashMap<ObjectId, ObjectId>>,
}

impl Replacements {
    fn map(&self) -> &HashMap<ObjectId, ObjectId> {
        self.map.get_or_init(|| (self.load)())
    }
}

impl std::fmt::Debug for ObjectDatabase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ObjectDatabase")
            .field("hash", &self.hash)
            .field("stores", &self.stores)
            .finish_non_exhaustive()
    }
}

impl ObjectDatabase {
    /// A database over `objects_dir` containing only its loose store (no
    /// packs, no alternates, no error sink, no lazy fetching).
    pub fn open(
        objects_dir: impl Into<PathBuf>,
        hash: HashKind,
        options: LooseOptions,
    ) -> ObjectDatabase {
        let loose = Arc::new(LooseStore::new(objects_dir, hash, options));
        ObjectDatabase {
            hash,
            stores: vec![loose.clone()],
            loose,
            packs: None,
            sink: None,
            dirs: ObjectDirs::default(),
            lazy: None,
            large: LargeObjectOptions::default(),
            bulk: Mutex::new(None),
            bulk_pending: AtomicBool::new(false),
            alternate_packs: Vec::new(),
            promisor: std::sync::OnceLock::new(),
            replace: None,
            small: Mutex::new(SmallCache::default()),
        }
    }

    /// The full database of an `objects` directory: its loose objects
    /// (where new objects are written), its packs, then the loose objects
    /// and packs of every alternate (those of [`ObjectDirs::alternates`],
    /// then `objects/info/alternates`, recursively; see
    /// [`resolve_alternates`](crate::resolve_alternates)). Loose objects
    /// are asked before packs, as git does when reading an object (a
    /// corrupt loose copy is reported, then the packed copy is used).
    ///
    /// ```no_run
    /// use rgit_hash::HashKind;
    /// use rgit_odb::{LooseOptions, ObjectDatabase, ObjectDirs};
    ///
    /// let odb = ObjectDatabase::open_with_packs(
    ///     ".git/objects",
    ///     HashKind::Sha1,
    ///     LooseOptions::default(),
    ///     &ObjectDirs::default(),
    /// );
    /// ```
    pub fn open_with_packs(
        objects_dir: impl Into<PathBuf>,
        hash: HashKind,
        options: LooseOptions,
        dirs: &ObjectDirs,
    ) -> ObjectDatabase {
        ObjectDatabase::open_with_packs_reusing(objects_dir, hash, options, dirs, &|_| None)
    }

    /// [`ObjectDatabase::open_with_packs`], taking the pack set of a
    /// `pack` directory from `reuse` where it has one (a program that
    /// opens the same repository twice then maps each pack once).
    pub fn open_with_packs_reusing(
        objects_dir: impl Into<PathBuf>,
        hash: HashKind,
        options: LooseOptions,
        dirs: &ObjectDirs,
        reuse: &dyn Fn(&std::path::Path) -> Option<Arc<rgit_pack::PackSet>>,
    ) -> ObjectDatabase {
        let objects_dir = objects_dir.into();
        let mut db = ObjectDatabase::open(&objects_dir, hash, options.clone());
        db.dirs = dirs.clone();
        let open = |pack_dir: PathBuf| {
            Arc::new(match reuse(&pack_dir) {
                Some(set) => PackStore::from_set(set),
                None => PackStore::open(pack_dir, hash),
            })
        };
        let packs = open(rgit_fs::path::join(&objects_dir, "pack"));
        db.push_store(packs.clone());
        db.packs = Some(packs);
        for alt in alternates::resolve(&objects_dir, dirs) {
            db.push_store(Arc::new(LooseStore::new(&alt, hash, options.clone())));
            let packs = open(rgit_fs::path::join(&alt, "pack"));
            db.alternate_packs.push(packs.clone());
            db.push_store(packs);
        }
        db
    }

    /// The pack sets of the database (its own directory first, then
    /// those of alternates), for [`ObjectDatabase::open_with_packs_reusing`].
    pub fn pack_sets(&self) -> Vec<Arc<rgit_pack::PackSet>> {
        self.packs
            .iter()
            .chain(&self.alternate_packs)
            .map(|p| p.set().clone())
            .collect()
    }

    /// [`ObjectDatabase::open_with_packs`], with the multi-pack index of
    /// every pack directory in use. Problems that make a MIDX unusable are
    /// appended to `errors` (git prints each as `error: <text>` and goes
    /// on without the MIDX), also when opening fails; a broken MIDX git
    /// dies on is [`Error::MultiPackIndex`].
    pub fn open_with_midx(
        objects_dir: impl Into<PathBuf>,
        hash: HashKind,
        options: LooseOptions,
        dirs: &ObjectDirs,
        errors: &mut Vec<String>,
    ) -> Result<ObjectDatabase, Error> {
        let objects_dir = objects_dir.into();
        let mut db = ObjectDatabase::open(&objects_dir, hash, options.clone());
        db.dirs = dirs.clone();
        let packs = Arc::new(PackStore::open_with_midx(
            rgit_fs::path::join(&objects_dir, "pack"),
            hash,
            errors,
        )?);
        db.push_store(packs.clone());
        db.packs = Some(packs);
        for alt in alternates::resolve(&objects_dir, dirs) {
            db.push_store(Arc::new(LooseStore::new(&alt, hash, options.clone())));
            let packs = Arc::new(PackStore::open_with_midx(
                rgit_fs::path::join(&alt, "pack"),
                hash,
                errors,
            )?);
            db.alternate_packs.push(packs.clone());
            db.push_store(packs);
        }
        Ok(db)
    }

    /// The database of a repository: [`ObjectDatabase::open_with_midx`]
    /// (or [`ObjectDatabase::open_with_packs`] when `core.multiPackIndex`
    /// is off) on [`ObjectDirs::objects_dir`] of its common directory,
    /// with the hash algorithm of the repository, the loose object
    /// settings from `config` ([`LooseOptions::from_config`]), the large
    /// object settings ([`LargeObjectOptions::from_config`]) and
    /// `core.deltaBaseCacheLimit`.
    ///
    /// Configuration warnings are appended to `warnings` (print each as
    /// `warning: <text>`), problems with a multi-pack index to `errors`
    /// (print each as `error: <text>`); invalid values are an
    /// [`Error::Config`] (fatal in git).
    ///
    /// ```no_run
    /// # fn f(setup: &rgit_repo::Setup, config: &rgit_config::ConfigSet) {
    /// use rgit_odb::{ObjectDatabase, ObjectDirs};
    ///
    /// let (mut warnings, mut errors) = (Vec::new(), Vec::new());
    /// let odb = ObjectDatabase::open_for_repo(
    ///     setup,
    ///     config,
    ///     &ObjectDirs::default(),
    ///     &mut warnings,
    ///     &mut errors,
    /// )
    /// .unwrap();
    /// # }
    /// ```
    pub fn open_for_repo(
        setup: &rgit_repo::Setup,
        config: &ConfigSet,
        dirs: &ObjectDirs,
        warnings: &mut Vec<String>,
        errors: &mut Vec<String>,
    ) -> Result<ObjectDatabase, Error> {
        let options = LooseOptions::from_config(config, warnings)?;
        let large = LargeObjectOptions::from_config(config)?;
        let hash = setup.format.object_format;
        let use_midx = config
            .bool("core.multiPackIndex")
            .map_err(|e| Error::Config(e.to_string()))?
            .unwrap_or(true);
        let objects_dir = dirs.objects_dir(&setup.common_dir);
        let mut db = if use_midx {
            ObjectDatabase::open_with_midx(objects_dir, hash, options, dirs, errors)?
        } else {
            ObjectDatabase::open_with_packs(objects_dir, hash, options, dirs)
        };
        db.set_large_object_options(large);
        let limit = config.int("core.deltaBaseCacheLimit").ok().flatten();
        if let (Some(limit), Some(packs)) = (limit, &db.packs) {
            packs.set_cache_limit(usize::try_from(limit).unwrap_or(0));
        }
        Ok(db)
    }

    /// Use delta base caches of `limit` bytes (`core.deltaBaseCacheLimit`)
    /// for the packs of the main `objects` directory.
    pub fn set_delta_base_cache_limit(&self, limit: usize) {
        if let Some(packs) = &self.packs {
            packs.set_cache_limit(limit);
        }
    }

    /// The limit of the delta base caches of the packs of the main
    /// `objects` directory (`core.deltaBaseCacheLimit`).
    pub fn delta_base_cache_limit(&self) -> usize {
        self.packs.as_ref().map_or(0, |packs| packs.cache_limit())
    }

    /// The packs of the main `objects` directory, if the database was
    /// opened with them.
    pub fn packs(&self) -> Option<&Arc<PackStore>> {
        self.packs.as_ref()
    }

    /// The directories the database was opened with
    /// ([`ObjectDatabase::open_with_packs`]); the default for
    /// [`ObjectDatabase::open`].
    pub fn object_dirs(&self) -> &ObjectDirs {
        &self.dirs
    }

    /// The hash kind of the repository.
    pub fn hash_kind(&self) -> HashKind {
        self.hash
    }

    /// The loose store new objects are written to.
    pub fn loose(&self) -> &LooseStore {
        &self.loose
    }

    /// The stores in lookup order (the loose store is first initially).
    pub fn stores(&self) -> &[Arc<dyn ObjectStore>] {
        &self.stores
    }

    /// Add a store at the end of the lookup order.
    pub fn push_store(&mut self, store: Arc<dyn ObjectStore>) {
        self.stores.push(store);
    }

    /// Name the packs of the main `objects` directory (`own`) and of its
    /// alternates for what works on packs rather than objects: pack
    /// generation reuses their deltas and bitmaps
    /// ([`ObjectDatabase::packs`], [`ObjectDatabase::pack_sets`]). The
    /// lookup order is left alone, for a caller that reads the same sets
    /// through stores of its own; nothing is opened again.
    pub fn set_pack_sets(
        &mut self,
        own: Arc<rgit_pack::PackSet>,
        alternates: impl IntoIterator<Item = Arc<rgit_pack::PackSet>>,
        cache_limit: usize,
    ) {
        let store = |set| {
            let store = PackStore::from_set(set);
            store.set_cache_limit(cache_limit);
            Arc::new(store)
        };
        self.packs = Some(store(own));
        self.alternate_packs = alternates.into_iter().map(store).collect();
    }

    /// Add a store at `index` of the lookup order (0 = asked first, e.g.
    /// packs before loose objects).
    pub fn insert_store(&mut self, index: usize, store: Arc<dyn ObjectStore>) {
        self.stores.insert(index, store);
    }

    /// Receive the problems the database works around: errors of object
    /// copies that are skipped during a lookup (git prints every line of
    /// [`Error::skipped_copy_lines`] as `error: <line>`), and a failure to
    /// finish the pack of large objects when it is finished on the way
    /// (a lookup of one of its objects, or dropping the database; git
    /// prints [`Error::git_lines`]). Without a sink they are dropped.
    ///
    /// An error git dies on in the middle of a read
    /// ([`Error::MultiPackIndex`], e.g. a large offset outside the table of
    /// the multi-pack index) is passed to the sink right before the read
    /// returns it, also when it ends the lookup of a delta base in another
    /// store (which then fails quietly). A host that ends the process like
    /// git does it there; the library only returns the error.
    ///
    /// The sink is called rarely (only for damaged or unfinished data), so
    /// it costs nothing on intact objects.
    ///
    /// ```no_run
    /// # let mut odb: rgit_odb::ObjectDatabase = todo!();
    /// odb.set_error_sink(|e| {
    ///     for line in e.skipped_copy_lines() {
    ///         eprintln!("error: {line}");
    ///     }
    /// });
    /// ```
    pub fn set_error_sink(&mut self, sink: impl Fn(&Error) + Send + Sync + 'static) {
        self.sink = Some(Box::new(sink));
    }

    /// Drop the error sink: skipped copies are not reported at all (the
    /// default).
    pub fn quiet(&mut self) {
        self.sink = None;
    }

    /// Fetch missing objects through `lazy` (partial clone, see
    /// [`crate::lazy`]); `None` turns lazy fetching off for this database
    /// (the default).
    pub fn set_lazy_fetch(&mut self, lazy: Option<Arc<LazyFetch>>) {
        self.lazy = lazy;
    }

    /// The lazy-fetch hook of the database, if any.
    pub fn lazy_fetch(&self) -> Option<&Arc<LazyFetch>> {
        self.lazy.as_ref()
    }

    /// Read objects through their replacements: `load` returns the
    /// replace refs (`original -> replacement`). It runs once, when the
    /// first object is read, so a command that reads no objects pays
    /// nothing.
    pub fn set_replacements(
        &mut self,
        load: impl Fn() -> HashMap<ObjectId, ObjectId> + Send + Sync + 'static,
    ) {
        self.replace = Some(Replacements {
            load: Box::new(load),
            map: OnceLock::new(),
        });
    }

    /// Stop following replace refs (commands that look at the stored
    /// objects themselves: `fsck`, pack transfer, `prune`).
    pub fn clear_replacements(&mut self) {
        self.replace = None;
    }

    /// The replace refs in use (`original -> replacement`), `None` when
    /// replacement is off.
    pub fn replacements(&self) -> Option<&HashMap<ObjectId, ObjectId>> {
        self.replace.as_ref().map(Replacements::map)
    }

    /// Whether objects are replaced at all (replacement is on and there is
    /// at least one replace ref).
    pub fn has_replacements(&self) -> bool {
        self.replacements().is_some_and(|m| !m.is_empty())
    }

    /// The object read in place of `oid`: its replacement, followed
    /// through further replacements, or `oid` itself.
    /// [`Error::ReplaceDepth`] when the chain is too long or loops.
    pub fn replaced(&self, oid: &ObjectId) -> Result<ObjectId, Error> {
        match self.replacements() {
            Some(map) if !map.is_empty() => follow_replacements(map, oid),
            _ => Ok(*oid),
        }
    }

    fn report(&self, e: &Error) {
        if let Some(sink) = &self.sink {
            sink(e);
        }
    }

    /// Ask the stores in order for `oid` with `f`. Stores may answer from
    /// cached listings (loose objects); at the first sign that the lookup
    /// fails (a broken copy, or no copy anywhere) they are refreshed
    /// ([`ObjectStore::refresh`]) and, if that may help, the lookup starts
    /// over before anything was reported.
    fn first_in_stores<T>(
        &self,
        oid: &ObjectId,
        report_skipped: bool,
        mut f: impl FnMut(&dyn ObjectStore, &mut dyn FnMut(&Error)) -> Result<Option<T>, Error>,
    ) -> Result<Option<T>, Error> {
        let mut refreshed = false;
        loop {
            let mut restart = false;
            let result = self.first_in_stores_once(
                report_skipped,
                &mut |e: &Error| {
                    if restart {
                        return;
                    }
                    if !refreshed {
                        refreshed = true;
                        if self.refresh(oid) {
                            restart = true;
                            return;
                        }
                    }
                    if report_skipped {
                        self.report(e)
                    }
                },
                &mut f,
            );
            if restart {
                continue;
            }
            let failed = match &result {
                Ok(None) => true,
                Err(e) => e.is_corruption(),
                Ok(Some(_)) => false,
            };
            if failed && !refreshed {
                refreshed = true;
                if self.refresh(oid) {
                    continue;
                }
            }
            return result;
        }
    }

    fn first_in_stores_once<T>(
        &self,
        report_skipped: bool,
        report: &mut dyn FnMut(&Error),
        f: &mut impl FnMut(&dyn ObjectStore, &mut dyn FnMut(&Error)) -> Result<Option<T>, Error>,
    ) -> Result<Option<T>, Error> {
        // Broken copies of whole stores. They are reported only when a later
        // store delivers the object; otherwise the first one is returned and
        // the caller reports it (git prints the full message then).
        let mut skipped: Vec<Error> = Vec::new();
        // Copies a store skipped internally (inside a set of packs) are
        // reported right away (through `report`), as git does.
        for store in &self.stores {
            match f(store.as_ref(), report) {
                Ok(Some(v)) => {
                    if report_skipped {
                        // A pack summary's causes were reported already.
                        for e in skipped
                            .iter()
                            .filter(|e| !matches!(e, Error::PackSummary(_)))
                        {
                            self.report(e);
                        }
                    }
                    return Ok(Some(v));
                }
                Ok(None) => {}
                Err(e) if e.is_corruption() => skipped.push(e),
                Err(e) => {
                    if matches!(e, Error::MultiPackIndex(_)) {
                        self.report(&e);
                    }
                    return Err(e);
                }
            }
        }
        match skipped.into_iter().next() {
            Some(e) => Err(e),
            None => Ok(None),
        }
    }

    /// Whether any store has the object.
    pub fn contains(&self, oid: &ObjectId) -> bool {
        self.settle(oid);
        self.stores.iter().any(|s| s.contains(oid))
            || is_empty_tree(oid)
            || (self.refresh(oid) && self.stores.iter().any(|s| s.contains(oid)))
    }

    /// Whether some store is known to have the object, by what the stores
    /// have read already ([`ObjectStore::contains_cached`]): the listings
    /// are not read again and the pack directory is not looked at, so an
    /// object another process added meanwhile is missed. For callers that
    /// only save work when the object is there and find out for certain
    /// otherwise (as [`ObjectDatabase::write`] does).
    pub fn contains_cached(&self, oid: &ObjectId) -> bool {
        self.settle(oid);
        self.stores.iter().any(|s| s.contains_cached(oid)) || is_empty_tree(oid)
    }

    /// A lookup of `oid` missed everywhere: let the stores drop cached
    /// listings that may be out of date; whether looking again may help.
    fn refresh(&self, oid: &ObjectId) -> bool {
        let mut any = false;
        for s in &self.stores {
            any |= s.refresh(oid);
        }
        any
    }

    /// Type and size of an object. Unlike [`ObjectDatabase::read`], copies
    /// skipped on the way are not reported (git is silent there too, e.g.
    /// `git cat-file -t` with a corrupt loose and an intact packed copy);
    /// when no copy answers, the first error is returned.
    /// Follows replace refs ([`ObjectDatabase::replaced`]).
    pub fn header(&self, oid: &ObjectId) -> Result<Option<ObjectHeader>, Error> {
        self.header_unreplaced(&self.replaced(oid)?)
    }

    /// [`ObjectDatabase::header`] of the stored object, ignoring replace
    /// refs.
    pub fn header_unreplaced(&self, oid: &ObjectId) -> Result<Option<ObjectHeader>, Error> {
        match self.header_here(oid) {
            Ok(None) if self.fetch_missing(oid) => self.header_here(oid),
            other => other,
        }
    }

    /// [`ObjectDatabase::header_unreplaced`] without asking a promisor
    /// remote.
    pub fn header_here(&self, oid: &ObjectId) -> Result<Option<ObjectHeader>, Error> {
        self.settle(oid);
        let found = self.first_in_stores(oid, false, |s, r| s.header_reporting(oid, r));
        match found {
            // A delta whose base is corrupt in its pack may still be
            // readable with a base from another store.
            Err(e) if e.is_corruption() => match self.read_here(oid) {
                Ok(Some(o)) => Ok(Some(o.header())),
                _ => Err(e),
            },
            Ok(None) if is_empty_tree(oid) => Ok(Some(empty_tree().header())),
            other => other,
        }
    }

    /// The leading bytes of object `oid` of type `kind` when a pack of
    /// this database's own object directory stores it whole: `enough` is
    /// called as by [`rgit_pack::PackData::with_head`] (first with the
    /// first `first` bytes, unchecked; then, if those are not enough, with
    /// the whole object), and its last answer is returned.
    ///
    /// `false` without a call whenever [`ObjectDatabase::read`] could
    /// give something else or would report something: with replace refs,
    /// an allocation limit, a loose copy of the object (those are read
    /// first) or an object that is not packed here in this form. The
    /// caller then reads the object with [`ObjectDatabase::read`].
    pub fn with_packed_head(
        &self,
        oid: &ObjectId,
        kind: ObjectKind,
        first: usize,
        enough: &mut dyn FnMut(&[u8], bool) -> bool,
    ) -> bool {
        let Some(packs) = &self.packs else {
            return false;
        };
        if self.has_replacements()
            || self.bulk_pending.load(Ordering::Acquire)
            || rgit_object::alloc::limit().is_some()
            || ObjectStore::contains(self.loose.as_ref(), oid)
        {
            return false;
        }
        packs.set().with_object_head(oid, kind, first, enough)
    }

    /// An object's type and content; follows replace refs
    /// ([`ObjectDatabase::replaced`]).
    pub fn read(&self, oid: &ObjectId) -> Result<Option<RawObject>, Error> {
        self.read_unreplaced(&self.replaced(oid)?)
    }

    /// The type and content of the stored object, ignoring replace refs.
    pub fn read_unreplaced(&self, oid: &ObjectId) -> Result<Option<RawObject>, Error> {
        match self.read_here(oid) {
            Ok(None) if self.fetch_missing(oid) => self.read_here(oid),
            other => other,
        }
    }

    /// Fetch `oid` from a promisor remote ([`crate::lazy`]); whether it
    /// may be here now.
    fn fetch_missing(&self, oid: &ObjectId) -> bool {
        let Some(lazy) = &self.lazy else {
            return false;
        };
        if !lazy.fetch(self.loose.objects_dir(), &[*oid]) {
            return false;
        }
        if self.contains(oid) {
            return true;
        }
        lazy.mark_failed(oid);
        false
    }

    /// Fetch those of `ids` that are missing in one batch from a promisor
    /// remote ([`crate::lazy`]), as `checkout` does before writing files.
    /// Does nothing without a [`LazyFetch`] with a fetcher, or when
    /// fetching is off.
    pub fn prefetch(&self, ids: &[ObjectId]) {
        let Some(lazy) = self.lazy.as_ref().filter(|l| l.enabled()) else {
            return;
        };
        let mut seen = std::collections::HashSet::new();
        let missing: Vec<ObjectId> = ids
            .iter()
            .filter(|id| seen.insert(**id) && !self.contains(id))
            .copied()
            .collect();
        if missing.is_empty() || !lazy.fetch(self.loose.objects_dir(), &missing) {
            return;
        }
        for id in missing.iter().filter(|id| !self.contains(id)) {
            lazy.mark_failed(id);
        }
    }

    /// [`ObjectDatabase::read_unreplaced`] without asking a promisor
    /// remote.
    pub fn read_here(&self, oid: &ObjectId) -> Result<Option<RawObject>, Error> {
        if let Some(raw) = self.small.lock().ok().and_then(|c| c.get(oid)) {
            return Ok(Some(raw));
        }
        let found = self.read_stores(oid);
        if let Ok(Some(raw)) = &found
            && let Ok(mut cache) = self.small.lock()
        {
            cache.put(oid, raw);
        }
        found
    }

    fn read_stores(&self, oid: &ObjectId) -> Result<Option<RawObject>, Error> {
        self.settle(oid);
        let found = self.first_in_stores(oid, true, |s, r| {
            // A delta base that is corrupt in this store may have a good
            // copy in another one (git reads it from there).
            s.read_with_bases(oid, r, &mut |base| self.base_elsewhere(s, base))
        });
        match found {
            Ok(None) if is_empty_tree(oid) => Ok(Some(empty_tree())),
            other => other,
        }
    }

    /// A copy of `oid` that hashes to its id, found among all the copies
    /// the database knows: every pack that has it, the loose object and
    /// the alternates (replace refs and promisor remotes are not asked).
    /// For the callers that found the copy [`read`](ObjectDatabase::read)
    /// returns corrupt: the object id proves a copy is the real one. The
    /// error sink gets an [`Error::UsedOtherCopy`] naming the file of the
    /// copy that is used. `None` when no copy is intact.
    pub fn read_intact(&self, oid: &ObjectId) -> Option<RawObject> {
        self.settle(oid);
        let mut found: Option<(String, RawObject)> = None;
        for store in &self.stores {
            store.for_each_copy(oid, &mut |from, raw| {
                let intact = rgit_hash::hash_object(self.hash, raw.kind.name(), &raw.data)
                    .is_ok_and(|actual| actual == *oid);
                if intact {
                    found = Some((from, raw));
                }
                intact
            });
            if found.is_some() {
                break;
            }
        }
        let (from, raw) = found?;
        self.report(&Error::UsedOtherCopy { oid: *oid, from });
        Some(raw)
    }

    /// Read `base` silently from the stores other than `skip`.
    fn base_elsewhere(&self, skip: &dyn ObjectStore, base: &ObjectId) -> Option<RawObject> {
        let lookup = || {
            self.stores
                .iter()
                .filter(|s| !std::ptr::addr_eq(s.as_ref() as *const dyn ObjectStore, skip))
                .find_map(|s| match s.read(base) {
                    Ok(found) => found,
                    Err(e) => {
                        if matches!(e, Error::MultiPackIndex(_)) {
                            self.report(&e);
                        }
                        None
                    }
                })
        };
        lookup().or_else(|| self.refresh(base).then(lookup).flatten())
    }

    /// An object, parsed.
    pub fn read_object(&self, oid: &ObjectId) -> Result<Option<Object>, ReadObjectError> {
        match self.read(oid)? {
            Some(raw) => Ok(Some(raw.parse(self.hash)?)),
            None => Ok(None),
        }
    }

    /// All objects whose id starts with `prefix`.
    pub fn resolve_prefix(&self, prefix: &Prefix) -> Result<PrefixMatch, Error> {
        self.settle_all();
        let mut found = BTreeSet::new();
        for store in &self.stores {
            store.for_each_prefix_match(prefix, &mut |oid| {
                found.insert(oid);
            })?;
        }
        Ok(match found.len() {
            0 => PrefixMatch::None,
            1 => PrefixMatch::Unique(found.into_iter().next().expect("one element")),
            _ => PrefixMatch::Ambiguous(found.into_iter().collect()),
        })
    }

    /// Whether any pack of the database is a promisor pack (has a
    /// `.promisor` file).
    pub fn has_promisor_packs(&self) -> bool {
        self.packs
            .iter()
            .chain(&self.alternate_packs)
            .any(|p| p.set().packs().iter().any(|p| p.is_promisor()))
    }

    /// The objects stored in promisor packs themselves, without the
    /// objects they refer to (where `rev-list --exclude-promisor-objects`
    /// stops its traversal).
    pub fn promisor_pack_objects(&self) -> HashSet<ObjectId> {
        let mut out = HashSet::new();
        for store in self.packs.iter().chain(&self.alternate_packs) {
            for pack in store.set().packs().iter().filter(|p| p.is_promisor()) {
                out.extend(pack.index().ids());
            }
        }
        out
    }

    /// The promisor objects (`Documentation/technical/partial-clone.adoc`):
    /// the objects in promisor packs and the objects they refer to (the
    /// tree and parents of a commit, the entries of a tree except
    /// submodule commits, the target of a tag). A missing object in this
    /// set is expected in a partial clone. Computed once per database.
    pub fn promisor_objects(&self) -> &HashSet<ObjectId> {
        self.promisor.get_or_init(|| {
            let mut out = HashSet::new();
            let mut cache = rgit_pack::DeltaBaseCache::default();
            for store in self.packs.iter().chain(&self.alternate_packs) {
                for pack in store.set().packs().iter().filter(|p| p.is_promisor()) {
                    for id in pack.index().ids() {
                        out.insert(id);
                        let Ok(Some(obj)) = pack.read(&id, &mut cache) else {
                            continue;
                        };
                        referenced_ids(self.hash, obj.kind, &obj.data, &mut out);
                    }
                }
            }
            out
        })
    }

    /// Whether `oid` is a promisor object ([`ObjectDatabase::promisor_objects`]).
    pub fn is_promisor_object(&self, oid: &ObjectId) -> bool {
        self.promisor_objects().contains(oid)
    }

    /// Every object id in all stores, sorted, without duplicates, as a
    /// vector ([`ObjectDatabase::all_objects`] without building a tree).
    pub fn all_object_ids(&self) -> Result<Vec<ObjectId>, Error> {
        self.settle_all();
        let mut all = Vec::new();
        // Room for all of them at once, not a doubling vector (which
        // costs up to twice the size while it grows).
        all.reserve_exact(self.stores.iter().map(|s| s.object_count_hint()).sum());
        for store in &self.stores {
            store.for_each_object(&mut |oid| all.push(oid))?;
        }
        // Packs hand out sorted runs: with one of them (the usual case)
        // there is nothing to sort, and the stable sort merges several.
        if !all.is_sorted() {
            all.sort();
        }
        all.dedup();
        Ok(all)
    }

    /// Every object id in all stores once, in the order that is cheapest
    /// to read (`cat-file --batch-all-objects --unordered`, as observed
    /// from git): loose objects by directory, then each pack in entry
    /// order, newest pack first; ids found again are left out. With each
    /// the header, if the store knew it without a lookup.
    pub fn all_objects_unordered(&self) -> Result<Vec<(ObjectId, Option<ObjectHeader>)>, Error> {
        self.settle_all();
        let mut all = Vec::new();
        let mut sources = 0;
        for store in &self.stores {
            let before = all.len();
            store.for_each_object_unordered(&mut |oid, h| all.push((oid, h)))?;
            sources += usize::from(all.len() > before);
        }
        if sources > 1 {
            let mut seen =
                rgit_hash::OidSet::with_capacity_and_hasher(all.len(), Default::default());
            all.retain(|(oid, _)| seen.insert(*oid));
        }
        Ok(all)
    }

    /// Every object id in all stores (sorted, without duplicates).
    pub fn all_objects(&self) -> Result<BTreeSet<ObjectId>, Error> {
        self.settle_all();
        let mut all = BTreeSet::new();
        for store in &self.stores {
            store.for_each_object(&mut |oid| {
                all.insert(oid);
            })?;
        }
        Ok(all)
    }

    /// Store an object unless some store has it already (then it is only
    /// freshened). Returns its id.
    pub fn write(&self, kind: ObjectKind, data: &[u8]) -> Result<ObjectId, Error> {
        let oid = rgit_hash::hash_object(self.hash, kind.name(), data)?;
        self.write_hashed(oid, kind, data)
    }

    /// [`ObjectDatabase::write`] of content whose id `oid` the caller has
    /// computed already (it is not hashed again).
    pub fn write_hashed(
        &self,
        oid: ObjectId,
        kind: ObjectKind,
        data: &[u8],
    ) -> Result<ObjectId, Error> {
        if self.freshen(&oid) {
            return Ok(oid);
        }
        self.loose.write_hashed(oid, kind, data)
    }

    /// Refreshes the modification time of the copy of `oid` some store
    /// has; false when none has it.
    pub fn freshen(&self, oid: &ObjectId) -> bool {
        self.stores.iter().any(|s| s.freshen(oid))
    }

    /// Serialise and store an object.
    pub fn write_object(&self, object: &Object) -> Result<ObjectId, Error> {
        self.write(object.kind(), &object.serialize())
    }

    /// Store an object of known size from a reader (large blobs). Existing
    /// copies in other stores are only detected after the data was read.
    pub fn write_stream(
        &self,
        kind: ObjectKind,
        size: u64,
        reader: &mut dyn Read,
    ) -> Result<ObjectId, Error> {
        self.loose.write_stream(kind, size, reader)
    }
}

/// Large objects.
impl ObjectDatabase {
    /// Use `options` for large objects (the default comes from
    /// [`LargeObjectOptions::default`]; [`ObjectDatabase::open_for_repo`]
    /// reads them from the configuration).
    pub fn set_large_object_options(&mut self, options: LargeObjectOptions) {
        self.large = options;
    }

    /// The settings for large objects.
    pub fn large_object_options(&self) -> LargeObjectOptions {
        self.large
    }

    /// `core.bigFileThreshold`.
    pub fn big_file_threshold(&self) -> u64 {
        self.large.big_file_threshold
    }

    /// Whether content of `size` bytes is above `core.bigFileThreshold`.
    pub fn is_big(&self, size: u64) -> bool {
        size > self.large.big_file_threshold
    }

    /// An object's content as a stream: loose objects and whole pack
    /// entries are inflated while being read, so memory use does not
    /// depend on the object's size. Copies that cannot be opened are
    /// skipped like in [`ObjectDatabase::read`]; damage found while
    /// reading is an error of the reader.
    /// Follows replace refs ([`ObjectDatabase::replaced`]).
    pub fn stream(&self, oid: &ObjectId) -> Result<Option<ObjectReader>, Error> {
        self.stream_unreplaced(&self.replaced(oid)?)
    }

    /// [`ObjectDatabase::stream`] of the stored object, ignoring replace
    /// refs.
    pub fn stream_unreplaced(&self, oid: &ObjectId) -> Result<Option<ObjectReader>, Error> {
        self.settle(oid);
        let found = self.first_in_stores(oid, true, |s, _| s.stream(oid));
        match found {
            Ok(None) if is_empty_tree(oid) => Ok(Some(ObjectReader::from_raw(empty_tree()))),
            other => other,
        }
    }

    /// Store a large object of known `size` from `reader` in the pack of
    /// large objects of this command, unless some store has it already
    /// (then it is only freshened). The content is never held in memory.
    /// The pack becomes visible with [`ObjectDatabase::flush_bulk`], when
    /// one of its objects is looked up, or when the database is dropped.
    pub fn write_bulk(
        &self,
        kind: ObjectKind,
        size: u64,
        reader: &mut dyn Read,
    ) -> Result<ObjectId, Error> {
        let mut bulk = self.bulk.lock().unwrap_or_else(|p| p.into_inner());
        let bulk = bulk.get_or_insert_with(|| {
            Bulk::new(
                self.loose.objects_dir(),
                self.hash,
                BulkOptions {
                    compression: self.large.pack_compression,
                    size_limit: self.large.pack_size_limit,
                    shared: self.loose.shared(),
                },
            )
        });
        let exists = |oid: &ObjectId| self.stores.iter().any(|s| s.freshen(oid));
        let oid = bulk.write(kind, size, reader, &exists)?;
        if bulk.pending(&oid) {
            self.bulk_pending.store(true, Ordering::Release);
        }
        Ok(oid)
    }

    /// Finish the pack of large objects, if one is being written: its
    /// header, checksum and index are written and it is moved into place.
    pub fn flush_bulk(&self) -> Result<(), Error> {
        let mut bulk = self.bulk.lock().unwrap_or_else(|p| p.into_inner());
        self.bulk_pending.store(false, Ordering::Release);
        match bulk.as_mut() {
            Some(b) => b.finish(),
            None => Ok(()),
        }
    }

    /// Make `oid` readable if it waits in the unfinished pack.
    fn settle(&self, oid: &ObjectId) {
        if !self.bulk_pending.load(Ordering::Acquire) {
            return;
        }
        let pending = self
            .bulk
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .is_some_and(|b| b.pending(oid));
        if pending {
            self.flush_reporting();
        }
    }

    fn settle_all(&self) {
        if self.bulk_pending.load(Ordering::Acquire) {
            self.flush_reporting();
        }
    }

    /// Finish the pack of large objects, passing a failure to the error
    /// sink.
    fn flush_reporting(&self) {
        if let Err(e) = self.flush_bulk() {
            self.report(&e);
        }
    }
}

impl Drop for ObjectDatabase {
    fn drop(&mut self) {
        self.flush_reporting();
    }
}

/// Errors of [`ObjectDatabase::read_object`].
#[derive(Debug, thiserror::Error)]
pub enum ReadObjectError {
    /// Reading failed.
    #[error("{0}")]
    Odb(#[from] Error),
    /// The object does not parse.
    #[error("{0}")]
    Parse(#[from] rgit_object::Error),
}

/// The pack writer reads objects through the database: packs, loose
/// objects and alternates. Packs hold the stored objects, never their
/// replacements.
impl rgit_pack::write::ObjectSource for ObjectDatabase {
    fn read(&self, id: &ObjectId) -> Result<Option<RawObject>, rgit_pack::write::SourceError> {
        Ok(self.read_unreplaced(id)?)
    }

    fn read_intact(
        &self,
        id: &ObjectId,
    ) -> Result<Option<RawObject>, rgit_pack::write::SourceError> {
        Ok(ObjectDatabase::read_intact(self, id))
    }

    fn kind(&self, id: &ObjectId) -> Result<Option<ObjectKind>, rgit_pack::write::SourceError> {
        Ok(self.header_unreplaced(id)?.map(|h| h.kind))
    }

    fn header(
        &self,
        id: &ObjectId,
    ) -> Result<Option<(ObjectKind, u64)>, rgit_pack::write::SourceError> {
        Ok(self.header_unreplaced(id)?.map(|h| (h.kind, h.size)))
    }

    fn stream(
        &self,
        id: &ObjectId,
    ) -> Result<Option<rgit_pack::write::SourceStream<'_>>, rgit_pack::write::SourceError> {
        Ok(self.stream_unreplaced(id)?.map(|r| {
            let (kind, size) = (r.kind(), r.size());
            (kind, size, Box::new(r) as Box<dyn Read>)
        }))
    }
}

/// `index-pack` looks up objects (collision checks, thin pack bases)
/// through the database.
impl rgit_pack::index_pack::ObjectDb for ObjectDatabase {
    fn contains(&self, id: &ObjectId) -> bool {
        id.kind() == self.hash && ObjectDatabase::contains(self, id)
    }

    fn contains_cached(&self, id: &ObjectId) -> bool {
        id.kind() == self.hash && ObjectDatabase::contains_cached(self, id)
    }

    /// Thin pack bases missing in a partial clone are fetched from a
    /// promisor remote, even where fetching is otherwise off (`fetch`).
    fn read(&self, id: &ObjectId) -> Result<Option<RawObject>, String> {
        match ObjectDatabase::read_here(self, id) {
            Ok(None)
                if self
                    .lazy
                    .as_ref()
                    .is_some_and(|l| l.fetch_anyway(self.loose.objects_dir(), &[*id])) =>
            {
                ObjectDatabase::read_here(self, id).map_err(|e| e.to_string())
            }
            other => other.map_err(|e| e.to_string()),
        }
    }

    fn stream(&self, id: &ObjectId) -> Result<Option<Box<dyn Read + '_>>, String> {
        ObjectDatabase::stream_unreplaced(self, id)
            .map(|r| r.map(|r| Box::new(r) as Box<dyn Read>))
            .map_err(|e| e.to_string())
    }

    fn header(&self, id: &ObjectId) -> Result<Option<(ObjectKind, u64)>, String> {
        ObjectDatabase::header_here(self, id)
            .map(|h| h.map(|h| (h.kind, h.size)))
            .map_err(|e| e.to_string())
    }
}

/// `oid` after following its replacements in `map`.
pub fn follow_replacements(
    map: &HashMap<ObjectId, ObjectId>,
    oid: &ObjectId,
) -> Result<ObjectId, Error> {
    let mut cur = *oid;
    for _ in 0..MAX_REPLACE_DEPTH {
        match map.get(&cur) {
            Some(next) => cur = *next,
            None => return Ok(cur),
        }
    }
    Err(Error::ReplaceDepth(*oid))
}

/// git knows the empty tree without storing it: it can be read in every
/// repository (t1060 "internal tree objects are not missing").
fn is_empty_tree(oid: &ObjectId) -> bool {
    *oid == ObjectId::empty_tree(oid.kind())
}

fn empty_tree() -> RawObject {
    RawObject {
        kind: rgit_object::ObjectKind::Tree,
        data: Vec::new(),
    }
}

/// Add the ids an object refers to (see [`ObjectDatabase::promisor_objects`]).
pub fn referenced_ids(hash: HashKind, kind: ObjectKind, data: &[u8], out: &mut HashSet<ObjectId>) {
    match kind {
        ObjectKind::Commit => {
            if let Ok(c) = rgit_object::Commit::parse(hash, data) {
                if let Ok(t) = c.tree() {
                    out.insert(t);
                }
                if let Ok(ps) = c.parents() {
                    out.extend(ps);
                }
            }
        }
        ObjectKind::Tree => {
            for e in rgit_object::TreeIter::new(hash, data).flatten() {
                if e.mode_bits & 0o170000 != 0o160000 {
                    out.insert(e.oid);
                }
            }
        }
        ObjectKind::Tag => {
            if let Ok(t) = rgit_object::Tag::parse(hash, data) {
                if let Ok(o) = t.object() {
                    out.insert(o);
                }
            }
        }
        ObjectKind::Blob => {}
    }
}
