// SPDX-License-Identifier: MIT

//! Streaming hashing of objects and file contents.

use std::io;

use sha2::Digest as _;

use crate::sha1dc::Sha1Dc;
use crate::{CollisionError, HashKind, ObjectId};

/// An incremental hasher for one [`HashKind`].
///
/// SHA-1 always runs with collision detection (the published
/// counter-cryptanalysis of Stevens and Shumow, as git's default sha1dc);
/// [`Hasher::finalize`] fails with [`CollisionError`] on input
/// that carries a collision attack. SHA-256 cannot fail.
///
/// Use it for object ids (see [`object_hasher`]) and for the trailing
/// checksums of packs, indexes and the index file. Implements
/// [`io::Write`], so `io::copy` into it works.
#[derive(Clone)]
pub struct Hasher(Inner);

#[derive(Clone)]
enum Inner {
    Sha1(Box<Sha1Dc>),
    /// Without collision detection ([`Hasher::new_checksum`]).
    Sha1Plain(sha1::Sha1),
    Sha256(sha2::Sha256),
}

impl Hasher {
    /// A fresh hasher for `kind`.
    pub fn new(kind: HashKind) -> Hasher {
        Hasher(match kind {
            // On detection the input is refused, with the plain SHA-1
            // digest in the error, like git does.
            HashKind::Sha1 => Inner::Sha1(Box::new(Sha1Dc::new())),
            HashKind::Sha256 => Inner::Sha256(sha2::Sha256::new()),
        })
    }

    /// A hasher for the trailing checksum of a file (a pack, a pack index,
    /// the index), written or verified: SHA-1 runs without collision
    /// detection, which costs about twice the plain hash here. git does
    /// the same since 2.47 ("the checksum at the tail of files are now
    /// computed without collision detection protection"): the trailer
    /// only guards against corruption, while the objects in the file are
    /// hashed with collision detection on their own. Never use it for
    /// object ids.
    pub fn new_checksum(kind: HashKind) -> Hasher {
        match kind {
            HashKind::Sha1 => Hasher(Inner::Sha1Plain(<sha1::Sha1 as sha1::Digest>::new())),
            HashKind::Sha256 => Hasher::new(kind),
        }
    }

    /// The kind this hasher produces.
    pub fn kind(&self) -> HashKind {
        match self.0 {
            Inner::Sha1(_) | Inner::Sha1Plain(_) => HashKind::Sha1,
            Inner::Sha256(_) => HashKind::Sha256,
        }
    }

    /// Feed more data.
    pub fn update(&mut self, data: &[u8]) {
        match &mut self.0 {
            Inner::Sha1(h) => h.update(data),
            Inner::Sha1Plain(h) => sha1::Digest::update(h, data),
            Inner::Sha256(h) => h.update(data),
        }
    }

    /// Finish and return the digest as an [`ObjectId`] of [`Hasher::kind`].
    pub fn finalize(self) -> Result<ObjectId, CollisionError> {
        match self.0 {
            Inner::Sha1(h) => match h.finalize() {
                (out, false) => Ok(ObjectId::Sha1(out)),
                (out, true) => Err(CollisionError {
                    id: ObjectId::Sha1(out),
                }),
            },
            Inner::Sha1Plain(h) => Ok(ObjectId::Sha1(sha1::Digest::finalize(h).into())),
            Inner::Sha256(h) => Ok(ObjectId::Sha256(h.finalize().into())),
        }
    }
}

impl std::fmt::Debug for Hasher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Hasher").field(&self.kind()).finish()
    }
}

impl io::Write for Hasher {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Hash `data` in one go (no object header).
pub fn hash(kind: HashKind, data: &[u8]) -> Result<ObjectId, CollisionError> {
    let mut h = Hasher::new(kind);
    h.update(data);
    h.finalize()
}

/// A hasher already fed with the object header `<type> <len>\0`.
///
/// Feed exactly `len` bytes of content afterwards, then call
/// [`Hasher::finalize`] to get the object id. `object_type` is the type
/// name as stored in the header (`"blob"`, `"tree"`, `"commit"`, `"tag"`);
/// it is not validated here.
pub fn object_hasher(kind: HashKind, object_type: &str, len: u64) -> Hasher {
    let mut h = Hasher::new(kind);
    h.update(object_type.as_bytes());
    h.update(b" ");
    h.update(len.to_string().as_bytes());
    h.update(b"\0");
    h
}

/// The id of an object of `object_type` with content `data`: the hash of
/// `<type> <len>\0<data>`, as `git hash-object -t <type>` computes it
/// (without any content filters).
pub fn hash_object(
    kind: HashKind,
    object_type: &str,
    data: &[u8],
) -> Result<ObjectId, CollisionError> {
    let mut h = object_hasher(kind, object_type, data.len() as u64);
    h.update(data);
    h.finalize()
}
