// SPDX-License-Identifier: MIT
//! Messages, usage lines and option help of `git rm` (CLEANROOM.md:
//! user-visible strings are reproduced verbatim and collected here).

pub const USAGE: &[&str] = &[
    "git rm [-f | --force] [-n] [-r] [--cached] [--ignore-unmatch]\n       [--quiet] [--pathspec-from-file=<file> [--pathspec-file-nul]]\n       [--] [<pathspec>...]",
];

pub const HELP_DRY_RUN: &str = "dry run";
pub const HELP_QUIET: &str = "do not list removed files";
pub const HELP_CACHED: &str = "only remove from the index";
pub const HELP_FORCE: &str = "override the up-to-date check";
pub const HELP_R: &str = "allow recursive removal";
pub const HELP_IGNORE_UNMATCH: &str = "exit with a zero status even if nothing matched";

pub const NO_PATHSPEC: &str = "No pathspec was given. Which files should I remove?";

#[must_use]
pub fn not_recursive(path: &str) -> String {
    format!("not removing '{path}' recursively without -r")
}

pub const GITMODULES_UNSTAGED: &str =
    "please stage your changes to .gitmodules or stash them to proceed";

/// A removed submodule has no section in `.gitmodules` (`warning:`).
#[must_use]
pub fn no_gitmodules_section(path: &str) -> String {
    format!("Could not find section in .gitmodules where path={path}")
}

/// Removing a file from the work tree failed (`fatal:`).
#[must_use]
pub fn unlink_failed(path: &str, reason: &str) -> String {
    format!("git rm: '{path}': {reason}")
}

#[must_use]
pub fn rm(path: &str) -> String {
    format!("rm '{path}'")
}

// The up-to-date check of `rm` (also done by the library).
pub use rgit_porcelain::messages::{RmProblem as Problem, rm_problem as problem};

pub const HELP_SPARSE: &str = "allow updating entries outside of the sparse-checkout cone";

/// A submodule directory that is the current directory (without `--force`).
pub fn could_not_remove(path: &str) -> String {
    format!("could not remove '{path}'")
}
