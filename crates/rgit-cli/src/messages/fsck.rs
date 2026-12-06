// SPDX-License-Identifier: MIT
//! Usage, option help and messages of `git fsck` (CLEANROOM.md: user-visible
//! strings are reproduced verbatim from the git binary's output and
//! collected here).

pub const USAGE: &[&str] = &[
    "git fsck [--tags] [--root] [--unreachable] [--cache] [--no-reflogs]\n         [--[no-]full] [--strict] [--verbose] [--lost-found]\n         [--[no-]dangling] [--[no-]progress] [--connectivity-only]\n         [--[no-]name-objects] [--[no-]references] [<object>...]",
];
pub const H_VERBOSE: &str = "be verbose";
pub const H_UNREACHABLE: &str = "show unreachable objects";
pub const H_DANGLING: &str = "show dangling objects";
pub const H_TAGS: &str = "report tags";
pub const H_ROOT: &str = "report root nodes";
pub const H_CACHE: &str = "make index objects head nodes";
pub const H_REFLOGS: &str = "make reflogs head nodes (default)";
pub const H_FULL: &str = "also consider packs and alternate objects";
pub const H_CONNECTIVITY: &str = "check only connectivity";
pub const H_STRICT: &str = "enable more strict checking";
pub const H_LOST_FOUND: &str = "write dangling objects in .git/lost-found";
pub const H_PROGRESS: &str = "show progress";
pub const H_NAME_OBJECTS: &str = "show verbose names for reachable objects";
pub const H_REFERENCES: &str = "check reference database consistency";

// The texts of the findings live with the checker.
pub use rgit_porcelain::fsck::messages::*;
