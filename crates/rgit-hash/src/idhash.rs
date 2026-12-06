// SPDX-License-Identifier: MIT

//! Hashing object ids for hash maps and sets.

use std::hash::{BuildHasher, Hasher};

/// A [`BuildHasher`] for maps and sets keyed by [`ObjectId`](crate::ObjectId):
/// the ids are cryptographic hashes already, so their leading bytes serve
/// as the hash (git's object hash tables do the same). Much cheaper than
/// the default SipHash in walks over hundreds of thousands of objects.
///
/// Only for keys that are object ids (or contain one as their only byte
/// data): other keys hash poorly.
///
/// ```
/// use std::collections::HashSet;
/// use rgit_hash::{HashKind, IdBuildHasher};
///
/// let mut seen: HashSet<_, IdBuildHasher> = HashSet::default();
/// assert!(seen.insert(HashKind::Sha1.empty_blob()));
/// assert!(!seen.insert(HashKind::Sha1.empty_blob()));
/// ```
#[derive(Debug, Default, Clone, Copy)]
pub struct IdBuildHasher;

impl BuildHasher for IdBuildHasher {
    type Hasher = IdHasher;
    fn build_hasher(&self) -> IdHasher {
        IdHasher(0)
    }
}

/// See [`IdBuildHasher`]. Integer writes (an enum discriminant, a slice
/// length) are ignored; byte writes fold in their first eight bytes.
#[derive(Debug, Default, Clone, Copy)]
pub struct IdHasher(u64);

impl Hasher for IdHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        let mut head = [0u8; 8];
        let n = bytes.len().min(8);
        head[..n].copy_from_slice(&bytes[..n]);
        self.0 = self.0.rotate_left(5) ^ u64::from_le_bytes(head);
    }

    fn write_u8(&mut self, _: u8) {}

    fn write_usize(&mut self, _: usize) {}

    fn write_isize(&mut self, _: isize) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{HashKind, hash};
    use std::collections::HashMap;

    #[test]
    fn maps_of_ids_work() {
        let mut m: HashMap<crate::ObjectId, u32, IdBuildHasher> = HashMap::default();
        for i in 0..1000u32 {
            m.insert(hash(HashKind::Sha1, &i.to_le_bytes()).unwrap(), i);
            m.insert(hash(HashKind::Sha256, &i.to_le_bytes()).unwrap(), i + 1000);
        }
        assert_eq!(m.len(), 2000);
        let id = hash(HashKind::Sha256, &7u32.to_le_bytes()).unwrap();
        assert_eq!(m.get(&id), Some(&1007));
    }

    #[test]
    fn ids_spread() {
        let a = IdBuildHasher.hash_one(hash(HashKind::Sha1, b"a").unwrap());
        let b = IdBuildHasher.hash_one(hash(HashKind::Sha1, b"b").unwrap());
        assert_ne!(a, b);
    }
}
