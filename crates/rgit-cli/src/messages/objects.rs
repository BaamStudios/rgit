// SPDX-License-Identifier: MIT
//! Messages about objects and object names, shared by the plumbing
//! commands (CLEANROOM.md: user-visible
//! strings are reproduced verbatim and collected here).

pub fn not_valid_object_name(name: &str) -> String {
    format!("Not a valid object name {name}")
}

pub fn invalid_object_type(name: &str) -> String {
    format!("invalid object type \"{name}\"")
}

pub fn loose_object_corrupt(oid: &str, path: &str) -> String {
    format!("loose object {oid} (stored in {path}) is corrupt")
}

pub fn could_not_read_from_stdin(err: &str) -> String {
    format!("could not read from stdin: {err}")
}

/// A tree nested deeper than `core.maxTreeDepth`.
pub const TREE_DEPTH_EXCEEDED: &str = "exceeded maximum allowed tree depth";

pub fn failed_to_unpack_tree(oid: &str) -> String {
    format!("failed to unpack tree object {oid}")
}

/// The lines (to be printed after `error: `, joined into one string with
/// `\nerror: `) for a blob of the work tree file `path` that the object
/// database refused: its own lines, then `<path>: failed to insert into
/// database`.
pub fn insert_failure(err: &rgit_odb::Error, path: &str) -> String {
    rgit_porcelain::add::insert_failure(err, path)
}
