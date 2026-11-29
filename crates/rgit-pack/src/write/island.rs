// SPDX-License-Identifier: MIT

//! Delta islands (`pack.island`, "DELTA ISLANDS" in
//! `Documentation/git-pack-objects.adoc`).
//!
//! Refs are grouped into named islands by the caller. Every object gets
//! the set of islands it is reachable from, and an object may only be
//! stored as a delta against a base present in all of its islands: the
//! base's set must include the object's set. Objects reachable from more
//! islands come earlier in the delta search, so that they can serve as
//! bases for the objects of each island alone.
//!
//! The sets are computed by spreading each tip's island over what it
//! reaches: tags and commits first (newest first, so a commit usually has
//! its final set before its parents are visited), then trees. An object
//! whose set grows after it was visited is visited again.

use std::collections::hash_map::Entry;
use std::collections::{BinaryHeap, HashMap, HashSet};

use rgit_hash::{HashKind, ObjectId};
use rgit_object::{Commit, Tag, TreeIter};

use super::ObjectSource;
use crate::ObjectKind;

/// The island sets of the objects reachable from the island tips.
#[derive(Debug, Clone, Default)]
pub struct Islands {
    /// Distinct sets as bit words; index 0 is the empty set.
    sets: Vec<Vec<u64>>,
    of: HashMap<ObjectId, u32>,
    core: Option<usize>,
}

/// Visiting order: tags and commits (newest first) before trees, trees in
/// the order they were found.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Pending {
    rank: u8,
    key: i64,
    id: ObjectId,
}

impl Islands {
    /// Spread `count` islands from `tips` (`(object, island)` pairs, the
    /// island an index below `count`). `core`: the island whose objects
    /// are written first (`pack.islandCore`). Objects that cannot be read
    /// are left as they are.
    pub fn compute<S: ObjectSource + ?Sized>(
        source: &S,
        hash: HashKind,
        tips: &[(ObjectId, usize)],
        count: usize,
        core: Option<usize>,
    ) -> Islands {
        let words = count.div_ceil(64).max(1);
        let mut marks: HashMap<ObjectId, Vec<u64>> = HashMap::new();
        let mut queued: HashSet<ObjectId> = HashSet::new();
        let mut heap: BinaryHeap<Pending> = BinaryHeap::new();
        let mut found = 0i64;
        let mut kinds: HashMap<ObjectId, ObjectKind> = HashMap::new();
        // Add `bits` to `id`; queue it when its set grew.
        let mut add = |marks: &mut HashMap<ObjectId, Vec<u64>>,
                       heap: &mut BinaryHeap<Pending>,
                       queued: &mut HashSet<ObjectId>,
                       id: ObjectId,
                       kind: ObjectKind,
                       bits: &[u64]| {
            let grew = match marks.entry(id) {
                Entry::Vacant(e) => {
                    e.insert(bits.to_vec());
                    bits.iter().any(|&w| w != 0)
                }
                Entry::Occupied(mut e) => {
                    let mut grew = false;
                    for (m, &b) in e.get_mut().iter_mut().zip(bits) {
                        grew |= b & !*m != 0;
                        *m |= b;
                    }
                    grew
                }
            };
            if grew && kind != ObjectKind::Blob && queued.insert(id) {
                found += 1;
                let (rank, key) = match kind {
                    ObjectKind::Tag => (3, 0),
                    ObjectKind::Commit => (2, commit_time(source, hash, &id)),
                    _ => (1, -found),
                };
                heap.push(Pending { rank, key, id });
            }
        };
        for &(id, island) in tips {
            if island >= count {
                continue;
            }
            let Ok(Some((kind, _))) = source.header(&id) else {
                continue;
            };
            kinds.insert(id, kind);
            let mut bits = vec![0u64; words];
            bits[island / 64] |= 1 << (island % 64);
            add(&mut marks, &mut heap, &mut queued, id, kind, &bits);
        }
        while let Some(p) = heap.pop() {
            queued.remove(&p.id);
            let bits = marks[&p.id].clone();
            let Ok(Some(o)) = source.read(&p.id) else {
                continue;
            };
            let mut next: Vec<(ObjectId, ObjectKind)> = Vec::new();
            match o.kind {
                ObjectKind::Commit => {
                    let Ok(c) = Commit::parse(hash, &o.data) else {
                        continue;
                    };
                    if let Ok(tree) = c.tree() {
                        next.push((tree, ObjectKind::Tree));
                    }
                    if !source.is_shallow(&p.id) {
                        for parent in c.parents().unwrap_or_default() {
                            next.push((parent, ObjectKind::Commit));
                        }
                    }
                }
                ObjectKind::Tag => {
                    let Ok(target) = Tag::parse(hash, &o.data).and_then(|t| t.object()) else {
                        continue;
                    };
                    let kind = match kinds.get(&target) {
                        Some(k) => *k,
                        None => match source.header(&target) {
                            Ok(Some((k, _))) => k,
                            _ => continue,
                        },
                    };
                    next.push((target, kind));
                }
                ObjectKind::Tree => {
                    for entry in TreeIter::new(hash, &o.data) {
                        let Ok(entry) = entry else { break };
                        match entry.mode_bits & 0o170000 {
                            0o160000 => {}
                            0o040000 => next.push((entry.oid, ObjectKind::Tree)),
                            _ => next.push((entry.oid, ObjectKind::Blob)),
                        }
                    }
                }
                _ => {}
            }
            for (id, kind) in next {
                add(&mut marks, &mut heap, &mut queued, id, kind, &bits);
            }
        }
        let mut sets: Vec<Vec<u64>> = vec![vec![0; words]];
        let mut interned: HashMap<Vec<u64>, u32> = HashMap::new();
        interned.insert(vec![0; words], 0);
        let mut of = HashMap::with_capacity(marks.len());
        for (id, bits) in marks {
            let n = *interned.entry(bits).or_insert_with_key(|bits| {
                sets.push(bits.clone());
                (sets.len() - 1) as u32
            });
            if n != 0 {
                of.insert(id, n);
            }
        }
        Islands { sets, of, core }
    }

    /// The set of `id` (0: in no island).
    pub(crate) fn set_of(&self, id: &ObjectId) -> u32 {
        self.of.get(id).copied().unwrap_or(0)
    }

    /// Whether an object of set `target` may be a delta against a base of
    /// set `base`: the base is in all of the object's islands.
    pub(crate) fn allowed(&self, target: u32, base: u32) -> bool {
        if target == base || target == 0 {
            return true;
        }
        let (t, b) = (&self.sets[target as usize], &self.sets[base as usize]);
        t.iter().zip(b).all(|(t, b)| t & !b == 0)
    }

    /// How many islands set `set` has: objects of more islands come first
    /// in the delta search.
    pub(crate) fn weight(&self, set: u32) -> u32 {
        self.sets[set as usize].iter().map(|w| w.count_ones()).sum()
    }

    /// Whether `id` is in the core island (`pack.islandCore`): such
    /// objects are written first.
    pub fn in_core(&self, id: &ObjectId) -> bool {
        let Some(core) = self.core else {
            return false;
        };
        let set = &self.sets[self.set_of(id) as usize];
        set.get(core / 64).is_some_and(|w| w & (1 << (core % 64)) != 0)
    }
}

/// The committer time of a commit (the visiting order), else 0.
fn commit_time<S: ObjectSource + ?Sized>(
    source: &S,
    hash: HashKind,
    id: &ObjectId,
) -> i64 {
    match source.read(id) {
        Ok(Some(o)) => Commit::parse(hash, &o.data).ok().map_or(0, |c| {
            c.committer()
                .and_then(|s| s.time())
                .map_or(0, |t| t.seconds)
        }),
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn islands(sets: Vec<Vec<u64>>) -> Islands {
        Islands {
            sets,
            of: HashMap::new(),
            core: None,
        }
    }

    #[test]
    fn subsets_are_allowed() {
        let i = islands(vec![vec![0], vec![0b01], vec![0b11], vec![0b10]]);
        assert!(i.allowed(0, 1));
        assert!(i.allowed(1, 2));
        assert!(i.allowed(3, 2));
        assert!(!i.allowed(2, 1));
        assert!(!i.allowed(1, 3));
        assert!(!i.allowed(1, 0));
        assert_eq!(i.weight(2), 2);
    }
}
