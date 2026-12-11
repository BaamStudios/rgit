// SPDX-License-Identifier: MIT

//! Pack index (`.idx`) files, versions 1 and 2.
//!
//! Layout (Documentation/gitformat-pack.adoc):
//!
//! - v1: 256 fan-out entries, then `n` entries of (4-byte offset, id), then
//!   the pack checksum and the index checksum.
//! - v2: magic `\377tOc`, version 2, 256 fan-out entries, `n` sorted ids,
//!   `n` CRC32 values, `n` 4-byte offsets (msb set: index into the 64-bit
//!   table), the 64-bit offset table, the pack checksum and the index
//!   checksum.
//!
//! All integers are big-endian.

use std::ops::Range;
use std::path::{Path, PathBuf};

use rgit_hash::{HashKind, Hasher, ObjectId, Prefix};

use crate::Error;
use crate::mmap::FileData;

const V2_MAGIC: [u8; 4] = [0xff, b't', b'O', b'c'];
const FANOUT_LEN: usize = 256 * 4;

/// A parsed, validated pack index.
///
/// Opening checks the header, the fan-out table and the file size against
/// the object count; lookups after that cannot read out of bounds. The
/// trailing checksums are only checked by [`PackIndex::verify_checksum`].
pub struct PackIndex {
    data: FileData,
    path: PathBuf,
    kind: HashKind,
    version: u32,
    num: u32,
    /// Start of the fan-out table.
    fanout: usize,
    /// Start of the id table (v2) or of the entry table (v1).
    ids: usize,
    /// Distance between consecutive ids.
    id_stride: usize,
    /// Start of the CRC32 table (v2 only).
    crcs: usize,
    /// Start of the 4-byte offset table (v2 only).
    offsets: usize,
    /// Start of the 64-bit offset table (v2 only).
    large: usize,
    /// Number of entries in the 64-bit offset table.
    large_count: usize,
}

fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn be64(b: &[u8], at: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[at..at + 8]);
    u64::from_be_bytes(a)
}

impl PackIndex {
    /// Open and validate the index at `path` for a repository using `kind`.
    pub fn open(path: impl AsRef<Path>, kind: HashKind) -> Result<PackIndex, Error> {
        let path = path.as_ref();
        let data = FileData::open(path).map_err(|e| Error::io(path, e))?;
        PackIndex::parse(data, path.to_path_buf(), kind)
    }

    /// Parse an index held in memory; `path` is only used in messages.
    pub fn from_bytes(
        bytes: Vec<u8>,
        path: impl Into<PathBuf>,
        kind: HashKind,
    ) -> Result<PackIndex, Error> {
        PackIndex::parse(FileData::Owned(bytes), path.into(), kind)
    }

    fn parse(data: FileData, path: PathBuf, kind: HashKind) -> Result<PackIndex, Error> {
        let b = data.as_slice();
        let h = kind.byte_len();
        let len = b.len();
        if len < FANOUT_LEN + 2 * h {
            return Err(Error::IndexTooSmall { path });
        }
        let (version, fanout) = if b[..4] == V2_MAGIC {
            let version = be32(b, 4);
            if version != 2 {
                return Err(Error::IndexVersion { path, version });
            }
            if len < 8 + FANOUT_LEN + 2 * h {
                return Err(Error::IndexTooSmall { path });
            }
            (2, 8)
        } else {
            (1, 0)
        };
        let mut prev = 0;
        for i in 0..256 {
            let n = be32(b, fanout + 4 * i);
            if n < prev {
                return Err(Error::IndexNonMonotonic { path });
            }
            prev = n;
        }
        let num = prev;
        let n = num as usize;
        let mut idx = PackIndex {
            data: FileData::Owned(Vec::new()),
            path,
            kind,
            version,
            num,
            fanout,
            ids: 0,
            id_stride: 0,
            crcs: 0,
            offsets: 0,
            large: 0,
            large_count: 0,
        };
        let wrong_size = |idx: PackIndex| Error::IndexWrongSize {
            path: idx.path,
            version,
        };
        if version == 1 {
            // Overflow-safe: n < 2^32 and the entry is at most 36 bytes.
            let expect = (FANOUT_LEN as u64) + (n as u64) * (4 + h as u64) + 2 * h as u64;
            if len as u64 != expect {
                return Err(wrong_size(idx));
            }
            idx.ids = FANOUT_LEN + 4;
            idx.id_stride = 4 + h;
        } else {
            let min = 8 + FANOUT_LEN as u64 + (n as u64) * (h as u64 + 8) + 2 * h as u64;
            // At most n - 1 large offsets can be needed (the first object
            // starts below 2^31), but accept n like other readers do.
            let max = min + 8 * (n as u64);
            let len64 = len as u64;
            if len64 < min || len64 > max || (len64 - min) % 8 != 0 {
                return Err(wrong_size(idx));
            }
            idx.ids = 8 + FANOUT_LEN;
            idx.id_stride = h;
            idx.crcs = idx.ids + n * h;
            idx.offsets = idx.crcs + n * 4;
            idx.large = idx.offsets + n * 4;
            idx.large_count = ((len64 - min) / 8) as usize;
        }
        idx.data = data;
        Ok(idx)
    }

    /// Path of the `.idx` file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Hash algorithm of the ids.
    pub fn hash_kind(&self) -> HashKind {
        self.kind
    }

    /// Index format version, 1 or 2.
    pub fn version(&self) -> u32 {
        self.version
    }

    /// Number of objects.
    pub fn len(&self) -> u32 {
        self.num
    }

    /// Whether the index lists no objects.
    pub fn is_empty(&self) -> bool {
        self.num == 0
    }

    fn bytes(&self) -> &[u8] {
        self.data.as_slice()
    }

    fn id_bytes(&self, pos: u32) -> &[u8] {
        let at = self.ids + pos as usize * self.id_stride;
        &self.bytes()[at..at + self.kind.byte_len()]
    }

    /// Id of the object at sorted position `pos` (`pos < len()`).
    ///
    /// # Panics
    /// If `pos` is out of range.
    pub fn id_at(&self, pos: u32) -> ObjectId {
        assert!(pos < self.num, "index position out of range");
        ObjectId::from_bytes(self.kind, self.id_bytes(pos)).expect("length checked")
    }

    /// Pack offset of the object at position `pos` (`pos < len()`).
    ///
    /// Fails when a v2 large offset refers outside the 64-bit table.
    ///
    /// # Panics
    /// If `pos` is out of range.
    pub fn offset_at(&self, pos: u32) -> Result<u64, Error> {
        assert!(pos < self.num, "index position out of range");
        let b = self.bytes();
        if self.version == 1 {
            return Ok(be32(b, FANOUT_LEN + pos as usize * self.id_stride) as u64);
        }
        let v = be32(b, self.offsets + 4 * pos as usize);
        if v & 0x8000_0000 == 0 {
            return Ok(v as u64);
        }
        let i = (v & 0x7fff_ffff) as usize;
        if i >= self.large_count {
            return Err(Error::OffsetBeyondIndex {
                path: self.pack_path(),
            });
        }
        Ok(be64(b, self.large + 8 * i))
    }

    /// CRC32 of the packed entry at position `pos` (v2 only).
    ///
    /// # Panics
    /// If `pos` is out of range.
    pub fn crc32_at(&self, pos: u32) -> Option<u32> {
        assert!(pos < self.num, "index position out of range");
        (self.version == 2).then(|| be32(self.bytes(), self.crcs + 4 * pos as usize))
    }

    /// Range of positions whose ids start with byte `first`.
    fn fanout_range(&self, first: u8) -> Range<u32> {
        let b = self.bytes();
        let end = be32(b, self.fanout + 4 * first as usize);
        let start = if first == 0 {
            0
        } else {
            be32(b, self.fanout + 4 * (first as usize - 1))
        };
        start..end
    }

    /// Position of `id`, if the index lists it.
    pub fn lookup(&self, id: &ObjectId) -> Option<u32> {
        if id.kind() != self.kind {
            return None;
        }
        let want = id.as_bytes();
        let Range { mut start, mut end } = self.fanout_range(want[0]);
        // Compare the leading eight bytes as a number first: a call of
        // `memcmp` per step costs more than the step itself.
        let lead = |b: &[u8]| u64::from_be_bytes(b[..8].try_into().expect("ids are longer"));
        let want_lead = lead(want);
        // Ids are evenly spread, so where `want` lies between the ends of
        // the range says where it is in the range: one guess lands within
        // a few hundred entries of it. The index is far larger than the
        // cache (and resident memory counts every page it touches), so
        // from the guess the search gallops away in steps that double until
        // it has passed `want`, and only then halves the small range left:
        // bisecting the whole range would read about ten more pages.
        let low = want_lead & !(u64::MAX >> 8);
        let high = want_lead | (u64::MAX >> 8);
        let order_at = |pos: u32| {
            let have = self.id_bytes(pos);
            let have_lead = lead(have);
            match have_lead.cmp(&want_lead) {
                std::cmp::Ordering::Equal => have.cmp(want),
                other => other,
            }
        };
        if start >= end {
            return None;
        }
        let len = end - start;
        let part = want_lead.saturating_sub(low) as f64 / (high.saturating_sub(low) as f64 + 1.0);
        let guess = start + ((part * f64::from(len)) as u32).min(len - 1);
        // Gallop. Steps are in entries; 16 ids (320 bytes) share a page.
        let mut step = 16u32;
        match order_at(guess) {
            std::cmp::Ordering::Equal => return Some(guess),
            std::cmp::Ordering::Less => {
                start = guess + 1;
                while start < end {
                    let probe = start.saturating_add(step - 1).min(end - 1);
                    match order_at(probe) {
                        std::cmp::Ordering::Equal => return Some(probe),
                        std::cmp::Ordering::Less => {
                            start = probe + 1;
                            step = step.saturating_mul(2);
                        }
                        std::cmp::Ordering::Greater => {
                            end = probe;
                            break;
                        }
                    }
                }
            }
            std::cmp::Ordering::Greater => {
                end = guess;
                while start < end {
                    let probe = if end - start > step {
                        end - step
                    } else {
                        start
                    };
                    match order_at(probe) {
                        std::cmp::Ordering::Equal => return Some(probe),
                        std::cmp::Ordering::Greater => {
                            end = probe;
                            step = step.saturating_mul(2);
                        }
                        std::cmp::Ordering::Less => {
                            start = probe + 1;
                            break;
                        }
                    }
                }
            }
        }
        while start < end {
            let mid = start + (end - start) / 2;
            match order_at(mid) {
                std::cmp::Ordering::Less => start = mid + 1,
                std::cmp::Ordering::Greater => end = mid,
                std::cmp::Ordering::Equal => return Some(mid),
            }
        }
        None
    }

    /// Positions of all ids that start with `prefix` (empty if none).
    pub fn lookup_prefix(&self, prefix: &Prefix) -> Range<u32> {
        if prefix.kind() != self.kind {
            return 0..0;
        }
        let first = prefix.as_id().as_bytes()[0];
        let range = if prefix.hex_len() >= 2 {
            self.fanout_range(first)
        } else {
            // One hex digit: ids starting with 0xN0 ..= 0xNf.
            let lo = self.fanout_range(first).start;
            let hi = self.fanout_range(first | 0x0f).end;
            lo..hi
        };
        if prefix.hex_len() <= 16 {
            // The prefix fits in the leading eight bytes: compare them as
            // masked numbers (the usual case, abbreviated ids), which
            // costs less per step than comparing byte slices.
            let lead = |b: &[u8]| u64::from_be_bytes(b[..8].try_into().expect("ids are longer"));
            let mask = !0u64 << (64 - 4 * prefix.hex_len());
            let want = lead(prefix.as_id().as_bytes());
            let lower = partition(range.clone(), |p| lead(self.id_bytes(p)) & mask < want);
            let upper = partition(lower..range.end, |p| lead(self.id_bytes(p)) & mask == want);
            return lower..upper;
        }
        // First position not before the prefix, then first one after it.
        let lower = partition(range.clone(), |p| {
            prefix.cmp_bytes(self.id_bytes(p)) == std::cmp::Ordering::Greater
        });
        let upper = partition(lower..range.end, |p| {
            prefix.cmp_bytes(self.id_bytes(p)) != std::cmp::Ordering::Less
        });
        lower..upper
    }

    /// All ids in sorted order.
    pub fn ids(&self) -> impl ExactSizeIterator<Item = ObjectId> + '_ {
        (0..self.num).map(|p| self.id_at(p))
    }

    /// The checksum of the pack this index belongs to (copied from the
    /// pack's trailer when the index was written).
    pub fn pack_checksum(&self) -> &[u8] {
        let b = self.bytes();
        let h = self.kind.byte_len();
        &b[b.len() - 2 * h..b.len() - h]
    }

    /// The trailing checksum over the index itself.
    pub fn index_checksum(&self) -> &[u8] {
        let b = self.bytes();
        &b[b.len() - self.kind.byte_len()..]
    }

    /// Hash the whole index and compare with its trailing checksum.
    pub fn verify_checksum(&self) -> Result<(), Error> {
        let b = self.bytes();
        let h = self.kind.byte_len();
        let mut hasher = Hasher::new_checksum(self.kind);
        hasher.update(&b[..b.len() - h]);
        match hasher.finalize() {
            Ok(id) if id.as_bytes() == self.index_checksum() => Ok(()),
            _ => Err(Error::Checksum {
                path: self.path.clone(),
            }),
        }
    }

    /// The `.pack` path next to this index (same name, `.pack` extension).
    pub fn pack_path(&self) -> PathBuf {
        self.path.with_extension("pack")
    }
}

/// First position in `range` for which `before` is false (`before` must be
/// true for a prefix of the range and false after it).
fn partition(range: Range<u32>, before: impl Fn(u32) -> bool) -> u32 {
    let Range { mut start, mut end } = range;
    while start < end {
        let mid = start + (end - start) / 2;
        if before(mid) {
            start = mid + 1;
        } else {
            end = mid;
        }
    }
    start
}

impl std::fmt::Debug for PackIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PackIndex")
            .field("path", &self.path)
            .field("version", &self.version)
            .field("objects", &self.num)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A version 2 index of `ids` (sorted here), every offset its position.
    fn index_of(ids: &mut Vec<[u8; 20]>) -> PackIndex {
        ids.sort_unstable();
        ids.dedup();
        let mut bytes = V2_MAGIC.to_vec();
        bytes.extend_from_slice(&2u32.to_be_bytes());
        for first in 0..=255u8 {
            let upto = ids.partition_point(|id| id[0] <= first) as u32;
            bytes.extend_from_slice(&upto.to_be_bytes());
        }
        for id in ids.iter() {
            bytes.extend_from_slice(id);
        }
        bytes.extend_from_slice(&vec![0u8; 4 * ids.len()]);
        for pos in 0..ids.len() as u32 {
            bytes.extend_from_slice(&pos.to_be_bytes());
        }
        bytes.extend_from_slice(&[0u8; 40]);
        PackIndex::from_bytes(bytes, "test.idx", HashKind::Sha1).unwrap()
    }

    fn check(mut ids: Vec<[u8; 20]>, absent: &[[u8; 20]]) {
        let idx = index_of(&mut ids);
        for (pos, id) in ids.iter().enumerate() {
            let id = ObjectId::from_bytes(HashKind::Sha1, id).unwrap();
            assert_eq!(idx.lookup(&id), Some(pos as u32), "{id}");
        }
        for id in absent {
            if ids.binary_search(id).is_err() {
                let id = ObjectId::from_bytes(HashKind::Sha1, id).unwrap();
                assert_eq!(idx.lookup(&id), None, "{id}");
            }
        }
    }

    /// Bytes from a counter (splitmix64 steps).
    fn spread(n: u64) -> [u8; 20] {
        let mut out = [0u8; 20];
        let mut x = n;
        for chunk in out.chunks_mut(8) {
            x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = x;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^= z >> 31;
            chunk.copy_from_slice(&z.to_be_bytes()[..chunk.len()]);
        }
        out
    }

    #[test]
    fn lookup_finds_evenly_spread_ids() {
        let ids: Vec<[u8; 20]> = (0..40_000).map(spread).collect();
        let absent: Vec<[u8; 20]> = (40_000..42_000).map(spread).collect();
        check(ids, &absent);
    }

    #[test]
    fn lookup_finds_ids_that_are_not_evenly_spread() {
        // Everything in one bucket, crowded at both ends of it and in a
        // run of ids that differ only in their last byte or only behind
        // the leading eight bytes.
        let mut ids = Vec::new();
        let mut absent = Vec::new();
        for n in 0..3000u32 {
            let mut low = [0u8; 20];
            low[0] = 0x42;
            low[16..].copy_from_slice(&n.to_be_bytes());
            let mut high = [0xffu8; 20];
            high[0] = 0x42;
            high[12..16].copy_from_slice(&n.to_be_bytes());
            let mut mid = [0x42u8; 20];
            mid[4..8].copy_from_slice(&(n * n).to_be_bytes());
            for id in [low, high, mid] {
                if n % 3 == 0 {
                    absent.push(id);
                } else {
                    ids.push(id);
                }
            }
        }
        absent.push([0x41; 20]);
        absent.push([0x43; 20]);
        absent.push([0u8; 20]);
        absent.push([0xff; 20]);
        check(ids, &absent);
        check(vec![[0u8; 20], [0xff; 20]], &absent);
        check(Vec::new(), &absent);
    }
}
