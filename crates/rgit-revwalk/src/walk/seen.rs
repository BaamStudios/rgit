// SPDX-License-Identifier: MIT
//! The set of objects an object walk has listed.
//!
//! `rev-list --objects` asks for every entry of every tree it reads whether
//! the object was listed before; almost all of them were. The table is made
//! for that question:
//!
//! - open addressing with linear probing, the ids stored in the slots (20 or
//!   32 bytes each, nothing else): a lookup reads one or two cache lines
//!   that follow each other, and the table takes about half the memory of a
//!   general hash set of ids;
//! - an id's first slot is computed from its leading eight bytes alone
//!   (they are uniformly distributed), without a hash function, so the
//!   first slots of all entries of a tree can be read ahead of the walk
//!   ([`SeenSet::mark_home`]): the processor then waits for several cache
//!   misses at once instead of one after the other;
//! - the slots are in id order (the first slot grows with the id), so
//!   growing the table reads and writes memory front to back.
//!
//! An all-zero slot is free. The all-zero id is kept beside the table.

use rgit_hash::{ObjectId, OidSet};

/// Slots of the first table.
const FIRST_SLOTS: usize = 1 << 10;

/// The table grows when more than `MAX_LOAD_NUM / MAX_LOAD_DEN` of its
/// slots are taken.
const MAX_LOAD_NUM: usize = 7;
const MAX_LOAD_DEN: usize = 10;

/// A set of object ids, see the [module](self) docs.
#[derive(Default)]
pub(crate) struct SeenSet {
    /// `slots * width` bytes.
    table: Vec<u8>,
    /// The byte length of the ids in the table (that of the first id
    /// inserted); 0 while the table is empty.
    width: usize,
    /// Ids in the table.
    len: usize,
    /// The table grows when `len` reaches this.
    limit: usize,
    /// Whether the all-zero id of `width` bytes is in the set.
    null: bool,
    /// Ids of another length than `width` (never used in practice: one
    /// repository has ids of one kind).
    other: OidSet,
}

/// The slot an id with the leading bytes `lead` is looked for first, of
/// `slots`.
#[inline]
fn home(lead: u64, slots: usize) -> usize {
    ((u128::from(lead) * slots as u128) >> 64) as usize
}

#[inline]
fn lead_of<const W: usize>(id: &[u8; W]) -> u64 {
    u64::from_be_bytes([id[0], id[1], id[2], id[3], id[4], id[5], id[6], id[7]])
}

/// Where `id` is in `slots`, or the free slot it belongs in.
#[inline]
fn probe<const W: usize>(slots: &[[u8; W]], id: &[u8; W]) -> Result<usize, usize> {
    let mut i = home(lead_of(id), slots.len());
    loop {
        let slot = &slots[i];
        if slot == id {
            return Ok(i);
        }
        if *slot == [0u8; W] {
            return Err(i);
        }
        i += 1;
        if i == slots.len() {
            i = 0;
        }
    }
}

impl SeenSet {
    /// The number of ids in the set.
    pub(crate) fn len(&self) -> usize {
        self.len + usize::from(self.null) + self.other.len()
    }

    /// Whether `id` is in the set.
    #[inline]
    pub(crate) fn contains(&self, id: &ObjectId) -> bool {
        self.contains_bytes(id.as_bytes())
    }

    /// [`SeenSet::contains`] for the raw bytes of an id.
    #[inline]
    pub(crate) fn contains_bytes(&self, id: &[u8]) -> bool {
        match (self.width, id.len()) {
            (20, 20) => self.contains_in::<20>(id),
            (32, 32) => self.contains_in::<32>(id),
            _ => ObjectId::from_bytes_any(id).is_ok_and(|id| self.other.contains(&id)),
        }
    }

    #[inline]
    fn contains_in<const W: usize>(&self, id: &[u8]) -> bool {
        let id: &[u8; W] = id.try_into().expect("length matched");
        let (slots, _) = self.table.as_chunks::<W>();
        match probe(slots, id) {
            // The all-zero id "found" a free slot.
            Ok(_) => lead_of(id) != 0 || *id != [0u8; W] || self.null,
            Err(_) => false,
        }
    }

    /// Add `id`; `false` when it was in the set already.
    #[inline]
    pub(crate) fn insert(&mut self, id: ObjectId) -> bool {
        let bytes = id.as_bytes();
        if self.width == 0 && matches!(bytes.len(), 20 | 32) {
            self.width = bytes.len();
            self.table = vec![0u8; FIRST_SLOTS * self.width];
            self.limit = FIRST_SLOTS / MAX_LOAD_DEN * MAX_LOAD_NUM;
        }
        match (self.width, bytes.len()) {
            (20, 20) => self.insert_in::<20>(bytes),
            (32, 32) => self.insert_in::<32>(bytes),
            _ => self.other.insert(id),
        }
    }

    #[inline]
    fn insert_in<const W: usize>(&mut self, id: &[u8]) -> bool {
        let id: &[u8; W] = id.try_into().expect("length matched");
        if lead_of(id) == 0 && *id == [0u8; W] {
            return !std::mem::replace(&mut self.null, true);
        }
        if self.len >= self.limit {
            self.grow::<W>();
        }
        let (slots, _) = self.table.as_chunks_mut::<W>();
        match probe(slots, id) {
            Ok(_) => false,
            Err(free) => {
                slots[free] = *id;
                self.len += 1;
                true
            }
        }
    }

    /// Double the table.
    #[cold]
    fn grow<const W: usize>(&mut self) {
        let old = std::mem::take(&mut self.table);
        let (old_slots, _) = old.as_chunks::<W>();
        let count = old_slots.len() * 2;
        self.table = vec![0u8; count * W];
        self.limit = count / MAX_LOAD_DEN * MAX_LOAD_NUM;
        let (slots, _) = self.table.as_chunks_mut::<W>();
        for id in old_slots.iter().filter(|s| **s != [0u8; W]) {
            let mut i = home(lead_of(id), count);
            while slots[i] != [0u8; W] {
                i += 1;
                if i == count {
                    i = 0;
                }
            }
            slots[i] = *id;
        }
    }

    /// For every `(offset, flag)` of `ids`, set the flag to whether the id
    /// at `data[offset..]` (of `id_len` bytes) is in the set *in its first
    /// slot or the one behind it* (most are): `true` means it is in the
    /// set, `false` that [`SeenSet::contains_bytes`] has to be asked. The
    /// loop does nothing else and does not branch on what it reads, so
    /// that the slots of the ids are read from memory side by side.
    pub(crate) fn mark_home<T>(
        &self,
        data: &[u8],
        id_len: usize,
        ids: &mut [T],
        at: impl Fn(&T) -> usize,
        set: impl Fn(&mut T, bool),
    ) {
        match (self.width, id_len) {
            (20, 20) => self.mark_in::<20, T>(data, ids, at, set),
            (32, 32) => self.mark_in::<32, T>(data, ids, at, set),
            _ => ids.iter_mut().for_each(|e| set(e, false)),
        }
    }

    #[inline]
    fn mark_in<const W: usize, T>(
        &self,
        data: &[u8],
        ids: &mut [T],
        at: impl Fn(&T) -> usize,
        set: impl Fn(&mut T, bool),
    ) {
        let (slots, _) = self.table.as_chunks::<W>();
        for e in ids {
            let start = at(e);
            let found = match data.get(start..start + W) {
                Some(id) => {
                    let id: &[u8; W] = id.try_into().expect("length taken");
                    let lead = lead_of(id);
                    let first = home(lead, slots.len());
                    let second = if first + 1 == slots.len() {
                        0
                    } else {
                        first + 1
                    };
                    // A zero lead may be the all-zero id meeting a free
                    // slot: left to the full lookup.
                    ((slots[first] == *id) | (slots[second] == *id)) & (lead != 0)
                }
                None => false,
            };
            set(e, found);
        }
    }
}

#[cfg(test)]
mod tests {
    use rgit_hash::HashKind;

    use super::*;

    /// A well-spread id from a counter (splitmix64 steps).
    fn id(kind: HashKind, n: u64) -> ObjectId {
        let mut bytes = vec![0u8; kind.byte_len()];
        let mut x = n;
        for chunk in bytes.chunks_mut(8) {
            x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = x;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^= z >> 31;
            chunk.copy_from_slice(&z.to_be_bytes()[..chunk.len()]);
        }
        ObjectId::from_bytes(kind, &bytes).unwrap()
    }

    #[test]
    fn inserts_once_and_grows() {
        for kind in [HashKind::Sha1, HashKind::Sha256] {
            let mut set = SeenSet::default();
            assert!(!set.contains(&id(kind, 1)));
            for n in 0..50_000 {
                assert!(set.insert(id(kind, n)), "{n}");
            }
            assert_eq!(set.len(), 50_000);
            for n in 0..50_000 {
                assert!(!set.insert(id(kind, n)), "{n}");
                assert!(set.contains(&id(kind, n)), "{n}");
            }
            for n in 50_000..60_000 {
                assert!(!set.contains(&id(kind, n)), "{n}");
            }
            assert_eq!(set.len(), 50_000);
        }
    }

    #[test]
    fn null_id_and_ids_that_share_a_lead() {
        let kind = HashKind::Sha1;
        let mut set = SeenSet::default();
        let null = kind.null();
        assert!(!set.contains(&null));
        assert!(set.insert(id(kind, 7)));
        assert!(!set.contains(&null));
        assert!(set.insert(null));
        assert!(!set.insert(null));
        assert!(set.contains(&null));
        // Same leading bytes (also all zero, and all ones at the end of
        // the table), different tails.
        for lead in [[0u8; 8], [0xff; 8], [0x80; 8]] {
            for tail in 1..200u8 {
                let mut bytes = [tail; 20];
                bytes[..8].copy_from_slice(&lead);
                let id = ObjectId::from_bytes(kind, &bytes).unwrap();
                assert!(!set.contains(&id));
                assert!(set.insert(id));
                assert!(set.contains(&id));
            }
        }
        for n in 100..5000 {
            assert!(set.insert(id(kind, n)));
        }
        for lead in [[0u8; 8], [0xff; 8], [0x80; 8]] {
            for tail in 1..200u8 {
                let mut bytes = [tail; 20];
                bytes[..8].copy_from_slice(&lead);
                assert!(set.contains(&ObjectId::from_bytes(kind, &bytes).unwrap()));
            }
        }
        assert_eq!(set.len(), 1 + 1 + 3 * 199 + 4900);
    }

    #[test]
    fn another_kind_is_kept_apart() {
        let mut set = SeenSet::default();
        assert!(set.insert(id(HashKind::Sha1, 1)));
        assert!(set.insert(id(HashKind::Sha256, 1)));
        assert!(!set.insert(id(HashKind::Sha256, 1)));
        assert!(set.contains(&id(HashKind::Sha256, 1)));
        assert!(!set.contains(&id(HashKind::Sha256, 2)));
        assert_eq!(set.len(), 2);
    }

    #[test]
    fn mark_home_never_claims_an_absent_id() {
        let kind = HashKind::Sha1;
        let mut set = SeenSet::default();
        for n in 0..3000 {
            set.insert(id(kind, n));
        }
        let mut data = Vec::new();
        let mut ids: Vec<(usize, bool)> = Vec::new();
        for n in 2000..4000 {
            ids.push((data.len(), true));
            data.extend_from_slice(id(kind, n).as_bytes());
        }
        // The all-zero id, absent, and an offset past the end.
        ids.push((data.len(), true));
        data.extend_from_slice(&[0u8; 20]);
        ids.push((data.len() - 3, true));
        set.mark_home(&data, 20, &mut ids, |e| e.0, |e, f| e.1 = f);
        let mut at_home = 0;
        for (i, &(_, found)) in ids.iter().enumerate() {
            if i < 1000 {
                at_home += usize::from(found);
            } else {
                assert!(!found, "{i}");
            }
        }
        // Most ids are in their first slot.
        assert!(at_home > 500, "{at_home}");
    }
}
