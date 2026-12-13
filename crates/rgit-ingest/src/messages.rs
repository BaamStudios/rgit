// SPDX-License-Identifier: MIT
//! Messages of the checks (CLEANROOM.md: user-visible strings are
//! reproduced verbatim and collected here). The messages of reading a pack
//! are those of `rgit_pack::index_pack::messages`.

/// `unpack-objects`: `.gitmodules` of the pack failed its checks.
pub const FSCK_ERROR_PACK: &str = "fsck error in pack objects";
/// `unpack-objects --strict`: an object refers to one of the wrong type.
pub const UNEXPECTED_TYPE: &str = "object of unexpected type";
/// The quarantine directory could not be made.
pub const CANNOT_CREATE_QUARANTINE: &str = "unable to create temporary object directory";
/// The quarantined objects could not be moved into the repository.
pub const CANNOT_MIGRATE: &str = "unable to migrate objects to permanent storage";

/// A skip list that cannot be opened.
pub fn could_not_open_skiplist(path: &str) -> String {
    format!("could not open object name list: {path}")
}

/// An entry of a pack with a type that does not exist.
pub fn bad_object_type(t: u8) -> String {
    format!("bad object type {t}")
}
