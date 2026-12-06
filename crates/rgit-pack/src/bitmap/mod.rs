// SPDX-License-Identifier: MIT

//! Reachability bitmaps (`.bitmap` files) for a pack or a multi-pack index.
//!
//! Format: `Documentation/technical/bitmap-format.adoc`. Bit `n` of every
//! bitmap stands for the `n`-th object in pack order (offset order) of the
//! pack, or in pseudo-pack order of the MIDX (see
//! `Documentation/gitformat-pack.adoc`, "multi-pack-index reverse
//! indexes"). The file has four type bitmaps (commits, trees, blobs, tags)
//! and one bitmap per selected commit, each possibly XORed with an earlier
//! one; optionally a name-hash cache and a lookup table.
//!
//! Each layer of an incremental MIDX chain may have its own `.bitmap`
//! (`Documentation/technical/multi-pack-index.adoc`): bit positions are
//! global, the pseudo-pack orders of the layers one after the other; a
//! layer's commit bitmaps cover the layers below too, its type bitmaps and
//! name hashes only its own objects.
//!
//! [`BitmapIndex`] reads such a file (or the files of all layers of a
//! chain together); [`write`] builds one.

pub mod ewah;
pub mod messages;
pub mod pseudo;
pub mod write;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use rgit_hash::{HashKind, ObjectId};

pub use ewah::Bitmap;

use crate::midx::MultiPackIndex;
use crate::mmap::FileData;
use crate::{ObjectKind, Pack};
use messages as m;

/// `BITM`.
pub const SIGNATURE: &[u8; 4] = b"BITM";
/// Every bitmap file has this flag: all objects reachable from a bitmapped
/// object are in the pack (or MIDX).
pub const FLAG_FULL_DAG: u16 = 0x1;
/// A name-hash cache follows the bitmaps.
pub const FLAG_HASH_CACHE: u16 = 0x4;
/// A commit lookup table precedes the name-hash cache.
pub const FLAG_LOOKUP_TABLE: u16 = 0x10;
/// Pseudo-merge bitmaps precede the lookup table.
pub const FLAG_PSEUDO_MERGES: u16 = 0x20;

/// The largest XOR offset of an entry.
pub const MAX_XOR_OFFSET: usize = 160;

/// A problem with a bitmap file; `Display` is git's message (printed as
/// `error: <message>`). Commands then go on without the bitmap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BitmapError(pub Vec<String>);

impl BitmapError {
    fn one(msg: impl Into<String>) -> BitmapError {
        BitmapError(vec![msg.into()])
    }
}

impl std::fmt::Display for BitmapError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0.join("\nerror: "))
    }
}

impl std::error::Error for BitmapError {}

/// One MIDX of a bitmap: the only one, or a layer of an incremental chain.
struct MidxLayer {
    midx: MultiPackIndex,
    /// The packs by pack-int-id (`None`: not loaded).
    packs: Vec<Option<Arc<Pack>>>,
    /// Number of objects in the layers below (the first global position
    /// of this layer).
    base: u32,
}

/// Where the objects of the bitmap live and in which order.
enum Order {
    /// One pack; `by_bit[n]` is the index position of the `n`-th object in
    /// pack order.
    Pack {
        pack: Arc<Pack>,
        /// (offset, index position) sorted by offset.
        by_bit: Vec<(u64, u32)>,
        /// Index position -> bit.
        bit_of: Vec<u32>,
    },
    /// A MIDX or an incremental MIDX chain (layers base first);
    /// `by_bit[n]` is the global MIDX position (the position within the
    /// layer plus the objects of the layers below) of the `n`-th object in
    /// the (concatenated) pseudo-pack order.
    Midx {
        layers: Vec<MidxLayer>,
        by_bit: Vec<u32>,
        bit_of: Vec<u32>,
        /// Where the order of the newest layer came from: `"midx"` (the
        /// `RIDX` chunk) or `"rev"` (the `.rev` file).
        source: &'static str,
    },
}

impl Order {
    fn num_objects(&self) -> usize {
        match self {
            Order::Pack { by_bit, .. } => by_bit.len(),
            Order::Midx { by_bit, .. } => by_bit.len(),
        }
    }

    /// The layer holding global MIDX position `pos`.
    fn layer(layers: &[MidxLayer], pos: u32) -> &MidxLayer {
        let i = layers.partition_point(|l| l.base <= pos);
        &layers[i.saturating_sub(1)]
    }

    fn id_at_index_pos(&self, pos: u32) -> ObjectId {
        match self {
            Order::Pack { pack, .. } => pack.index().id_at(pos),
            Order::Midx { layers, .. } => {
                let l = Order::layer(layers, pos);
                l.midx.id_at(pos - l.base)
            }
        }
    }
}

/// One commit bitmap entry in the file.
#[derive(Debug, Clone, Copy)]
struct Entry {
    /// Index (or global MIDX) position of the commit.
    pos: u32,
    /// Entry this one is XORed with (absolute index into `entries`).
    xor_with: Option<usize>,
    flags: u8,
    /// Offset of the EWAH data in the file.
    ewah: usize,
}

/// One `.bitmap` file: of the pack, the MIDX or one layer of a chain.
struct BitmapFile {
    data: FileData,
    path: PathBuf,
    flags: u16,
    entries: Vec<Entry>,
    resolved: Vec<OnceLock<Result<Arc<Bitmap>, BitmapError>>>,
    /// Offset of the name-hash cache, which lists the objects of this
    /// file's pack or layer by their position there.
    hash_cache: Option<usize>,
    /// First (global) position covered by the hash cache.
    base: usize,
    /// Number of objects of the pack or layer.
    count: usize,
    /// The pseudo-merge bitmaps of the file.
    pseudo: Vec<PseudoMerge>,
}

/// A pseudo-merge bitmap (`Documentation/gitpacking.adoc`): a set of
/// commits and the objects reachable from any of them.
#[derive(Debug, Clone)]
pub struct PseudoMerge {
    /// The commits (bit positions).
    pub commits: Bitmap,
    /// The objects reachable from the commits.
    pub merge: Bitmap,
}

/// A loaded `.bitmap` file, or the files of all layers of an incremental
/// MIDX chain read together.
pub struct BitmapIndex {
    kind: HashKind,
    order: Order,
    /// The type bitmaps (of all layers, combined).
    types: [Bitmap; 4],
    /// The files, base layer first.
    files: Vec<BitmapFile>,
    /// Commit -> (file, entry).
    by_commit: HashMap<ObjectId, (usize, usize)>,
    /// Read from the layers of an incremental MIDX chain.
    chain: bool,
}

impl std::fmt::Debug for BitmapIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BitmapIndex")
            .field("path", &self.path())
            .field("entries", &self.by_commit.len())
            .finish()
    }
}

/// Path of the `.bitmap` of the pack whose index is `idx`.
pub fn pack_bitmap_path(idx: &Path) -> PathBuf {
    idx.with_extension("bitmap")
}

/// Path of the `.bitmap` of the MIDX with `checksum` in `pack_dir` (or of
/// a chain layer, when `pack_dir` is the chain directory).
pub fn midx_bitmap_path(pack_dir: &Path, checksum: &ObjectId) -> PathBuf {
    pack_dir.join(format!("multi-pack-index-{}.bitmap", checksum.to_hex()))
}

/// Path of the `.rev` of the MIDX with `checksum` in `pack_dir` (or of a
/// chain layer, when `pack_dir` is the chain directory).
pub fn midx_rev_path(pack_dir: &Path, checksum: &ObjectId) -> PathBuf {
    pack_dir.join(format!("multi-pack-index-{}.rev", checksum.to_hex()))
}

fn be16(b: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([b[at], b[at + 1]])
}

fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(b[at..at + 4].try_into().expect("4 bytes"))
}

fn be64(b: &[u8], at: usize) -> u64 {
    u64::from_be_bytes(b[at..at + 8].try_into().expect("8 bytes"))
}

/// Decode the EWAH bitmap at `at`, with git's messages for truncation.
fn read_ewah(data: &[u8], at: usize, end: usize) -> Result<(Bitmap, usize), String> {
    let avail = end.saturating_sub(at);
    let b = &data[at.min(end)..end];
    if avail < 4 {
        return Err(m::ewah_corrupt(m::EWAH_EOF_BIT_SIZE));
    }
    if avail < 8 {
        return Err(m::ewah_corrupt(m::EWAH_EOF_LENGTH));
    }
    let words = be32(b, 4) as usize;
    let need = words.saturating_mul(8);
    if avail - 8 < need {
        return Err(m::ewah_corrupt(&m::ewah_eof_data(need - (avail - 8))));
    }
    if avail - 8 - need < 4 {
        return Err(m::ewah_corrupt(m::EWAH_EOF_RLW));
    }
    ewah::decode(b)
        .ok_or_else(|| m::ewah_corrupt(m::EWAH_EOF_RLW))
        .map(|(bm, used)| (bm, at + used))
}

/// The pseudo-merge section that ends at `end` (before the lookup table
/// and name-hash cache): the bitmaps and the offset the section starts at.
fn read_pseudo_merges(
    b: &[u8],
    header: usize,
    end: usize,
) -> Result<(Vec<PseudoMerge>, usize), String> {
    let bad = || m::ewah_corrupt(m::EWAH_EOF_RLW);
    if end < header + 24 {
        return Err(bad());
    }
    let meta = end - 24;
    let count = be32(b, meta) as usize;
    let size = be64(b, meta + 16) as usize;
    if size > end - header || count.saturating_mul(8) > meta {
        return Err(bad());
    }
    let start = end - size;
    let table = meta - count * 8;
    if table < start {
        return Err(bad());
    }
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let at = be64(b, table + 8 * i) as usize;
        if at < start || at >= table {
            return Err(bad());
        }
        let (commits, next) = read_ewah(b, at, table)?;
        let (merge, _) = read_ewah(b, next, table)?;
        out.push(PseudoMerge { commits, merge });
    }
    Ok((out, start))
}

/// The pseudo-pack order of `midx` (global positions, in
/// `base..base + len`): from the `RIDX` chunk unless `read_ridx` is false,
/// else from the `.rev` file in `dir`.
fn midx_order(
    dir: &Path,
    midx: &MultiPackIndex,
    base: u32,
    read_ridx: bool,
) -> Result<(Vec<u32>, &'static str), BitmapError> {
    let (rev, source) = match midx.reverse_index().filter(|_| read_ridx) {
        Some(r) => (r, "midx"),
        None => match read_midx_rev(&midx_rev_path(dir, &midx.checksum()), midx) {
            Some(r) => (r, "rev"),
            None => return Err(BitmapError::one(m::MIDX_NO_REVINDEX)),
        },
    };
    let n = midx.len() as usize;
    let end = u64::from(base) + n as u64;
    if rev.len() != n || rev.iter().any(|&p| p < base || u64::from(p) >= end) {
        return Err(BitmapError::one(m::MIDX_NO_REVINDEX));
    }
    Ok((rev, source))
}

impl BitmapIndex {
    /// Open the bitmap of `pack`. `Ok(None)`: the pack has none.
    pub fn open_pack(pack: Arc<Pack>) -> Result<Option<BitmapIndex>, BitmapError> {
        let path = pack_bitmap_path(pack.index().path());
        let Ok(data) = FileData::open(&path) else {
            return Ok(None);
        };
        let idx = pack.index();
        let mut by_bit: Vec<(u64, u32)> = Vec::with_capacity(idx.len() as usize);
        for p in 0..idx.len() {
            let off = idx
                .offset_at(p)
                .map_err(|e| BitmapError::one(e.to_string()))?;
            by_bit.push((off, p));
        }
        by_bit.sort_unstable();
        let mut bit_of = vec![0u32; by_bit.len()];
        for (b, &(_, p)) in by_bit.iter().enumerate() {
            bit_of[p as usize] = b as u32;
        }
        let kind = idx.hash_kind();
        let order = Order::Pack {
            pack,
            by_bit,
            bit_of,
        };
        BitmapIndex::parse(vec![(data, path)], kind, order).map(Some)
    }

    /// Open the bitmap of the MIDX `midx` of `pack_dir`; `packs` are the
    /// opened packs of the directory. The pseudo-pack order comes from the
    /// MIDX's `RIDX` chunk (unless `read_ridx` is false) or its `.rev`
    /// file. `Ok(None)`: there is no bitmap.
    pub fn open_midx(
        pack_dir: &Path,
        midx: MultiPackIndex,
        packs: &[Arc<Pack>],
        read_ridx: bool,
    ) -> Result<Option<BitmapIndex>, BitmapError> {
        BitmapIndex::open_midx_layers(pack_dir, pack_dir, vec![midx], packs, read_ridx)
    }

    /// Open the bitmaps of the layers of an incremental MIDX chain
    /// (`layers` base first) together. Their `.bitmap` (and `.rev`) files
    /// are in `dir` (`multi-pack-index.d`), the packs in `pack_dir`. Bit
    /// positions are global: the pseudo-pack orders of the layers one
    /// after the other (`Documentation/technical/multi-pack-index.adoc`).
    /// `Ok(None)`: the newest layer has no bitmap. Every layer below must
    /// have one.
    pub fn open_midx_layers(
        pack_dir: &Path,
        dir: &Path,
        layers: Vec<MultiPackIndex>,
        packs: &[Arc<Pack>],
        read_ridx: bool,
    ) -> Result<Option<BitmapIndex>, BitmapError> {
        let Some(tip) = layers.last() else {
            return Ok(None);
        };
        if !midx_bitmap_path(dir, &tip.checksum()).exists() {
            return Ok(None);
        }
        let mut files = Vec::with_capacity(layers.len());
        for l in &layers {
            let path = midx_bitmap_path(dir, &l.checksum());
            let Ok(data) = FileData::open(&path) else {
                return Err(BitmapError::one(m::NO_BASE_BITMAP));
            };
            files.push((data, path));
        }
        let mut by_bit: Vec<u32> = Vec::new();
        let mut source = "midx";
        let mut opened = Vec::with_capacity(layers.len());
        let mut base = 0u32;
        for midx in layers {
            let (rev, src) = midx_order(dir, &midx, base, read_ridx)?;
            by_bit.extend_from_slice(&rev);
            source = src;
            let pack_list: Vec<Option<Arc<Pack>>> = midx
                .pack_names()
                .iter()
                .map(|name| {
                    let idx = pack_dir.join(name);
                    packs.iter().find(|p| p.index().path() == idx).cloned()
                })
                .collect();
            let len = midx.len();
            opened.push(MidxLayer {
                midx,
                packs: pack_list,
                base,
            });
            base = base
                .checked_add(len)
                .ok_or_else(|| BitmapError::one(m::MIDX_NO_REVINDEX))?;
        }
        let mut bit_of = vec![0u32; by_bit.len()];
        for (b, &p) in by_bit.iter().enumerate() {
            bit_of[p as usize] = b as u32;
        }
        let kind = tip_kind(&opened);
        let order = Order::Midx {
            layers: opened,
            by_bit,
            bit_of,
            source,
        };
        let mut index = BitmapIndex::parse(files, kind, order)?;
        index.chain = dir != pack_dir;
        Ok(Some(index))
    }

    /// Read `files` (one per pack, MIDX or chain layer, base first).
    fn parse(
        files: Vec<(FileData, PathBuf)>,
        kind: HashKind,
        order: Order,
    ) -> Result<BitmapIndex, BitmapError> {
        let mut index = BitmapIndex {
            kind,
            order,
            types: Default::default(),
            files: Vec::with_capacity(files.len()),
            by_commit: HashMap::new(),
            chain: false,
        };
        let ranges: Vec<(usize, usize)> = match &index.order {
            Order::Pack { by_bit, .. } => vec![(0, by_bit.len())],
            Order::Midx { layers, .. } => layers
                .iter()
                .map(|l| (l.base as usize, l.midx.len() as usize))
                .collect(),
        };
        for (i, ((data, path), (base, count))) in files.into_iter().zip(ranges).enumerate() {
            let (file, types, commits) = index.parse_file(data, path, base, count)?;
            for (t, add) in index.types.iter_mut().zip(types.iter()) {
                t.or(add);
            }
            for (id, e) in commits {
                index.by_commit.insert(id, (i, e));
            }
            index.files.push(file);
        }
        Ok(index)
    }

    /// Read one file covering the `count` objects from global position
    /// `base`; its commit bitmaps may refer to the objects below too.
    #[allow(clippy::type_complexity)]
    fn parse_file(
        &self,
        data: FileData,
        path: PathBuf,
        base: usize,
        count: usize,
    ) -> Result<(BitmapFile, [Bitmap; 4], Vec<(ObjectId, usize)>), BitmapError> {
        let h = self.kind.byte_len();
        let b = data.as_slice();
        let header = 12 + h;
        if b.len() < header + h {
            return Err(BitmapError::one(m::TOO_SMALL));
        }
        if &b[..4] != SIGNATURE {
            return Err(BitmapError::one(m::WRONG_HEADER));
        }
        let version = be16(b, 4);
        if version != 1 {
            return Err(BitmapError::one(m::unsupported_version(version)));
        }
        let flags = be16(b, 6);
        if flags & FLAG_FULL_DAG == 0 {
            return Err(BitmapError::one(m::NO_FULL_DAG));
        }
        let nentries = be32(b, 8) as usize;
        let num_objects = base + count;
        let mut end = b.len() - h;
        let mut hash_cache = None;
        if flags & FLAG_HASH_CACHE != 0 {
            let need = count * 4;
            if end < header + need {
                return Err(BitmapError::one(m::SHORT_HASH_CACHE));
            }
            end -= need;
            hash_cache = Some(end);
        }
        let mut table = None;
        if flags & FLAG_LOOKUP_TABLE != 0 {
            let need = nentries * 16;
            if end < header + need {
                return Err(BitmapError::one(m::SHORT_LOOKUP_TABLE));
            }
            end -= need;
            table = Some(end);
        }
        let failed = |e: String| BitmapError(vec![e, m::FAILED_TO_LOAD.into()]);
        let mut pseudo = Vec::new();
        if flags & FLAG_PSEUDO_MERGES != 0 {
            (pseudo, end) = read_pseudo_merges(b, header, end).map_err(failed)?;
        }
        let mut at = header;
        let mut types: [Bitmap; 4] = Default::default();
        for t in &mut types {
            let (bm, next) = read_ewah(b, at, end).map_err(failed)?;
            *t = bm;
            at = next;
        }
        let mut entries: Vec<Entry> = Vec::with_capacity(nentries);
        let mut commits: Vec<(ObjectId, usize)> = Vec::with_capacity(nentries);
        let mut seen: HashMap<ObjectId, usize> = HashMap::with_capacity(nentries);
        let mut add = |id: ObjectId, i: usize| -> Result<(), BitmapError> {
            if seen.insert(id, i).is_some() {
                return Err(BitmapError::one(m::duplicate_entry(&id.to_hex())));
            }
            commits.push((id, i));
            Ok(())
        };
        match table {
            None => {
                for i in 0..nentries {
                    if at + 6 > end {
                        return Err(failed(m::ewah_corrupt(m::EWAH_EOF_BIT_SIZE)));
                    }
                    let pos = be32(b, at);
                    let xor = usize::from(b[at + 4]);
                    let fl = b[at + 5];
                    let ewah_at = at + 6;
                    let (_, next) = read_ewah(b, ewah_at, end).map_err(failed)?;
                    at = next;
                    if pos as usize >= num_objects {
                        return Err(BitmapError::one(m::commit_out_of_range(pos)));
                    }
                    if xor > MAX_XOR_OFFSET || xor > i {
                        return Err(BitmapError::one(m::CORRUPTED_PACK_INDEX));
                    }
                    add(self.order.id_at_index_pos(pos), i)?;
                    entries.push(Entry {
                        pos,
                        xor_with: (xor > 0).then(|| i - xor),
                        flags: fl,
                        ewah: ewah_at,
                    });
                }
            }
            Some(t) => {
                // Triplets sorted by commit position: position, offset of
                // the entry, row of the XOR base.
                let mut rows: Vec<(u32, usize, u32)> = Vec::with_capacity(nentries);
                for i in 0..nentries {
                    let p = t + i * 16;
                    rows.push((be32(b, p), be64(b, p + 4) as usize, be32(b, p + 12)));
                }
                for (i, &(pos, off, xor_row)) in rows.iter().enumerate() {
                    if pos as usize >= num_objects || off + 6 > end {
                        return Err(BitmapError::one(m::LOOKUP_OUT_OF_INDEX));
                    }
                    if xor_row != u32::MAX && xor_row as usize >= nentries {
                        return Err(BitmapError::one(m::LOOKUP_OUT_OF_INDEX));
                    }
                    add(self.order.id_at_index_pos(pos), i)?;
                    entries.push(Entry {
                        pos,
                        xor_with: (xor_row != u32::MAX).then_some(xor_row as usize),
                        flags: b[off + 5],
                        ewah: off + 6,
                    });
                }
                // XOR chains must end.
                for i in 0..nentries {
                    let mut cur = i;
                    let mut steps = 0;
                    while let Some(x) = entries[cur].xor_with {
                        cur = x;
                        steps += 1;
                        if steps > nentries {
                            return Err(BitmapError::one(m::CORRUPTED_PACK_INDEX));
                        }
                    }
                }
            }
        }
        let resolved = (0..entries.len()).map(|_| OnceLock::new()).collect();
        let file = BitmapFile {
            data,
            path,
            flags,
            entries,
            resolved,
            hash_cache,
            base,
            count,
            pseudo,
        };
        Ok((file, types, commits))
    }

    fn tip(&self) -> &BitmapFile {
        self.files.last().expect("at least one bitmap file")
    }

    /// The pseudo-merge bitmaps (of the newest layer, for a MIDX chain).
    pub fn pseudo_merges(&self) -> &[PseudoMerge] {
        &self.tip().pseudo
    }

    /// The file (of the newest layer, for a MIDX chain).
    pub fn path(&self) -> &Path {
        &self.tip().path
    }

    /// Hash algorithm.
    pub fn hash_kind(&self) -> HashKind {
        self.kind
    }

    /// The header flags (of the newest layer, for a MIDX chain).
    pub fn flags(&self) -> u16 {
        self.tip().flags
    }

    /// Whether this is a MIDX bitmap.
    pub fn is_midx(&self) -> bool {
        matches!(self.order, Order::Midx { .. })
    }

    /// Number of objects (bits).
    pub fn num_objects(&self) -> usize {
        self.order.num_objects()
    }

    fn id_at_index_pos(&self, pos: u32) -> ObjectId {
        self.order.id_at_index_pos(pos)
    }

    /// Id of the object at bit `bit` (`bit < num_objects()`).
    pub fn id_at(&self, bit: usize) -> ObjectId {
        self.id_at_index_pos(self.index_pos(bit))
    }

    /// Bit of `id`, if the pack (MIDX) has it.
    pub fn position(&self, id: &ObjectId) -> Option<usize> {
        match &self.order {
            Order::Pack { pack, bit_of, .. } => {
                pack.index().lookup(id).map(|p| bit_of[p as usize] as usize)
            }
            Order::Midx { layers, bit_of, .. } => layers.iter().find_map(|l| {
                l.midx
                    .lookup(id)
                    .map(|p| bit_of[(l.base + p) as usize] as usize)
            }),
        }
    }

    /// Index (or global MIDX) position of the object at `bit`.
    pub fn index_pos(&self, bit: usize) -> u32 {
        match &self.order {
            Order::Pack { by_bit, .. } => by_bit[bit].1,
            Order::Midx { by_bit, .. } => by_bit[bit],
        }
    }

    /// The type bitmap of `kind` (commits, trees, blobs, tags).
    pub fn type_bitmap(&self, kind: ObjectKind) -> &Bitmap {
        &self.types[type_slot(kind)]
    }

    /// The type of the object at `bit`, by the type bitmaps.
    pub fn kind_at(&self, bit: usize) -> Option<ObjectKind> {
        [
            ObjectKind::Commit,
            ObjectKind::Tree,
            ObjectKind::Blob,
            ObjectKind::Tag,
        ]
        .into_iter()
        .find(|k| self.types[type_slot(*k)].get(bit))
    }

    /// The commits that have a bitmap, in file order (base layer first).
    pub fn commits(&self) -> impl Iterator<Item = ObjectId> + '_ {
        self.files
            .iter()
            .flat_map(|f| f.entries.iter().map(|e| self.id_at_index_pos(e.pos)))
    }

    /// Number of commit bitmaps (of all layers).
    pub fn num_entries(&self) -> usize {
        self.files.iter().map(|f| f.entries.len()).sum()
    }

    /// Number of commit bitmaps of the newest layer.
    pub fn num_tip_entries(&self) -> usize {
        self.tip().entries.len()
    }

    /// Whether `commit` has a bitmap.
    pub fn has_commit(&self, commit: &ObjectId) -> bool {
        self.by_commit.contains_key(commit)
    }

    /// The flags byte of the entry of `commit`.
    pub fn entry_flags(&self, commit: &ObjectId) -> Option<u8> {
        self.by_commit
            .get(commit)
            .map(|&(f, i)| self.files[f].entries[i].flags)
    }

    /// The MIDX (layer) whose bitmap holds the entry of `commit`.
    pub fn commit_midx(&self, commit: &ObjectId) -> Option<&MultiPackIndex> {
        let &(f, _) = self.by_commit.get(commit)?;
        match &self.order {
            Order::Midx { layers, .. } => layers.get(f).map(|l| &l.midx),
            Order::Pack { .. } => None,
        }
    }

    /// The bitmap of the objects reachable from `commit`, if it has one.
    pub fn commit_bitmap(&self, commit: &ObjectId) -> Result<Option<Arc<Bitmap>>, BitmapError> {
        match self.by_commit.get(commit) {
            None => Ok(None),
            Some(&(f, i)) => self.files[f].entry_bitmap(self.kind, i).map(Some),
        }
    }

    /// The name hash of the object at `bit` from the hash cache.
    pub fn name_hash(&self, bit: usize) -> Option<u32> {
        let pos = self.index_pos(bit) as usize;
        let f = self
            .files
            .iter()
            .find(|f| pos >= f.base && pos < f.base + f.count)?;
        let at = f.hash_cache?;
        Some(be32(f.data.as_slice(), at + 4 * (pos - f.base)))
    }

    /// Whether the file has a name-hash cache (every layer, for a chain).
    pub fn has_hash_cache(&self) -> bool {
        self.files.iter().all(|f| f.hash_cache.is_some())
    }

    /// The pack holding the object at `bit` and its offset there.
    pub fn location(&self, bit: usize) -> Option<(Arc<Pack>, u64)> {
        match &self.order {
            Order::Pack { pack, by_bit, .. } => Some((pack.clone(), by_bit[bit].0)),
            Order::Midx { layers, by_bit, .. } => {
                let pos = by_bit[bit];
                let l = Order::layer(layers, pos);
                let p = l.midx.pack_id(pos - l.base).ok()?;
                let off = l.midx.offset(pos - l.base).ok()?;
                Some((l.packs.get(p as usize)?.clone()?, off))
            }
        }
    }

    /// The bytes the object at `bit` takes in its pack.
    pub fn disk_size(&self, bit: usize) -> u64 {
        match &self.order {
            Order::Pack { pack, by_bit, .. } => {
                let start = by_bit[bit].0;
                let end = match by_bit.get(bit + 1) {
                    Some(n) => n.0,
                    None => pack.data().map(|d| d.entries_end()).unwrap_or(start),
                };
                end - start
            }
            Order::Midx { .. } => self
                .location(bit)
                .and_then(|(p, off)| p.entry_end(off).ok().map(|e| e - off))
                .unwrap_or(0),
        }
    }

    /// The pack of a single-pack bitmap.
    pub fn pack(&self) -> Option<&Arc<Pack>> {
        match &self.order {
            Order::Pack { pack, .. } => Some(pack),
            Order::Midx { .. } => None,
        }
    }

    /// Where the pseudo-pack order of a MIDX bitmap came from (`"midx"`
    /// or `"rev"`).
    pub fn revindex_source(&self) -> Option<&'static str> {
        match &self.order {
            Order::Midx { source, .. } => Some(source),
            Order::Pack { .. } => None,
        }
    }

    /// The MIDX of a multi-pack bitmap (the newest layer of a chain).
    pub fn midx(&self) -> Option<&MultiPackIndex> {
        match &self.order {
            Order::Midx { layers, .. } => layers.last().map(|l| &l.midx),
            Order::Pack { .. } => None,
        }
    }

    /// Whether this is the bitmap of an incremental MIDX chain.
    pub fn is_chain(&self) -> bool {
        self.chain
    }
}

fn tip_kind(layers: &[MidxLayer]) -> HashKind {
    layers.last().map_or(HashKind::Sha1, |l| l.midx.hash_kind())
}

impl BitmapFile {
    fn entry_bitmap(&self, kind: HashKind, i: usize) -> Result<Arc<Bitmap>, BitmapError> {
        if let Some(r) = self.resolved[i].get() {
            return r.clone();
        }
        // Resolve the XOR chain from its base up, iteratively.
        let mut chain = vec![i];
        let mut cur = i;
        while let Some(x) = self.entries[cur].xor_with {
            if self.resolved[x].get().is_some() {
                break;
            }
            chain.push(x);
            cur = x;
        }
        for &e in chain.iter().rev() {
            if self.resolved[e].get().is_some() {
                continue;
            }
            let r = self.decode_entry(kind, e);
            let _ = self.resolved[e].set(r);
        }
        self.resolved[i].get().expect("resolved").clone()
    }

    fn decode_entry(&self, kind: HashKind, e: usize) -> Result<Arc<Bitmap>, BitmapError> {
        let b = self.data.as_slice();
        let (mut bm, _) = read_ewah(b, self.entries[e].ewah, b.len() - kind.byte_len())
            .map_err(BitmapError::one)?;
        if let Some(x) = self.entries[e].xor_with {
            let base = self.resolved[x].get().expect("base resolved").clone()?;
            bm.xor(&base);
        }
        Ok(Arc::new(bm))
    }
}

/// Slot of `kind` among the type bitmaps.
pub fn type_slot(kind: ObjectKind) -> usize {
    match kind {
        ObjectKind::Commit => 0,
        ObjectKind::Tree => 1,
        ObjectKind::Blob => 2,
        ObjectKind::Tag => 3,
    }
}

/// Read a MIDX `.rev` file (the same layout as a pack `.rev`, with the
/// MIDX checksum in the trailer). `None` if missing or not matching.
pub fn read_midx_rev(path: &Path, midx: &MultiPackIndex) -> Option<Vec<u32>> {
    let data = std::fs::read(path).ok()?;
    let h = midx.hash_kind().byte_len();
    let n = midx.len() as usize;
    if data.len() != 12 + 4 * n + 2 * h || &data[..4] != b"RIDX" || be32(&data, 4) != 1 {
        return None;
    }
    if data[12 + 4 * n..12 + 4 * n + h] != *midx.checksum().as_bytes() {
        return None;
    }
    Some((0..n).map(|i| be32(&data, 12 + 4 * i)).collect())
}

/// The name hash git stores in the hash cache (`bitmap-format.adoc`,
/// appendix B): over the whole path, whitespace skipped.
pub fn name_hash_v1(path: &[u8]) -> u32 {
    name_hash_v1_continue(0, path)
}

/// [`name_hash_v1`] of a path followed by `more`, from the hash of the
/// path (the hash is a fold over the bytes): the hash of `dir/name` is
/// `name_hash_v1_continue(name_hash_v1_continue(name_hash_v1(dir), b"/"), name)`.
pub fn name_hash_v1_continue(mut hash: u32, more: &[u8]) -> u32 {
    for &c in more {
        if matches!(c, b' ' | b'\t' | b'\n' | b'\r') {
            continue;
        }
        hash = (hash >> 2).wrapping_add(u32::from(c) << 24);
    }
    hash
}
