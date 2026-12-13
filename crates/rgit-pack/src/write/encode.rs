// SPDX-License-Identifier: MIT

//! Creating deltas (`Documentation/gitformat-pack.adoc`, "Deltified
//! representation").
//!
//! The base is cut into blocks of [`BLOCK`] bytes; a table maps the hash
//! of each block to the places it occurs. The target is scanned with a
//! rolling hash over every [`BLOCK`]-byte window. Where a window's hash
//! names base blocks, the candidates are compared byte by byte, the
//! longest match is extended backwards over the literal bytes collected
//! so far and forwards as far as it goes, and emitted as a copy. Bytes
//! that match nothing become insert instructions.

/// Block length for the base table and the rolling hash.
const BLOCK: usize = 16;
/// Blocks kept of a run of equal blocks (git: of a bucket); repetitive bases would otherwise
/// make the scan quadratic.
const MAX_PER_BUCKET: usize = 64;
/// A match this long ends the search among the candidates of a block.
const GOOD_MATCH: usize = 4096;
/// Longest copy written as one instruction. The format allows three size
/// bytes, but 64 KiB copies are what every reader handles.
const MAX_COPY: usize = 0x10000;
/// Longest insert instruction.
const MAX_INSERT: usize = 0x7f;
/// Largest base offset a copy instruction can address.
const MAX_OFFSET: usize = u32::MAX as usize;

/// Multiplier of the polynomial rolling hash.
const MUL: u32 = 0x0100_0193;

/// A pseudo-random 32-bit value per byte value, so that the polynomial
/// hash mixes all bits of the input bytes.
const BYTE_MIX: [u32; 256] = {
    let mut t = [0u32; 256];
    let mut state: u64 = 0x2545_f491_4f6c_dd1d;
    let mut i = 0;
    while i < 256 {
        // splitmix64
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        t[i] = z as u32;
        i += 1;
    }
    t
};

/// `MUL` to the power `BLOCK - 1`: the weight of the byte that leaves the
/// window.
const OUT_WEIGHT: u32 = {
    let mut w = 1u32;
    let mut i = 1;
    while i < BLOCK {
        w = w.wrapping_mul(MUL);
        i += 1;
    }
    w
};

fn block_hash(block: &[u8]) -> u32 {
    block.iter().fold(0u32, |h, &b| {
        h.wrapping_mul(MUL).wrapping_add(BYTE_MIX[b as usize])
    })
}

fn roll(h: u32, out: u8, inp: u8) -> u32 {
    h.wrapping_sub(BYTE_MIX[out as usize].wrapping_mul(OUT_WEIGHT))
        .wrapping_mul(MUL)
        .wrapping_add(BYTE_MIX[inp as usize])
}

/// The block table of one base.
#[derive(Debug, Clone)]
pub(crate) struct DeltaIndex {
    /// `bits` high bits of a mixed hash select the bucket.
    bits: u32,
    /// Bucket `b` holds `entries[starts[b]..starts[b + 1]]`.
    starts: Vec<u32>,
    /// (block hash, block offset in the base).
    entries: Vec<(u32, u32)>,
    /// Length of the base the table was built for.
    base_len: usize,
    /// One bit per slot (`filter_bits` high bits of the mixed hash) that
    /// has a block: most windows of a target are not in the base, and the
    /// bits are a much smaller table to look at than the buckets.
    filter: Vec<u64>,
    filter_bits: u32,
}

impl DeltaIndex {
    /// Index `base`. Bases of 4 GiB or more cannot be addressed by copy
    /// instructions; for them the table stays empty.
    pub(crate) fn new(base: &[u8]) -> DeltaIndex {
        // Blocks start one byte into each 16-byte piece (git's index).
        let blocks = if base.len() > MAX_OFFSET {
            0
        } else {
            base.len().saturating_sub(1) / BLOCK
        };
        let bits = bucket_bits(blocks);
        let buckets = 1usize << bits;
        // Of a run of equal blocks (a repeated byte, say) only the first
        // is kept: a match found there runs on through the others.
        let mut hashes: Vec<(u32, u32)> = Vec::with_capacity(blocks);
        let mut prev: Option<&[u8]> = None;
        for i in 0..blocks {
            let at = i * BLOCK + 1;
            let block = &base[at..at + BLOCK];
            if prev == Some(block) {
                continue;
            }
            prev = Some(block);
            hashes.push((block_hash(block), at as u32));
        }
        // Group by bucket, then by hash, earliest offsets first: among
        // equally long matches the first in the base wins, as in git. The
        // blocks come in offset order, so a counting sort by bucket keeps
        // the offsets in order; a bucket holds a few blocks, which are
        // then ordered by their hash (stably).
        let bucket_of = |h: u32| bucket(h, bits);
        let mut starts = vec![0u32; buckets + 1];
        for e in &hashes {
            starts[bucket_of(e.0)] += 1;
        }
        let mut end = 0u32;
        for s in &mut starts[..buckets] {
            end += *s;
            *s = end;
        }
        starts[buckets] = end;
        // Placed from the back, each bucket ends up starting at its entry.
        let mut entries: Vec<(u32, u32)> = vec![(0, 0); hashes.len()];
        for e in hashes.iter().rev() {
            let s = &mut starts[bucket_of(e.0)];
            *s -= 1;
            entries[*s as usize] = *e;
        }
        drop(hashes);
        // Order each bucket by hash, stably (its blocks are in offset
        // order here), and cull the runs of equal hashes: git culls a
        // bucket of more than 64 blocks, and such a bucket is in practice
        // a run of one block repeated. The table is compacted in place
        // (it is the largest transient of a search).
        let mut kept = 0usize;
        let mut from = 0usize;
        for b in 0..buckets {
            let to = starts[b + 1] as usize;
            starts[b] = kept as u32;
            let bucket = &mut entries[from..to];
            if bucket.len() > 1 {
                if bucket.len() <= 16 {
                    for i in 1..bucket.len() {
                        let mut j = i;
                        while j > 0 && bucket[j - 1].0 > bucket[j].0 {
                            bucket.swap(j - 1, j);
                            j -= 1;
                        }
                    }
                } else {
                    bucket.sort_by_key(|e| e.0);
                }
            }
            let mut r = from;
            while r < to {
                let mut e = r + 1;
                while e < to && entries[e].0 == entries[r].0 {
                    e += 1;
                }
                cull(e - r, |i| {
                    entries[kept] = entries[r + i];
                    kept += 1;
                });
                r = e;
            }
            from = to;
        }
        starts[buckets] = kept as u32;
        entries.truncate(kept);
        let filter_bits = (bits + 4).min(26);
        let mut filter = vec![0u64; ((1usize << filter_bits) / 64).max(1)];
        for e in &entries {
            let slot = slot(e.0, filter_bits);
            filter[slot >> 6] |= 1 << (slot & 63);
        }
        DeltaIndex {
            bits,
            starts,
            entries,
            base_len: base.len(),
            filter,
            filter_bits,
        }
    }

    /// Approximate memory use in bytes.
    pub(crate) fn memory(&self) -> usize {
        self.starts.len() * 4 + self.entries.len() * 8 + self.filter.len() * 8
    }

    /// Whether a block with hash `h` may be in the table.
    #[inline]
    fn may_have(&self, h: u32) -> bool {
        let slot = slot(h, self.filter_bits);
        self.filter[slot >> 6] & (1 << (slot & 63)) != 0
    }

    fn candidates(&self, h: u32) -> impl Iterator<Item = usize> + '_ {
        let b = bucket(h, self.bits);
        let (from, to) = (self.starts[b] as usize, self.starts[b + 1] as usize);
        self.entries[from..to]
            .iter()
            .filter(move |e| e.0 == h)
            .map(|e| e.1 as usize)
    }
}

/// The bucket count is git's (the smallest power of two that is at least
/// a quarter of the blocks, and 16 at least).
fn bucket_bits(blocks: usize) -> u32 {
    (usize::BITS - (blocks / 4).max(1).saturating_sub(1).leading_zeros()).clamp(4, 28)
}

/// Positions kept of a bucket of `count` blocks, taken from the list in
/// its order: `kept` is given the index of each. At most [`MAX_PER_BUCKET`]
/// remain, spread over the list.
fn cull(count: usize, mut kept: impl FnMut(usize)) {
    if count <= MAX_PER_BUCKET {
        (0..count).for_each(kept);
        return;
    }
    let mut at = 0usize;
    let mut acc = 0i64;
    while at < count {
        kept(at);
        at += 1;
        acc += (count - MAX_PER_BUCKET) as i64;
        while acc > 0 && at < count {
            at += 1;
            acc -= MAX_PER_BUCKET as i64;
        }
    }
}

fn slot(h: u32, bits: u32) -> usize {
    (h.wrapping_mul(0x9e37_79b1) >> (32 - bits)) as usize
}

fn bucket(h: u32, bits: u32) -> usize {
    (h.wrapping_mul(0x9e37_79b1) >> (32 - bits)) as usize
}

/// Length of the common prefix of `a` and `b`.
fn common_prefix(a: &[u8], b: &[u8]) -> usize {
    let n = a.len().min(b.len());
    let mut i = 0;
    while i + 8 <= n {
        let x = u64::from_le_bytes(a[i..i + 8].try_into().expect("8 bytes"));
        let y = u64::from_le_bytes(b[i..i + 8].try_into().expect("8 bytes"));
        let d = x ^ y;
        if d != 0 {
            return i + (d.trailing_zeros() / 8) as usize;
        }
        i += 8;
    }
    while i < n && a[i] == b[i] {
        i += 1;
    }
    i
}

fn push_size(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let low = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(low);
            return;
        }
        out.push(0x80 | low);
    }
}

fn push_inserts(out: &mut Vec<u8>, mut data: &[u8]) {
    while !data.is_empty() {
        let n = data.len().min(MAX_INSERT);
        out.push(n as u8);
        out.extend_from_slice(&data[..n]);
        data = &data[n..];
    }
}

fn push_copies(out: &mut Vec<u8>, mut offset: usize, mut len: usize) {
    while len > 0 {
        let n = len.min(MAX_COPY);
        let at = out.len();
        out.push(0x80);
        let mut op = 0x80u8;
        for (bit, byte) in (offset as u32).to_le_bytes().into_iter().enumerate() {
            if byte != 0 {
                op |= 1 << bit;
                out.push(byte);
            }
        }
        // A size of 0x10000 is written as no size bytes at all.
        if n != MAX_COPY {
            for (bit, byte) in (n as u32).to_le_bytes()[..3].iter().enumerate() {
                if *byte != 0 {
                    op |= 0x10 << bit;
                    out.push(*byte);
                }
            }
        }
        out[at] = op;
        offset += n;
        len -= n;
    }
}

/// Shortest run after the end of a window that makes a match.
const MIN_MATCH: usize = 4;

/// The best match for the window that ends at target position `d`
/// (inclusive, hash `h`) that is longer than `floor` (the match carried on
/// from before, or 0): the base position lined up with `d` and the length
/// of the run from there. The window must equal an indexed base block and
/// the run must reach [`MIN_MATCH`] bytes; the first of the longest wins.
/// The candidates of the bucket are given up on as soon as what is left of
/// the target cannot beat the best so far.
fn best_match(
    base: &[u8],
    index: &DeltaIndex,
    target: &[u8],
    d: usize,
    h: u32,
    floor: usize,
) -> Option<(usize, usize)> {
    if !index.may_have(h) {
        return None;
    }
    let window = &target[d + 1 - BLOCK..=d];
    let left = target.len() - d;
    let mut best: Option<(usize, usize)> = None;
    let mut best_len = floor.max(MIN_MATCH - 1);
    for at in index.candidates(h) {
        if left <= best_len {
            break;
        }
        if base[at..at + BLOCK] != *window {
            continue;
        }
        let src = at + BLOCK - 1;
        let len = common_prefix(&base[src..], &target[d..]);
        if len > best_len {
            best = Some((src, len));
            best_len = len;
            // A match of this length is good enough: the other candidates
            // of the bucket are not looked at.
            if len >= GOOD_MATCH {
                break;
            }
        }
    }
    best
}

/// A delta that turns `base` into `target`, using `index` (built from
/// `base`). `None` when the delta would be longer than `max_size` bytes.
///
/// The deltas are the ones git makes, because which objects become
/// deltas (and so the object counts of thin packs and bundles) depends
/// on their sizes (observed behaviour, t6020, t9300):
/// - the target is scanned with a window of [`BLOCK`] bytes that ends at
///   the current position, starting with the window `1..=BLOCK`; the
///   bytes before the current position are pending literals;
/// - a window equal to an indexed base block whose run continues for
///   [`MIN_MATCH`] bytes from the current position starts a copy, which
///   is extended backwards over the pending literals of the insert
///   instruction not yet full (at most [`MAX_INSERT`] bytes);
/// - with `strict`, the delta is given up as soon as it is longer than
///   `max_size`, counting the pending literals: also when the match about
///   to be found would shorten it again. git limits the first delta of an
///   object that way; a delta that has to beat one already found is only
///   measured when complete (observed, t5320).
pub(crate) fn create_delta(
    base: &[u8],
    index: &DeltaIndex,
    target: &[u8],
    max_size: usize,
    strict: bool,
) -> Option<Vec<u8>> {
    debug_assert_eq!(index.base_len, base.len());
    let mut out = Vec::with_capacity((target.len() / 4).min(max_size) + 16);
    push_size(&mut out, base.len() as u64);
    push_size(&mut out, target.len() as u64);
    // Every pending literal costs one byte, and one more per insert
    // instruction.
    let over = |out: &Vec<u8>, pending: usize| {
        out.len() + pending + pending.div_ceil(MAX_INSERT) > max_size
    };
    let n = target.len();
    let mut literal_from = 0usize;
    // The window ends at `d`.
    let mut d = BLOCK;
    let mut h = 0u32;
    let mut hashed = false;
    // A match that goes on after a copy of the longest size: the base
    // position lined up with `d` and what is left of it.
    let mut carried: Option<(usize, usize)> = None;
    while d < n {
        let floor = carried.map_or(0, |c| c.1);
        let mut found = carried;
        if floor < GOOD_MATCH {
            if !hashed {
                h = block_hash(&target[d + 1 - BLOCK..=d]);
                hashed = true;
            }
            if let Some(m) = best_match(base, index, target, d, h, floor) {
                found = Some(m);
            }
        }
        let Some((src, len)) = found.filter(|m| m.1 >= MIN_MATCH) else {
            carried = None;
            d += 1;
            if d < n {
                if hashed {
                    h = roll(h, target[d - BLOCK], target[d]);
                }
            }
            if strict && (d - literal_from) % 256 == 0 && over(&out, d - literal_from) {
                return None;
            }
            continue;
        };
        // The literals of the very first window are not measured before
        // its match: a target that starts like its base (a prefix of it)
        // becomes a delta even with a limit below those 16 bytes
        // (observed, t5332 with sha256's tighter limit).
        if strict && !(literal_from == 0 && d == BLOCK) && over(&out, d - literal_from) {
            return None;
        }
        // Full insert instructions are written already.
        let pending = d - literal_from;
        let floor_at = literal_from + pending / MAX_INSERT * MAX_INSERT;
        let mut back = 0;
        while d - back > floor_at && src > back && target[d - back - 1] == base[src - back - 1] {
            back += 1;
        }
        push_inserts(&mut out, &target[literal_from..d - back]);
        // One copy at most; what is more of the match is carried on.
        let total = back + len;
        let chunk = total.min(MAX_COPY);
        push_copies(&mut out, src - back, chunk);
        literal_from = d - back + chunk;
        d = literal_from;
        carried = (total > chunk).then(|| (src - back + chunk, total - chunk));
        hashed = false;
        if over(&out, 0) {
            return None;
        }
    }
    let rest = n - literal_from;
    if over(&out, rest) {
        return None;
    }
    push_inserts(&mut out, &target[literal_from..]);
    Some(out)
}

/// A delta that turns `base` into `target`, or `None` when it would be
/// longer than `max_size` bytes. For callers that pick the base
/// themselves (`fast-import` deltifies against the previous object).
pub fn delta(base: &[u8], target: &[u8], max_size: usize) -> Option<Vec<u8>> {
    create_delta(base, &DeltaIndex::new(base), target, max_size, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apply_delta;

    fn check(base: &[u8], target: &[u8]) -> usize {
        let index = DeltaIndex::new(base);
        let d = create_delta(base, &index, target, usize::MAX, true).expect("delta");
        assert_eq!(apply_delta(base, &d).expect("applies"), target);
        d.len()
    }

    fn pseudo_random(n: usize, seed: u64) -> Vec<u8> {
        let mut s = seed;
        (0..n)
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                s as u8
            })
            .collect()
    }

    #[test]
    fn rolling_hash_matches_block_hash() {
        let data = pseudo_random(200, 7);
        let mut h = block_hash(&data[..BLOCK]);
        for i in 1..data.len() - BLOCK {
            h = roll(h, data[i - 1], data[i + BLOCK - 1]);
            assert_eq!(h, block_hash(&data[i..i + BLOCK]), "at {i}");
        }
    }

    #[test]
    fn edge_cases_round_trip() {
        check(b"", b"");
        check(b"", b"hello");
        check(b"hello", b"");
        check(b"short", b"short");
        let base = pseudo_random(5000, 1);
        check(&base, &base);
        check(&base, &base[100..4000]);
        check(&base, &pseudo_random(5000, 2));
        // Larger than one copy instruction.
        let big = pseudo_random(300_000, 3);
        let n = check(&big, &big);
        assert!(n < 64, "{n}");
    }

    #[test]
    fn edits_give_small_deltas() {
        let base = pseudo_random(20_000, 9);
        let mut target = base.clone();
        target.splice(5000..5000, b"inserted text".iter().copied());
        target.drain(12_000..12_500);
        target[15_000] ^= 0xff;
        let n = check(&base, &target);
        assert!(n < 120, "delta of {n} bytes");
        // Content moved around.
        let mut moved = base[10_000..].to_vec();
        moved.extend_from_slice(&base[..10_000]);
        let n = check(&base, &moved);
        assert!(n < 40, "delta of {n} bytes");
    }

    #[test]
    fn repetitive_data() {
        let base = vec![0u8; 100_000];
        let mut target = vec![0u8; 150_000];
        target[70_000] = 1;
        check(&base, &target);
        let text: Vec<u8> = b"abcabcabd".iter().copied().cycle().take(50_000).collect();
        check(&text, &text[3..]);
    }

    #[test]
    fn copy_offsets_and_sizes_encode() {
        // Offsets with zero bytes in the middle, and sizes at the limits.
        let base = pseudo_random(0x2_0100, 5);
        for (from, len) in [(0, 0x10000), (0x10000, 0x100), (0x100, 0x1_0001), (1, 17)] {
            check(&base, &base[from..from + len]);
        }
    }

    /// The table built the plain way: the blocks of each bucket as lists
    /// in offset order, culled, then ordered by hash.
    fn sorted_table(base: &[u8]) -> (Vec<u32>, Vec<(u32, u32)>) {
        let blocks = base.len().saturating_sub(1) / BLOCK;
        let bits = bucket_bits(blocks);
        let buckets = 1usize << bits;
        let mut lists: Vec<Vec<(u32, u32)>> = vec![Vec::new(); buckets];
        let mut prev: Option<&[u8]> = None;
        for i in 0..blocks {
            let at = i * BLOCK + 1;
            let block = &base[at..at + BLOCK];
            if prev == Some(block) {
                continue;
            }
            prev = Some(block);
            let h = block_hash(block);
            lists[bucket(h, bits)].push((h, at as u32));
        }
        let mut starts = vec![0u32; buckets + 1];
        let mut entries = Vec::new();
        for (b, list) in lists.iter().enumerate() {
            let mut keep = Vec::new();
            let mut sorted = list.clone();
            sorted.sort_by_key(|e| e.0);
            let mut r = 0;
            while r < sorted.len() {
                let run: Vec<_> = sorted[r..]
                    .iter()
                    .take_while(|e| e.0 == sorted[r].0)
                    .copied()
                    .collect();
                r += run.len();
                if run.len() <= MAX_PER_BUCKET {
                    keep.extend(run);
                } else {
                    // 64 are kept, evenly spread over the run.
                    let count = run.len();
                    let mut at = 0usize;
                    let mut acc = 0i64;
                    while at < count {
                        keep.push(run[at]);
                        at += 1;
                        acc += (count - MAX_PER_BUCKET) as i64;
                        while acc > 0 && at < count {
                            at += 1;
                            acc -= MAX_PER_BUCKET as i64;
                        }
                    }
                }
            }
            keep.sort_by_key(|e| e.0);
            entries.extend(keep);
            starts[b + 1] = entries.len() as u32;
        }
        (starts, entries)
    }

    #[test]
    fn table_is_the_sorted_one() {
        let mut bases = vec![
            Vec::new(),
            vec![7u8; 5],
            vec![0u8; 100_000],
            pseudo_random(17, 3),
            pseudo_random(5000, 4),
            pseudo_random(200_003, 5),
        ];
        // Many equal blocks (more than a hash may keep), some repeated runs.
        let mut rep = Vec::new();
        for i in 0..4000u32 {
            rep.extend_from_slice(&[b'a' + (i % 7) as u8; 16]);
            if i % 5 == 0 {
                rep.extend_from_slice(&pseudo_random(16, u64::from(i) + 1));
            }
        }
        bases.push(rep);
        for base in bases {
            let index = DeltaIndex::new(&base);
            let (starts, entries) = sorted_table(&base);
            assert_eq!(index.starts, starts, "starts, {} bytes", base.len());
            assert_eq!(index.entries, entries, "entries, {} bytes", base.len());
        }
    }

    #[test]
    fn size_limit() {
        let base = pseudo_random(4000, 11);
        let target = pseudo_random(4000, 12);
        let index = DeltaIndex::new(&base);
        assert!(create_delta(&base, &index, &target, 1000, true).is_none());
        let similar = [&base[..2000], b"x", &base[2000..]].concat();
        assert!(create_delta(&base, &index, &similar, 1000, true).is_some());
    }

    /// The instructions of a delta: `(true, offset, len)` copies,
    /// `(false, 0, len)` inserts.
    fn ops(d: &[u8]) -> Vec<(bool, usize, usize)> {
        let mut p = 0;
        for _ in 0..2 {
            while d[p] & 0x80 != 0 {
                p += 1;
            }
            p += 1;
        }
        let mut out = Vec::new();
        while p < d.len() {
            let op = d[p];
            p += 1;
            if op & 0x80 != 0 {
                let (mut off, mut len) = (0usize, 0usize);
                for i in 0..4 {
                    if op & (1 << i) != 0 {
                        off |= usize::from(d[p]) << (8 * i);
                        p += 1;
                    }
                }
                for i in 0..3 {
                    if op & (0x10 << i) != 0 {
                        len |= usize::from(d[p]) << (8 * i);
                        p += 1;
                    }
                }
                out.push((true, off, if len == 0 { 0x10000 } else { len }));
            } else {
                out.push((false, 0, usize::from(op)));
                p += usize::from(op);
            }
        }
        out
    }

    fn changed(base: &[u8], at: usize, len: usize) -> Vec<u8> {
        let mut t = base.to_vec();
        for b in &mut t[at..at + len] {
            *b ^= 0x55;
        }
        t
    }

    #[test]
    fn deltas_as_git_makes_them() {
        let base = pseudo_random(400, 21);
        let delta = |t: &[u8]| {
            let index = DeltaIndex::new(&base);
            let d = create_delta(&base, &index, t, usize::MAX, true).expect("delta");
            assert_eq!(apply_delta(&base, &d).expect("applies"), t);
            ops(&d)
        };
        // A copy from the start needs the first block (bytes 1 to 16)
        // and the 4 bytes after its end: 20 equal bytes.
        assert_eq!(
            delta(&changed(&base, 16, 5)),
            [(false, 0, 21), (true, 21, 379)]
        );
        assert_eq!(
            delta(&changed(&base, 20, 5)),
            [(true, 0, 20), (false, 0, 5), (true, 25, 375)]
        );
        // Backing up over literals stops at a full insert instruction.
        assert_eq!(
            delta(&changed(&base, 0, 100)),
            [(false, 0, 127), (true, 127, 273)]
        );
    }

    #[test]
    fn strict_limit_counts_the_pending_window() {
        // 178 bytes changed at 17..37: the match is found at position 64,
        // with 64 literals pending; the delta itself is 45 bytes.
        let limits = |n: usize| {
            let base = pseudo_random(n, 22);
            let target = changed(&base, 17, 20);
            let index = DeltaIndex::new(&base);
            let len = create_delta(&base, &index, &target, usize::MAX, true)
                .expect("delta")
                .len();
            let strict = create_delta(&base, &index, &target, 68, true).is_some();
            let loose = create_delta(&base, &index, &target, 68, false).is_some();
            (len, strict, loose)
        };
        assert_eq!(limits(178), (45, false, true));
    }

    #[test]
    fn strict_limit_skips_the_first_window() {
        // `seq 32` against `seq 64`: one copy, five bytes, also with a
        // limit of 11 (87 / 2 - 32 with sha256).
        let seq = |n: usize| (1..=n).map(|i| format!("{i}\n")).collect::<String>();
        let (base, target) = (seq(64).into_bytes(), seq(32).into_bytes());
        let index = DeltaIndex::new(&base);
        let d = create_delta(&base, &index, &target, 11, true).expect("delta");
        assert_eq!(d.len(), 5);
    }

    #[test]
    fn random_round_trips() {
        for seed in 0..40u64 {
            let base = pseudo_random(1000 + (seed as usize * 37) % 3000, seed + 100);
            let mut target = Vec::new();
            let mut s = seed + 1;
            for _ in 0..10 {
                s = s
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let from = (s >> 33) as usize % base.len();
                let len = ((s >> 13) as usize % 300).min(base.len() - from);
                target.extend_from_slice(&base[from..from + len]);
                target.extend_from_slice(&pseudo_random((s >> 50) as usize % 20, s));
            }
            check(&base, &target);
        }
    }
}
