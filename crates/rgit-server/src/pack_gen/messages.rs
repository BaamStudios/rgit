// SPDX-License-Identifier: MIT
//! Messages of pack generation, word for word as git 2.56 prints them.

/// `pack.compression` / `core.compression` out of range.
pub fn bad_compression(level: i64) -> String {
    format!("bad pack compression level {level}")
}

/// A value of `uploadpack.blobPackfileUri` that is not
/// `<object-hash> <pack-hash> <uri>`.
pub fn bad_blob_packfile_uri(value: &str) -> String {
    format!("uploadpack.blobpackfileuri must be '<object-hash> <pack-hash> <uri>', not '{value}'")
}

/// A `pack.island` value that is not a regular expression.
pub fn island_regex(pattern: &str) -> String {
    format!("failed to load island regex for 'pack.island': {pattern}")
}

/// Progress meter while listing the objects to send.
pub const PROGRESS_ENUMERATING: &str = "Enumerating objects";
/// Progress meter while looking up the objects to send.
pub const PROGRESS_COUNTING: &str = "Counting objects";

/// The `Total` line of a written pack.
pub fn total(objects: usize, deltas: u32, reused: u32, reused_deltas: u32) -> String {
    total_reused(objects, deltas, reused, reused_deltas, 0, 0)
}

/// The `Total` line with the objects sent verbatim from a bitmapped pack.
pub fn total_reused(
    objects: usize,
    deltas: u32,
    reused: u32,
    reused_deltas: u32,
    pack_reused: usize,
    packs_reused: usize,
) -> String {
    format!(
        "Total {objects} (delta {deltas}), reused {reused} (delta {reused_deltas}), \
         pack-reused {pack_reused} (from {packs_reused})"
    )
}

/// A multi-pack index bitmap without the reverse index it needs.
pub const MIDX_BITMAP_NO_REVINDEX: &str = "multi-pack bitmap is missing required reverse index";

/// A pack a multi-pack index lists could not be opened.
pub fn could_not_open_pack(name: &str) -> String {
    format!("could not open pack {name}")
}
