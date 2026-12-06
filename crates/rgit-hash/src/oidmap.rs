// SPDX-License-Identifier: MIT

//! Hash maps and sets keyed by [`ObjectId`] without SipHash.
//!
//! Object ids are the output of a cryptographic hash, so their first
//! eight bytes are already uniformly distributed: [`OidHasher`] uses them
//! as the hash value as they are (git does the same for its object
//! tables). Use [`OidMap`] and [`OidSet`] for large tables of ids in hot
//! paths such as history and object walks; for keys that are not object
//! ids the hasher falls back to FNV-1a, which is fast but not resistant to
//! chosen collisions.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};

use crate::ObjectId;

/// A [`Hasher`] for [`ObjectId`] keys (see the [module](self) docs).
#[derive(Clone, Copy, Debug, Default)]
pub struct OidHasher(u64);

impl Hasher for OidHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write_u64(&mut self, n: u64) {
        // `ObjectId::hash` writes exactly one u64; anything written before
        // (e.g. in a tuple key) is mixed in.
        self.0 = self.0.rotate_left(29) ^ n;
    }

    fn write(&mut self, bytes: &[u8]) {
        // FNV-1a for keys that are not object ids.
        let mut h = self.0 ^ 0xcbf2_9ce4_8422_2325;
        for &b in bytes {
            h = (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
        }
        self.0 = h;
    }
}

/// Builds [`OidHasher`]s.
pub type BuildOidHasher = BuildHasherDefault<OidHasher>;

/// A `HashMap` keyed by object ids, hashed with [`OidHasher`].
pub type OidMap<V> = HashMap<ObjectId, V, BuildOidHasher>;

/// A `HashSet` of object ids, hashed with [`OidHasher`].
pub type OidSet = HashSet<ObjectId, BuildOidHasher>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HashKind;

    #[test]
    fn ids_hash_to_their_leading_bytes() {
        let id = ObjectId::from_hex(HashKind::Sha1, b"0123456789abcdef0123456789abcdef01234567")
            .unwrap();
        let mut h = OidHasher::default();
        std::hash::Hash::hash(&id, &mut h);
        assert_eq!(
            h.finish(),
            u64::from_le_bytes(*b"\x01\x23\x45\x67\x89\xab\xcd\xef")
        );
        let mut set = OidSet::default();
        assert!(set.insert(id));
        assert!(!set.insert(id));
        assert!(set.contains(&id));
    }
}
