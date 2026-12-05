// SPDX-License-Identifier: MIT
//! The texts of the messages this crate returns, as git words them
//! (CLEANROOM.md: messages live with the code that raises them).

/// Why a gentle setup passes over a repository it cannot handle:
/// `ignoring git dir '<dir>': <reason>`.
pub fn ignoring_git_dir(dir: &str, reason: &str) -> String {
    format!("ignoring git dir '{dir}': {reason}")
}
