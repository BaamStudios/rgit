// SPDX-License-Identifier: MIT
//! The texts of the messages the diff machinery returns, as git words
//! them (CLEANROOM.md: messages live with the code that raises them).

/// A tree that cannot be read or does not parse.
pub fn could_not_read(id: &str) -> String {
    format!("unable to read tree ({id})")
}

/// A tree nested deeper than `core.maxTreeDepth`.
pub const TREE_DEPTH_EXCEEDED: &str = "exceeded maximum allowed tree depth";

/// A tree with duplicate entries compared with the index.
pub const CORRUPTED_CACHE_TREE: &str = "corrupted cache-tree has entries not present in index";

/// A blob of a file pair that is missing.
pub fn unable_to_read_blob(hex: &str) -> String {
    format!("unable to read {hex}")
}

/// A work tree file that cannot be read.
pub fn read_failed(path: &str) -> String {
    format!("cannot read '{path}'")
}

/// The line of an unmerged path in a patch (followed by the path).
pub const UNMERGED_PATH: &str = "* Unmerged path ";

/// The last line of `--stat` and `--shortstat`.
pub fn stat_summary(files: usize, insertions: usize, deletions: usize) -> String {
    let mut s = format!(" {files} file{} changed", if files == 1 { "" } else { "s" });
    if files == 0 {
        return s;
    }
    if insertions > 0 || deletions == 0 {
        s.push_str(&format!(
            ", {insertions} insertion{}(+)",
            if insertions == 1 { "" } else { "s" }
        ));
    }
    if deletions > 0 || insertions == 0 {
        s.push_str(&format!(
            ", {deletions} deletion{}(-)",
            if deletions == 1 { "" } else { "s" }
        ));
    }
    s
}
