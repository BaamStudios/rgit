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
    Write(#[from] pw::WriteError),
    /// A configuration value is not valid.
    #[error("{0}")]
    Config(String),
    /// The [`Cancel`] token was cancelled.
    #[error("{}", rgit_progress::messages::CANCELLED)]
    Cancelled,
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
/// An object cannot be read, or the filter cannot be applied.
pub fn enumerate<'a>(repo: &PackRepo<'a>, selection: &Selection<'_>) -> Result<Enumerated<'a>> {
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
    Ok(Enumerated {
        listed,
        bases: if selection.thin { bases } else { Vec::new() },
        haves,
        wants,
        has_shallow: !selection.shallow.is_empty(),
        walk_cache: Some(walk_cache),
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
    /// The references below `refs/tags/` (for `include-tag`).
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
}

/// What [`generate`] made.
#[derive(Debug)]
pub struct Generated {
    /// What was written.
    pub summary: PackSummary,
    /// The `<pack-hash> <uri>` lines for objects left out (they go to the
    /// reader before the pack).
    pub uri_lines: Vec<String>,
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
/// possibly thin). `lines` is called first with the `packfile-uris` lines
/// (`<pack-hash> <uri>`), before the first byte of the pack, when there
/// are any.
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
    let check = || cancel.check().map_err(|_| PackError::Cancelled);
    check()?;
    let mut found = enumerate(repo, &request.selection)?;
    check()?;
    if request.include_tag {
        add_tags(repo, &request.tags, &mut found.listed);
    }
    let mut opts = match &request.options {
        Some(o) => o.clone(),
        None => pack_options(repo.config).map_err(PackError::Config)?,
    };
    opts.ofs_delta = request.ofs_delta;
    opts.cancel = cancel.clone();
    // As `pack-objects --progress --stdout`: the delta search is shown,
    // writing is not.
    opts.progress = pw::WriteProgress {
        meters: request.meters.clone(),
        compress: request.meters.is_shown(),
        write: false,
        throughput: false,
    };
    if request.meters.is_shown() {
        // `Enumerating objects` and `Counting objects`.
        crate::pack_gen::show_enumerated(&found.listed, &found.bases, 0, &request.meters);
    }
    if use_path_walk(repo.config) {
        opts.path_groups = Some(path_groups(
            repo.odb,
            repo.hash,
            &found.listed,
            &found.bases,
        )?);
    }
    if !request.island_refs.0.is_empty() {
        opts.islands = delta_island_sets(&request.island_refs, repo.config, repo.odb, repo.hash)?;
    }
    let mut ordered = pw::pack_order(&found.listed, &pw::tag_targets(repo.odb, &found.listed));
    drop(found.listed);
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
    let (summary, writer) = pw::write_thin_pack(
        writer,
        repo.hash,
        &ordered,
        &found.bases,
        repo.odb,
        &packs,
        &opts,
    )?;
    Ok((Generated { summary, uri_lines }, writer.inner))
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
