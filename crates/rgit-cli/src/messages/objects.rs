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

/// `<path>: failed to insert into database` (after the object database's
/// own error lines, when a file of the work tree cannot be written as a
/// blob).
pub fn failed_to_insert(path: &str) -> String {
    format!("{path}: failed to insert into database")
}

/// The lines (to be printed after `error: `, joined into one string with
/// `\nerror: `) for a blob of the work tree file `path` that the object
/// database refused: its own lines, then [`failed_to_insert`].
/// A tree nested deeper than `core.maxTreeDepth`.
pub const TREE_DEPTH_EXCEEDED: &str = "exceeded maximum allowed tree depth";

pub fn failed_to_unpack_tree(oid: &str) -> String {
    format!("failed to unpack tree object {oid}")
}

pub fn insert_failure(err: &rgit_odb::Error, path: &str) -> String {
    let mut lines = err.git_lines();
    lines.push(failed_to_insert(path));
    lines.join("\nerror: ")
}
