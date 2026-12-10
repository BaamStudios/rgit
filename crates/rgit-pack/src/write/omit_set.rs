// SPDX-License-Identifier: MIT

//! The set of objects a filter left out, in the order `rev-list
//! --filter-print-omitted` prints them.
//!
//! git prints the omitted objects in the iteration order of a hash table,
//! so the order is part of the output. It was found by experiment against
//! git 2.56 (tables of up to 40 000 ids, with removals and insertions
//! mixed): the table has 2^14 slots to begin with and doubles when it
//! holds more than 77% of its size (counted with the slots of removed
//! entries), an id lives in the slot given by the low bits of its first
//! four bytes read little-endian, a taken slot sends the id to the next
//! slot at distances 1, 3, 6, 10, ... (triangular numbers), a removed
//! entry leaves a marker that is probed past (and is reused by a later
//! insertion), and growing re-inserts the entries in table order.

use rgit_hash::ObjectId;

const INITIAL_BITS: u32 = 14;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Slot {
    Empty,
    Removed,
    Full(ObjectId),
}

/// A set of object ids with git's iteration order.
#[derive(Clone, Debug)]
pub struct OmitSet {
    slots: Vec<Slot>,
    /// log2 of the size of the table when the first id comes.
    bits: u32,
    /// Entries.
    len: usize,
    /// Slots that are not empty (entries and removal markers).
    used: usize,
}

impl Default for OmitSet {
    fn default() -> Self {
        OmitSet::new()
    }
}

fn hash(id: &ObjectId) -> usize {
    let b = id.as_bytes();
    u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize
}

impl OmitSet {
    /// An empty set.
    pub fn new() -> OmitSet {
        OmitSet::with_bits(INITIAL_BITS)
    }

    /// An empty set whose table starts with `2^bits` slots (`rev-list
    /// --missing=print` starts with 2^16 where the omitted objects of
    /// `--filter-print-omitted` start with 2^14).
    pub fn with_bits(bits: u32) -> OmitSet {
        OmitSet {
            slots: Vec::new(),
            bits,
            len: 0,
            used: 0,
        }
    }

    /// The number of ids.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether there are no ids.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn limit(size: usize) -> usize {
        (size as f64 * 0.77 + 0.5) as usize
    }

    /// Where `id` is, or the slot an insertion would use.
    fn find(&self, id: &ObjectId) -> (Option<usize>, usize) {
        let mask = self.slots.len() - 1;
        let mut i = hash(id) & mask;
        let mut step = 0;
        let mut marker = None;
        loop {
            match self.slots[i] {
                Slot::Empty => return (None, marker.unwrap_or(i)),
                Slot::Removed => {
                    marker.get_or_insert(i);
                }
                Slot::Full(ref k) if k == id => return (Some(i), i),
                Slot::Full(_) => {}
            }
            step += 1;
            i = (i + step) & mask;
        }
    }

    /// Add `id`; whether it was new.
    pub fn insert(&mut self, id: ObjectId) -> bool {
        if self.slots.is_empty() {
            self.slots = vec![Slot::Empty; 1 << self.bits];
        } else if self.used >= Self::limit(self.slots.len()) {
            self.grow();
        }
        let (found, slot) = self.find(&id);
        if found.is_some() {
            return false;
        }
        if self.slots[slot] == Slot::Empty {
            self.used += 1;
        }
        self.slots[slot] = Slot::Full(id);
        self.len += 1;
        true
    }

    fn grow(&mut self) {
        // Removal markers are dropped when more than half the slots are
        // them; else the table doubles.
        let size = if self.slots.len() > self.len * 2 {
            self.slots.len()
        } else {
            self.slots.len() * 2
        };
        let old = std::mem::replace(&mut self.slots, vec![Slot::Empty; size]);
        self.len = 0;
        self.used = 0;
        for slot in old {
            if let Slot::Full(id) = slot {
                let (_, at) = self.find(&id);
                self.slots[at] = Slot::Full(id);
                self.len += 1;
                self.used += 1;
            }
        }
    }

    /// Remove `id`; whether it was there.
    pub fn remove(&mut self, id: &ObjectId) -> bool {
        if self.slots.is_empty() {
            return false;
        }
        match self.find(id).0 {
            Some(i) => {
                self.slots[i] = Slot::Removed;
                self.len -= 1;
                true
            }
            None => false,
        }
    }

    /// Whether `id` is in the set.
    pub fn contains(&self, id: &ObjectId) -> bool {
        !self.slots.is_empty() && self.find(id).0.is_some()
    }

    /// The ids in git's order.
    pub fn iter(&self) -> impl Iterator<Item = &ObjectId> {
        self.slots.iter().filter_map(|s| match s {
            Slot::Full(id) => Some(id),
            _ => None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rgit_hash::HashKind;

    fn id(a: u8, b: u8) -> ObjectId {
        let mut raw = [0u8; 20];
        raw[0] = a;
        raw[1] = b;
        ObjectId::from_bytes(HashKind::Sha1, &raw).unwrap()
    }

    #[test]
    fn iterates_by_low_bits_of_the_first_four_bytes() {
        let mut s = OmitSet::new();
        // Slots 0x0302 (low 14 bits: 0x0302), 0x0101, 0x0100 + 0x80.
        s.insert(id(0x02, 0x03));
        s.insert(id(0x01, 0x01));
        s.insert(id(0x80, 0x01));
        let got: Vec<_> = s.iter().copied().collect();
        assert_eq!(got, vec![id(0x01, 0x01), id(0x80, 0x01), id(0x02, 0x03)]);
    }

    #[test]
    fn collisions_probe_forward() {
        let mut s = OmitSet::new();
        // Same slot: the second goes one further, the third three.
        let a = id(5, 0);
        // Differ in the bytes the hash ignores.
        let mut raw = [0u8; 20];
        raw[0] = 5;
        raw[10] = 1;
        let b = ObjectId::from_bytes(HashKind::Sha1, &raw).unwrap();
        raw[10] = 2;
        let c = ObjectId::from_bytes(HashKind::Sha1, &raw).unwrap();
        s.insert(c);
        s.insert(a);
        s.insert(b);
        let d = id(7, 0);
        s.insert(d);
        let got: Vec<_> = s.iter().copied().collect();
        // Slots 5, 6 and 8; `d` has slot 7.
        assert_eq!(got, vec![c, a, d, b]);
        assert!(s.remove(&a));
        assert!(!s.contains(&a) && s.contains(&b));
        // The removed slot is reused.
        s.insert(a);
        assert_eq!(s.iter().copied().collect::<Vec<_>>(), vec![c, a, d, b]);
    }

    #[test]
    fn grows_past_the_limit() {
        let mut s = OmitSet::new();
        for i in 0..20000u32 {
            let mut raw = [0u8; 20];
            raw[..4].copy_from_slice(&(i.wrapping_mul(2654435761)).to_le_bytes());
            raw[4] = 1;
            s.insert(ObjectId::from_bytes(HashKind::Sha1, &raw).unwrap());
        }
        assert_eq!(s.len(), 20000);
        assert_eq!(s.iter().count(), 20000);
    }
}
