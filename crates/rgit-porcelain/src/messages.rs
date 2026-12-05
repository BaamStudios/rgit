// SPDX-License-Identifier: MIT
//! The texts of the messages this crate returns, as git words them
//! (CLEANROOM.md: messages live with the code that raises them).

/// Why a gentle setup passes over a repository it cannot handle:
/// `ignoring git dir '<dir>': <reason>`.
pub fn ignoring_git_dir(dir: &str, reason: &str) -> String {
    format!("ignoring git dir '{dir}': {reason}")
}

/// Messages of `describe`.
pub mod describe {
    /// There is no reference that could name a commit.
    pub const NO_NAMES: &str = "No names found, cannot describe anything.";

    /// `--exact-match` and the commit has no name.
    pub fn no_exact_match(hex: &str) -> String {
        format!("no tag exactly matches '{hex}'")
    }

    /// Only lightweight tags could describe the commit, and `--tags` was
    /// not given.
    pub fn no_annotated_tags(hex: &str) -> String {
        format!(
            "No annotated tags can describe '{hex}'.\nHowever, there were unannotated tags: try --tags."
        )
    }

    /// No name can describe the commit.
    pub fn no_tags(hex: &str) -> String {
        format!("No tags can describe '{hex}'.\nTry --always, or create some tags.")
    }

    /// An annotated tag whose own name differs from its reference.
    pub fn externally_known(path: &str, tag: &str) -> String {
        format!("tag '{path}' is externally known as '{tag}'")
    }
}

/// Messages of `blame`.
pub mod blame {
    /// The file to blame is not in the commit `rev`.
    pub fn no_such_path_in(path: &str, rev: &str) -> String {
        format!("no such path {path} in {rev}")
    }

    /// A line range that starts after the end of the file.
    pub fn only_lines(path: &str, n: usize) -> String {
        let unit = if n == 1 { "line" } else { "lines" };
        format!("file {path} has only {n} {unit}")
    }
}
