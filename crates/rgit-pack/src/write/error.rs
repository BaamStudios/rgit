// SPDX-License-Identifier: MIT

//! Errors from enumerating objects and writing packs.

use std::fmt;
use std::io;
use std::sync::Arc;

use rgit_hash::ObjectId;

use super::messages as m;
use crate::ObjectKind;

/// The error type of an [`ObjectSource`](super::ObjectSource).
pub type SourceError = Box<dyn std::error::Error + Send + Sync>;

/// Errors from [`write_pack`](super::write_pack) and
/// [`enumerate`](super::enumerate).
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum WriteError {
    /// Writing the output failed.
    Io(Arc<io::Error>),
    /// An object to pack, or one reachable from a tip, does not exist.
    Missing(ObjectId),
    /// A parent of a listed commit does not exist (the history is cut
    /// off). git reports `Could not read <parent>` and then
    /// `Failed to traverse parents of commit <commit>`; the `Display` text
    /// is the second line, [`WriteError::missing_parent`] gives the object
    /// of the first.
    MissingParent {
        /// The commit whose parents were being walked.
        commit: ObjectId,
        /// The parent that is not there.
        parent: ObjectId,
    },
    /// An object exists but could not be read.
    Read {
        /// The object.
        id: ObjectId,
        /// Why reading failed.
        detail: String,
    },
    /// An object needed for the walk has another type than expected (for
    /// example the tree of a commit is a blob).
    WrongType {
        /// The object.
        id: ObjectId,
        /// The type found.
        found: ObjectKind,
        /// The type expected.
        expected: ObjectKind,
    },
    /// A commit, tree or tag could not be parsed during the walk.
    Corrupt {
        /// The object.
        id: ObjectId,
        /// Its type.
        kind: ObjectKind,
    },
    /// An object read for packing does not hash to its id (corrupt data,
    /// for example a damaged delta in a pack).
    Mismatch(ObjectId),
    /// More objects than a pack header can count.
    TooManyObjects,
    /// The trailing checksum hit a SHA-1 collision attack pattern.
    Collision,
    /// The object filter cannot be applied.
    Filter(super::FilterError),
    /// The [`Cancel`](rgit_progress::callback::Cancel) token of the
    /// [`WriteOptions`](super::WriteOptions) was cancelled.
    Cancelled,
}

impl WriteError {
    pub(crate) fn read(id: ObjectId, e: impl fmt::Display) -> WriteError {
        WriteError::Read {
            id,
            detail: e.to_string(),
        }
    }
}

impl WriteError {
    /// For [`WriteError::MissingParent`], the parent that could not be
    /// read: git prints `error: Could not read <id>` before the fatal
    /// line.
    pub fn missing_parent(&self) -> Option<&ObjectId> {
        match self {
            WriteError::MissingParent { parent, .. } => Some(parent),
            _ => None,
        }
    }
}

impl From<io::Error> for WriteError {
    fn from(e: io::Error) -> Self {
        WriteError::Io(Arc::new(e))
    }
}

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WriteError::Io(e) => m::write_failed(f, e),
            WriteError::Missing(id) => m::unable_to_read(f, id),
            WriteError::MissingParent { commit, .. } => m::failed_to_traverse(f, commit),
            WriteError::Read { id, detail } => m::read_failed(f, id, detail),
            WriteError::WrongType {
                id,
                found,
                expected,
            } => m::wrong_object_type(f, id, found.name(), expected.name()),
            WriteError::Corrupt { id, kind } => m::bad_object_of_kind(f, id, kind.name()),
            WriteError::Mismatch(id) => m::hash_mismatch(f, id),
            WriteError::TooManyObjects => m::too_many_objects(f),
            WriteError::Collision => m::trailer_collision(f),
            WriteError::Filter(e) => fmt::Display::fmt(e, f),
            WriteError::Cancelled => f.write_str(rgit_progress::messages::CANCELLED),
        }
    }
}

impl std::error::Error for WriteError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            WriteError::Io(e) => Some(e.as_ref()),
            _ => None,
        }
    }
}
