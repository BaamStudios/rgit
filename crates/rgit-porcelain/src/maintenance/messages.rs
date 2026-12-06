// SPDX-License-Identifier: MIT
//! The texts of the messages of the maintenance operations, as git words
//! them (CLEANROOM.md: messages live with the code that raises them).

/// A file in the object directory that does not belong there.
pub fn garbage(path: &str) -> String {
    format!("garbage found: {path}")
}
/// A pack index without its pack.
pub const NO_PACK: &str = "no corresponding .pack";
/// A pack without its index.
pub const NO_IDX: &str = "no corresponding .idx";
/// Another file of a pack without the pack and its index.
pub const NO_IDX_OR_PACK: &str = "no corresponding .idx or .pack";

/// An object that cannot be parsed.
pub fn bad_object(name: &str) -> String {
    format!("bad object {name}")
}

/// An object that cannot be read.
pub fn unable_to_read(hex: &str) -> String {
    format!("unable to read {hex}")
}

/// A tree that cannot be read.
pub fn unable_to_read_tree(hex: &str) -> String {
    format!("unable to read tree ({hex})")
}

/// A parent of a commit that cannot be read.
pub fn could_not_read(hex: &str) -> String {
    format!("Could not read {hex}")
}

/// The walk stopped at a commit whose parents cannot be read.
pub fn failed_to_traverse(hex: &str) -> String {
    format!("Failed to traverse parents of commit {hex}")
}

/// `pack.compression` / `core.compression` out of range.
pub fn bad_compression(level: i64) -> String {
    format!("bad pack compression level {level}")
}

/// A file of a new pack that cannot be written.
pub fn cannot_write(path: &str, err: &str) -> String {
    format!("unable to write {path}: {err}")
}

/// `pack-objects --cruft`: a pack name in the input that does not exist.
pub fn could_not_find_pack(name: &str) -> String {
    format!("could not find pack '{name}'")
}

/// A starting point of the walk that cannot be used.
pub fn unable_to_parse(name: &str) -> String {
    format!("unable to parse object: {name}")
}

/// The operation was cancelled through its token.
pub const CANCELLED: &str = "operation cancelled";

/// A line of `objects/info/packs` that is not understood.
pub fn info_packs_unrecognized(line: &str) -> String {
    format!("unrecognized: {line}")
}

/// A reflog names objects that are gone.
pub fn reflog_references_pruned(name: &str) -> String {
    format!("reflog of '{name}' references pruned commits")
}

/// A bitmap cannot be written: the pack does not have every object its
/// objects refer to.
pub fn bitmap_no_closure(id: &str) -> String {
    format!(
        "Failed to write bitmap index. Packfile doesn't have full closure (object {id} is missing)"
    )
}

/// A bitmap could not be written.
pub const FAILED_TO_WRITE_BITMAP: &str = "failed to write bitmap index";

/// A `gc.*` expiry setting that does not parse.
pub fn invalid_config(key: &str, value: &str) -> String {
    format!("Invalid {key}: '{value}'")
}

/// The progress meters of `multi-pack-index expire`.
pub const PROGRESS_COUNTING_REFERENCED: &str = "Counting referenced objects";
pub const PROGRESS_FINDING_UNREFERENCED: &str = "Finding and deleting unreferenced packfiles";

/// `gc.recentObjectsHook` failed (the short form `pack-objects` and
/// `prune` report).
pub const HOOK_FAILED: &str = "unable to enumerate additional recent objects";

/// `gc.recentObjectsHook` command `cmd` failed.
pub fn hook_failed(cmd: &str) -> String {
    format!("unable to enumerate additional recent objects: '{cmd}' failed")
}

/// A line of `gc.recentObjectsHook` that is no object id.
pub fn hook_bad_line(line: &str) -> String {
    format!("invalid extra cruft tip: '{line}'")
}

/// `--filter-to` without `--filter`.
pub const REPACK_FILTER_TO_NEEDS_FILTER: &str =
    "option '--filter-to' can only be used along with '--filter'";

/// `--geometric` with `-a`, `-A` or `--cruft`.
pub const REPACK_GEOMETRIC_AND_ALL: &str =
    "options '--geometric' and '-A/-a' cannot be used together";

/// `maintenance.strategy` with an unknown value.
pub fn unknown_strategy(name: &str) -> String {
    format!("unknown maintenance strategy: '{name}'")
}
