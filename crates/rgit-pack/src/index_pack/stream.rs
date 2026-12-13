// SPDX-License-Identifier: MIT

//! Resolving deltas while the pack is read ([`Options::stream_resolve`]),
//! as `git unpack-objects` does it: an object whose id is known is
//! handed to the hook at once and is read back from the object database
//! where a delta needs it as a base. What is kept is one small record
//! per object, a few recently made objects (bases of what comes next) and
//! the deltas whose base has not come yet.

use std::collections::{HashMap, VecDeque};

use rgit_hash::{HashKind, ObjectId, hash_object};

use super::{BadEntry, Checker, Error};
use crate::ObjectKind;
use crate::delta::apply_delta;

/// Bytes of recent objects kept as delta bases.
const CACHE_BYTES: usize = 256 << 10;

/// Where the base of a delta is.
enum BaseSrc {
    /// The entry with this index (resolved).
    Rec(u32),
    /// The object with this id in the database.
    Id(ObjectId),
}

/// A delta waiting for its base.
struct Waiting {
    rec: u32,
    offset: u64,
    delta: Vec<u8>,
}

pub(crate) struct Stream {
    hash: HashKind,
    /// What is known of each entry of the pack, in parallel vectors (the
    /// ids packed without padding): where it starts, its id, and its type
    /// (`None` while the entry is a delta that is not resolved).
    offsets: Vec<u64>,
    ids: Vec<u8>,
    kinds: Vec<Option<ObjectKind>>,
    /// By index of the base entry.
    waiting_ofs: HashMap<u32, Vec<Waiting>>,
    /// By id of the base object.
    waiting_ref: HashMap<ObjectId, Vec<Waiting>>,
    cache: VecDeque<(u32, Vec<u8>)>,
    cache_bytes: usize,
    /// Deltas seen.
    pub deltas: u64,
}

impl Stream {
    pub fn new(hash: HashKind, count: u32) -> Stream {
        Stream {
            hash,
            // The count is the pack's claim; address space is cheap, the
            // pages are only touched as records are added.
            offsets: Vec::with_capacity((count as usize).min(1 << 22)),
            ids: Vec::with_capacity((count as usize).min(1 << 22) * hash.byte_len()),
            kinds: Vec::with_capacity((count as usize).min(1 << 22)),
            waiting_ofs: HashMap::new(),
            waiting_ref: HashMap::new(),
            cache: VecDeque::new(),
            cache_bytes: 0,
            deltas: 0,
        }
    }

    /// The index of the entry that starts at `offset`.
    pub fn find(&self, offset: u64) -> Option<u32> {
        self.offsets.binary_search(&offset).ok().map(|i| i as u32)
    }

    /// Deltas whose base never came.
    pub fn unresolved(&self) -> u64 {
        let n: usize = self.waiting_ofs.values().map(Vec::len).sum::<usize>()
            + self.waiting_ref.values().map(Vec::len).sum::<usize>();
        n as u64
    }

    fn id(&self, rec: u32) -> ObjectId {
        let n = self.hash.byte_len();
        let at = rec as usize * n;
        ObjectId::from_bytes(self.hash, &self.ids[at..at + n]).expect("length matches")
    }

    fn set_id(&mut self, rec: u32, id: &ObjectId) {
        let n = self.hash.byte_len();
        let at = rec as usize * n;
        self.ids[at..at + n].copy_from_slice(id.as_bytes());
    }

    fn push(&mut self, offset: u64, id: &ObjectId, kind: Option<ObjectKind>) -> u32 {
        let rec = self.offsets.len() as u32;
        self.offsets.push(offset);
        self.ids.extend_from_slice(id.as_bytes());
        self.kinds.push(kind);
        rec
    }

    fn remember(&mut self, rec: u32, data: Vec<u8>) {
        if data.len() > CACHE_BYTES / 4 {
            return;
        }
        self.cache_bytes += data.len();
        self.cache.push_back((rec, data));
        while self.cache_bytes > CACHE_BYTES {
            if let Some((_, d)) = self.cache.pop_front() {
                self.cache_bytes -= d.len();
            }
        }
    }

    /// A whole object (already given to the hook).
    pub fn object(
        &mut self,
        checker: &Checker<'_>,
        offset: u64,
        id: ObjectId,
        kind: ObjectKind,
        data: Option<Vec<u8>>,
    ) -> Result<(), Error> {
        let rec = self.push(offset, &id, Some(kind));
        if let Some(d) = data {
            self.remember(rec, d);
        }
        self.release(checker, rec)
    }

    /// A delta entry of the pack with its inflated data, against the
    /// entry `base_ofs` or the object `base_ref`.
    pub fn delta(
        &mut self,
        checker: &Checker<'_>,
        offset: u64,
        delta: Vec<u8>,
        base_ofs: Option<u32>,
        base_ref: Option<ObjectId>,
    ) -> Result<(), Error> {
        self.deltas += 1;
        let rec = self.push(offset, &self.hash.null(), None);
        let w = Waiting { rec, offset, delta };
        let src = match (base_ofs, base_ref) {
            (Some(b), _) => {
                if self.kinds[b as usize].is_some() {
                    Some(BaseSrc::Rec(b))
                } else {
                    self.waiting_ofs.entry(b).or_default().push(w);
                    return Ok(());
                }
            }
            (None, Some(id)) => {
                if checker.odb.is_some_and(|db| db.contains(&id)) {
                    Some(BaseSrc::Id(id))
                } else {
                    self.waiting_ref.entry(id).or_default().push(w);
                    return Ok(());
                }
            }
            (None, None) => None,
        };
        let Some(src) = src else {
            return Ok(());
        };
        self.settle(checker, vec![(w, src)])
    }

    /// Resolve what waits for the entry `rec`, which is resolved now.
    fn release(&mut self, checker: &Checker<'_>, rec: u32) -> Result<(), Error> {
        if self.waiting_ofs.is_empty() && self.waiting_ref.is_empty() {
            return Ok(());
        }
        let mut work = Vec::new();
        if let Some(v) = self.waiting_ofs.remove(&rec) {
            work.extend(v.into_iter().map(|w| (w, BaseSrc::Rec(rec))));
        }
        let id = self.id(rec);
        if let Some(v) = self.waiting_ref.remove(&id) {
            work.extend(v.into_iter().map(|w| (w, BaseSrc::Rec(rec))));
        }
        self.settle(checker, work)
    }

    fn settle(
        &mut self,
        checker: &Checker<'_>,
        mut work: Vec<(Waiting, BaseSrc)>,
    ) -> Result<(), Error> {
        while let Some((w, src)) = work.pop() {
            let bad_delta = |reason| Error::BadObject {
                offset: w.offset,
                what: BadEntry::BadDelta {
                    note: super::resolve::delta_note(&w.delta, reason),
                },
            };
            let (kind, out) = match src {
                BaseSrc::Rec(b) => {
                    let kind = self.kinds[b as usize].expect("resolved base");
                    let cached = self.cache.iter().find(|(r, _)| *r == b);
                    let out = match cached {
                        Some((_, d)) => apply_delta(d, &w.delta).map_err(bad_delta)?,
                        None => {
                            let id = self.id(b);
                            let o = base_object(checker, &id)?;
                            apply_delta(&o.data, &w.delta).map_err(bad_delta)?
                        }
                    };
                    (kind, out)
                }
                BaseSrc::Id(id) => {
                    let o = base_object(checker, &id)?;
                    let out = apply_delta(&o.data, &w.delta).map_err(bad_delta)?;
                    (o.kind, out)
                }
            };
            let id = hash_object(self.hash, kind.as_str(), &out)
                .map_err(|_| Error::CollisionAttack(w.offset))?;
            checker.check(&id, kind, &out)?;
            self.set_id(w.rec, &id);
            self.kinds[w.rec as usize] = Some(kind);
            self.remember(w.rec, out);
            if let Some(v) = self.waiting_ofs.remove(&w.rec) {
                work.extend(v.into_iter().map(|x| (x, BaseSrc::Rec(w.rec))));
            }
            if let Some(v) = self.waiting_ref.remove(&id) {
                work.extend(v.into_iter().map(|x| (x, BaseSrc::Rec(w.rec))));
            }
        }
        Ok(())
    }
}

/// The base object `id` from the database.
fn base_object(checker: &Checker<'_>, id: &ObjectId) -> Result<crate::Object, Error> {
    let Some(db) = checker.odb else {
        return Err(Error::Hook("no object database for delta bases".into()));
    };
    match db.read(id) {
        Ok(Some(o)) => Ok(o),
        Ok(None) => Err(Error::Hook(format!("delta base {id} is missing"))),
        Err(m) => Err(Error::Hook(m)),
    }
}
