// SPDX-License-Identifier: MIT
//! Messages of `git fsck` (CLEANROOM.md: user-visible strings are
//! reproduced verbatim from the git binary's output and collected here).
//! The command line formats its lines from these texts and the values of
//! the events of [`super::Event`].

pub fn finding(level: &str, kind: &str, oid: &str, text: &str) -> String {
    format!("{level} in {kind} {oid}: {text}")
}

pub fn broken_links(kind: &str, oid: &str) -> String {
    format!("error in {kind} {oid}: broken links")
}

pub fn invalid_parameter(arg: &str) -> String {
    format!("invalid parameter: expected sha1, got '{arg}'")
}

pub fn invalid_sha1_pointer(name: &str, oid: &str) -> String {
    format!("{name}: invalid sha1 pointer {oid}")
}

pub fn invalid_reflog_entry(name: &str, oid: &str) -> String {
    format!("{name}: invalid reflog entry {oid}")
}

pub fn not_a_commit(name: &str) -> String {
    format!("{name}: not a commit")
}

pub fn invalid_cache_tree(oid: &str, index: &str) -> String {
    format!("{oid}: invalid sha1 pointer in cache-tree of {index}")
}

pub fn object_corrupt(oid: &str, path: &str) -> String {
    format!("{oid}: object corrupt or missing: {path}")
}

pub fn unable_to_unpack_header(path: &str) -> String {
    format!("unable to unpack header of {path}")
}

pub fn unable_to_unpack_contents(path: &str) -> String {
    format!("unable to unpack contents of {path}")
}

pub fn unable_to_parse_type(found: &str, path: &str) -> String {
    format!("unable to parse type from header '{found}' of {path}")
}

pub fn missing(kind: &str, oid: &str) -> String {
    format!("missing {kind} {oid}")
}

pub fn broken_link(from_kind: &str, from: &str, to_kind: &str, to: &str) -> String {
    format!("broken link from {from_kind:>7} {from}\n              to {to_kind:>7} {to}")
}

pub fn dangling(kind: &str, oid: &str) -> String {
    format!("dangling {kind} {oid}")
}

pub fn unreachable(kind: &str, oid: &str) -> String {
    format!("unreachable {kind} {oid}")
}

pub fn root(oid: &str) -> String {
    format!("root {oid}")
}

pub fn tagged(kind: &str, target: &str, name: &str, tag: &str) -> String {
    format!("tagged {kind} {target} ({name}) in {tag}")
}

pub fn checking(what: &str) -> String {
    format!("Checking {what}")
}

pub fn checking_connectivity(n: usize) -> String {
    format!("Checking connectivity ({n} objects)")
}

pub const NO_DEFAULT_REFERENCES: &str = "notice: No default references";
pub const CHECKING_OBJECT_DIRECTORY: &str = "Checking object directory";
pub const CHECKING_OBJECT_DIRECTORIES: &str = "Checking object directories";
/// git: progress meter over the packed objects.
pub const CHECKING_OBJECTS: &str = "Checking objects";
pub const CHECKING_REFS_CONSISTENCY: &str = "Checking references consistency";
pub const CHECKING_REF_DATABASE: &str = "Checking ref database";

pub fn could_not_create_lost_found(path: &str) -> String {
    format!("could not create lost-found file {path}")
}

pub const GITATTRIBUTES_LINE_LENGTH: &str = ".gitattributes has too long lines to parse";
pub const GITATTRIBUTES_LARGE: &str = ".gitattributes too large to parse";
pub const GITATTRIBUTES_BLOB: &str = "non-blob found at .gitattributes";
pub const GITMODULES_BLOB: &str = "non-blob found at .gitmodules";

/// Detail of `badRefOid`.
pub fn bad_ref_oid(oid: &str) -> String {
    format!("points to invalid object ID '{oid}'")
}

/// Detail of `badHeadTarget`.
pub fn bad_head_target(target: &str) -> String {
    format!("HEAD points to non-branch '{target}'")
}

/// Detail of `refMissingNewline`.
pub const REF_MISSING_NEWLINE: &str = "misses LF at the end";

/// Detail of `trailingRefContent`.
pub fn trailing_ref_content(rest: &str) -> String {
    format!("has trailing garbage: '{rest}'")
}

pub fn ref_finding(level: &str, name: &str, text: &str) -> String {
    format!("{level}: {name}: {text}")
}

pub fn packed_hash_mismatch(oid: &str, pack: &str, offset: u64) -> String {
    format!("{oid}: hash mismatch at offset {offset} in {pack}")
}

pub fn could_not_open_skiplist(path: &str) -> String {
    format!("could not open object name list: {path}")
}

pub fn missing_config_value(name: &str) -> String {
    format!("missing value for '{name}'")
}

pub fn unable_to_parse_config(name: &str) -> String {
    format!("unable to parse '{name}' from command-line config")
}

pub fn type_mismatch(oid: &str, is: &str, not: &str) -> String {
    format!("object {oid} is a {is}, not a {not}")
}

pub fn invalid_rev_index(pack: &str) -> String {
    format!("invalid rev-index for pack '{pack}'")
}

pub fn unable_to_load_rev_index(pack: &str) -> String {
    format!("unable to load rev-index for pack '{pack}'")
}

pub fn bitmap_invalid_checksum(path: &str) -> String {
    format!("bitmap file '{path}' has invalid checksum")
}
