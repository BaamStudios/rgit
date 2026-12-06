// SPDX-License-Identifier: MIT
//! Messages, usage lines and option help of `git apply` (CLEANROOM.md:
//! user-visible strings are reproduced verbatim and collected here; they
//! were taken from the reference git's output).

pub const USAGE: &[&str] = &["git apply [<options>] [<patch>...]"];

pub const HELP_EXCLUDE: &str = "don't apply changes matching the given path";
pub const HELP_INCLUDE: &str = "apply changes matching the given path";
pub const HELP_P: &str = "remove <num> leading slashes from traditional diff paths";
pub const HELP_NO_ADD: &str = "ignore additions made by the patch";
pub const HELP_ADD: &str = "opposite of --no-add";
pub const HELP_STAT: &str = "instead of applying the patch, output diffstat for the input";
pub const HELP_NUMSTAT: &str = "show number of added and deleted lines in decimal notation";
pub const HELP_SUMMARY: &str = "instead of applying the patch, output a summary for the input";
pub const HELP_CHECK: &str = "instead of applying the patch, see if the patch is applicable";
pub const HELP_INDEX: &str = "make sure the patch is applicable to the current index";
pub const HELP_ITA: &str = "mark new files with `git add --intent-to-add`";
pub const HELP_CACHED: &str = "apply a patch without touching the working tree";
pub const HELP_UNSAFE: &str = "accept a patch that touches outside the working area";
pub const HELP_APPLY: &str = "also apply the patch (use with --stat/--summary/--check)";
pub const HELP_3WAY: &str = "attempt three-way merge, fall back on normal patch if that fails";
pub const HELP_OURS: &str = "for conflicts, use our version";
pub const HELP_THEIRS: &str = "for conflicts, use their version";
pub const HELP_UNION: &str = "for conflicts, use a union version";
pub const HELP_FAKE_ANCESTOR: &str = "build a temporary index based on embedded index information";
pub const HELP_Z: &str = "paths are separated with NUL character";
pub const HELP_C: &str = "ensure at least <n> lines of context match";
pub const HELP_WHITESPACE: &str = "detect new or modified lines that have whitespace errors";
pub const HELP_IGNORE_WS: &str = "ignore changes in whitespace when finding context";
pub const HELP_REVERSE: &str = "apply the patch in reverse";
pub const HELP_UNIDIFF_ZERO: &str = "don't expect at least one line of context";
pub const HELP_REJECT: &str = "leave the rejected hunks in corresponding *.rej files";
pub const HELP_OVERLAP: &str = "allow overlapping hunks";
pub const HELP_VERBOSE: &str = "be more verbose";
pub const HELP_QUIET: &str = "be more quiet";
pub const HELP_INACCURATE_EOF: &str =
    "tolerate incorrectly detected missing new-line at the end of file";
pub const HELP_RECOUNT: &str = "do not trust the line counts in the hunk headers";
pub const HELP_DIRECTORY: &str = "prepend <root> to all filenames";
pub const HELP_ALLOW_EMPTY: &str = "don't return error for empty patches";

pub const OURS_NEEDS_3WAY: &str = "--ours, --theirs, and --union require --3way";

pub fn outside_repository(option: &str) -> String {
    format!("'{option}' outside a repository")
}

pub fn bad_p_value(arg: &str) -> String {
    format!("option -p expects a non-negative integer, got '{arg}'")
}

pub fn bad_directory(arg: &str) -> String {
    format!("unable to normalize directory: '{arg}'")
}

pub fn bad_whitespace(arg: &str) -> String {
    format!("unrecognized whitespace option '{arg}'")
}

pub fn cannot_open(name: &str, err: &str) -> String {
    format!("can't open patch '{name}': {err}")
}

pub fn bad_ignore_whitespace(arg: &str) -> String {
    format!("unrecognized whitespace ignore option '{arg}'")
}

pub use rgit_porcelain::messages::apply::REJECT_AND_3WAY;
