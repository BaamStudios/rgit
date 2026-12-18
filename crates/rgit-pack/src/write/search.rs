// SPDX-License-Identifier: MIT

//! Delta search (`Documentation/technical/pack-heuristics.adoc`,
//! `--window` and `--depth` in `Documentation/git-pack-objects.adoc`).
//!
//! Objects are sorted by type, then by the hash of the path they were
//! found under, then by size, largest first. Each object is compared with
//! the objects shortly before it in that order (the window), and stored
//! as a delta against the one that gives the smallest delta. Large objects
//! thus become bases for smaller ones (removing data is cheaper to encode
//! than adding it), and versions of the same file meet in the window.
//!
//! With path groups (`--path-walk`) the objects of each group come
//! together, and the window never reaches across groups.
//!
//! The sorted list is cut into one piece per thread; pieces are searched
//! independently, so the result depends on the thread count.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex};

use flate2::Compression;
use rgit_hash::ObjectId;
use rgit_progress::Progress;

use super::encode::{DeltaIndex, create_delta};
use super::island::Islands;
use super::pack::{check_id, intact_copy};
use super::{ObjectSource, WriteError};
use crate::{DeltaBaseCache, ObjectKind, Pack};

/// Delta base cache of each search thread: its share of this much, and
/// between the two limits.
const CACHE_TOTAL: usize = 32 << 20;
const THREAD_CACHE_MAX: usize = 4 << 20;
const THREAD_CACHE_MIN: usize = 1 << 20;

/// Reads objects for one search thread: from the packs with a cache of
/// its own (the source's cache is shared and locked), else from the
/// source.
struct Reader<'a, S: ?Sized> {
    source: &'a S,
    packs: &'a [Arc<Pack>],
    cache: DeltaBaseCache,
}

impl<S: ObjectSource + ?Sized> Reader<'_, S> {
    fn read(&mut self, id: &ObjectId) -> Result<Vec<u8>, WriteError> {
        let o = self.read_unchecked(id)?;
        match check_id(id, o.kind, &o.data) {
            Ok(()) => Ok(o.data),
            Err(e) => intact_copy(self.source, id).map(|o| o.data).ok_or(e),
        }
    }

    fn read_unchecked(&mut self, id: &ObjectId) -> Result<crate::Object, WriteError> {
        for pack in self.packs {
            match pack.read(id, &mut self.cache) {
                Ok(Some(o)) => return Ok(o),
                Ok(None) => continue,
                // Corrupt here, or a base elsewhere: let the source try.
                Err(_) => break,
            }
        }
        match self.source.read(id) {
            Ok(Some(o)) => Ok(o),
            Ok(None) => Err(WriteError::Missing(*id)),
            Err(e) => Err(WriteError::read(*id, e)),
        }
    }
}

/// Delta search settings (see [`WriteOptions`](super::WriteOptions)).
#[derive(Debug, Clone)]
pub(crate) struct SearchOptions {
    /// Called by a search thread after each piece.
    pub release_memory: Option<fn()>,
    pub window: usize,
    pub window_memory: u64,
    pub max_depth: u32,
    pub threads: usize,
    pub big_file_threshold: u64,
    pub level: Compression,
    /// Length of an object id: a `REF_DELTA` costs that much more.
    pub id_len: usize,
    /// Delta islands: a base must be in all islands of its delta.
    pub islands: Option<Arc<Islands>>,
    /// Checked once per object.
    pub cancel: rgit_progress::callback::Cancel,
}

impl SearchOptions {
    /// Whether `cand` counts towards the `Compressing objects` meter: an
    /// object that may get a new delta. Like git, objects of less than
    /// [`MIN_SIZE`] bytes are not counted.
    pub fn counted(&self, cand: &Candidate) -> bool {
        cand.fixed_depth.is_none()
            && !cand.base_only
            && cand.size >= MIN_SIZE
            && cand.size <= self.big_file_threshold
    }
}

/// One object taking part in the search.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Candidate {
    /// Position in the writer's object list.
    pub pos: u32,
    pub id: ObjectId,
    pub kind: ObjectKind,
    pub name_hash: u32,
    /// `delta` attribute unset: not searched, unless it keeps a delta.
    pub no_delta: bool,
    /// Path group (`--path-walk`, 0: none): the window holds objects of
    /// one group only.
    pub group: u32,
    pub size: u64,
    /// The object keeps a delta copied from an existing pack: it is only a
    /// base here, at this depth.
    /// (The depth plus one: a depth is below 4096.)
    pub fixed_depth: Option<std::num::NonZeroU32>,
    /// The longest chain of reused deltas that has this object as its base.
    pub below: u32,
    /// Only a base (thin pack bases): never stored in the pack.
    pub base_only: bool,
    /// Island set ([`Islands`], 0: none).
    pub island: u32,
    /// Position of the object at the end of this object's chain of deltas
    /// chosen so far (its own when it is no delta): an object must not
    /// become a delta against a base whose chain ends in it.
    pub root: u32,
    /// The pack (index in the writer's pack list) the object is copied
    /// from whole, or [`NO_PACK`]. An object stored whole in a pack is not
    /// compared with another object of that pack: the search that wrote
    /// the pack found no delta between them (git does the same when
    /// reusing deltas).
    pub in_pack: u32,
    /// The pack the object is stored in, in whatever form (also when its
    /// stored delta is not used): [`NO_PACK`] if in none, or not looked up.
    pub found_in: u32,
}

// One per object in a search: keep it small.
const _: () = assert!(std::mem::size_of::<Candidate>() <= 80);

/// [`Candidate::in_pack`] of an object not copied whole from a pack.
pub(crate) const NO_PACK: u32 = u32::MAX;

/// A delta found by the search.
#[derive(Debug, Clone)]
pub(crate) struct Found {
    /// Position of the base in the writer's object list.
    pub base: usize,
    /// Length of the delta data before compression.
    pub raw_len: u64,
    /// The zlib-compressed delta.
    pub compressed: Vec<u8>,
}

struct Slot {
    cand: Candidate,
    /// The content, read when the slot is first compared.
    data: Data,
    index: Option<DeltaIndex>,
    depth: u32,
}

/// Content of a window object, read only when it is needed: in a repack
/// most pairs are ruled out by size, type or pack without reading.
enum Data {
    Unread,
    Read(Vec<u8>),
    /// Could not be read (an object that is only a base): never used.
    Missing,
}

impl Slot {
    fn memory(&self) -> u64 {
        let data = match &self.data {
            Data::Read(d) => d.len() as u64,
            _ => 0,
        };
        data + self.index.as_ref().map_or(0, DeltaIndex::memory) as u64
    }

    /// The content, read now if needed; `None` when it cannot be read.
    fn data<S: ObjectSource + ?Sized>(&mut self, reader: &mut Reader<'_, S>) -> Option<&[u8]> {
        if let Data::Unread = self.data {
            self.data = match reader.read(&self.cand.id) {
                Ok(d) => Data::Read(d),
                Err(_) => Data::Missing,
            };
        }
        match &self.data {
            Data::Read(d) => Some(d),
            _ => None,
        }
    }
}

/// Smaller objects (of the new deltas' targets and bases alike) are left
/// out of the search altogether, as in git.
const MIN_SIZE: u64 = 50;

/// Sort `cands` and search deltas. Returns `(position, delta)` pairs.
pub(crate) fn search<S: ObjectSource + Sync + ?Sized>(
    source: &S,
    packs: &[Arc<Pack>],
    mut cands: Vec<Candidate>,
    opts: &SearchOptions,
    meter: Option<&Mutex<Progress>>,
) -> Result<Vec<(usize, Found)>, WriteError> {
    if opts.window == 0 || opts.max_depth == 0 {
        return Ok(Vec::new());
    }
    cands.retain(|c| {
        c.size >= MIN_SIZE
            && c.size <= opts.big_file_threshold
            && (!c.no_delta || c.fixed_depth.is_some() || c.base_only)
    });
    // Path hashes are searched from the highest down, as git does: of
    // `f-a`, `f-b` and `f-c` (equal sizes aside), `f-c` comes first and so
    // becomes the base of the others.
    // Thin bases come first in their group: they cost nothing to keep and
    // are the only bases the newest objects can have.
    // With islands, objects of more islands come first: they may be
    // bases for the objects of fewer islands, not the other way round.
    let weight =
        |c: &Candidate| std::cmp::Reverse(opts.islands.as_ref().map_or(0, |i| i.weight(c.island)));
    cands.sort_by(|a, b| {
        (
            a.group,
            a.kind.pack_type(),
            std::cmp::Reverse(a.name_hash),
            !a.base_only,
            weight(a),
            std::cmp::Reverse(a.size),
            a.pos,
        )
            .cmp(&(
                b.group,
                b.kind.pack_type(),
                std::cmp::Reverse(b.name_hash),
                !b.base_only,
                weight(b),
                std::cmp::Reverse(b.size),
                b.pos,
            ))
    });
    // More pieces than threads, taken by the threads one after the other,
    // the costliest first: a piece that takes long does not hold up the
    // others, and a thread works on one piece at a time.
    let threads = opts.threads.max(1);
    // (A single thread searches the whole list in one piece.)
    let pieces = split(
        &cands,
        if threads == 1 {
            1
        } else {
            threads * PIECES_PER_THREAD
        },
        opts.window,
    );
    // A thread of a many-threaded machine is mostly the second thread of a
    // core: it adds little speed, but a window of objects and their tables
    // to hold.
    let workers = (if threads >= 24 { threads / 2 } else { threads }).min(pieces.len());
    let cache = (CACHE_TOTAL / workers).clamp(THREAD_CACHE_MIN, THREAD_CACHE_MAX);
    let reader = || Reader {
        source,
        packs,
        cache: DeltaBaseCache::new(cache),
    };
    if pieces.len() <= 1 {
        return search_piece(&mut reader(), &cands, opts, meter);
    }
    let mut order: Vec<usize> = (0..pieces.len()).collect();
    order.sort_by_key(|&i| {
        std::cmp::Reverse(cands[pieces[i].clone()].iter().map(cost).sum::<u64>())
    });
    // What each piece holds at most: the objects of its window and their
    // tables. Pieces start while what the running ones hold, with this
    // one, stays within a budget (an idle thread takes a smaller piece
    // when the next one is too large; the first piece always starts).
    let needs: Vec<u64> = pieces
        .iter()
        .map(|r| window_need(&cands[r.clone()], opts.window))
        .collect();
    let queue = Mutex::new((order, 0u64));
    let freed = Condvar::new();
    let done = std::thread::scope(|s| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                s.spawn(|| {
                    let mut reader = reader();
                    let mut mine = Vec::new();
                    loop {
                        let i = {
                            let mut q = queue.lock().unwrap_or_else(|e| e.into_inner());
                            loop {
                                if q.0.is_empty() {
                                    return Ok::<_, WriteError>(mine);
                                }
                                let busy = q.1;
                                let pick = q
                                    .0
                                    .iter()
                                    .position(|&i| busy == 0 || busy + needs[i] <= WINDOW_BUDGET);
                                if let Some(at) = pick {
                                    let i = q.0.remove(at);
                                    q.1 += needs[i];
                                    break i;
                                }
                                q = freed.wait(q).unwrap_or_else(|e| e.into_inner());
                            }
                        };
                        let piece = &cands[pieces[i].clone()];
                        let found = search_piece(&mut reader, piece, opts, meter);
                        if let Some(release) = opts.release_memory {
                            release();
                        }
                        queue.lock().unwrap_or_else(|e| e.into_inner()).1 -= needs[i];
                        freed.notify_all();
                        mine.push((i, found?));
                    }
                })
            })
            .collect();
        let mut all: Vec<(usize, Vec<(usize, Found)>)> = Vec::new();
        for h in handles {
            all.extend(h.join().expect("delta search thread")?);
        }
        Ok::<_, WriteError>(all)
    })?;
    // In the order of the pieces, whichever thread searched them.
    let mut done = done;
    done.sort_by_key(|(i, _)| *i);
    Ok(done.into_iter().flat_map(|(_, found)| found).collect())
}

/// What the windows of the running search pieces may hold, about.
const WINDOW_BUDGET: u64 = 24 << 20;

/// The most a piece's window holds: the content of its objects and the
/// table of each (about the size of its object).
fn window_need(piece: &[Candidate], window: usize) -> u64 {
    let slots = window + 1;
    let mut sum = 0u64;
    let mut most = 0u64;
    for (i, c) in piece.iter().enumerate() {
        sum += c.size * 2;
        if i >= slots {
            sum -= piece[i - slots].size * 2;
        }
        most = most.max(sum);
    }
    most
}

/// Search pieces per thread: they even out what the pieces cost.
const PIECES_PER_THREAD: usize = 4;

/// What searching `c` costs, about: an object that is not searched (it
/// keeps a delta from a pack, or is only a base) is cheap, and one that is
/// searched costs by its size (up to a limit): comparing it with the
/// objects of its window is a pass over both.
fn cost(c: &Candidate) -> u64 {
    if c.fixed_depth.is_none() && !c.base_only {
        64 + c.size.min(1 << 20) / 16
    } else {
        64
    }
}

/// Cut the sorted list into about `threads` pieces of equal cost, at
/// changes of group, type or path hash where possible.
fn split(cands: &[Candidate], threads: usize, window: usize) -> Vec<std::ops::Range<usize>> {
    let n = cands.len();
    let pieces = threads.min(n / (window * 4).max(64)).max(1);
    let total: u64 = cands.iter().map(cost).sum();
    let mut out = Vec::with_capacity(pieces);
    let mut start = 0;
    // The cost of the objects before `cut`.
    let mut acc = 0u64;
    let mut cut = 0usize;
    for p in 1..pieces {
        let p = p as u64;
        let target = total * p / pieces as u64;
        let limit = total * (2 * p + 1) / (2 * pieces as u64);
        while cut < n && acc + cost(&cands[cut]) <= target {
            acc += cost(&cands[cut]);
            cut += 1;
        }
        while cut > start
            && cut < n
            && acc < limit
            && (cands[cut].group, cands[cut].kind, cands[cut].name_hash)
                == (
                    cands[cut - 1].group,
                    cands[cut - 1].kind,
                    cands[cut - 1].name_hash,
                )
        {
            acc += cost(&cands[cut]);
            cut += 1;
        }
        if cut > start && cut < n {
            out.push(start..cut);
            start = cut;
        }
    }
    out.push(start..n);
    out
}

fn search_piece<S: ObjectSource + ?Sized>(
    reader: &mut Reader<'_, S>,
    piece: &[Candidate],
    opts: &SearchOptions,
    meter: Option<&Mutex<Progress>>,
) -> Result<Vec<(usize, Found)>, WriteError> {
    let mut out = Vec::new();
    // Oldest first. Like git (which searches with one slot more than the
    // window it is given), an object that is searched takes the place of
    // the oldest one before the search starts: it sees `window` others.
    let mut window: VecDeque<Slot> = VecDeque::with_capacity(opts.window + 1);
    // The new deltas found here: object -> end of its base's chain.
    let mut roots = Roots::default();
    let mut group = piece.first().map_or(0, |c| c.group);
    let mut kind = piece.first().map(|c| c.kind);
    for (n, cand) in piece.iter().enumerate() {
        if opts.cancel.is_cancelled() {
            return Err(WriteError::Cancelled);
        }
        if n % 4096 == 4095
            && let Some(release) = opts.release_memory
        {
            release();
        }
        if cand.group != group || Some(cand.kind) != kind {
            // Objects of another group or type are never compared.
            window.clear();
            group = cand.group;
            kind = Some(cand.kind);
        }
        if let Some(m) = meter {
            if opts.counted(cand) {
                m.lock().unwrap_or_else(|e| e.into_inner()).inc();
            }
        }
        // Objects that are only bases (thin bases, and objects that keep a
        // delta) are read when first compared, and simply not used when
        // they cannot be read.
        let mut data = Data::Unread;
        let mut depth = cand.fixed_depth.map_or(0, |d| d.get() - 1);
        let mut best_base = None;
        if cand.fixed_depth.is_none() && !cand.base_only {
            if window.len() > opts.window {
                window.pop_front();
            }
            let found = best_delta(&mut window, cand, &mut data, reader, opts, &roots)?;
            if let Some((slot, delta)) = found {
                depth = window[slot].depth + 1;
                let base = window[slot].cand.pos as usize;
                best_base = Some(slot);
                roots.0.insert(
                    cand.pos as usize,
                    roots.end(window[slot].cand.root as usize),
                );
                let mut compressed = Vec::new();
                super::pack::deflate_once(&delta, opts.level, &mut compressed)?;
                compressed.shrink_to_fit();
                out.push((
                    cand.pos as usize,
                    Found {
                        base,
                        raw_len: delta.len() as u64,
                        compressed,
                    },
                ));
            }
        } else if window.len() > opts.window {
            window.pop_front();
        }
        // An object at the end of a chain can be no one's base: it does not
        // take a place in the window. (For an object that has just got a
        // delta, the deltas kept below it count towards the depth.)
        let limit = if best_base.is_some() {
            opts.max_depth.saturating_sub(cand.below)
        } else {
            opts.max_depth
        };
        if depth >= limit {
            continue;
        }
        let slot = Slot {
            cand: *cand,
            data,
            index: None,
            depth,
        };
        window.push_back(slot);
        // The base of a delta is moved up behind the new object: it is the
        // first one tried for the next.
        if let Some(b) = best_base {
            let base = window.remove(b).expect("in window");
            window.push_back(base);
        }
        if opts.window_memory > 0 {
            let mut memory: u64 = window.iter().map(Slot::memory).sum();
            while memory > opts.window_memory && window.len() > 1 {
                let old = window.pop_front().expect("not empty");
                memory -= old.memory();
            }
        }
    }
    Ok(out)
}

/// The deltas found by one search piece, as object -> end of its base's
/// chain ([`Candidate::root`]).
#[derive(Default)]
struct Roots(HashMap<usize, usize>);

impl Roots {
    /// Where a chain that reaches `pos` ends now.
    fn end(&self, mut pos: usize) -> usize {
        // Every step goes to an object found earlier: no cycles.
        while let Some(&next) = self.0.get(&pos) {
            pos = next;
        }
        pos
    }
}

/// The window slot giving the best delta for `target`, with the delta.
///
/// Slots are tried newest first. The first delta may take up to half of
/// the target (less the cost of naming the base); a later one must fit in
/// the best so far, scaled by the depths: `best * (max_depth - base_depth)
/// / (max_depth - depth_of_best + 1)`. A deep base must so give a
/// proportionally smaller delta, because reading the result costs every
/// delta below it. A delta of the size of the best so far wins only when
/// its base is shallower.
fn best_delta<S: ObjectSource + ?Sized>(
    window: &mut VecDeque<Slot>,
    cand: &Candidate,
    target: &mut Data,
    reader: &mut Reader<'_, S>,
    opts: &SearchOptions,
    roots: &Roots,
) -> Result<Option<(usize, Vec<u8>)>, WriteError> {
    let size = cand.size as usize;
    // The deltas kept below the target take their share of the depth.
    let m = (opts.max_depth as usize).saturating_sub(cand.below as usize);
    let mut best: Option<(usize, Vec<u8>)> = None;
    // Depth of the best delta so far (1 before any).
    let mut best_depth = 1usize;
    for slot in (0..window.len()).rev() {
        let w = &mut window[slot];
        if w.cand.kind != cand.kind || w.depth + 1 + cand.below > opts.max_depth {
            continue;
        }
        // A base whose chain of deltas ends in the target would close a
        // cycle (the target is the root of deltas kept from a pack).
        if roots.end(w.cand.root as usize) == cand.pos as usize {
            continue;
        }
        if cand.in_pack != NO_PACK && w.cand.found_in == cand.in_pack && !w.cand.base_only {
            continue;
        }
        if let Some(islands) = &opts.islands {
            if !w.cand.base_only && !islands.allowed(cand.island, w.cand.island) {
                continue;
            }
        }
        let current = match &best {
            Some((_, d)) => d.len(),
            None => (size / 2).saturating_sub(opts.id_len),
        };
        let max = current * (m - w.depth as usize) / (m + 1 - best_depth);
        let base_len = w.cand.size as usize;
        // The delta contains at least the size difference as literals.
        if max == 0 || size.saturating_sub(base_len) >= max || size < base_len / 32 {
            continue;
        }
        if w.data(reader).is_none() {
            continue;
        }
        if let Data::Unread = target {
            *target = Data::Read(reader.read(&cand.id)?);
        }
        let Data::Read(target) = &*target else {
            unreachable!("read above")
        };
        let Data::Read(base) = &w.data else {
            unreachable!("read above")
        };
        let index = w.index.get_or_insert_with(|| DeltaIndex::new(base));
        if let Some(d) = create_delta(base, index, target, max, true) {
            if let Some((_, b)) = &best {
                if d.len() == b.len() && w.depth as usize + 1 >= best_depth {
                    continue;
                }
            }
            best_depth = w.depth as usize + 1;
            best = Some((slot, d));
        }
    }
    Ok(best)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rgit_hash::HashKind;

    fn cand(pos: u32, name_hash: u32) -> Candidate {
        Candidate {
            pos,
            id: HashKind::Sha1.null(),
            kind: ObjectKind::Blob,
            name_hash,
            no_delta: false,
            group: 0,
            size: 100,
            fixed_depth: None,
            below: 0,
            base_only: false,
            island: 0,
            root: pos,
            in_pack: NO_PACK,
            found_in: NO_PACK,
        }
    }

    #[test]
    fn roots_follow_new_deltas() {
        let mut roots = Roots::default();
        assert_eq!(roots.end(3), 3);
        roots.0.insert(5, 3);
        roots.0.insert(3, 1);
        assert_eq!(roots.end(5), 1);
        assert_eq!(roots.end(1), 1);
    }

    #[test]
    fn split_keeps_groups_together() {
        let cands: Vec<Candidate> = (0..1000).map(|i| cand(i, i / 300)).collect();
        let pieces = split(&cands, 4, 10);
        assert_eq!(pieces.first().unwrap().start, 0);
        assert_eq!(pieces.last().unwrap().end, 1000);
        for w in pieces.windows(2) {
            assert_eq!(w[0].end, w[1].start);
        }
        assert!(pieces.len() > 1);
        // Small inputs stay in one piece.
        assert_eq!(split(&cands[..50], 8, 10).len(), 1);
    }
}
