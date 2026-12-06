// SPDX-License-Identifier: MIT
//! Messages, usage lines and option help of `git mv` (CLEANROOM.md:
//! user-visible strings are reproduced verbatim and collected here; they
//! were taken from the reference git's output).

pub const USAGE: &[&str] = &[
    "git mv [-v] [-f] [-n] [-k] <source> <destination>",
    "git mv [-v] [-f] [-n] [-k] <source>... <destination-directory>",
];

pub const HELP_VERBOSE: &str = "be verbose";
pub const HELP_DRY_RUN: &str = "dry run";
pub const HELP_FORCE: &str = "force move/rename even if target exists";
pub const HELP_K: &str = "skip move/rename errors";
pub const HELP_SPARSE: &str = "allow updating entries outside of the sparse-checkout cone";

pub use rgit_porcelain::messages::mv::*;

#[must_use]
pub fn outside_repository(path: &str, root: &str) -> String {
    format!("'{path}' is outside repository at '{root}'")
}
