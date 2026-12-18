// SPDX-License-Identifier: MIT

//! A bounded cache of delta base objects.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use crate::ObjectKind;

/// Default byte limit, the same as git's `core.deltaBaseCacheLimit` default.
pub const DEFAULT_DELTA_BASE_CACHE_LIMIT: usize = 96 * 1024 * 1024;

type Key = (u64, u64);

/// FxHash-style hasher for the (pack, offset) keys: SipHash costs more
/// than the lookup itself here, and the keys come from the pack, not from
/// an attacker who could choose collisions cheaply.
#[derive(Default, Clone, Copy)]
pub(crate) struct KeyHasher(u64);

impl std::hash::Hasher for KeyHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write_u64(&mut self, n: u64) {
        self.0 = (self.0.rotate_left(5) ^ n).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.write_u64(u64::from(b));
        }
    }
}

type KeyMap<V> = HashMap<Key, V, std::hash::BuildHasherDefault<KeyHasher>>;

struct Entry {
    kind: ObjectKind,
    data: Arc<Vec<u8>>,
    tick: u64,
    /// Not a whole object of the pack but the result of one delta of a
    /// chain (see [`DeltaBaseCache::insert_intermediate`]).
    intermediate: bool,
}

/// Least-recently-used cache of reconstructed delta bases, keyed by pack and
/// offset, limited by the total size of the cached objects.
///
/// Reading objects that share bases (all versions of one file, for example)
/// then inflates and applies each base only once. The cache is owned by the
/// caller and passed to every read; use one per thread.
pub struct DeltaBaseCache {
    limit: usize,
    used: usize,
    /// Bytes of `used` held by intermediate results.
    intermediate: usize,
    tick: u64,
    map: KeyMap<Entry>,
    lru: BTreeMap<u64, Key>,
    /// The intermediate results in the order of `lru`.
    mid_lru: BTreeMap<u64, Key>,
}

impl Default for DeltaBaseCache {
    fn default() -> Self {
        DeltaBaseCache::new(DEFAULT_DELTA_BASE_CACHE_LIMIT)
    }
}

impl DeltaBaseCache {
    /// A cache holding at most `limit` bytes of object data (0 disables it).
    pub fn new(limit: usize) -> DeltaBaseCache {
        DeltaBaseCache {
            limit,
            used: 0,
            intermediate: 0,
            tick: 0,
            map: KeyMap::default(),
            lru: BTreeMap::new(),
            mid_lru: BTreeMap::new(),
        }
    }

    /// The byte limit.
    pub fn limit(&self) -> usize {
        self.limit
    }

    /// Bytes currently held.
    pub fn used(&self) -> usize {
        self.used
    }

    /// Number of cached objects.
    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// Whether nothing is cached.
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Drop everything.
    pub fn clear(&mut self) {
        self.map.clear();
        self.lru.clear();
        self.mid_lru.clear();
        self.used = 0;
        self.intermediate = 0;
    }

    pub(crate) fn get(&mut self, pack: u64, offset: u64) -> Option<(ObjectKind, Arc<Vec<u8>>)> {
        self.tick += 1;
        let tick = self.tick;
        let e = self.map.get_mut(&(pack, offset))?;
        self.lru.remove(&e.tick);
        if e.intermediate {
            self.mid_lru.remove(&e.tick);
            self.mid_lru.insert(tick, (pack, offset));
        }
        e.tick = tick;
        self.lru.insert(tick, (pack, offset));
        Some((e.kind, e.data.clone()))
    }

    pub(crate) fn insert(&mut self, pack: u64, offset: u64, kind: ObjectKind, data: Arc<Vec<u8>>) {
        self.put(pack, offset, kind, data, false);
    }

    /// Caches the result of one delta in the middle of a chain. Such
    /// results are many, and each is the base of the next version only;
    /// they may take half of the limit: a walk back through the versions
    /// of one file (the newest is a delta of the older ones) then finds
    /// every version of a chain of 50 in the cache instead of applying
    /// the chain from its start again after a few steps. The whole
    /// objects keep the rest, so that a long walk over many objects keeps
    /// its memory to the limit.
    pub(crate) fn insert_intermediate(
        &mut self,
        pack: u64,
        offset: u64,
        kind: ObjectKind,
        data: Arc<Vec<u8>>,
    ) {
        let room = self.limit / 2;
        if data.len() > room {
            return;
        }
        while self.intermediate + data.len() > room {
            let Some((_, key)) = self.mid_lru.pop_first() else {
                break;
            };
            if let Some(old) = self.map.remove(&key) {
                self.lru.remove(&old.tick);
                self.used -= old.data.len();
                self.intermediate -= old.data.len();
            }
        }
        self.put(pack, offset, kind, data, true);
    }

    fn put(&mut self, pack: u64, offset: u64, kind: ObjectKind, data: Arc<Vec<u8>>, mid: bool) {
        let size = data.len();
        if size > self.limit / 2 || self.map.contains_key(&(pack, offset)) {
            return;
        }
        while self.used + size > self.limit {
            let Some((_, key)) = self.lru.pop_first() else {
                break;
            };
            if let Some(old) = self.map.remove(&key) {
                self.used -= old.data.len();
                if old.intermediate {
                    self.intermediate -= old.data.len();
                    self.mid_lru.remove(&old.tick);
                }
            }
        }
        self.tick += 1;
        self.lru.insert(self.tick, (pack, offset));
        if mid {
            self.mid_lru.insert(self.tick, (pack, offset));
        }
        self.map.insert(
            (pack, offset),
            Entry {
                kind,
                data,
                tick: self.tick,
                intermediate: mid,
            },
        );
        self.used += size;
        if mid {
            self.intermediate += size;
        }
    }
}

impl std::fmt::Debug for DeltaBaseCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeltaBaseCache")
            .field("limit", &self.limit)
            .field("used", &self.used)
            .field("entries", &self.map.len())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evicts_least_recently_used() {
        let mut c = DeltaBaseCache::new(10);
        let d = |n: usize| -> Arc<Vec<u8>> { vec![0u8; n].into() };
        c.insert(1, 1, ObjectKind::Blob, d(4));
        c.insert(1, 2, ObjectKind::Blob, d(4));
        assert!(c.get(1, 1).is_some());
        c.insert(1, 3, ObjectKind::Blob, d(4));
        assert!(c.get(1, 2).is_none());
        assert!(c.get(1, 1).is_some());
        assert!(c.get(1, 3).is_some());
        assert_eq!(c.used(), 8);
        // Too large for the cache.
        c.insert(1, 4, ObjectKind::Blob, d(6));
        assert!(c.get(1, 4).is_none());
    }

    #[test]
    fn intermediate_results_keep_to_half() {
        let mut c = DeltaBaseCache::new(160);
        let d = |n: usize| -> Arc<Vec<u8>> { vec![0u8; n].into() };
        c.insert(1, 1, ObjectKind::Blob, d(40));
        c.insert_intermediate(1, 2, ObjectKind::Blob, d(50));
        c.insert_intermediate(1, 3, ObjectKind::Blob, d(50));
        // The older result gave way to the newer; the whole object stays.
        assert!(c.get(1, 2).is_none());
        assert!(c.get(1, 3).is_some());
        assert!(c.get(1, 1).is_some());
        assert_eq!(c.used(), 90);
        // A result above half is not kept.
        c.insert_intermediate(1, 4, ObjectKind::Blob, d(90));
        assert!(c.get(1, 4).is_none());
    }
}
