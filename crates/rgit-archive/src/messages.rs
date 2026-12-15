// SPDX-License-Identifier: MIT
//! User-visible messages of the archive code (CLEANROOM.md: reproduced
//! verbatim where scripts depend on them, collected here for review).

/// Channel 3 message of `upload-archive` when the archiver failed.
pub const ARCHIVER_DIED: &str = "git upload-archive: archiver died with error";

/// The archiver got a packet that is not an argument.
pub const ARGUMENT_EXPECTED: &str = "'argument' token or flush expected";

/// The client got neither `ACK` nor `NACK`.
pub const PROTOCOL_ERROR: &str = "git archive: protocol error";

/// The client got a flush (or delimiter, response-end) packet instead of
/// `ACK` or `NACK`.
pub const EXPECTED_ACK_GOT_FLUSH: &str = "git archive: expected ACK/NAK, got a flush packet";

/// The `ACK` was not followed by a flush packet.
pub const EXPECTED_FLUSH: &str = "git archive: expected a flush";

pub fn too_many_options(max: usize) -> String {
    format!("Too many options (>{max})")
}

pub fn nack(reason: &str) -> String {
    format!("git archive: NACK {reason}")
}

pub fn sent_error(msg: &str) -> String {
    format!("sent error to the client: {msg}")
}

/// A path of the archived tree that is not in the archive's reach.
pub fn pathspec_did_not_match(spec: &str) -> String {
    format!("pathspec '{spec}' did not match any files")
}

pub fn file_not_found(path: &str) -> String {
    format!("File not found: {path}")
}

pub fn not_a_regular_file(path: &str) -> String {
    format!("Not a regular file: {path}")
}

pub fn not_valid_utf8(path: &str) -> String {
    format!("path is not valid UTF-8: {path}")
}

pub fn could_not_read(id: &str) -> String {
    format!("cannot read '{id}'")
}

/// A tree nested deeper than `core.maxTreeDepth`.
pub const TREE_DEPTH_EXCEEDED: &str = "exceeded maximum allowed tree depth";

pub fn failed_to_unpack_tree(oid: &str) -> String {
    format!("failed to unpack tree object {oid}")
}

pub fn invalid_path(path: &str) -> String {
    format!("invalid path '{path}'")
}
