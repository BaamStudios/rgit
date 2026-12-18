// SPDX-License-Identifier: MIT
//! The repository behind the revision parser and the history walk
//! (`rgit_revwalk`): adapters from objects, references, configuration and
//! work tree to its lookup traits, and the parts of the history git
//! changes behind the objects' back: replace refs, the graft file,
//! shallow boundaries and the commit-graph.
//!
//! - [`History`] holds what is the same for every walk of a repository
//!   (shallow commits, grafts, the commit-graph, loaded on first use).
//!   It is `Send + Sync`; [`crate::Repo::history`] keeps one per handle.
//! - [`Objects`] is the [`ObjectLookup`] of one operation: an object
//!   database and a [`History`], owned or borrowed, plus a small cache
//!   of the commits read last.
//! - [`Refs`], [`Config`] and [`WorkTree`] are the other lookups.
//!
//! Nothing here prints or ends the process. What git prints on the way
//! (a damaged commit-graph, a bad graft line) is kept as [`Diagnostic`]s
//! ([`History::take_diagnostics`]) unless the caller installs
//! [`Hooks`]; what git dies on is a fatal [`LookupError`].

use std::borrow::Borrow;
use std::cell::{OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use rgit_commitgraph::{Graph, LoadOptions};
use rgit_config::ConfigSet;
use rgit_hash::{HashKind, ObjectId, Prefix};
use rgit_object::ObjectKind;
use rgit_odb::ObjectDatabase;
use rgit_refs::files::FilesStore;
use rgit_refs::{IterItem, IterOptions, RefStore};
use rgit_repo::Setup;
use rgit_revwalk::revision::{
    CommitSummary, ConfigLookup, Hint, LookupError, ObjectLookup, Options, PushDefault, RefLookup,
    RefValue, ReflogEntry, WorkTreeInfo, WorkTreeLookup,
};

use crate::commit_graph::{self, GraphCommit, GraphError};
use crate::error::Diagnostic;
use crate::grafts;
use crate::objects::{Kept, Recent};

/// What ends the operation, for [`Hooks::fatal`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fatal<'a> {
    /// The commit-graph is damaged in a way git dies on.
    Graph(&'a str),
    /// A chain of replace refs is too long or loops.
    Replace(&'a str),
}

/// How a caller that is a command takes the messages of a [`History`]
/// and its [`Objects`] at the moment git prints them, instead of
/// collecting them ([`History::take_diagnostics`]).
#[derive(Debug, Clone, Copy)]
pub struct Hooks {
    /// A message git prints and goes on (`error: `, `warning: `).
    pub report: fn(&Diagnostic),
    /// A failure git dies on. When it returns, the failure becomes a
    /// fatal [`LookupError`] (or a missing object where the call has no
    /// error).
    pub fatal: fn(Fatal<'_>),
}

/// Where the commit-graph comes from and the graph once loaded.
struct GraphSource {
    dirs: Vec<PathBuf>,
    options: LoadOptions,
    paranoid: bool,
    /// Asked when the graph is first needed: `false` leaves it unused
    /// (replace refs exist, which the graph does not know).
    usable: Option<GraphGate>,
    graph: OnceLock<Option<Graph>>,
}

/// See [`GraphSource::usable`].
type GraphGate = Box<dyn Fn() -> bool + Send + Sync>;

/// The parts of a repository that change the history the objects
/// describe, shared by all walks: shallow boundaries, the graft file and
/// the commit-graph (with its generation numbers), each read on first
/// use.
///
/// ```
/// use rgit_hash::HashKind;
/// use rgit_porcelain::revision::History;
///
/// let history = History::new(Default::default());
/// assert!(history.commit_graph().is_none());
/// # let _ = HashKind::Sha1;
/// ```
pub struct History {
    shallow: HashSet<ObjectId>,
    grafts: grafts::Lazy,
    graph: Option<GraphSource>,
    hooks: Option<Hooks>,
    edge_error: AtomicBool,
    grafts_reported: AtomicBool,
    diagnostics: Mutex<Vec<Diagnostic>>,
    /// Counts the packed objects of the repository's own object
    /// directory, for databases that do not keep their packs apart.
    packed_count: Option<PackedCount>,
}

/// Counts packed objects, see [`History::set_packed_count`].
pub type PackedCount = Box<dyn Fn() -> u64 + Send + Sync>;

impl std::fmt::Debug for History {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("History")
            .field("shallow", &self.shallow.len())
            .field("grafts", &self.grafts)
            .field("commit_graph", &self.graph.is_some())
            .finish_non_exhaustive()
    }
}

// One history may serve several threads.
const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<History>();
};

/// The commits of a `shallow` file (empty if there is none).
pub fn read_shallow(path: &Path, hash: HashKind) -> HashSet<ObjectId> {
    std::fs::read(path)
        .map(|data| {
            data.split(|&b| b == b'\n')
                .filter_map(|l| ObjectId::from_hex(hash, l.trim_ascii()).ok())
                .collect()
        })
        .unwrap_or_default()
}

impl History {
    /// A history whose commits end at `shallow`, without grafts and
    /// without a commit-graph.
    pub fn new(shallow: HashSet<ObjectId>) -> History {
        History {
            shallow,
            grafts: grafts::Lazy::default(),
            graph: None,
            hooks: None,
            edge_error: AtomicBool::new(false),
            grafts_reported: AtomicBool::new(false),
            diagnostics: Mutex::new(Vec::new()),
            packed_count: None,
        }
    }

    /// Take the messages as they happen instead of collecting them.
    pub fn set_hooks(&mut self, hooks: Hooks) {
        self.hooks = Some(hooks);
    }

    /// The hooks, if set.
    pub fn hooks(&self) -> Option<&Hooks> {
        self.hooks.as_ref()
    }

    /// How [`Objects`] count the packed objects for the length of
    /// abbreviations, when the object database does not keep its packs
    /// apart (`ObjectDatabase::packs` is `None`). Called at most once per
    /// [`Objects`].
    pub fn set_packed_count(&mut self, count: PackedCount) {
        self.packed_count = Some(count);
    }

    /// Use the grafted parents of `grafts`.
    pub fn set_grafts(&mut self, grafts: grafts::Lazy) {
        self.grafts = grafts;
    }

    /// Read commits through the commit-graph of the object directories
    /// `dirs` (the repository's own first). The caller decides whether
    /// the graph describes the history ([`commit_graph::enabled`], no
    /// replace refs, no grafts, not shallow); `paranoid` checks that
    /// commits found in the graph exist in the object database.
    pub fn use_commit_graph(&mut self, dirs: Vec<PathBuf>, options: LoadOptions, paranoid: bool) {
        self.graph = Some(GraphSource {
            dirs,
            options,
            paranoid,
            usable: None,
            graph: OnceLock::new(),
        });
    }

    /// [`History::use_commit_graph`], where `usable` is asked when the
    /// graph is first needed: with `false` no commit is read from it
    /// (see [`Objects::replacement_gate`]).
    pub fn use_commit_graph_when(
        &mut self,
        dirs: Vec<PathBuf>,
        options: LoadOptions,
        paranoid: bool,
        usable: impl Fn() -> bool + Send + Sync + 'static,
    ) {
        self.use_commit_graph(dirs, options, paranoid);
        if let Some(src) = self.graph.as_mut() {
            src.usable = Some(Box::new(usable));
        }
    }

    /// The commits the history ends at (`$GIT_DIR/shallow`).
    pub fn shallow(&self) -> &HashSet<ObjectId> {
        &self.shallow
    }

    /// The grafted parents of `id`, if the graft file has a line for it.
    pub fn grafted_parents(&self, id: &ObjectId) -> Option<&[ObjectId]> {
        self.grafts.parents(id)
    }

    /// The graft file.
    pub fn grafts(&self) -> &grafts::Lazy {
        &self.grafts
    }

    fn report(&self, d: Diagnostic) {
        match &self.hooks {
            Some(h) => (h.report)(&d),
            None => {
                if let Ok(mut list) = self.diagnostics.lock() {
                    list.push(d);
                }
            }
        }
    }

    fn fatal(&self, f: Fatal<'_>) {
        if let Some(h) = &self.hooks {
            (h.fatal)(f);
        }
    }

    /// The messages collected so far (without [`Hooks`]): problems with
    /// the commit-graph and the graft file. The list is empty afterwards.
    pub fn take_diagnostics(&self) -> Vec<Diagnostic> {
        let mut out = self
            .diagnostics
            .lock()
            .map(|mut list| std::mem::take(&mut *list))
            .unwrap_or_default();
        // The malformed lines of the graft file, once it has been read
        // (and once per history, as git reports them once per process).
        if self.hooks.is_none()
            && self.grafts.is_loaded()
            && !self.grafts_reported.swap(true, Ordering::Relaxed)
        {
            out.extend(self.grafts.problems().iter().cloned());
        }
        out
    }

    /// The commit-graph, if it is used and exists (loaded on first use).
    pub fn commit_graph(&self) -> Option<&Graph> {
        let src = self.graph.as_ref()?;
        src.graph
            .get_or_init(|| {
                if src.usable.as_ref().is_some_and(|usable| !usable()) {
                    return None;
                }
                let (g, diags) = commit_graph::load(&src.dirs, src.options);
                for d in diags {
                    self.report(d);
                }
                g
            })
            .as_ref()
    }

    /// Commit `id` as the commit-graph has it. `Ok(None)`: not in the
    /// graph (or no graph). `odb` is asked whether the commit exists when
    /// the graph is used paranoidly.
    ///
    /// # Errors
    /// The commit is in the graph only (paranoid mode), or the graph is
    /// damaged in a way git dies on.
    pub fn graph_commit(
        &self,
        odb: &ObjectDatabase,
        id: &ObjectId,
    ) -> Result<Option<GraphCommit>, LookupError> {
        let Some(g) = self.commit_graph() else {
            return Ok(None);
        };
        let Some(pos) = g.lookup(id) else {
            return Ok(None);
        };
        if self.graph.as_ref().is_some_and(|s| s.paranoid) && !odb.contains(id) {
            return Err(LookupError::corrupt(vec![exists_in_graph_only(
                &id.to_hex(),
            )]));
        }
        match commit_graph::read_at(g, pos) {
            Ok(c) => Ok(Some(c)),
            Err(GraphError::ExtraEdges(text)) => {
                if !self.edge_error.swap(true, Ordering::Relaxed) {
                    self.report(Diagnostic::error(text));
                }
                Ok(None)
            }
            Err(GraphError::Fatal(text)) => {
                self.fatal(Fatal::Graph(&text));
                Err(LookupError::fatal(text))
            }
        }
    }
}

pub use crate::messages::revision::exists_in_graph_only;

/// An object database error as git reports it: an invalid type ends the
/// operation, other corruption makes only this object unusable.
pub fn odb_error(e: rgit_odb::Error) -> LookupError {
    match e {
        rgit_odb::Error::InvalidType { .. } | rgit_odb::Error::Config(_) => {
            LookupError::fatal(e.to_string())
        }
        e => LookupError::corrupt(e.git_lines()),
    }
}

/// Reads the replace refs, see [`Objects::set_replacements_with`].
type ReplaceLoader = Box<dyn FnOnce() -> HashMap<ObjectId, ObjectId> + Send>;

/// The replace refs, read when first needed.
#[derive(Default)]
struct Replacements {
    map: OnceLock<HashMap<ObjectId, ObjectId>>,
    loader: Mutex<Option<ReplaceLoader>>,
}

impl Replacements {
    fn loaded(map: HashMap<ObjectId, ObjectId>) -> Replacements {
        Replacements {
            map: OnceLock::from(map),
            loader: Mutex::new(None),
        }
    }

    fn lazy(load: ReplaceLoader) -> Replacements {
        Replacements {
            map: OnceLock::new(),
            loader: Mutex::new(Some(load)),
        }
    }

    fn get(&self) -> &HashMap<ObjectId, ObjectId> {
        self.map.get_or_init(|| {
            let load = self.loader.lock().ok().and_then(|mut l| l.take());
            load.map(|f| f()).unwrap_or_default()
        })
    }
}

/// The objects of a repository for the revision parser and the history
/// walk: an object database `D` and a [`History`] `H`, each owned or
/// borrowed.
///
/// Objects are read through the replace refs given with
/// [`Objects::set_replacements`] (on top of those the database itself
/// follows), commits through the commit-graph of the history where it
/// has them.
pub struct Objects<D = ObjectDatabase, H = History> {
    odb: D,
    history: H,
    dir: PathBuf,
    count: OnceCell<u64>,
    /// Replacements (`refs/replace/<id>`), see [`Objects::set_replacements`].
    replace: Arc<Replacements>,
    replacing: bool,
    /// Commits read last (a walk reads each one several times).
    recent: RefCell<Recent>,
}

impl<D: Borrow<ObjectDatabase>, H: Borrow<History>> Objects<D, H> {
    /// The objects of `odb` whose loose objects are in `dir`, with the
    /// history `history`.
    pub fn new(odb: D, history: H, dir: PathBuf) -> Objects<D, H> {
        Objects {
            odb,
            history,
            dir,
            count: OnceCell::new(),
            replace: Arc::new(Replacements::default()),
            replacing: false,
            recent: RefCell::new(Recent::new(1024, 4 << 20)),
        }
    }

    /// The object database.
    pub fn odb(&self) -> &ObjectDatabase {
        self.odb.borrow()
    }

    /// The objects directory whose loose objects are counted.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The history.
    pub fn history(&self) -> &History {
        self.history.borrow()
    }

    /// Read replaced objects through their replacements `map`
    /// (`original -> replacement`, git-replace(1)).
    pub fn set_replacements(&mut self, map: HashMap<ObjectId, ObjectId>) {
        self.replacing = true;
        self.replace = Arc::new(Replacements::loaded(map));
    }

    /// Like [`Objects::set_replacements`], with the map read by `load`
    /// when the first object is looked up (or the replacements are asked
    /// for): a command that reads no object never lists the replace refs.
    pub fn set_replacements_with(
        &mut self,
        load: impl FnOnce() -> HashMap<ObjectId, ObjectId> + Send + 'static,
    ) {
        self.replacing = true;
        self.replace = Arc::new(Replacements::lazy(Box::new(load)));
    }

    /// Whether replace refs are in use (see [`Objects::set_replacements`]).
    pub fn replacing(&self) -> bool {
        self.replacing
    }

    /// The replacements given to [`Objects::set_replacements`].
    pub fn replacements(&self) -> &HashMap<ObjectId, ObjectId> {
        self.replace.get()
    }

    /// For [`History::use_commit_graph_when`]: whether the commit-graph
    /// may be used, which is when there are no replace refs. Reads them
    /// (once) when asked.
    pub fn replacement_gate(&self) -> impl Fn() -> bool + Send + Sync + 'static {
        let replace = Arc::clone(&self.replace);
        move || replace.get().is_empty()
    }

    /// `oid` after following its replacements; `Err` with git's message
    /// when the chain is too long or loops.
    fn replaced<'a>(&'a self, oid: &'a ObjectId) -> Result<&'a ObjectId, String> {
        let mut cur = oid;
        let replace = self.replacements();
        if replace.is_empty() {
            return Ok(cur);
        }
        for _ in 0..rgit_odb::MAX_REPLACE_DEPTH {
            match replace.get(cur) {
                Some(next) => cur = next,
                None => return Ok(cur),
            }
        }
        let text = rgit_odb::messages::replace_depth_too_high(oid);
        self.history().fatal(Fatal::Replace(&text));
        Err(text)
    }

    /// Blob `oid` as a stream when it is above `core.bigFileThreshold`
    /// (after replacements); `None` for anything else.
    pub fn big_blob(&self, oid: &ObjectId) -> Option<rgit_odb::ObjectReader> {
        let oid = self.replaced(oid).ok()?;
        let odb = self.odb();
        let h = odb.header(oid).ok()??;
        if h.kind != ObjectKind::Blob || !odb.is_big(h.size) {
            return None;
        }
        odb.stream(oid).ok()?
    }

    /// The type of `oid` (after replacements) without reading it.
    pub fn kind_of(&self, oid: &ObjectId) -> Option<ObjectKind> {
        let oid = self.replaced(oid).ok()?;
        Some(self.odb().header(oid).ok()??.kind)
    }

    /// The promisor objects of the repository (partial clone, see
    /// [`rgit_odb::ObjectDatabase::promisor_objects`]).
    pub fn promisor_objects(&self) -> HashSet<ObjectId> {
        self.odb().promisor_objects().clone()
    }

    /// The objects stored in promisor packs (not those they refer to).
    pub fn promisor_pack_objects(&self) -> HashSet<ObjectId> {
        self.odb().promisor_pack_objects()
    }

    /// Whether the object exists here (no lazy fetch).
    pub fn contains(&self, oid: &ObjectId) -> bool {
        self.replaced(oid).is_ok_and(|id| self.odb().contains(id))
    }

    /// The size of an object here (no lazy fetch), `None` when it is
    /// missing.
    pub fn size_here(&self, oid: &ObjectId) -> Option<u64> {
        let oid = self.replaced(oid).ok()?;
        self.odb().header_here(oid).ok().flatten().map(|h| h.size)
    }

    /// The size of an object, `None` when it is missing.
    pub fn size(&self, oid: &ObjectId) -> Option<u64> {
        let oid = self.replaced(oid).ok()?;
        self.odb().header(oid).ok().flatten().map(|h| h.size)
    }

    /// The commit-graph, if it is used and exists.
    pub fn commit_graph(&self) -> Option<&Graph> {
        self.history().commit_graph()
    }

    /// Commit `id` as the commit-graph has it, see
    /// [`History::graph_commit`].
    ///
    /// # Errors
    /// As [`History::graph_commit`].
    pub fn graph_commit(&self, id: &ObjectId) -> Result<Option<GraphCommit>, LookupError> {
        self.history().graph_commit(self.odb(), id)
    }
}

impl<D: Borrow<ObjectDatabase>> Objects<D, History> {
    /// The history, to change it.
    pub fn history_mut(&mut self) -> &mut History {
        &mut self.history
    }
}

impl<H: Borrow<History>> Objects<ObjectDatabase, H> {
    /// The object database, to change it.
    pub fn odb_mut(&mut self) -> &mut ObjectDatabase {
        &mut self.odb
    }
}

impl<D: Borrow<ObjectDatabase>, H: Borrow<History>> Objects<D, H> {
    /// [`ObjectLookup::read`] as a shared buffer: commits are kept in the
    /// cache of recent objects, and a commit read again (a walk reads it
    /// to find its parents, the output to show it) is not copied.
    pub fn read_shared(&self, oid: &ObjectId) -> Result<Option<Kept>, LookupError> {
        let oid = self.replaced(oid).map_err(LookupError::fatal)?;
        if let Some(kept) = self.recent.borrow_mut().get(oid) {
            return Ok(Some(kept));
        }
        match self.odb().read(oid) {
            Ok(Some(r)) => {
                let data: std::rc::Rc<[u8]> = r.data.into();
                if r.kind == ObjectKind::Commit {
                    self.recent.borrow_mut().insert(*oid, r.kind, data.clone());
                }
                Ok(Some((r.kind, data)))
            }
            Ok(None) => Ok(None),
            Err(e) => Err(odb_error(e)),
        }
    }
}

impl<D: Borrow<ObjectDatabase>, H: Borrow<History>> Objects<D, H> {
    /// The leading bytes of object `oid` of type `kind`, without reading
    /// the rest when they are enough: see
    /// [`ObjectDatabase::with_packed_head`]. `false` without a call of
    /// `enough` also when replace refs are in use; the caller then reads
    /// the object with [`Objects::read_shared`].
    pub fn with_packed_head(
        &self,
        oid: &ObjectId,
        kind: ObjectKind,
        first: usize,
        enough: &mut dyn FnMut(&[u8], bool) -> bool,
    ) -> bool {
        self.replacements().is_empty() && self.odb().with_packed_head(oid, kind, first, enough)
    }
}

impl<D: Borrow<ObjectDatabase>, H: Borrow<History>> ObjectLookup for Objects<D, H> {
    fn hash_kind(&self) -> HashKind {
        self.odb().hash_kind()
    }

    fn read(&self, oid: &ObjectId) -> Result<Option<(ObjectKind, Vec<u8>)>, LookupError> {
        let oid = self.replaced(oid).map_err(LookupError::fatal)?;
        if let Some((kind, data)) = self.recent.borrow_mut().get(oid) {
            return Ok(Some((kind, data.to_vec())));
        }
        match self.odb().read(oid) {
            Ok(Some(r)) => {
                if r.kind == ObjectKind::Commit {
                    self.recent
                        .borrow_mut()
                        .insert(*oid, r.kind, r.data.as_slice().into());
                }
                Ok(Some((r.kind, r.data)))
            }
            Ok(None) => Ok(None),
            Err(e) => Err(odb_error(e)),
        }
    }

    fn kind(&self, oid: &ObjectId) -> Result<Option<ObjectKind>, LookupError> {
        let real = self.replaced(oid).map_err(LookupError::fatal)?;
        match self.odb().header(real) {
            Ok(Some(h)) => Ok(Some(h.kind)),
            // A commit the commit-graph knows (git does not look into the
            // object database for those).
            Ok(None) => Ok(self.graph_commit(oid)?.map(|_| ObjectKind::Commit)),
            Err(e) => Err(odb_error(e)),
        }
    }

    fn commit_summary(&self, oid: &ObjectId) -> Result<Option<CommitSummary>, LookupError> {
        Ok(self.graph_commit(oid)?.map(|c| CommitSummary {
            parents: c.parents,
            time: u64::try_from(c.time).unwrap_or(0),
            generation: c.generation,
        }))
    }

    fn prefix_matches(&self, prefix: &Prefix) -> Result<Vec<ObjectId>, LookupError> {
        let mut out = Vec::new();
        for store in self.odb().stores() {
            store
                .for_each_prefix_match(prefix, &mut |id| out.push(id))
                .map_err(odb_error)?;
        }
        Ok(out)
    }

    fn abbrev_matches(&self, prefix: &Prefix) -> Result<Vec<ObjectId>, LookupError> {
        let mut out = Vec::new();
        for store in self.odb().stores() {
            store
                .for_each_prefix_match_quick(prefix, &mut |id| out.push(id))
                .map_err(odb_error)?;
        }
        Ok(out)
    }

    fn is_shallow(&self, oid: &ObjectId) -> bool {
        self.history().shallow.contains(oid)
    }

    fn grafted_parents(&self, oid: &ObjectId) -> Option<Vec<ObjectId>> {
        self.history()
            .grafted_parents(oid)
            .map(<[ObjectId]>::to_vec)
    }

    fn approximate_count(&self) -> u64 {
        // The packed objects only, see
        // `Repo::approximate_object_count`.
        *self.count.get_or_init(
            || match (self.odb().packs(), &self.history().packed_count) {
                (None, Some(count)) => count(),
                (packs, _) => packs
                    .map(|p| p.set().packs())
                    .unwrap_or_default()
                    .iter()
                    .map(|p| u64::from(p.index().len()))
                    .sum(),
            },
        )
    }
}

/// References (files or reftable backend) and reflogs.
///
/// In a linked work tree, `HEAD` and the other per-worktree references
/// live in its own git directory and everything else in the common
/// directory; the store tells them apart.
#[derive(Debug, Clone)]
pub struct Refs {
    store: FilesStore,
    git_dir: PathBuf,
    common_dir: PathBuf,
    kind: HashKind,
}

impl Refs {
    /// The references of the repository of `setup`.
    pub fn new(setup: &Setup, kind: HashKind) -> Refs {
        Refs {
            store: FilesStore::new(&setup.common_dir, kind).with_worktree(&setup.git_dir),
            git_dir: setup.git_dir.clone(),
            common_dir: setup.common_dir.clone(),
            kind,
        }
    }

    /// The references of `store` (a clone shares its cache of
    /// `packed-refs`) in the repository of `setup`.
    pub fn with_store(store: FilesStore, setup: &Setup) -> Refs {
        Refs {
            kind: setup.format.object_format,
            store,
            git_dir: setup.git_dir.clone(),
            common_dir: setup.common_dir.clone(),
        }
    }

    /// The reference store.
    pub fn store(&self) -> &FilesStore {
        &self.store
    }

    /// The reflog of `name` as lines of the files format.
    fn log_data(&self, name: &str) -> Option<Vec<u8>> {
        let logs = rgit_refs::reflog::FilesReflog::new(&self.git_dir, &self.common_dir, self.kind);
        if logs.is_reftable() {
            return logs.read_raw(name).ok().flatten();
        }
        std::fs::read(logs.path(name)).ok()
    }
}

fn lookup_err(e: impl std::fmt::Display) -> LookupError {
    LookupError::fatal(e.to_string())
}

/// One reflog line: `<old> <new> <ident> <time> <tz>\t<message>`.
pub fn parse_reflog_line(kind: HashKind, line: &str) -> Option<ReflogEntry> {
    let (head, message) = line.split_once('\t').unwrap_or((line, ""));
    let hexlen = kind.hex_len();
    let old = ObjectId::from_hex(kind, head.get(..hexlen)?.as_bytes()).ok()?;
    let new = ObjectId::from_hex(kind, head.get(hexlen + 1..2 * hexlen + 1)?.as_bytes()).ok()?;
    let rest = head.get(2 * hexlen + 2..)?;
    let after_email = &rest[rest.rfind('>')? + 1..];
    let mut parts = after_email.split_whitespace();
    let time: u64 = parts.next()?.parse().ok()?;
    let tz: i32 = parts.next().and_then(|t| t.parse().ok()).unwrap_or(0);
    Some(ReflogEntry {
        old,
        new,
        time,
        tz,
        message: message.to_string(),
    })
}

impl RefLookup for Refs {
    fn resolve(&self, name: &str) -> Result<Option<RefValue>, LookupError> {
        let r = self.store.resolve(name).map_err(lookup_err)?;
        Ok(r.map(|r| RefValue {
            name: r.final_name().to_string(),
            oid: r.oid,
        }))
    }

    fn for_each_ref(
        &self,
        prefix: &str,
        f: &mut dyn FnMut(&str, &ObjectId),
    ) -> Result<(), LookupError> {
        let items = self
            .store
            .iter(&IterOptions::prefix(prefix))
            .map_err(lookup_err)?;
        for item in items {
            if let IterItem::Ref(r) = item {
                if let Some(oid) = r.oid {
                    f(&r.name, &oid);
                }
            }
        }
        Ok(())
    }

    fn reflog(&self, name: &str) -> Result<Option<Vec<ReflogEntry>>, LookupError> {
        let Some(data) = self.log_data(name) else {
            return Ok(None);
        };
        let text = String::from_utf8_lossy(&data);
        Ok(Some(
            text.lines()
                .filter_map(|l| parse_reflog_line(self.kind, l))
                .collect(),
        ))
    }
}

/// The configuration as a [`ConfigLookup`]. Keys and values are strings
/// whose bytes that are not UTF-8 are escaped ([`rgit_bstr`]): a branch
/// name that is not UTF-8 finds its section `[branch "<raw bytes>"]`.
pub struct Config<'a>(pub &'a ConfigSet);

fn text(v: &[u8]) -> String {
    rgit_bstr::from_bytes(v).into_owned()
}

impl ConfigLookup for Config<'_> {
    fn get(&self, key: &str) -> Option<String> {
        self.0
            .get(rgit_bstr::to_bytes(key))
            .and_then(|e| e.value.as_ref())
            .map(|v| text(v))
    }

    fn get_all(&self, key: &str) -> Vec<String> {
        self.0
            .get_all(rgit_bstr::to_bytes(key))
            .filter_map(|e| e.value.as_ref().map(|v| text(v)))
            .collect()
    }

    fn entries_with_prefix(&self, prefix: &str) -> Vec<(String, String)> {
        let prefix = rgit_bstr::to_bytes(prefix);
        self.0
            .entries()
            .iter()
            .filter(|e| e.name.starts_with(&prefix))
            .filter_map(|e| Some((text(&e.name), text(e.value.as_ref()?))))
            .collect()
    }
}

/// Files in the work tree.
pub struct WorkTree(pub PathBuf);

impl WorkTreeLookup for WorkTree {
    fn exists(&self, path: &str) -> bool {
        // Windows git ignores a trailing slash: `a/` finds the file `a`.
        let path = if cfg!(windows) {
            path.trim_end_matches('/')
        } else {
            path
        };
        std::fs::symlink_metadata(self.0.join(path)).is_ok()
    }
}

/// Where the caller runs in the work tree of `setup`.
pub fn work_tree_info(setup: &Setup) -> Option<WorkTreeInfo> {
    let wt = setup.work_tree.as_ref()?;
    let prefix = setup
        .prefix
        .as_ref()
        .map(|p| {
            let mut s = p.to_string_lossy().into_owned();
            if !s.is_empty() && !s.ends_with('/') {
                s.push('/');
            }
            s
        })
        .unwrap_or_default();
    Some(WorkTreeInfo {
        path: wt.display().to_string(),
        prefix,
        cwd_inside: setup.is_inside_work_tree(),
    })
}

/// The revision settings from the configuration, ignoring invalid values
/// (for lookups that do not report them), with the clock and time zone
/// `date`.
pub fn options_lenient(
    config: &ConfigSet,
    kind: HashKind,
    date: rgit_date::DateContext,
) -> Options {
    let mut o = Options {
        date,
        ..Options::default()
    };
    if let Ok(Some(b)) = config.bool("core.warnAmbiguousRefs") {
        o.warn_ambiguous_refs = b;
    }
    let value = |key: &str| {
        config
            .get(key)
            .and_then(|e| e.value.as_ref().map(|v| v.to_string()))
    };
    if let Some(h) = value("core.disambiguate").and_then(|v| Hint::from_config(&v)) {
        o.disambiguate = h;
    }
    if let Some(v) = value("core.abbrev") {
        if v.eq_ignore_ascii_case("auto") {
            o.abbrev = None;
        } else if let Ok(n) = v.parse::<usize>() {
            o.abbrev = Some(n.clamp(4, kind.hex_len()));
        }
    }
    if let Some(p) = value("push.default").and_then(|v| PushDefault::from_config(&v)) {
        o.push_default = p;
    }
    o
}

#[cfg(test)]
mod replace_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn replacements_are_listed_when_first_needed() {
        let a = ObjectId::from_hex(HashKind::Sha1, &[b'a'; 40]).unwrap();
        let b = ObjectId::from_hex(HashKind::Sha1, &[b'b'; 40]).unwrap();
        static LISTED: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join("rgit-no-such-objects");
        let odb = ObjectDatabase::open(dir.clone(), HashKind::Sha1, Default::default());
        let mut objects = Objects::new(odb, History::new(HashSet::new()), dir);
        objects.set_replacements_with(move || {
            LISTED.fetch_add(1, Ordering::SeqCst);
            HashMap::from([(a, b)])
        });
        assert!(objects.replacing());
        assert_eq!(LISTED.load(Ordering::SeqCst), 0);
        assert_eq!(objects.replacements().get(&a), Some(&b));
        assert_eq!(objects.replacements().len(), 1);
        assert_eq!(LISTED.load(Ordering::SeqCst), 1);
    }
}
