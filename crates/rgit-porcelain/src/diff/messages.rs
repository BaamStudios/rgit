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

/// A setting with a value git does not know (`error:` before the fatal
/// [`unable_to_parse`]).
pub fn unknown_config_value(key: &str, value: &str) -> String {
    format!("unknown value for config '{key}': {value}")
}

/// A setting whose value cannot be used, naming where it was set.
pub fn unable_to_parse(key: &str, e: &rgit_config::Entry) -> String {
    match &e.source.origin {
        rgit_config::Origin::File(p) => format!(
            "bad config variable '{key}' in file '{}' at line {}",
            p.display(),
            e.line
        ),
        rgit_config::Origin::CommandLine => {
            format!("unable to parse '{key}' from command-line config")
        }
        o => format!("unable to parse '{key}' from {}", o.describe()),
    }
}

/// A hunk-header pattern (`diff.<driver>.xfuncname`) that does not
/// compile.
pub fn invalid_funcname_regex(pattern: &str) -> String {
    format!("Invalid regexp to look for hunk header: {pattern}")
}

/// The last line of a hunk-header pattern is negated.
pub fn last_negated(pattern: &str) -> String {
    format!("Last expression must not be negated: {pattern}")
}

/// A word regex (`diff.wordRegex`, `--word-diff-regex`) that does not
/// compile.
pub fn invalid_word_regex(pattern: &str) -> String {
    format!("invalid regular expression: {pattern}")
}

/// A textconv program failed.
pub const UNABLE_TO_READ_FILES: &str = "unable to read files to diff";

/// The `--stat` count of a binary file: `Bin <old> -> <new> bytes`.
pub fn binary_stat(old: usize, new: usize) -> String {
    format!("Bin {old} -> {new} bytes")
}

/// The `--stat` count of an unmerged path.
pub const UNMERGED_STAT: &str = "Unmerged";

/// A `--dirstat` parameter git does not know (the line of the error).
pub fn dirstat_unknown(param: &str) -> String {
    format!("  Unknown dirstat parameter '{param}'\n")
}

/// A `--dirstat` cut-off that is not a percentage.
pub fn dirstat_bad_percentage(param: &str) -> String {
    format!("  Failed to parse dirstat cut-off percentage '{param}'\n")
}

/// A pickaxe pattern that does not compile.
pub fn invalid_regex(reason: &str) -> String {
    format!("invalid regex: {reason}")
}

/// `-G`, `-S` and `--find-object` together.
pub const PICKAXE_EXCLUSIVE: &str =
    "options '-G', '-S', and '--find-object' cannot be used together";

/// `--pickaxe-all` with `--find-object`.
pub const PICKAXE_ALL_WITH_FIND_OBJECT: &str = "options '--pickaxe-all' and '--find-object' cannot be used together, use '--pickaxe-all' with '-G' and '-S'";

/// A letter of `--diff-filter` git does not know.
pub fn unknown_change_class(c: char, value: &str) -> String {
    format!("unknown change class '{c}' in --diff-filter={value}")
}

/// The order file cannot be read.
pub fn orderfile_failed(path: &str, reason: &str) -> String {
    format!("failed to read orderfile '{path}': {reason}")
}

/// `core.whitespace` (or the attribute) asks for two rules that exclude
/// each other.
pub const WS_RULE_CONFLICT: &str = "cannot enforce both tab-in-indent and indent-with-non-tab";

/// A `--color-moved` / `diff.colorMoved` value git does not know.
pub const COLOR_MOVED_MUST_BE: &str = "color moved setting must be one of 'no', 'default', 'blocks', 'zebra', 'dimmed-zebra', 'plain'";

/// A `--color-moved-ws` / `diff.colorMovedWS` word git does not know.
#[must_use]
pub fn unknown_color_moved_ws(mode: &str) -> String {
    format!(
        "unknown color-moved-ws mode '{mode}', possible values are 'ignore-space-change', 'ignore-space-at-eol', 'ignore-all-space', 'allow-indentation-change'"
    )
}

/// `allow-indentation-change` with another `--color-moved-ws` mode.
pub const COLOR_MOVED_WS_INDENT_COMBINED: &str =
    "color-moved-ws: allow-indentation-change cannot be combined with other whitespace modes";

/// An external diff program died or failed.
#[must_use]
pub fn external_diff_died(path: &str) -> String {
    format!("external diff died, stopping at {path}")
}
