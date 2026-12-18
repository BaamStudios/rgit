// SPDX-License-Identifier: MIT

//! Writing a pack from a list of objects, reusing packed data.

use std::io::Write;
use std::sync::{Arc, Mutex};

use flate2::Compression;
use flate2::write::ZlibEncoder;
use rgit_hash::{HashKind, ObjectId, OidMap};
use rgit_progress::callback::Cancel;
use rgit_progress::{Meters, Progress};

use super::entry::{TYPE_OFS_DELTA, TYPE_REF_DELTA, push_base_distance, push_entry_header};
use super::island::Islands;
use super::output::PackStream;
use super::search::{Candidate, NO_PACK, SearchOptions, search};
use super::walk::Phase;
use super::{ListedObject, ObjectSource, PathGroups, WriteError, messages};
use crate::data::EntryKind;
use crate::index_pack::{IndexedObject, IndexedPack};
use crate::{ObjectKind, Pack, PackData};

/// The longest delta chain allowed in a pack.
pub const MAX_DEPTH: u32 = 4095;

/// How [`write_pack`] writes.
#[derive(Debug, Clone)]
pub struct WriteOptions {
    /// Write deltas as `OFS_DELTA` (base given as a distance back in the
    /// pack) instead of `REF_DELTA` (base given by id). Only when the
    /// reader understands it (`--delta-base-offset`, capability
    /// `ofs-delta`).
    pub ofs_delta: bool,
    /// Copy deltas from existing packs when their base is in the output.
    pub reuse_delta: bool,
    /// Copy compressed whole objects from existing packs.
    pub reuse_object: bool,
    /// Only these packs (by path, in this order) are read from, an object
    /// from the first one that has it, as a delta if that is how it is
    /// stored there (`--stdin-packs`: the packs newest first).
    pub source_packs: Option<Vec<std::path::PathBuf>>,
    /// Called when a phase that used much memory is over (the allocator
    /// may give free pages back).
    pub release_memory: Option<fn()>,
    /// zlib level 0–9 for data compressed anew; `None`: zlib's default.
    pub compression: Option<u32>,
    /// Longest delta chain; longer reused chains are cut by storing an
    /// object whole. At most [`MAX_DEPTH`]. 0 disables deltas.
    pub max_depth: u32,
    /// Delta search: how many preceding objects each object is compared
    /// with (`--window`, `pack.window`). 0 searches no new deltas.
    pub window: usize,
    /// Delta search: memory for the window's objects in bytes; 0 means no
    /// limit (`--window-memory`, `pack.windowMemory`).
    pub window_memory: u64,
    /// Threads for the delta search; 0 uses one per CPU (`--threads`,
    /// `pack.threads`).
    pub threads: usize,
    /// Objects larger than this are never deltified
    /// (`core.bigFileThreshold`).
    pub big_file_threshold: u64,
    /// Progress meters on standard error.
    pub progress: WriteProgress,
    /// Objects grouped by path ([`path_groups`](super::path_groups),
    /// `--path-walk`): the delta search first looks within each group
    /// (`Compressing objects by path`), then over all objects that did not
    /// get a delta there, in the usual order.
    pub path_groups: Option<Arc<PathGroups>>,
    /// Delta islands (`--delta-islands`): deltas only against bases in
    /// all islands of the object, also when copied from a pack.
    pub islands: Option<Arc<Islands>>,
    /// Stops the delta search at its next object and the writing at its
    /// next entry with [`WriteError::Cancelled`]. A token that is never
    /// cancelled (the default) costs one atomic load per object.
    pub cancel: Cancel,
    /// Objects sent verbatim from a bitmapped pack (pack reuse): the
    /// first [`Verbatim::packs`]`.len()` objects of the list are copied
    /// as they are stored in the named packs, in list order, and take part
    /// in no delta search (neither as target nor as base).
    pub verbatim: Option<Arc<Verbatim>>,
}

/// The objects at the start of the list that are copied verbatim.
#[derive(Debug, Clone, Default)]
pub struct Verbatim {
    /// For each of the leading objects, the [`uid`](Pack::uid) of the
    /// pack it is copied from.
    pub packs: Vec<u64>,
}

/// Which progress meters [`write_pack`] shows, and where
/// (`pack-objects --progress`/`--all-progress`, push).
#[derive(Debug, Clone, Default)]
pub struct WriteProgress {
    /// Where the meters are drawn; the line `Delta compression using up
    /// to N threads` goes to its sink as an info line.
    pub meters: Meters,
    /// `Compressing objects` over the delta search.
    pub compress: bool,
    /// `Writing objects`, and `Delta compression using up to N threads`
    /// before a delta search with several threads.
    pub write: bool,
    /// Add the bytes written and the rate to `Writing objects`.
    pub throughput: bool,
}

impl Default for WriteOptions {
    fn default() -> Self {
        WriteOptions {
            ofs_delta: false,
            reuse_delta: true,
            reuse_object: true,
            source_packs: None,
            release_memory: None,
            compression: None,
            max_depth: DEFAULT_DEPTH,
            window: DEFAULT_WINDOW,
            window_memory: 0,
            threads: 0,
            big_file_threshold: DEFAULT_BIG_FILE_THRESHOLD,
            progress: WriteProgress::default(),
            path_groups: None,
            islands: None,
            verbatim: None,
            cancel: Cancel::default(),
        }
    }
}

/// Default of `--depth` / `pack.depth`.
pub const DEFAULT_DEPTH: u32 = 50;
/// Default of `--window` / `pack.window`.
pub const DEFAULT_WINDOW: usize = 10;
/// Default of `core.bigFileThreshold` (512 MiB).
pub const DEFAULT_BIG_FILE_THRESHOLD: u64 = 512 << 20;

/// One entry as written, with the values a `.idx` needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WrittenEntry {
    /// The object.
    pub id: ObjectId,
    /// Its type.
    pub kind: ObjectKind,
    /// Whether it is stored as a delta.
    pub delta: bool,
    /// Offset of its entry in the pack.
    pub offset: u64,
    /// CRC32 of the entry bytes (header and data).
    pub crc32: u32,
}

/// What [`write_pack`] did.
#[derive(Debug, Clone)]
pub struct PackSummary {
    /// The trailing checksum (also the pack's name).
    pub checksum: ObjectId,
    /// Entries in pack order.
    pub entries: Vec<WrittenEntry>,
    /// Entries stored as deltas.
    pub deltas: u32,
    /// Entries copied from an existing pack.
    pub reused: u32,
    /// Deltas copied from an existing pack.
    pub reused_deltas: u32,
    /// Deltas against objects that are not in the pack (thin packs).
    pub thin_deltas: u32,
    /// Size of the pack in bytes, trailer included.
    pub pack_len: u64,
}

impl PackSummary {
    /// The pack as [`index_pack`](crate::index_pack) would describe it,
    /// for writing its `.idx` and `.rev` files.
    pub fn indexed(&self, hash: HashKind) -> IndexedPack {
        IndexedPack::from_parts(
            hash,
            self.entries
                .iter()
                .map(|e| IndexedObject {
                    id: e.id,
                    kind: e.kind,
                    offset: e.offset,
                    crc32: e.crc32,
                    delta: e.delta,
                })
                .collect(),
            self.checksum,
            self.pack_len,
        )
    }
}

/// How one object is stored.
#[derive(Clone)]
enum Rep {
    /// Read the object and compress it.
    Whole,
    /// Copy the compressed data of a whole object from pack number
    /// `pack`: its entry `rev` in offset order ([`Pack::rev_entry`]).
    PackedWhole { pack: u32, rev: u32 },
    /// Copy a delta from a pack; its base is entry `base` of the output.
    PackedDelta { pack: u32, rev: u32, base: u32 },
    /// A delta found by the search against entry `base` (an entry of the
    /// output, or a thin base after them).
    NewDelta {
        base: u32,
        raw_len: u64,
        compressed: Box<[u8]>,
    },
}

// One per object: keep it small.
const _: () = assert!(std::mem::size_of::<Rep>() <= 32);

impl Rep {
    fn base(&self) -> Option<usize> {
        match self {
            Rep::PackedDelta { base, .. } | Rep::NewDelta { base, .. } => Some(*base as usize),
            _ => None,
        }
    }
}

/// Write the objects in `objects` (in this order, duplicates dropped) as a
/// self-contained version 2 pack to `out`.
///
/// Objects are read from `source`. When an object is found in one of
/// `packs` (searched in order) its compressed data is copied instead of
/// compressing it again; a stored delta is copied when its base is also in
/// the output. Objects without a reusable delta go through the delta
/// search ([`WriteOptions::window`]). Delta bases are always written
/// before their deltas. Copied data is checked against the CRC32 in the
/// pack index (or inflated, for version 1 indexes) and written anew if it
/// does not match.
pub fn write_pack<W: Write, S: ObjectSource + Sync + ?Sized>(
    out: W,
    hash: HashKind,
    objects: &[ListedObject],
    source: &S,
    packs: &[Arc<Pack>],
    opts: &WriteOptions,
) -> Result<(PackSummary, W), WriteError> {
    write_thin_pack(out, hash, objects, &[], source, packs, opts)
}

/// Like [`write_pack`], but objects may also be stored as deltas against
/// `bases`: objects the reader is known to have (`--thin`). Such deltas
/// are written as `REF_DELTA`; the bases themselves are not written, so
/// the reader must complete the pack (`index-pack --fix-thin`). Bases that
/// are also in `objects`, or cannot be read, are ignored.
pub fn write_thin_pack<W: Write, S: ObjectSource + Sync + ?Sized>(
    out: W,
    hash: HashKind,
    objects: &[ListedObject],
    bases: &[ListedObject],
    source: &S,
    packs: &[Arc<Pack>],
    opts: &WriteOptions,
) -> Result<(PackSummary, W), WriteError> {
    let mut written = write_impl(out, None, hash, objects, bases, source, packs, opts)?;
    Ok(written.pop().expect("one pack"))
}

/// Write the objects as several self-contained packs of at most
/// `max_size` bytes each (`--max-pack-size`, `pack.packSizeLimit`); a
/// single object larger than that gets a pack of its own. Each pack goes
/// to a new file from `open`. Deltas never cross packs: an object whose
/// base went into an earlier pack is stored whole.
pub fn write_pack_files<S: ObjectSource + Sync + ?Sized>(
    open: &mut dyn FnMut() -> std::io::Result<std::fs::File>,
    hash: HashKind,
    objects: &[ListedObject],
    source: &S,
    packs: &[Arc<Pack>],
    opts: &WriteOptions,
    max_size: u64,
) -> Result<Vec<(PackSummary, std::fs::File)>, WriteError> {
    let first = open()?;
    let mut written = write_impl(
        first,
        Some((open, max_size)),
        hash,
        objects,
        &[],
        source,
        packs,
        opts,
    )?;
    for (summary, file) in &mut written {
        summary.checksum = fix_header(file, hash, summary.entries.len() as u32)?;
    }
    Ok(written)
}

/// Set the object count of a pack file written with another count, and
/// write its trailer anew. Returns the new checksum.
fn fix_header(
    file: &mut std::fs::File,
    hash: HashKind,
    count: u32,
) -> Result<ObjectId, WriteError> {
    use std::io::{Read, Seek, SeekFrom};
    let len = file.seek(SeekFrom::End(0))?;
    let body = len - hash.byte_len() as u64;
    file.seek(SeekFrom::Start(8))?;
    file.write_all(&count.to_be_bytes())?;
    file.seek(SeekFrom::Start(0))?;
    let mut hasher = rgit_hash::Hasher::new_checksum(hash);
    let mut left = body;
    let mut chunk = vec![0u8; 1 << 16];
    while left > 0 {
        let n = (left as usize).min(chunk.len());
        file.read_exact(&mut chunk[..n])?;
        hasher.update(&chunk[..n]);
        left -= n as u64;
    }
    let id = hasher.finalize().map_err(|_| WriteError::Collision)?;
    file.write_all(id.as_bytes())?;
    file.flush()?;
    Ok(id)
}

/// The ids of the listed objects, by position (without a copy).
struct Ids<'a>(&'a [ListedObject]);

impl Ids<'_> {
    fn len(&self) -> usize {
        self.0.len()
    }
}

impl std::ops::Index<usize> for Ids<'_> {
    type Output = ObjectId;

    fn index(&self, i: usize) -> &ObjectId {
        &self.0[i].id
    }
}

/// Where the next pack goes when the current one is full, and the size
/// limit.
type Split<'a, W> = Option<(&'a mut dyn FnMut() -> std::io::Result<W>, u64)>;

#[allow(clippy::too_many_arguments)]
fn write_impl<W: Write, S: ObjectSource + Sync + ?Sized>(
    out: W,
    mut split: Split<'_, W>,
    hash: HashKind,
    objects: &[ListedObject],
    bases: &[ListedObject],
    source: &S,
    packs: &[Arc<Pack>],
    opts: &WriteOptions,
) -> Result<Vec<(PackSummary, W)>, WriteError> {
    let ordered_packs: Vec<Arc<Pack>>;
    let packs = match &opts.source_packs {
        Some(paths) => {
            ordered_packs = paths
                .iter()
                .filter_map(|p| packs.iter().find(|q| q.path() == p.as_path()).cloned())
                .collect();
            &ordered_packs[..]
        }
        None => packs,
    };
    // Positions by id; duplicates are dropped (the list is copied only
    // when there are any).
    let mut index: OidMap<usize> =
        OidMap::with_capacity_and_hasher(objects.len(), Default::default());
    let mut duplicates = false;
    for o in objects {
        let next = index.len();
        duplicates |= *index.entry(o.id).or_insert(next) != next;
    }
    let listed: std::borrow::Cow<'_, [ListedObject]> = if duplicates {
        let mut next = 0;
        objects
            .iter()
            .filter(|o| {
                let first = index[&o.id] == next;
                next += usize::from(first);
                first
            })
            .copied()
            .collect::<Vec<_>>()
            .into()
    } else {
        objects.into()
    };
    let count = u32::try_from(listed.len()).map_err(|_| WriteError::TooManyObjects)?;
    let ids = Ids(&listed);
    let max_depth = opts.max_depth.min(MAX_DEPTH);

    // Thin bases get positions after the pack's own objects.
    let mut thin: Vec<ListedObject> = Vec::new();
    let mut thin_index: OidMap<usize> = OidMap::default();
    for b in bases {
        if !index.contains_key(&b.id) && !thin_index.contains_key(&b.id) {
            thin_index.insert(b.id, ids.len() + thin.len());
            thin.push(*b);
        }
    }

    if let Some(release) = opts.release_memory {
        release();
    }
    let verbatim = opts
        .verbatim
        .as_ref()
        .map_or(0, |v| v.packs.len().min(listed.len()));
    // The objects sent verbatim come first; their representation is
    // looked up below, the others' here.
    let mut reps = choose_representations(&listed, verbatim, &index, &thin_index, packs, opts);
    if let Some(v) = &opts.verbatim {
        for pos in 0..verbatim {
            reps[pos] = match verbatim_rep(&listed[pos].id, v.packs[pos], &index, packs) {
                Some(rep) => rep,
                None if opts.reuse_object => {
                    choose_representation(&listed[pos].id, &index, &thin_index, packs, opts)
                }
                None => Rep::Whole,
            };
        }
    }
    // Every entry header was read: let go of the pages of the packs.
    for p in packs {
        p.release_pages();
    }
    // A stored delta against a thin base starts its chain.
    let fixed: Vec<Option<usize>> = reps
        .iter()
        .map(|r| r.base().filter(|&b| b < ids.len()))
        .collect();
    let (whole, mut depths) = limit_chains(&fixed, max_depth);
    for (rep, whole) in reps.iter_mut().zip(whole) {
        if whole {
            *rep = Rep::Whole;
        }
    }

    let level = match opts.compression {
        Some(l) => Compression::new(l.min(9)),
        None => Compression::default(),
    };

    if opts.window > 0 && max_depth > 0 {
        let mut cands = Vec::with_capacity(listed.len() + thin.len());
        for (pos, o) in listed.iter().chain(thin.iter()).enumerate() {
            if pos % (1 << 18) == 0 {
                for p in packs {
                    p.release_pages();
                }
            }
            let base_only = pos >= listed.len();
            // Sent verbatim: not searched, and not a base either.
            if pos < verbatim {
                continue;
            }
            // Like git, a delta copied from a pack is neither searched nor
            // a base in the window: its chain is settled already, and
            // reading it would mean resolving that chain.
            if matches!(reps.get(pos), Some(Rep::PackedDelta { .. })) {
                continue;
            }
            // Where the object is stored, for the search to leave pairs from
            // the same pack alone (their stored deltas are as good as new
            // ones): also when the stored delta cannot be used (against a
            // base across islands, too deep a chain).
            let (packed, in_pack, found_in) = match reps.get(pos) {
                Some(&Rep::PackedWhole { pack, rev }) => {
                    let p = &packs[pack as usize];
                    let size = p.rev_entry(rev).and_then(|(offset, _, _)| {
                        p.data()
                            .and_then(|d| d.entry_header(offset))
                            .ok()
                            .map(|h| h.size)
                    });
                    let pack = if opts.reuse_delta { pack } else { NO_PACK };
                    (size, pack, pack)
                }
                Some(Rep::Whole) => match super::source::packed_location(packs, &o.id) {
                    Some((number, _, size)) => (
                        Some(size),
                        NO_PACK,
                        if opts.reuse_delta { number } else { NO_PACK },
                    ),
                    None => (None, NO_PACK, NO_PACK),
                },
                _ => (
                    super::source::packed_header(packs, &o.id).map(|(_, size)| size),
                    NO_PACK,
                    NO_PACK,
                ),
            };
            let size = match packed {
                Some(size) => size,
                None => match object_size(source, &o.id, base_only)? {
                    Some(size) => size,
                    None => continue,
                },
            };
            cands.push(Candidate {
                pos: pos as u32,
                id: o.id,
                kind: o.kind,
                name_hash: o.name_hash,
                no_delta: o.no_delta,
                group: 0,
                size,
                fixed_depth: None,
                below: 0,
                base_only,
                island: opts.islands.as_ref().map_or(0, |i| i.set_of(&o.id)),
                root: pos as u32,
                in_pack,
                found_in,
            });
        }
        let search_opts = SearchOptions {
            release_memory: opts.release_memory,
            window: opts.window,
            window_memory: opts.window_memory,
            max_depth,
            threads: effective_threads(opts.threads),
            big_file_threshold: opts.big_file_threshold,
            level,
            id_len: hash.byte_len(),
            islands: opts.islands.clone(),
            cancel: opts.cancel.clone(),
        };
        let mut threads_shown = !(opts.progress.write && search_opts.threads > 1);
        let mut run = |cands: Vec<Candidate>, title: &str, total: Option<u64>| {
            let targets = cands.iter().filter(|c| search_opts.counted(c)).count() as u64;
            let meter = (opts.progress.compress && targets > 0).then(|| {
                if !threads_shown {
                    opts.progress
                        .meters
                        .sink()
                        .info(&messages::delta_threads(search_opts.threads));
                    threads_shown = true;
                }
                Mutex::new(Progress::start(
                    title,
                    total.unwrap_or(targets),
                    &opts.progress.meters,
                ))
            });
            let found = search(source, packs, cands, &search_opts, meter.as_ref());
            if let Some(m) = meter {
                let mut m = m.into_inner().unwrap_or_else(|e| e.into_inner());
                if let Some(t) = total {
                    m.set(t);
                }
                m.stop();
            }
            found
        };
        // `--path-walk`: deltas within each path first.
        if let Some(groups) = &opts.path_groups {
            let by_path: Vec<Candidate> = cands
                .iter()
                .filter_map(|c| {
                    let group = groups.group(&c.id)?;
                    Some(Candidate {
                        group,
                        name_hash: 0,
                        ..fix(c, &reps, &depths)
                    })
                })
                .collect();
            let total = listed.len() as u64;
            let found = run(by_path, messages::PROGRESS_COMPRESSING_BY_PATH, Some(total))?;
            for (pos, found) in found {
                reps[pos] = Rep::NewDelta {
                    base: found.base as u32,
                    raw_len: found.raw_len,
                    compressed: found.compressed.into_boxed_slice(),
                };
            }
            depths = settle_chains(&mut reps, thin.len(), max_depth);
        }
        let below = hanging_below(&reps, &depths);
        for c in &mut cands {
            *c = Candidate {
                below: below.get(c.pos as usize).copied().unwrap_or(0),
                ..fix(c, &reps, &depths)
            };
        }
        if let Some(release) = opts.release_memory {
            release();
        }
        let found = run(cands, messages::PROGRESS_COMPRESSING, None)?;
        for (pos, found) in found {
            reps[pos] = Rep::NewDelta {
                base: found.base as u32,
                raw_len: found.raw_len,
                compressed: found.compressed.into_boxed_slice(),
            };
        }
        // New deltas may lengthen reused chains or, across search
        // threads, close a cycle through them.
        settle_chains(&mut reps, thin.len(), max_depth);
    }

    if let Some(release) = opts.release_memory {
        release();
    }
    let mut stream = PackStream::new(out, hash, count)?;
    let mut meter = opts.progress.write.then(|| {
        Progress::start(
            messages::PROGRESS_WRITING,
            u64::from(count),
            &opts.progress.meters,
        )
    });
    if opts.progress.throughput {
        if let Some(m) = &mut meter {
            m.throughput(0);
        }
    }
    // Bytes in the output packs finished before the current one.
    let mut finished_bytes = 0u64;
    let mut written = 0u64;
    let mut m_last = 0u64;
    let mut offsets: Vec<Option<u64>> = vec![None; ids.len()];
    // Which output pack each written object went to.
    let mut pack_of: Vec<u32> = vec![0; ids.len()];
    let mut current = 0u32;
    let mut done: Vec<(PackSummary, W)> = Vec::new();
    let new_summary = || PackSummary {
        checksum: hash.null(),
        entries: Vec::new(),
        deltas: 0,
        reused: 0,
        reused_deltas: 0,
        thin_deltas: 0,
        pack_len: 0,
    };
    let mut summary = new_summary();
    let mut todo: Vec<usize> = Vec::new();
    let mut buf: Vec<u8> = Vec::new();
    let order = write_order(&reps, &listed, ids.len(), thin.len());
    // The objects of the core island (`pack.islandCore`) are written
    // first (after those sent verbatim); the delta search saw them in
    // the order of the list.
    let island_order: Option<Vec<usize>> = opts.islands.as_ref().map(|islands| {
        let at = |k: usize| order.as_ref().map_or(k, |o| o[k] as usize);
        let (mut front, rest): (Vec<usize>, Vec<usize>) = (0..ids.len())
            .map(at)
            .partition(|&i| i < verbatim || islands.in_core(&ids[i]));
        // Verbatim objects keep their place at the very front.
        front.sort_by_key(|&i| i >= verbatim);
        front.extend(rest);
        front
    });
    for k in 0..ids.len() {
        let first = match &island_order {
            Some(v) => v[k],
            None => order.as_ref().map_or(k, |o| o[k] as usize),
        };
        // Now and then give back what the output has no use for any more:
        // the allocator's free pages and the pages of the packs read so
        // far (the next objects are mostly elsewhere).
        if k % 8192 == 0 {
            if let Some(r) = opts.release_memory {
                r();
            }
            for p in packs {
                p.release_pages();
            }
        }
        // The packs copied from are read through once: let go of their
        // pages now and then.
        if first % (1 << 18) == 0 && first > 0 {
            for p in packs {
                p.release_pages();
            }
        }
        if opts.cancel.is_cancelled() {
            return Err(WriteError::Cancelled);
        }
        todo.push(first);
        while let Some(&i) = todo.last() {
            if offsets[i].is_some() {
                todo.pop();
                continue;
            }
            if let Some(base) = reps[i].base() {
                if base < ids.len() && offsets[base].is_none() {
                    todo.push(base);
                    continue;
                }
            }
            todo.pop();
            let mut offset = stream.begin_entry();
            buf.clear();
            // A base in an earlier output pack cannot be used.
            let base_here = |base: usize, current: u32, pack_of: &[u32]| {
                base >= ids.len() || pack_of[base] == current
            };
            let usable = reps[i]
                .base()
                .is_none_or(|b| base_here(b, current, &pack_of));
            let base_ref = |base: usize| {
                if base >= ids.len() {
                    BaseRef::Id(thin[base - ids.len()].id)
                } else if opts.ofs_delta {
                    BaseRef::Distance(offset - offsets[base].expect("base written"))
                } else {
                    BaseRef::Id(ids[base])
                }
            };
            let mut delta = false;
            let mut reused = false;
            // Large objects go to the output without being held in
            // memory: copied compressed data, or a stream compressed on
            // the way.
            let mut direct: Option<Direct<'_>> = None;
            match &reps[i] {
                _ if !usable => {}
                Rep::Whole => {}
                &Rep::PackedWhole { pack, rev } => {
                    let pack = &packs[pack as usize];
                    let big = pack
                        .rev_entry(rev)
                        .is_some_and(|(from, end, _)| end - from > opts.big_file_threshold);
                    if big {
                        direct = direct_copy(pack, rev);
                        reused = direct.is_some();
                    } else {
                        reused = copy_whole(pack, rev, &mut buf).is_some();
                    }
                }
                &Rep::PackedDelta { pack, rev, base } => {
                    let base = base as usize;
                    reused =
                        copy_delta(&packs[pack as usize], rev, base_ref(base), &mut buf).is_some();
                    delta = reused;
                    if reused {
                        summary.reused_deltas += 1;
                        if base >= ids.len() {
                            summary.thin_deltas += 1;
                        }
                    }
                }
                Rep::NewDelta {
                    base,
                    raw_len,
                    compressed,
                } => {
                    let base = *base as usize;
                    push_delta_header(&mut buf, base_ref(base), *raw_len);
                    buf.extend_from_slice(compressed);
                    if base >= ids.len() {
                        summary.thin_deltas += 1;
                    }
                    delta = true;
                }
            }
            if !reused && !delta {
                buf.clear();
                let big = source
                    .header(&ids[i])
                    .ok()
                    .flatten()
                    .is_some_and(|(_, size)| size > opts.big_file_threshold);
                match big.then(|| source.stream(&ids[i])).transpose() {
                    Ok(Some(Some((kind, size, reader)))) => {
                        direct = Some(Direct::Compress { kind, size, reader });
                    }
                    _ => compress_whole(source, &ids[i], level, &mut buf)?,
                }
            }
            let entry_len = match &direct {
                Some(Direct::Copy { len, .. }) => *len,
                Some(Direct::Compress { size, .. }) => *size,
                None => buf.len() as u64,
            };
            if let Some((next, limit)) = split.as_mut() {
                let end = stream.offset() + entry_len + hash.byte_len() as u64;
                if end > *limit && !summary.entries.is_empty() {
                    summary.pack_len = stream.offset() + hash.byte_len() as u64;
                    let (checksum, w) = stream.finish_partial()?;
                    summary.checksum = checksum;
                    finished_bytes += summary.pack_len;
                    done.push((std::mem::replace(&mut summary, new_summary()), w));
                    stream = PackStream::new(next()?, hash, count)?;
                    current += 1;
                    offset = stream.begin_entry();
                    if delta {
                        // Its base stayed in the previous pack.
                        if matches!(reps[i], Rep::PackedDelta { .. }) {
                            summary.reused_deltas = summary.reused_deltas.saturating_sub(1);
                        }
                        delta = false;
                        reused = false;
                        buf.clear();
                        compress_whole(source, &ids[i], level, &mut buf)?;
                    }
                }
            }
            summary.reused += u32::from(reused);
            summary.deltas += u32::from(delta);
            match direct {
                Some(Direct::Copy { pack, start, len }) => {
                    let data = pack.data().map_err(|e| WriteError::read(ids[i], e))?;
                    data.touch(start, start + len);
                    let bytes = data
                        .bytes()
                        .get(start as usize..(start + len) as usize)
                        .ok_or(WriteError::Mismatch(ids[i]))?;
                    for chunk in bytes.chunks(1 << 16) {
                        stream.put(chunk)?;
                    }
                }
                Some(Direct::Compress { kind, size, reader }) => {
                    compress_stream(&mut stream, &ids[i], kind, size, reader, level)?;
                }
                None => stream.put(&buf)?,
            }
            let crc32 = stream.end_entry();
            offsets[i] = Some(offset);
            pack_of[i] = current;
            summary.entries.push(WrittenEntry {
                id: ids[i],
                kind: listed[i].kind,
                delta,
                offset,
                crc32,
            });
            written += 1;
        }
        // Like git, the meter moves once per object in list order, with
        // the bases written ahead of it counted in the same step.
        if let Some(m) = &mut meter {
            if m_last != written {
                m_last = written;
                if opts.progress.throughput {
                    m.throughput(finished_bytes + stream.offset());
                }
                m.set(written);
            }
        }
    }
    summary.pack_len = stream.offset() + hash.byte_len() as u64;
    let (checksum, out) = if split.is_some() {
        stream.finish_partial()?
    } else {
        stream.finish()?
    };
    summary.checksum = checksum;
    if let Some(mut m) = meter {
        if opts.progress.throughput {
            m.throughput(finished_bytes + summary.pack_len);
        }
        m.stop();
    }
    done.push((summary, out));
    Ok(done)
}

/// The order git writes objects in (`listed` is in the order of
/// [`pack_order_tagged`]; a delta is written after its base wherever the
/// writer meets it first):
///
/// 1. the [`Phase::Lead`] objects in list order;
/// 2. the commits, then the trees, of the middle phase, by the type they
///    have for this purpose: an object whose delta is taken from a pack
///    counts as a delta, not as a commit or a tree, so it waits for 3;
/// 3. going through the list, for each object not written yet, the family
///    of the top of its chain of deltas: the top and then its descendants,
///    all the deltas against one object together (in list order) before
///    those against them.
///
/// `None` when the list order stays.
fn write_order(reps: &[Rep], listed: &[ListedObject], n: usize, thin: usize) -> Option<Vec<u32>> {
    const NONE: u32 = u32::MAX;
    const UNLINKED: u32 = u32::MAX - 1;
    if !reps.iter().any(|r| r.base().is_some()) {
        // No deltas: the trees (and commits) before the rest, each in
        // list order.
        if listed.iter().all(|o| o.phase != Phase::Rest) {
            return None;
        }
        let first_rest = listed.iter().position(|o| o.phase == Phase::Rest)?;
        if listed[first_rest..].iter().all(|o| o.phase == Phase::Rest) {
            return None;
        }
        let mut out: Vec<u32> = (0..n as u32)
            .filter(|&i| listed[i as usize].phase != Phase::Rest)
            .collect();
        out.extend((0..n as u32).filter(|&i| listed[i as usize].phase == Phase::Rest));
        return Some(out);
    }
    let total = n + thin;
    let mut head = vec![NONE; total];
    let mut next = vec![UNLINKED; total];
    let link = |i: usize, reps: &[Rep], head: &mut [u32], next: &mut [u32]| {
        if let Some(b) = reps[i].base() {
            if next[i] == UNLINKED && b < total {
                next[i] = head[b];
                head[b] = i as u32;
            }
        }
    };
    // Prepending in reverse leaves each list in list order.
    for i in (0..n).rev() {
        link(i, reps, &mut head, &mut next);
    }
    let sibling = |x: usize, next: &[u32]| if next[x] == UNLINKED { NONE } else { next[x] };
    let mut done = vec![false; n];
    let mut out = Vec::with_capacity(n);
    let mut chain: Vec<usize> = Vec::new();
    // Write `x`, its base ahead of it when that is not written yet.
    let mut add = |x: usize, done: &mut [bool], out: &mut Vec<u32>| {
        let mut at = x;
        while at < n && !done[at] {
            chain.push(at);
            match reps[at].base() {
                Some(b) if b < n => at = b,
                _ => break,
            }
        }
        while let Some(c) = chain.pop() {
            if !done[c] {
                done[c] = true;
                out.push(c as u32);
            }
        }
    };
    let is_delta = |i: usize| matches!(reps[i], Rep::PackedDelta { .. });
    for (i, o) in listed.iter().enumerate().take(n) {
        if o.phase == Phase::Lead {
            add(i, &mut done, &mut out);
        }
    }
    for kind in [ObjectKind::Commit, ObjectKind::Tree] {
        for (i, o) in listed.iter().enumerate().take(n) {
            if o.phase == Phase::Middle && o.kind == kind && !is_delta(i) {
                add(i, &mut done, &mut out);
            }
        }
    }
    for first in 0..n {
        if done[first] {
            continue;
        }
        let mut root = first;
        // Chains are settled (no cycles); the bound is only a safeguard.
        for _ in 0..=total {
            match reps[root].base() {
                Some(b) if b < n => root = b,
                _ => break,
            }
        }
        let top = match reps[root].base() {
            Some(b) if b < total => b,
            _ => root,
        };
        add(top, &mut done, &mut out);
        let mut cur = top;
        loop {
            let c = head[cur];
            if c != NONE {
                // The first child: it and the deltas against the same
                // base after it.
                cur = c as usize;
                let mut s = c;
                while s != NONE {
                    add(s as usize, &mut done, &mut out);
                    s = sibling(s as usize, &next);
                }
                continue;
            }
            // No deltas below: on to the next sibling, or up to the
            // parent's next sibling, without writing again.
            let mut moved = false;
            while cur != top {
                let sib = sibling(cur, &next);
                if sib != NONE {
                    cur = sib as usize;
                    moved = true;
                    break;
                }
                cur = reps[cur].base().expect("a node below the top has a base");
            }
            if !moved {
                break;
            }
        }
    }
    Some(out)
}

/// `c` as the delta search sees it with the deltas chosen so far: an
/// object that is a delta already is only a base, at its depth, and its
/// chain ends at `root`.
fn fix(c: &Candidate, reps: &[Rep], depths: &[u32]) -> Candidate {
    let fixed_depth = match reps.get(c.pos as usize) {
        Some(Rep::PackedDelta { .. } | Rep::NewDelta { .. }) => {
            std::num::NonZeroU32::new(depths[c.pos as usize] + 1)
        }
        _ => None,
    };
    let mut root = c.pos as usize;
    // Chains are settled (no cycles); the bound is only a safeguard.
    for _ in 0..reps.len() {
        match reps.get(root).and_then(Rep::base) {
            Some(b) => root = b,
            None => break,
        }
    }
    Candidate {
        fixed_depth,
        root: root as u32,
        ..*c
    }
}

/// How far deltas hang below each object: a new delta for it must leave
/// room for them within the depth limit.
fn hanging_below(reps: &[Rep], depths: &[u32]) -> Vec<u32> {
    let mut below = vec![0u32; reps.len()];
    let mut by_depth: Vec<usize> = (0..reps.len())
        .filter(|&i| reps[i].base().is_some())
        .collect();
    by_depth.sort_unstable_by_key(|&i| std::cmp::Reverse(depths[i]));
    for i in by_depth {
        if let Some(b) = reps[i].base() {
            if b < below.len() {
                below[b] = below[b].max(below[i] + 1);
            }
        }
    }
    below
}

/// Store whole the deltas that close a cycle or make a chain too long
/// (see [`limit_chains`]); `thin` bases follow the entries. Returns the
/// depth of every entry.
fn settle_chains(reps: &mut [Rep], thin: usize, max_depth: u32) -> Vec<u32> {
    let all: Vec<Option<usize>> = reps
        .iter()
        .map(Rep::base)
        .chain(std::iter::repeat_n(None, thin))
        .collect();
    let (whole, mut depths) = limit_chains(&all, max_depth);
    for (rep, whole) in reps.iter_mut().zip(whole) {
        if whole {
            *rep = Rep::Whole;
        }
    }
    depths.truncate(reps.len());
    depths
}

/// The size of an object for the delta search; `None` for a thin base
/// that cannot be read (it is then simply not used).
fn object_size<S: ObjectSource + ?Sized>(
    source: &S,
    id: &ObjectId,
    optional: bool,
) -> Result<Option<u64>, WriteError> {
    match source.header(id) {
        Ok(Some((_, size))) => Ok(Some(size)),
        Ok(None) if optional => Ok(None),
        Ok(None) => Err(WriteError::Missing(*id)),
        Err(_) if optional => Ok(None),
        Err(e) => Err(WriteError::read(*id, e)),
    }
}

fn effective_threads(requested: usize) -> usize {
    if requested > 0 {
        return requested;
    }
    std::thread::available_parallelism().map_or(1, |n| n.get())
}

/// Pick a stored representation for every object after the first `skip`
/// ones (which get a placeholder).
fn choose_representations(
    listed: &[ListedObject],
    skip: usize,
    index: &OidMap<usize>,
    thin: &OidMap<usize>,
    packs: &[Arc<Pack>],
    opts: &WriteOptions,
) -> Vec<Rep> {
    if !opts.reuse_object {
        return listed.iter().map(|_| Rep::Whole).collect();
    }
    let (head, listed) = listed.split_at(skip.min(listed.len()));
    let mut reps: Vec<Rep> = head.iter().map(|_| Rep::Whole).collect();
    // Every object is looked up on its own: by several threads for large
    // lists.
    const CHUNK: usize = 1 << 15;
    let threads = effective_threads(opts.threads)
        .min(listed.len().div_ceil(CHUNK))
        .max(1);
    if threads == 1 {
        reps.extend(
            listed
                .iter()
                .map(|o| choose_representation(&o.id, index, thin, packs, opts)),
        );
        return reps;
    }
    let chunk = listed.len().div_ceil(threads);
    std::thread::scope(|s| {
        let parts: Vec<_> = listed
            .chunks(chunk)
            .map(|part| {
                s.spawn(move || {
                    let mut out = Vec::with_capacity(part.len());
                    // The headers touch all of the packs: let go of their
                    // pages now and then.
                    for block in part.chunks(1 << 18) {
                        out.extend(
                            block
                                .iter()
                                .map(|o| choose_representation(&o.id, index, thin, packs, opts)),
                        );
                        for p in packs {
                            p.release_pages();
                        }
                    }
                    out
                })
            })
            .collect();
        reps.reserve(listed.len());
        for p in parts {
            reps.extend(p.join().expect("representation thread"));
        }
        reps
    })
}

/// How `id` is stored in the pack with `uid`, when the output has the
/// base of a delta. `None` if the pack does not have it that way.
fn verbatim_rep(
    id: &ObjectId,
    uid: u64,
    index: &OidMap<usize>,
    packs: &[Arc<Pack>],
) -> Option<Rep> {
    let number = packs.iter().position(|p| p.uid() == uid)?;
    let pack = &packs[number];
    let pos = pack.index().lookup(id)?;
    let offset = pack.index().offset_at(pos).ok()?;
    let header = pack.data().and_then(|d| d.entry_header(offset)).ok()?;
    let rev = pack.rev_position(offset)?;
    let pack_no = number as u32;
    let base = match header.kind {
        EntryKind::Base(_) => return Some(Rep::PackedWhole { pack: pack_no, rev }),
        EntryKind::RefDelta { base } => base,
        EntryKind::OfsDelta { base_offset } => pack.id_at_offset(base_offset)?,
    };
    let base = *index.get(&base)?;
    Some(Rep::PackedDelta {
        pack: pack_no,
        rev,
        base: base as u32,
    })
}

fn choose_representation(
    id: &ObjectId,
    index: &OidMap<usize>,
    thin: &OidMap<usize>,
    packs: &[Arc<Pack>],
    opts: &WriteOptions,
) -> Rep {
    // A delta whose base is in the output beats a whole copy, in
    // whichever pack it is: packs completed with `--fix-thin` hold
    // the bases of their deltas whole, while an older pack has the
    // same object as a delta.
    let mut whole = None;
    for (number, pack) in packs.iter().enumerate() {
        let number = number as u32;
        let Some(pos) = pack.index().lookup(id) else {
            continue;
        };
        let first = opts.source_packs.is_some();
        let Ok(offset) = pack.index().offset_at(pos) else {
            continue;
        };
        let Ok(header) = pack.data().and_then(|d| d.entry_header(offset)) else {
            continue;
        };
        let Some(rev) = pack.rev_position(offset) else {
            continue;
        };
        if let EntryKind::Base(_) = header.kind {
            if first {
                return Rep::PackedWhole { pack: number, rev };
            }
            whole.get_or_insert(Rep::PackedWhole { pack: number, rev });
            continue;
        }
        if !opts.reuse_delta {
            if first {
                return Rep::Whole;
            }
            continue;
        }
        let base = match header.kind {
            EntryKind::RefDelta { base } => Some(base),
            EntryKind::OfsDelta { base_offset } => pack.id_at_offset(base_offset),
            EntryKind::Base(_) => None,
        };
        if let Some(base) = base {
            // A stored delta across islands is searched anew.
            if let Some(islands) = &opts.islands {
                if !islands.allowed(islands.set_of(id), islands.set_of(&base)) {
                    if first {
                        return Rep::Whole;
                    }
                    continue;
                }
            }
            if let Some(&b) = index.get(&base).or_else(|| thin.get(&base)) {
                return Rep::PackedDelta {
                    pack: number,
                    rev,
                    base: b as u32,
                };
            }
        }
        if first {
            return Rep::Whole;
        }
    }
    whole.unwrap_or(Rep::Whole)
}

/// Find the deltas to store whole instead: one per cycle (possible when
/// the chosen copies come from different packs), and those that would end
/// up deeper than `max_depth` in a chain. `bases[i]` is the base of entry
/// `i` if it is a delta. Also returns the depth of every entry.
fn limit_chains(bases: &[Option<usize>], max_depth: u32) -> (Vec<bool>, Vec<u32>) {
    const NEW: u8 = 0;
    const ON_PATH: u8 = 1;
    const DONE: u8 = 2;
    let n = bases.len();
    let mut whole = vec![false; n];
    let mut state = vec![NEW; n];
    let mut depth = vec![0u32; n];
    let mut path = Vec::new();
    let base_of = |i: usize, whole: &[bool]| if whole[i] { None } else { bases[i] };
    for start in 0..n {
        // Follow the chain down to a finished entry, a whole object or a
        // cycle.
        let mut cur = start;
        while state[cur] != DONE {
            if state[cur] == ON_PATH {
                // Back at an entry of this path: a cycle. Store it whole.
                whole[cur] = true;
                depth[cur] = 0;
                state[cur] = DONE;
                break;
            }
            state[cur] = ON_PATH;
            path.push(cur);
            match base_of(cur, &whole) {
                Some(b) => cur = b,
                None => break,
            }
        }
        // Unwind from the base end, so every base is finished first.
        while let Some(i) = path.pop() {
            if state[i] == DONE {
                continue;
            }
            depth[i] = match base_of(i, &whole) {
                Some(b) => depth[b] + 1,
                None => 0,
            };
            if depth[i] > max_depth {
                whole[i] = true;
                depth[i] = 0;
            }
            state[i] = DONE;
        }
    }
    (whole, depth)
}

enum BaseRef {
    Distance(u64),
    Id(ObjectId),
}

/// The compressed bytes of the entry at `offset`, after checking them.
/// Returns the header and the data range.
/// The `rev`-th entry of `pack` in offset order, checked (CRC32, or
/// that it inflates to its end): data, header, offset and end.
fn checked_entry(pack: &Pack, rev: u32) -> Option<(&PackData, crate::EntryHeader, u64, u64)> {
    let data = pack.data().ok()?;
    let (offset, end, pos) = pack.rev_entry(rev)?;
    let header = data.entry_header(offset).ok()?;
    match pack.index().crc32_at(pos) {
        Some(expected) => {
            data.touch(offset, end);
            let raw = data.bytes().get(offset as usize..end as usize)?;
            if crc32fast::hash(raw) != expected {
                return None;
            }
        }
        None => {
            let (_, used) = data.inflate(&header).ok()?;
            if header.data_offset + used != end {
                return None;
            }
        }
    }
    Some((data, header, offset, end))
}

fn copy_whole(pack: &Pack, rev: u32, buf: &mut Vec<u8>) -> Option<bool> {
    let (data, header, _, end) = checked_entry(pack, rev)?;
    let EntryKind::Base(kind) = header.kind else {
        return None;
    };
    push_entry_header(buf, kind.pack_type(), header.size);
    buf.extend_from_slice(
        data.bytes()
            .get(header.data_offset as usize..end as usize)?,
    );
    Some(true)
}

fn push_delta_header(buf: &mut Vec<u8>, base: BaseRef, size: u64) {
    match base {
        BaseRef::Distance(d) => {
            push_entry_header(buf, TYPE_OFS_DELTA, size);
            push_base_distance(buf, d);
        }
        BaseRef::Id(id) => {
            push_entry_header(buf, TYPE_REF_DELTA, size);
            buf.extend_from_slice(id.as_bytes());
        }
    }
}

fn copy_delta(pack: &Pack, rev: u32, base: BaseRef, buf: &mut Vec<u8>) -> Option<bool> {
    let (data, header, _, end) = checked_entry(pack, rev)?;
    if let EntryKind::Base(_) = header.kind {
        return None;
    }
    push_delta_header(buf, base, header.size);
    buf.extend_from_slice(
        data.bytes()
            .get(header.data_offset as usize..end as usize)?,
    );
    Some(true)
}

/// A large entry written straight to the output.
enum Direct<'a> {
    /// The whole entry (header and compressed data) at `start` of `pack`.
    Copy {
        pack: Arc<Pack>,
        start: u64,
        len: u64,
    },
    /// An object compressed while it is read.
    Compress {
        kind: ObjectKind,
        size: u64,
        reader: Box<dyn std::io::Read + 'a>,
    },
}

/// The `rev`-th entry of `pack`, checked, for a direct copy.
fn direct_copy(pack: &Arc<Pack>, rev: u32) -> Option<Direct<'static>> {
    let (_, header, offset, end) = checked_entry(pack, rev)?;
    let EntryKind::Base(_) = header.kind else {
        return None;
    };
    Some(Direct::Copy {
        pack: pack.clone(),
        start: offset,
        len: end - offset,
    })
}

/// Write the entry of a large object read from `reader`: header, then the
/// content compressed piece by piece. The content must hash to `id`.
fn compress_stream<W: Write>(
    stream: &mut PackStream<W>,
    id: &ObjectId,
    kind: ObjectKind,
    size: u64,
    mut reader: Box<dyn std::io::Read + '_>,
    level: Compression,
) -> Result<(), WriteError> {
    struct Put<'s, W: Write>(&'s mut PackStream<W>);
    impl<W: Write> Write for Put<'_, W> {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.put(b).map_err(std::io::Error::other)?;
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut header = Vec::with_capacity(10);
    push_entry_header(&mut header, kind.pack_type(), size);
    stream.put(&header)?;
    let mut hasher = rgit_hash::object_hasher(id.kind(), kind.name(), size);
    let mut z = ZlibEncoder::new(Put(stream), level);
    let mut buf = vec![0u8; 1 << 16];
    let mut left = size;
    while left > 0 {
        let want = left.min(buf.len() as u64) as usize;
        let n = match reader.read(&mut buf[..want]) {
            Ok(0) => return Err(WriteError::Mismatch(*id)),
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(WriteError::read(*id, e)),
        };
        hasher.update(&buf[..n]);
        z.write_all(&buf[..n])?;
        left -= n as u64;
    }
    z.finish()?;
    match hasher.finalize() {
        Ok(actual) if actual == *id => Ok(()),
        _ => Err(WriteError::Mismatch(*id)),
    }
}

/// The copy of `id` that [`ObjectSource::read_intact`] finds when the one
/// read first does not hash to its id, checked again.
pub(crate) fn intact_copy<S: ObjectSource + ?Sized>(
    source: &S,
    id: &ObjectId,
) -> Option<crate::Object> {
    let copy = source.read_intact(id).ok().flatten()?;
    check_id(id, copy.kind, &copy.data).ok()?;
    Some(copy)
}

/// Objects are checked against their id before they are written anew or
/// used for a delta, so that corrupt data is not passed on.
pub(crate) fn check_id(id: &ObjectId, kind: ObjectKind, data: &[u8]) -> Result<(), WriteError> {
    match rgit_hash::hash_object(id.kind(), kind.name(), data) {
        Ok(actual) if actual == *id => Ok(()),
        _ => Err(WriteError::Mismatch(*id)),
    }
}

fn compress_whole<S: ObjectSource + ?Sized>(
    source: &S,
    id: &ObjectId,
    level: Compression,
    buf: &mut Vec<u8>,
) -> Result<(), WriteError> {
    let object = match source.read(id) {
        Ok(Some(o)) => o,
        Ok(None) => return Err(WriteError::Missing(*id)),
        Err(e) => return Err(WriteError::read(*id, e)),
    };
    let object = match check_id(id, object.kind, &object.data) {
        Ok(()) => object,
        Err(e) => intact_copy(source, id).ok_or(e)?,
    };
    push_entry_header(buf, object.kind.pack_type(), object.data.len() as u64);
    deflate_once(&object.data, level, buf)?;
    Ok(())
}

pub(crate) fn deflate_once(
    data: &[u8],
    level: Compression,
    out: &mut Vec<u8>,
) -> Result<(), WriteError> {
    crate::deflate::deflate_once(data, level, out)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{deflate_once, limit_chains};
    use flate2::Compression;
    use std::io::Read;

    /// A source whose `read` returns a blob that does not hash to its id.
    struct Damaged {
        id: rgit_hash::ObjectId,
        intact: Option<Vec<u8>>,
    }

    impl super::ObjectSource for Damaged {
        fn read(
            &self,
            id: &rgit_hash::ObjectId,
        ) -> Result<Option<crate::Object>, super::super::SourceError> {
            Ok((*id == self.id).then(|| crate::Object {
                kind: crate::ObjectKind::Blob,
                data: b"wrong\n".to_vec(),
            }))
        }

        fn read_intact(
            &self,
            id: &rgit_hash::ObjectId,
        ) -> Result<Option<crate::Object>, super::super::SourceError> {
            Ok(self
                .intact
                .as_ref()
                .filter(|_| *id == self.id)
                .map(|data| crate::Object {
                    kind: crate::ObjectKind::Blob,
                    data: data.clone(),
                }))
        }
    }

    #[test]
    fn corrupt_object_is_replaced_by_an_intact_copy_or_refused() {
        use crate::write::{ListedObject, WriteError, WriteOptions, write_pack};
        let hash = rgit_hash::HashKind::Sha1;
        let real = b"the real content\n".to_vec();
        let id = rgit_hash::hash_object(hash, "blob", &real).unwrap();
        let listed = [ListedObject::new(id, crate::ObjectKind::Blob)];
        let opts = WriteOptions::default();

        let source = Damaged {
            id,
            intact: Some(real.clone()),
        };
        let (summary, out) = write_pack(Vec::new(), hash, &listed, &source, &[], &opts).unwrap();
        assert_eq!(summary.entries.len(), 1);
        assert!(!out.is_empty());

        // An "intact" copy that is wrong too is not used.
        let source = Damaged {
            id,
            intact: Some(b"also wrong\n".to_vec()),
        };
        let err = write_pack(Vec::new(), hash, &listed, &source, &[], &opts).unwrap_err();
        assert!(matches!(err, WriteError::Mismatch(m) if m == id), "{err}");

        // No other copy: refused as before.
        let source = Damaged { id, intact: None };
        let err = write_pack(Vec::new(), hash, &listed, &source, &[], &opts).unwrap_err();
        assert!(matches!(err, WriteError::Mismatch(m) if m == id), "{err}");
    }

    #[test]
    fn deflate_once_round_trips() {
        let data: Vec<u8> = (0..300_000u32)
            .map(|i| (i % 251) as u8 ^ (i >> 9) as u8)
            .collect();
        for input in [&data[..], &data[..0], &data[..1]] {
            let mut out = vec![1, 2, 3];
            deflate_once(input, Compression::default(), &mut out).unwrap();
            let mut back = Vec::new();
            flate2::read::ZlibDecoder::new(&out[3..])
                .read_to_end(&mut back)
                .unwrap();
            assert_eq!(back, input);
            assert_eq!(out[..3], [1, 2, 3]);
        }
    }

    #[test]
    fn chains_without_problems_stay() {
        let bases = [None, Some(0), Some(1), Some(0)];
        assert_eq!(limit_chains(&bases, 50).0, [false; 4]);
    }

    #[test]
    fn cycles_are_broken_once() {
        // 0 -> 1 -> 2 -> 0, and 3 -> 1.
        let bases = [Some(1), Some(2), Some(0), Some(1)];
        let whole = limit_chains(&bases, 50).0;
        assert_eq!(whole.iter().filter(|w| **w).count(), 1);
        // Self-reference.
        assert_eq!(limit_chains(&[Some(0)], 50).0, [true]);
    }

    #[test]
    fn long_chains_are_cut() {
        // 0 <- 1 <- 2 <- ... <- 9
        let bases: Vec<Option<usize>> = (0..10usize).map(|i| i.checked_sub(1)).collect();
        let whole = limit_chains(&bases, 3).0;
        // Depths 0 1 2 3 | 0 1 2 3 | 0 1
        let expect: Vec<bool> = (0..10).map(|i| i == 4 || i == 8).collect();
        assert_eq!(whole, expect);
        // Starting in the middle of the chain gives the same result.
        let mut rev = bases.clone();
        rev.reverse();
        let rev: Vec<Option<usize>> = rev.into_iter().map(|b| b.map(|b| 9 - b)).collect();
        let whole = limit_chains(&rev, 3).0;
        let expect: Vec<bool> = (0..10).map(|i| 9 - i == 4 || 9 - i == 8).collect();
        assert_eq!(whole, expect);
    }
}
