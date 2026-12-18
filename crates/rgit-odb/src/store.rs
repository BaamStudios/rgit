// SPDX-License-Identifier: MIT

//! The interface every object store implements (loose objects, packs,
//! alternates).

use std::fmt;

use rgit_hash::{HashKind, ObjectId, Prefix};
use rgit_object::ObjectHeader;

use crate::Error;
use crate::stream::ObjectReader;

pub use rgit_object::RawObject;

/// A source of objects.
///
/// [`crate::LooseStore`] implements it; the pack reader (#17) and
/// alternates (#93) plug in through it too. A store only ever returns
/// whole objects: a pack store resolves deltas itself and hands back the
/// object's type and bytes.
///
/// `Ok(None)` means "not in this store". An `Err` means the store has the
/// object but cannot deliver it intact; [`crate::ObjectDatabase`] then
/// tries the remaining stores (see there for how errors are reported).
pub trait ObjectStore: Send + Sync + fmt::Debug {
    /// The hash kind of the ids in this store.
    fn hash_kind(&self) -> HashKind;

    /// Whether the store has the object (cheap; does not check integrity).
    fn contains(&self, oid: &ObjectId) -> bool;

    /// [`contains`](ObjectStore::contains) by what the store has read
    /// already, without looking whether another process added `oid`
    /// since: `false` is no proof that the object is missing. The default
    /// is `contains`.
    fn contains_cached(&self, oid: &ObjectId) -> bool {
        self.contains(oid)
    }

    /// Type and size of an object, if possible without reading it all.
    fn header(&self, oid: &ObjectId) -> Result<Option<ObjectHeader>, Error> {
        Ok(self.read(oid)?.map(|o| o.header()))
    }

    /// The whole object.
    fn read(&self, oid: &ObjectId) -> Result<Option<RawObject>, Error>;

    /// [`read`](ObjectStore::read), passing problems with single copies
    /// that the store skipped on its own (a store holding several copies,
    /// such as a set of packs) to `report`. The default calls `read`.
    fn read_reporting(
        &self,
        oid: &ObjectId,
        report: &mut dyn FnMut(&Error),
    ) -> Result<Option<RawObject>, Error> {
        let _ = report;
        self.read(oid)
    }

    /// [`read_reporting`](ObjectStore::read_reporting), with `bases`
    /// asked for delta bases this store holds only in unreadable copies
    /// (git then uses e.g. a loose copy of the base). The default ignores
    /// `bases`.
    fn read_with_bases(
        &self,
        oid: &ObjectId,
        report: &mut dyn FnMut(&Error),
        bases: &mut dyn FnMut(&ObjectId) -> Option<RawObject>,
    ) -> Result<Option<RawObject>, Error> {
        let _ = bases;
        self.read_reporting(oid, report)
    }

    /// [`header`](ObjectStore::header) with skipped copies passed to
    /// `report` (see [`read_reporting`](ObjectStore::read_reporting)).
    fn header_reporting(
        &self,
        oid: &ObjectId,
        report: &mut dyn FnMut(&Error),
    ) -> Result<Option<ObjectHeader>, Error> {
        let _ = report;
        self.header(oid)
    }

    /// Call `f` with every copy of `oid` this store can read, and where it
    /// lies, until `f` returns `true`. Copies that cannot be read are
    /// skipped. The default offers the copy [`read`](ObjectStore::read)
    /// returns.
    fn for_each_copy(&self, oid: &ObjectId, f: &mut dyn FnMut(String, RawObject) -> bool) {
        if let Ok(Some(raw)) = self.read(oid) {
            f(format!("{self:?}"), raw);
        }
    }

    /// The object as a stream (see [`crate::ObjectDatabase::stream`]). The
    /// default reads the whole object.
    fn stream(&self, oid: &ObjectId) -> Result<Option<ObjectReader>, Error> {
        Ok(self.read(oid)?.map(ObjectReader::from_raw))
    }

    /// Call `f` for every object id in the store that starts with `prefix`
    /// (in any order; duplicates are allowed).
    fn for_each_prefix_match(
        &self,
        prefix: &Prefix,
        f: &mut dyn FnMut(ObjectId),
    ) -> Result<(), Error>;

    /// [`for_each_prefix_match`](ObjectStore::for_each_prefix_match) for
    /// abbreviating ids: may answer from what the store has cached (a
    /// listing of loose objects, the packs known so far) without looking
    /// for objects other processes added meanwhile, as git does there.
    fn for_each_prefix_match_quick(
        &self,
        prefix: &Prefix,
        f: &mut dyn FnMut(ObjectId),
    ) -> Result<(), Error> {
        self.for_each_prefix_match(prefix, f)
    }

    /// A lookup of `oid` missed in every store: drop what the store has
    /// cached about where `oid` would be (another process may have added
    /// it) and say whether it may have the object now. The default caches
    /// nothing and returns `false`.
    fn refresh(&self, oid: &ObjectId) -> bool {
        let _ = oid;
        false
    }

    /// [`for_each_object`](ObjectStore::for_each_object) in the order that
    /// is cheapest to read (packs: entry order), with the header when it
    /// is known without a lookup. The default is `for_each_object`
    /// without headers.
    fn for_each_object_unordered(
        &self,
        f: &mut dyn FnMut(ObjectId, Option<ObjectHeader>),
    ) -> Result<(), Error> {
        self.for_each_object(&mut |oid| f(oid, None))
    }

    /// About how many objects [`for_each_object`](ObjectStore::for_each_object)
    /// lists, to size a vector for them (0: unknown).
    fn object_count_hint(&self) -> usize {
        0
    }

    /// Call `f` for every object id in the store.
    fn for_each_object(&self, f: &mut dyn FnMut(ObjectId)) -> Result<(), Error>;

    /// If the store has the object, mark it as recently used (git updates
    /// the file's modification time so that `gc` does not prune it) and
    /// return `true`. Used instead of writing an object that exists.
    fn freshen(&self, oid: &ObjectId) -> bool {
        self.contains(oid)
    }
}
