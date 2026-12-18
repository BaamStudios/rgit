// SPDX-License-Identifier: MIT
//! Pack generation as a library call: what `git pack-objects --revs
//! --stdout` does for `upload-pack`, without a child process.
//!
//! The objects to send are the ones reachable from the wanted tips and not
//! from the ones the reader has ([`Selection`], [`enumerate`]), plus the
//! tags `include-tag` asks for ([`add_tags`]). They are put in pack order,
//! deltas are searched or reused, and the pack is written to any
//! [`Write`] ([`generate`]). Everything the caller decides is an explicit
//! input: the repository handle ([`PackRepo`]), a [`Request`], the output,
//! a [`Cancel`] token and the [`Meters`] the progress goes to. Nothing is
//! read from the environment or the current directory, nothing is
//! printed, and no process is started.
//!
//! `rgit pack-objects` calls the same functions, one at a time (it has
//! more to do around them: bitmaps, object lists, cruft packs).
//!
//! The format is described in `Documentation/gitformat-pack.adoc`, the
//! behaviour in `Documentation/git-pack-objects.adoc` and
//! `Documentation/gitprotocol-pack.adoc`.

pub mod bitmap;
pub mod delta_attr;
pub mod messages;

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::sync::Arc;

use rgit_config::ConfigSet;
use rgit_hash::{HashKind, ObjectId};
use rgit_object::ObjectKind;
use rgit_odb::ObjectDatabase;
use rgit_pack::write::{self as pw, ListedObject, ObjectFilter, PackSummary, Tip, WriteOptions};
use rgit_progress::Meters;
use rgit_progress::callback::Cancel;
use rgit_refs::{IterItem, IterOptions, RefStore};

pub use rgit_pack::write::SparsePatterns;

/// Why generating a pack failed. The text is git's message.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PackError {
    /// Enumerating or writing failed (an object is missing or corrupt,
    /// the output failed).
    #[error("{0}")]
    Write(pw::WriteError),
    /// A configuration value is not valid.
    #[error("{0}")]
    Config(String),
    /// The [`Cancel`] token was cancelled.
    #[error("{}", rgit_progress::messages::CANCELLED)]
    Cancelled,
}

impl From<pw::WriteError> for PackError {
    fn from(e: pw::WriteError) -> PackError {
        match e {
            pw::WriteError::Cancelled => PackError::Cancelled,
            e => PackError::Write(e),
        }
    }
}

/// Result alias of this module.
pub type Result<T, E = PackError> = std::result::Result<T, E>;

/// The repository a pack is made from.
#[derive(Clone, Copy)]
pub struct PackRepo<'a> {
    /// Hash algorithm.
    pub hash: HashKind,
    /// The objects.
    pub odb: &'a ObjectDatabase,
    /// The configuration (`pack.*`, `uploadpack.blobPackfileUri`).
    pub config: &'a ConfigSet,
    /// How bitmaps are opened and where their problems go.
    pub bitmap_env: bitmap::Env<'a>,
    /// Where the `delta` attribute is read from; without it `-delta` is
    /// not applied.
    pub attributes: Option<&'a delta_attr::DeltaAttributes<'a>>,
}

impl<'a> PackRepo<'a> {
    /// A repository with quiet bitmaps and without attributes.
    pub fn new(hash: HashKind, odb: &'a ObjectDatabase, config: &'a ConfigSet) -> PackRepo<'a> {
        PackRepo {
            hash,
            odb,
            config,
            bitmap_env: bitmap::Env::QUIET,
            attributes: None,
        }
    }
}

/// A snapshot of references (name and object), for the parts of pack
/// generation that need them (`include-tag`, delta islands). Taken on the
/// calling thread so that generating may run on another one.
#[derive(Debug, Clone, Default)]
pub struct Refs(pub Vec<(String, ObjectId)>);

impl Refs {
    /// Every reference of `store` that names an object.
    pub fn read(store: &dyn RefStore) -> Refs {
        Refs::read_with(store, &IterOptions::default())
    }

    /// The references of `store` below `prefix` (`refs/tags/`).
    pub fn read_prefix(store: &dyn RefStore, prefix: &str) -> Refs {
        Refs::read_with(store, &IterOptions::prefix(prefix))
    }

    fn read_with(store: &dyn RefStore, options: &IterOptions) -> Refs {
        let Ok(items) = store.iter(options) else {
            return Refs::default();
        };
        Refs(
            items
                .into_iter()
                .filter_map(|item| match item {
                    IterItem::Ref(r) => r.oid.map(|oid| (r.name.to_string(), oid)),
                    _ => None,
                })
                .collect(),
        )
    }
}

/// `--missing=<action>`: what to do with an object that is listed but
/// missing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Missing {
    /// Fail.
    #[default]
    Error,
    /// Leave every missing object out.
    AllowAny,
    /// Leave out the missing objects a promisor remote promises.
    AllowPromisor,
}

/// Which objects to list ([`enumerate`]): `git pack-objects --revs` with
/// its input and options.
#[derive(Default)]
pub struct Selection<'a> {
    /// Wanted tips (`exclude: false`) and tips the reader has
    /// (`exclude: true`).
    pub tips: Vec<Tip>,
    /// Commits to treat as having no parents (`--shallow <id>` lines, and
    /// the repository's own shallow commits for a command line).
    pub shallow: HashSet<ObjectId>,
    /// `--shallow`: the pack is thin for a reader with a shallow history.
    pub shallow_reader: bool,
    /// `--thin`: also return the objects at the edge the reader has, as
    /// delta bases.
    pub thin: bool,
    /// The names trees were given as tips (`<rev>:<path>`), for the sparse
    /// patterns.
    pub tip_names: HashMap<ObjectId, Vec<u8>>,
    /// Tips that come from a set of references (`--all`).
    pub unnamed_tips: Vec<ObjectId>,
    /// `--filter`.
    pub filter: Option<&'a ObjectFilter>,
    /// The patterns of the `sparse:oid=` filters of `filter`, in order.
    pub sparse_patterns: &'a [&'a (dyn SparsePatterns + Sync)],
    /// `--sparse` / `pack.useSparse`; `None` reads the configuration
    /// (default on).
    pub sparse: Option<bool>,
    /// `--missing`.
    pub missing: Missing,
    /// `--exclude-promisor-objects`: leave out the objects of the promisor
    /// remote.
    pub omit_promisor: bool,
    /// `--exclude-promisor-objects-best-effort`.
    pub best_effort: bool,
    /// Called now and then to give memory back to the system (the
    /// allocator's free pages); the command line sets one.
    pub release: Option<fn()>,
}

/// Bytes of the delta base cache the walk keeps: it reads each tree once
/// or twice, and more only holds memory (the full cache is set again for
/// the writing, see [`WalkCache`]).
const WALK_CACHE: usize = 32 << 20;

/// The delta base cache of the object database at the size the walk
/// needs; the size it had comes back when this is dropped.
pub struct WalkCache<'a> {
    odb: &'a ObjectDatabase,
    limit: usize,
}

impl<'a> WalkCache<'a> {
    fn new(odb: &'a ObjectDatabase) -> WalkCache<'a> {
        let limit = odb.delta_base_cache_limit();
        odb.set_delta_base_cache_limit(limit.min(WALK_CACHE));
        WalkCache { odb, limit }
    }
}

impl Drop for WalkCache<'_> {
    fn drop(&mut self) {
        self.odb.set_delta_base_cache_limit(self.limit);
    }
}

/// What [`enumerate`] found.
#[derive(Default)]
pub struct Enumerated<'a> {
    /// The objects to pack.
    pub listed: Vec<ListedObject>,
    /// For a thin pack, the objects the reader has that may serve as
    /// delta bases (empty without [`Selection::thin`]).
    pub bases: Vec<ListedObject>,
    /// The tips the reader has.
    pub haves: Vec<ObjectId>,
    /// The tips that were asked for.
    pub wants: Vec<ObjectId>,
    /// The history is shallow: [`Selection::shallow`] was not empty.
    pub has_shallow: bool,
    /// The small delta base cache of the walk, until the objects are
    /// ordered (the walk's trees are not needed again).
    pub walk_cache: Option<WalkCache<'a>>,
    /// `listed` starts with this many objects taken from the reachability
    /// bitmap ([`enumerate_bitmap`]), already in the order of the bitmap;
    /// [`plan`] does not look them up again. Objects added after them
    /// (`include-tag`) are not part of it.
    pub bitmap_listed: Option<usize>,
    /// The reachability bitmap that listed them, still open.
    pub bitmap: Option<rgit_pack::bitmap::BitmapIndex>,
}

/// An object source on which the missing objects `allow` accepts look
/// like blobs too large for any `blob:limit` filter, so that a filtered
/// walk leaves them out instead of failing (`--missing=allow-*`).
struct MissingOk<'a, S: pw::ObjectSource + ?Sized> {
    inner: &'a S,
    allow: &'a dyn Fn(&ObjectId) -> bool,
}

impl<S: pw::ObjectSource + ?Sized> pw::ObjectSource for MissingOk<'_, S> {
    fn read(&self, id: &ObjectId) -> Result<Option<rgit_pack::Object>, pw::SourceError> {
        self.inner.read(id)
    }

    fn stream(&self, id: &ObjectId) -> Result<Option<pw::SourceStream<'_>>, pw::SourceError> {
        self.inner.stream(id)
    }

    fn read_intact(&self, id: &ObjectId) -> Result<Option<rgit_pack::Object>, pw::SourceError> {
        self.inner.read_intact(id)
    }

    fn kind(&self, id: &ObjectId) -> Result<Option<ObjectKind>, pw::SourceError> {
        self.inner.kind(id)
    }

    fn header(&self, id: &ObjectId) -> Result<Option<(ObjectKind, u64)>, pw::SourceError> {
        match self.inner.header(id)? {
            None if (self.allow)(id) => Ok(Some((ObjectKind::Blob, u64::MAX))),
            h => Ok(h),
        }
    }

    fn is_shallow(&self, id: &ObjectId) -> bool {
        self.inner.is_shallow(id)
    }
}

/// List the objects reachable from the wanted tips of `selection` and not
/// from the ones the reader has.
///
/// # Errors
///
/// An object cannot be read, the filter cannot be applied, or `cancel`
/// was cancelled ([`PackError::Cancelled`]; it is looked at before each
/// object is read).
pub fn enumerate<'a>(
    repo: &PackRepo<'a>,
    selection: &Selection<'_>,
    cancel: Option<&Cancel>,
) -> Result<Enumerated<'a>> {
    let odb = repo.odb;
    let allow_missing = |id: &ObjectId| match selection.missing {
        Missing::Error => false,
        Missing::AllowAny => true,
        Missing::AllowPromisor => odb.is_promisor_object(id),
    };
    let sparse = selection.sparse.unwrap_or_else(|| {
        repo.config
            .bool("pack.usesparse")
            .ok()
            .flatten()
            .unwrap_or(true)
    });
    let source = pw::ShallowSource {
        inner: odb,
        shallow: selection.shallow.clone(),
    };
    // For a reader with a shallow history the edge also holds the trees
    // of the excluded tips (see `--shallow`).
    let aggressive = selection.shallow_reader && selection.thin;
    let source = MissingOk {
        inner: &source,
        allow: &allow_missing,
    };
    // Blobs in promisor packs are packed all the same (as observed).
    let in_promisor_packs: HashSet<ObjectId> = if selection.best_effort {
        odb.promisor_pack_objects()
            .into_iter()
            .filter(|id| !matches!(odb.header(id), Ok(Some(h)) if h.kind == ObjectKind::Blob))
            .collect()
    } else {
        HashSet::new()
    };
    let sparse_patterns: Vec<&dyn SparsePatterns> = selection
        .sparse_patterns
        .iter()
        .map(|p| *p as &dyn SparsePatterns)
        .collect();
    let walk = pw::EnumerateOptions {
        sparse: sparse && !aggressive,
        aggressive,
        filter: selection.filter,
        unnamed_tips: &selection.unnamed_tips,
        sparse_patterns: &sparse_patterns,
        tip_names: Some(&selection.tip_names),
        leave_out: match (selection.omit_promisor, selection.best_effort) {
            (false, _) => pw::LeaveOut::Nothing,
            (true, false) => pw::LeaveOut::Objects(odb.promisor_objects()),
            (true, true) => pw::LeaveOut::BestEffort(&in_promisor_packs),
        },
        release: selection.release,
        cancel,
    };
    let haves = selection
        .tips
        .iter()
        .filter(|t| t.exclude)
        .map(|t| t.id)
        .collect();
    let wants = selection
        .tips
        .iter()
        .filter(|t| !t.exclude)
        .map(|t| t.id)
        .collect();
    let walk_cache = WalkCache::new(odb);
    let (mut listed, bases) = pw::enumerate_with(&source, repo.hash, &selection.tips, &walk)?;
    // `--missing=allow-*`: the missing objects allowed are left out.
    if selection.missing != Missing::Error {
        listed.retain(|o| odb.contains(&o.id) || !allow_missing(&o.id));
    }
    // A delta base this repository does not have (a promisor object of a
    // partial clone) is left out rather than fetched: only objects sent
    // may be fetched lazily.
    let bases = if !selection.thin {
        Vec::new()
    } else if odb.has_promisor_packs() {
        bases.into_iter().filter(|b| odb.contains(&b.id)).collect()
    } else {
        bases
    };
    Ok(Enumerated {
        listed,
        bases,
        haves,
        wants,
        has_shallow: !selection.shallow.is_empty(),
        walk_cache: Some(walk_cache),
        bitmap_listed: None,
        bitmap: None,
    })
}

/// [`enumerate`] without the walk, when the reachability bitmap can name
/// the objects by itself: nothing is shallow, filtered, partial or left
/// out, a thin pack has nothing to take bases from, and every tip is in
/// the bitmap ([`bitmap::list`]). The result is what a walk followed by
/// [`plan`]'s bitmap lookup would give. `None` means: use [`enumerate`].
///
/// The caller must have checked that the bitmap may be used at all
/// (`pack.useBitmaps`, `--use-bitmap-index`) and that [`plan`] gets
/// `use_bitmaps`, `stdout` and `revs` set and nothing skipped.
pub fn enumerate_bitmap<'a>(
    repo: &PackRepo<'a>,
    selection: &Selection<'_>,
) -> Option<Enumerated<'a>> {
    if !selection.shallow.is_empty()
        || selection.shallow_reader
        || selection.filter.is_some()
        || selection.missing != Missing::Error
        || selection.omit_promisor
        || selection.best_effort
        || repo.odb.has_promisor_packs()
    {
        return None;
    }
    let haves: Vec<ObjectId> = selection
        .tips
        .iter()
        .filter(|t| t.exclude)
        .map(|t| t.id)
        .collect();
    // A thin pack takes the objects at the edge of the walk as delta
    // bases; the bitmap does not know them.
    if selection.thin && !haves.is_empty() {
        return None;
    }
    let wants: Vec<ObjectId> = selection
        .tips
        .iter()
        .filter(|t| !t.exclude)
        .map(|t| t.id)
        .collect();
    let index = bitmap::open(repo.odb.packs()?.set(), &repo.bitmap_env)?;
    let listed = bitmap::list(&index, repo.odb, repo.hash, &wants, &haves)?;
    Some(Enumerated {
        bitmap_listed: Some(listed.len()),
        bitmap: Some(index),
        listed,
        bases: Vec::new(),
        haves,
        wants,
        has_shallow: false,
        walk_cache: None,
    })
}

/// `include-tag` / `--include-tag`: the annotated tags among `tags` (the
/// references below `refs/tags/`) whose target (through any further tags)
/// is packed are added, with the tags in between.
pub fn add_tags(repo: &PackRepo<'_>, tags: &Refs, listed: &mut Vec<ListedObject>) {
    let mut have: HashSet<ObjectId> = listed.iter().map(|o| o.id).collect();
    for (name, start) in &tags.0 {
        if !name.starts_with("refs/tags/") {
            continue;
        }
        let mut id = *start;
        let mut chain = Vec::new();
        let peeled = loop {
            if chain.len() > 64 {
                break None;
            }
            let Ok(Some(o)) = pw::ObjectSource::read(repo.odb, &id) else {
                break None;
            };
            if o.kind != ObjectKind::Tag {
                break Some(id);
            }
            chain.push(id);
            match rgit_object::Tag::parse(repo.hash, &o.data).and_then(|t| t.object()) {
                Ok(next) => id = next,
                Err(_) => break None,
            }
        };
        if chain.is_empty() || !peeled.is_some_and(|p| have.contains(&p)) {
            continue;
        }
        for t in chain {
            if have.insert(t) {
                listed.push(ListedObject::new(t, ObjectKind::Tag));
            }
        }
    }
}

/// `pack.usePathWalk`: group objects by path for the delta search.
pub fn use_path_walk(config: &ConfigSet) -> bool {
    config
        .bool("pack.usepathwalk")
        .ok()
        .flatten()
        .unwrap_or(false)
}

/// The objects grouped by path for `--path-walk`
/// ([`pw::path_groups`]), traced like git's path walk: region
/// `pack-objects/path-walk` holding `path-walk/commit-walk` (data
/// `commits`) and `path-walk/path-walk` (data `paths`).
///
/// # Errors
///
/// An object cannot be read.
pub fn path_groups<S: pw::ObjectSource + ?Sized>(
    source: &S,
    hash: HashKind,
    listed: &[ListedObject],
    bases: &[ListedObject],
) -> Result<Arc<pw::PathGroups>> {
    use rgit_trace::trace2;
    let _region = trace2::region("pack-objects", "path-walk", true);
    // The commits were walked by the enumeration already; the region is
    // reported all the same.
    {
        let _commits = trace2::region("path-walk", "commit-walk", true);
        let n = listed
            .iter()
            .filter(|o| o.kind == ObjectKind::Commit)
            .count();
        trace2::data_int("path-walk", "commits", n as i64, true);
    }
    let _walk = trace2::region("path-walk", "path-walk", true);
    let groups = pw::path_groups(source, hash, listed, bases)?;
    trace2::data_int("path-walk", "paths", groups.paths as i64, true);
    Ok(Arc::new(groups))
}

/// `--delta-islands`: the islands of `pack.island` over `refs` (also used
/// by repack). Each value is a regular expression anchored at the start of
/// the reference name; the island is named by its capture groups joined
/// with `-`, and of several matching expressions the last one counts.
/// `pack.islandCore` names the island written first. `None` when no
/// reference is in an island.
///
/// # Errors
///
/// A `pack.island` value is not a regular expression.
pub fn delta_island_sets<S: pw::ObjectSource + ?Sized>(
    refs: &Refs,
    config: &ConfigSet,
    source: &S,
    hash: HashKind,
) -> Result<Option<Arc<pw::Islands>>> {
    let mut patterns = Vec::new();
    for entry in config.get_all("pack.island") {
        let Ok(value) = entry.string() else { continue };
        let value = value.to_string();
        let re = regex::bytes::Regex::new(&format!("^(?:{value})"))
            .map_err(|_| PackError::Config(messages::island_regex(&value)))?;
        patterns.push(re);
    }
    if patterns.is_empty() {
        return Ok(None);
    }
    let mut names: Vec<Vec<u8>> = Vec::new();
    let mut tips: Vec<(ObjectId, usize)> = Vec::new();
    for (name, oid) in &refs.0 {
        let Some(caps) = patterns
            .iter()
            .rev()
            .find_map(|re| re.captures(name.as_bytes()))
        else {
            continue;
        };
        let name = caps
            .iter()
            .skip(1)
            .flatten()
            .map(|m| m.as_bytes())
            .collect::<Vec<_>>()
            .join(&b'-');
        let island = match names.iter().position(|n| *n == name) {
            Some(i) => i,
            None => {
                names.push(name);
                names.len() - 1
            }
        };
        tips.push((*oid, island));
    }
    if tips.is_empty() {
        return Ok(None);
    }
    let core = config
        .string("pack.islandcore")
        .ok()
        .flatten()
        .and_then(|c| {
            names
                .iter()
                .position(|n| n.as_slice() == c.as_ref() as &[u8])
        });
    Ok(Some(Arc::new(pw::Islands::compute(
        source,
        hash,
        &tips,
        names.len(),
        core,
    ))))
}

/// The `<pack-hash> <uri>` lines for `packfile-uris` / `--uri-protocol`:
/// each value of `uploadpack.blobPackfileUri` is `<object> <pack-hash>
/// <uri>`; a blob of `ordered` with such a value whose URI has one of
/// `protocols` is taken out of `ordered`.
///
/// # Errors
///
/// A value of the variable is malformed.
pub fn blob_packfile_uris(
    config: &ConfigSet,
    hash: HashKind,
    protocols: &[String],
    ordered: &mut Vec<ListedObject>,
) -> Result<Vec<String>> {
    let bad = |value: &str| PackError::Config(messages::bad_blob_packfile_uri(value));
    let mut by_blob: HashMap<ObjectId, String> = HashMap::new();
    for entry in config.get_all("uploadpack.blobpackfileuri") {
        let value = entry.string().map(|v| v.to_string()).unwrap_or_default();
        let mut parts = value.splitn(3, ' ');
        let (Some(oid), Some(pack), Some(uri)) = (parts.next(), parts.next(), parts.next()) else {
            return Err(bad(&value));
        };
        let id = ObjectId::from_hex(hash, oid.as_bytes()).map_err(|_| bad(&value))?;
        if pack.len() != hash.hex_len() {
            return Err(bad(&value));
        }
        let scheme = uri.split_once(':').map_or("", |(s, _)| s);
        if protocols.iter().any(|p| p == scheme) {
            by_blob.insert(id, format!("{pack} {uri}"));
        }
    }
    let mut lines = Vec::new();
    ordered.retain(|o| match by_blob.get(&o.id) {
        Some(line) if o.kind == ObjectKind::Blob => {
            lines.push(line.clone());
            false
        }
        _ => true,
    });
    Ok(lines)
}

/// `-1` is zlib's default; 0 to 9 is a level.
///
/// # Errors
///
/// `level` is out of range (git's message).
pub fn compression_level(level: i64) -> std::result::Result<Option<u32>, String> {
    match level {
        -1 => Ok(None),
        0..=9 => Ok(Some(level as u32)),
        _ => Err(messages::bad_compression(level)),
    }
}

/// The pack settings from configuration: `pack.window`, `pack.depth`,
/// `pack.windowMemory`, `pack.threads`, `pack.compression` (else
/// `core.compression`) and `core.bigFileThreshold`.
///
/// # Errors
///
/// A value that is not valid, with git's message.
pub fn pack_options(config: &ConfigSet) -> std::result::Result<WriteOptions, String> {
    let mut compression = None;
    for key in ["pack.compression", "core.compression"] {
        if let Ok(Some(v)) = config.int(key) {
            compression = compression_level(v)?;
            break;
        }
    }
    let mut opts = WriteOptions {
        compression,
        ..WriteOptions::default()
    };
    let int = |key: &str, wide: bool| -> std::result::Result<Option<i64>, String> {
        let v = if wide {
            config.int64(key)
        } else {
            config.int(key)
        };
        v.map_err(|e| e.to_string())
    };
    if let Some(v) = int("pack.window", false)? {
        opts.window = v.max(0) as usize;
    }
    if let Some(v) = int("pack.depth", false)? {
        opts.max_depth = v.max(0) as u32;
    }
    if let Some(v) = int("pack.windowmemory", true)? {
        opts.window_memory = v.max(0) as u64;
    }
    if let Some(v) = int("pack.threads", false)? {
        opts.threads = v.max(0) as usize;
    }
    if let Some(v) = config
        .ulong("core.bigfilethreshold")
        .map_err(|e| e.to_string())?
    {
        opts.big_file_threshold = v;
    }
    Ok(opts)
}

/// A pack to make for a fetch (`upload-pack`).
pub struct Request<'a> {
    /// Which objects.
    pub selection: Selection<'a>,
    /// `ofs-delta`: the reader understands `OFS_DELTA`.
    pub ofs_delta: bool,
    /// `include-tag`.
    pub include_tag: bool,
    /// The references below `refs/tags/`: for `include-tag` and for the
    /// order of the pack (what the tags point to is written first).
    pub tags: Refs,
    /// All references (for `pack.island`; empty without islands).
    pub island_refs: Refs,
    /// `packfile-uris`: protocols the reader takes pack URIs for.
    pub uri_protocols: Vec<String>,
    /// Which meters to draw ([`WriteProgress`](pw::WriteProgress) `compress`
    /// and `write`), and where. Hidden meters draw nothing.
    pub meters: Meters,
    /// Settings that override the configuration (`None`: the
    /// configuration's [`pack_options`]).
    pub options: Option<WriteOptions>,
    /// Called now and then to give memory back to the system (the
    /// allocator's free pages): during the delta search and the writing.
    /// The walk uses [`Selection::release`].
    pub release_memory: Option<fn()>,
}

/// What [`generate`] made.
#[derive(Debug)]
pub struct Generated {
    /// What was written.
    pub summary: PackSummary,
    /// How many objects were written, reused and sent verbatim.
    pub stats: Stats,
    /// The `<pack-hash> <uri>` lines for objects left out (they go to the
    /// reader before the pack).
    pub uri_lines: Vec<String>,
}

/// The numbers of the `Total` line of a pack that was written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stats {
    /// Objects in the packs.
    pub objects: usize,
    /// Of them stored as deltas (of the ones this process searched or
    /// copied one by one).
    pub deltas: u32,
    /// Objects copied from a pack one by one.
    pub reused: u32,
    /// Deltas among them.
    pub reused_deltas: u32,
    /// Objects sent verbatim from a bitmapped pack.
    pub pack_reused: usize,
    /// The number of packs they came from.
    pub packs_reused: usize,
}

impl Stats {
    /// The numbers of `summaries` (the packs one run wrote). Objects sent
    /// verbatim are not counted as written by the pack writer: git copies
    /// them before its own entries.
    pub fn new(summaries: &[PackSummary], reused: &bitmap::Reused) -> Stats {
        let objects: usize = summaries.iter().map(|s| s.entries.len()).sum();
        let verbatim_deltas = summaries
            .iter()
            .flat_map(|s| &s.entries)
            .filter(|e| e.delta && reused.ids.contains(&e.id))
            .count() as u32;
        let sum = |f: fn(&PackSummary) -> u32| summaries.iter().map(f).sum::<u32>();
        let pack_reused = reused.ids.len();
        Stats {
            objects,
            deltas: sum(|s| s.deltas).saturating_sub(verbatim_deltas),
            reused: sum(|s| s.reused).saturating_sub(pack_reused as u32),
            reused_deltas: sum(|s| s.reused_deltas).saturating_sub(verbatim_deltas),
            pack_reused,
            packs_reused: reused.packs,
        }
    }

    /// The `Total ...` line.
    pub fn total_line(&self) -> String {
        messages::total_reused(
            self.objects,
            self.deltas,
            self.reused,
            self.reused_deltas,
            self.pack_reused,
            self.packs_reused,
        )
    }

    /// The numbers as trace2 data of `pack-objects`.
    pub fn trace(&self) {
        for (key, value) in [
            ("written", self.objects),
            ("written/delta", self.deltas as usize),
            ("reused", self.reused as usize),
            ("reused/delta", self.reused_deltas as usize),
            ("pack-reused", self.pack_reused),
            ("packs-reused", self.packs_reused),
        ] {
            rgit_trace::trace2::data("pack-objects", key, &value.to_string(), true);
        }
    }
}

/// What [`plan`] works from: the objects found, and how the pack is to
/// be sent.
pub struct PlanInput<'a> {
    /// The objects to pack.
    pub listed: Vec<ListedObject>,
    /// The objects the reader has that may serve as delta bases.
    pub bases: Vec<ListedObject>,
    /// The tips the reader has.
    pub haves: &'a [ObjectId],
    /// The tips that were asked for.
    pub wants: &'a [ObjectId],
    /// The history is shallow.
    pub has_shallow: bool,
    /// The small delta base cache of the walk, given up once the objects
    /// are in order.
    pub walk_cache: Option<WalkCache<'a>>,
    /// The first objects of `listed` came from the bitmap, in its order
    /// ([`Enumerated::bitmap_listed`]).
    pub bitmap_listed: Option<usize>,
    /// Objects of `listed` from this position on were added after the
    /// enumeration (the tags of `include-tag`): the bitmap does not know
    /// them, and they stay in the pack.
    pub added_from: usize,
    /// The open bitmap of [`Enumerated::bitmap`].
    pub bitmap: Option<rgit_pack::bitmap::BitmapIndex>,
    /// The references below `refs/tags/`: what they point to is written
    /// ahead of the other objects.
    pub tags: &'a Refs,
    /// Pack reuse and the bitmap walk may be used (`pack.useBitmaps`,
    /// `--use-bitmap-index`).
    pub use_bitmaps: bool,
    /// The pack goes to standard output (a stream, not files).
    pub stdout: bool,
    /// The objects come from a walk of revisions.
    pub revs: bool,
    /// Objects were left out of `listed` for being in other packs
    /// (`--local`, `--incremental`, ...).
    pub skip_any: bool,
    /// `--thin`.
    pub thin: bool,
    /// A filter was applied.
    pub filtered: bool,
    /// Group the objects by path for the delta search (`--path-walk`).
    pub path_walk: bool,
    /// The references to take delta islands from, if islands are on and
    /// the configuration names any.
    pub islands: Option<&'a Refs>,
    /// Progress meters to show `Enumerating objects` and `Counting
    /// objects` on, if progress is shown.
    pub meters: Option<&'a Meters>,
}

/// What [`plan`] decided.
pub struct Plan {
    /// The objects in the order they are written.
    pub ordered: Vec<ListedObject>,
    /// The delta bases of a thin pack (more with a bitmap).
    pub bases: Vec<ListedObject>,
    /// The objects sent verbatim from the bitmapped pack.
    pub reused: bitmap::Reused,
}

/// What the references under `refs/tags/` point to, and what that peels
/// to: the objects git writes ahead of the others.
pub fn tagged_objects(repo: &PackRepo<'_>, tags: &Refs) -> rgit_hash::OidSet {
    let mut out = rgit_hash::OidSet::default();
    for (name, start) in &tags.0 {
        if !name.starts_with("refs/tags/") {
            continue;
        }
        let mut id = *start;
        out.insert(id);
        for _ in 0..64 {
            let Ok(Some(o)) = pw::ObjectSource::read(repo.odb, &id) else {
                break;
            };
            if o.kind != ObjectKind::Tag {
                break;
            }
            match rgit_object::Tag::parse(repo.hash, &o.data).and_then(|t| t.object()) {
                Ok(next) => id = next,
                Err(_) => break,
            }
        }
        out.insert(id);
    }
    out
}

/// Decide how the objects found are sent: with a reachability bitmap the
/// objects of the walk are exactly those reachable from the wanted tips
/// and not from the excluded ones, in the order of the bitmap, and the
/// objects it lets git send verbatim from the bitmapped pack come first;
/// else they are put in pack order. Sets in `opts` what the writer needs
/// (the objects sent verbatim, the groups of the path walk, delta
/// islands).
///
/// # Errors
///
/// An object cannot be read.
pub fn plan(repo: &PackRepo<'_>, input: PlanInput<'_>, opts: &mut WriteOptions) -> Result<Plan> {
    let PlanInput {
        mut listed,
        mut bases,
        haves,
        wants,
        has_shallow,
        walk_cache,
        bitmap_listed,
        added_from,
        bitmap: opened,
        tags,
        use_bitmaps,
        stdout,
        revs,
        skip_any,
        thin,
        filtered,
        path_walk,
        islands,
        meters,
    } = input;
    let env = &repo.bitmap_env;
    let whole = use_bitmaps && stdout && revs && !skip_any;
    // With a bitmap the objects of the walk are exactly those reachable
    // from the wanted tips and not from the excluded ones (a plain walk
    // also lists objects of older excluded commits that new commits
    // happen to contain), in the order of the bitmap.
    let mut bitmap_order: Option<Vec<ObjectId>> = None;
    // The bitmap is opened once for everything below.
    let index = if whole {
        opened.or_else(|| repo.odb.packs().and_then(|p| bitmap::open(p.set(), env)))
    } else {
        None
    };
    // What was added to the list after the enumeration is not in the
    // bitmap's result; it is kept and goes last.
    let mut added = Vec::new();
    if let Some(n) = bitmap_listed {
        // The list is the bitmap's already.
        added = listed.split_off(n.min(listed.len()));
    } else if whole && !has_shallow && !filtered {
        if let Some(found) = index
            .as_ref()
            .and_then(|i| bitmap::walk_in(i, repo.odb, repo.hash, wants, haves))
        {
            added = listed.split_off(added_from.min(listed.len()));
            let have: HashSet<ObjectId> = found.iter().copied().collect();
            listed.retain(|o| have.contains(&o.id));
            bitmap_order = Some(found);
        }
    }
    let reused = match &index {
        Some(index) if whole && !has_shallow => {
            bitmap::reusable_in(index, &listed, bitmap::PackReuse::from_config(repo.config))
        }
        _ => bitmap::Reused::default(),
    };
    let pack_reused = reused.ids.len();
    listed.append(&mut added);
    // Like git, a reachability bitmap is preferred to the path walk.
    let bitmap_walk = whole && index.is_some();
    if bitmap_walk {
        rgit_trace::trace2::data_int("bitmap", "bitmap/hits", 1, true);
        if thin && let Some(index) = &index {
            bitmap::thin_bases_in(index, haves, &listed, &mut bases);
        }
    }
    if path_walk && !bitmap_walk {
        opts.path_groups = Some(path_groups(repo.odb, repo.hash, &listed, &bases)?);
    }
    if let Some(refs) = islands {
        opts.islands = delta_island_sets(refs, repo.config, repo.odb, repo.hash)?;
    }
    if let Some(meters) = meters {
        show_enumerated(&listed, &bases, pack_reused, meters);
    }
    let mut ordered = match &bitmap_order {
        _ if bitmap_listed.is_some() => std::mem::take(&mut listed),
        Some(order) => {
            let mut by_id: HashMap<ObjectId, ListedObject> =
                listed.iter().map(|o| (o.id, *o)).collect();
            let mut out: Vec<ListedObject> =
                order.iter().filter_map(|id| by_id.remove(id)).collect();
            // Whatever the bitmap walk did not name keeps its place at the end.
            out.extend(listed.iter().filter(|o| by_id.contains_key(&o.id)).copied());
            out
        }
        None => {
            let tag_map = pw::tag_targets(repo.odb, &listed);
            pw::pack_order_tagged(&listed, &tag_map, &tagged_objects(repo, tags))
        }
    };
    // The ordered copy is all the writing needs, and what the walk read
    // of the trees is not needed again.
    drop(listed);
    drop(walk_cache);
    // Pack reuse: the objects sent verbatim come first, in the order of
    // the bitmapped pack, followed by the others in their usual order.
    if !reused.order.is_empty() {
        let mut by_id: HashMap<ObjectId, ListedObject> = ordered
            .iter()
            .filter(|o| reused.ids.contains(&o.id))
            .map(|o| (o.id, *o))
            .collect();
        let mut front: Vec<ListedObject> = Vec::with_capacity(by_id.len());
        let mut uids: Vec<u64> = Vec::with_capacity(by_id.len());
        for (id, uid) in &reused.order {
            if let Some(o) = by_id.remove(id) {
                front.push(o);
                uids.push(*uid);
            }
        }
        front.extend(
            ordered
                .iter()
                .filter(|o| !reused.ids.contains(&o.id))
                .copied(),
        );
        ordered = front;
        opts.verbatim = Some(Arc::new(pw::Verbatim { packs: uids }));
    }
    Ok(Plan {
        ordered,
        bases,
        reused,
    })
}

/// Wraps a writer so that it fails with [`Cancelled`](rgit_progress::callback::Cancelled)
/// once the token is cancelled.
struct CancelWriter<W: Write> {
    inner: W,
    cancel: Cancel,
}

impl<W: Write> Write for CancelWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.cancel.check()?;
        self.inner.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Make the pack for `request` and write it to `out` (version 2 pack,
/// possibly thin), as `pack-objects --revs --stdout` does: the objects
/// are found ([`enumerate`]), tags added, the `delta` attribute applied,
/// then ordered and sent as [`plan`] decides, with a reachability bitmap
/// where there is one. `lines` is called first with the `packfile-uris`
/// lines (`<pack-hash> <uri>`), before the first byte of the pack, when
/// there are any.
///
/// The work runs on the calling thread (the delta search starts threads of
/// its own and joins them); give the call to a thread of your own to keep
/// serving the connection meanwhile. `cancel` stops it at the next object
/// or write with [`PackError::Cancelled`].
///
/// # Errors
///
/// An object is missing or corrupt, the output fails, a configuration
/// value is not valid, or the token was cancelled.
pub fn generate<W: Write>(
    repo: &PackRepo<'_>,
    request: &Request<'_>,
    cancel: &Cancel,
    lines: &mut dyn FnMut(&[String]) -> std::io::Result<()>,
    out: W,
) -> Result<(Generated, W)> {
    // The trace2 events of the work are those of git's `pack-objects`
    // child.
    rgit_trace::trace2::as_child(|| generate_traced(repo, request, cancel, lines, out))
}

fn generate_traced<W: Write>(
    repo: &PackRepo<'_>,
    request: &Request<'_>,
    cancel: &Cancel,
    lines: &mut dyn FnMut(&[String]) -> std::io::Result<()>,
    out: W,
) -> Result<(Generated, W)> {
    let check = || cancel.check().map_err(|_| PackError::Cancelled);
    check()?;
    let mut opts = match &request.options {
        Some(o) => o.clone(),
        None => pack_options(repo.config).map_err(PackError::Config)?,
    };
    opts.ofs_delta = request.ofs_delta;
    opts.cancel = cancel.clone();
    opts.release_memory = request.release_memory;
    // As `pack-objects --progress --stdout`: the delta search is shown,
    // writing is not.
    let show_progress = request.meters.is_shown();
    opts.progress = pw::WriteProgress {
        meters: request.meters.clone(),
        compress: show_progress,
        write: false,
        throughput: false,
    };
    let use_bitmaps = repo
        .config
        .bool("pack.usebitmaps")
        .ok()
        .flatten()
        .unwrap_or(true);
    let bitmap_found = if use_bitmaps {
        enumerate_bitmap(repo, &request.selection)
    } else {
        None
    };
    let mut found = match bitmap_found {
        Some(found) => found,
        None => enumerate(repo, &request.selection, Some(cancel))?,
    };
    check()?;
    let added_from = found.listed.len();
    if request.include_tag {
        add_tags(repo, &request.tags, &mut found.listed);
    }
    // The `delta` attribute matters when deltas are searched.
    if opts.window > 0
        && opts.max_depth > 0
        && let Some(attributes) = repo.attributes
    {
        delta_attr::mark(repo.odb, repo.hash, attributes, &mut found.listed);
    }
    let Enumerated {
        listed,
        bases,
        haves,
        wants,
        has_shallow,
        walk_cache,
        bitmap_listed,
        bitmap,
    } = found;
    let plan = plan(
        repo,
        PlanInput {
            listed,
            bases,
            haves: &haves,
            wants: &wants,
            has_shallow,
            walk_cache,
            bitmap_listed,
            added_from,
            bitmap,
            tags: &request.tags,
            use_bitmaps,
            stdout: true,
            revs: true,
            skip_any: false,
            thin: request.selection.thin,
            filtered: request.selection.filter.is_some(),
            path_walk: use_path_walk(repo.config),
            islands: (!request.island_refs.0.is_empty()).then_some(&request.island_refs),
            meters: show_progress.then_some(&request.meters),
        },
        &mut opts,
    )?;
    let Plan {
        mut ordered,
        bases,
        reused,
    } = plan;
    let uri_lines = if request.uri_protocols.is_empty() {
        Vec::new()
    } else {
        blob_packfile_uris(repo.config, repo.hash, &request.uri_protocols, &mut ordered)?
    };
    if !uri_lines.is_empty() {
        lines(&uri_lines).map_err(|e| PackError::Write(e.into()))?;
    }
    check()?;
    let packs = repo
        .odb
        .packs()
        .map(|p| p.set().packs())
        .unwrap_or_default();
    let writer = CancelWriter {
        inner: out,
        cancel: cancel.clone(),
    };
    let (summary, writer) =
        pw::write_thin_pack(writer, repo.hash, &ordered, &bases, repo.odb, &packs, &opts)?;
    let stats = Stats::new(std::slice::from_ref(&summary), &reused);
    stats.trace();
    Ok((
        Generated {
            summary,
            stats,
            uri_lines,
        },
        writer.inner,
    ))
}

/// The `Enumerating objects` and `Counting objects` meters. Like git,
/// both count the objects to pack plus the delta bases the other side has
/// under the path of a tree or blob that is packed; `reused` objects sent
/// verbatim from a bitmapped pack are not counted.
pub fn show_enumerated(
    listed: &[ListedObject],
    bases: &[ListedObject],
    reused: usize,
    meters: &Meters,
) {
    let paths: HashSet<u32> = listed
        .iter()
        .filter(|o| matches!(o.kind, ObjectKind::Tree | ObjectKind::Blob))
        .map(|o| o.name_hash)
        .collect();
    let n = (listed.len()
        + bases
            .iter()
            .filter(|b| paths.contains(&b.name_hash))
            .count()) as u64;
    let mut meter = rgit_progress::Progress::start(messages::PROGRESS_ENUMERATING, 0, meters);
    meter.set(n);
    meter.stop();
    let counted = n.saturating_sub(reused as u64);
    let mut meter = rgit_progress::Progress::start(messages::PROGRESS_COUNTING, counted, meters);
    for i in 1..=counted {
        meter.set(i);
    }
    meter.stop();
}
