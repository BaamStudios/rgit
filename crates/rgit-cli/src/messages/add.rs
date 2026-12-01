// SPDX-License-Identifier: MIT
//! Messages, usage lines and option help of `git add` (CLEANROOM.md:
//! user-visible strings are reproduced verbatim and collected here).

pub const USAGE: &[&str] = &["git add [<options>] [--] <pathspec>..."];

pub const HELP_DRY_RUN: &str = "dry run";
pub const HELP_VERBOSE: &str = "be verbose";
pub const HELP_FORCE: &str = "allow adding otherwise ignored files";
pub const HELP_UPDATE: &str = "update tracked files";
pub const HELP_RENORMALIZE: &str = "renormalize EOL of tracked files (implies -u)";
pub const HELP_ALL: &str = "add changes from all tracked and untracked files";
pub const HELP_IGNORE_REMOVAL: &str = "ignore paths removed in the working tree (same as --no-all)";

pub fn unable_to_stat(path: &str, err: &str) -> String {
    format!("unable to stat '{path}': {err}")
}
pub const HELP_INTERACTIVE: &str = "interactive picking";
pub const HELP_PATCH: &str = "select hunks interactively";
pub const HELP_AUTO_ADVANCE: &str =
    "auto advance to the next file when selecting hunks interactively";
pub const HELP_UNIFIED: &str = "generate diffs with <n> lines context";
pub const HELP_INTER_HUNK: &str =
    "show context between diff hunks up to the specified number of lines";
pub const HELP_EDIT: &str = "edit current diff and apply";
pub const INTERACTIVE: &str = "--interactive/--patch";
pub const DRY_RUN_WITH_PATCH: &str =
    "options '--dry-run' and '--interactive/--patch' cannot be used together";
pub const FROM_FILE_WITH_PATCH: &str =
    "options '--pathspec-from-file' and '--interactive/--patch' cannot be used together";
pub const FROM_FILE_WITH_EDIT: &str =
    "options '--pathspec-from-file' and '--edit' cannot be used together";

pub const NOTHING_SPECIFIED: &str = "Nothing specified, nothing added.";
/// Advice `addEmptyPathspec`.
pub const HINT_ADD_DOT: &str = "Maybe you wanted to say 'git add .'?";
pub const IGNORED_HEADER: &str = "The following paths are ignored by one of your .gitignore files:";
/// Advice `addIgnoredFile`.
pub const IGNORED_HINT: &str = "Use -f if you really want to add them.";
pub const UPDATE_AND_ALL: &str = "options '-u/--update' and '-A/--all' cannot be used together";

#[must_use]
pub fn add(path: &str) -> String {
    format!("add '{path}'")
}

#[must_use]
pub fn remove(path: &str) -> String {
    format!("remove '{path}'")
}

pub const HELP_RESOLVED: &str = "add conflict-resolved tracked files";
/// `--resolved` with paths that still have conflict markers; the paths
/// follow, one per line after a tab.
pub const STILL_HAVE_MARKERS: &str = "the following paths still have conflict markers:";

/// `options 'a' and 'b' cannot be used together`, or for three
/// `options 'a', 'b', and 'c' cannot be used together`.
pub fn incompatible(opts: &[&str]) -> String {
    match opts {
        [a, b] => format!("options '{a}' and '{b}' cannot be used together"),
        [a, b, c] => format!("options '{a}', '{b}', and '{c}' cannot be used together"),
        _ => opts.join(" "),
    }
}

pub const HELP_INTENT_TO_ADD: &str = "record only the fact that the path will be added later";
pub const HELP_IGNORE_ERRORS: &str = "just skip files which cannot be added because of errors";
pub const HELP_IGNORE_MISSING: &str = "check if - even missing - files are ignored in dry run";
pub const HELP_REFRESH: &str = "don't add, only refresh the index";
pub const HELP_SPARSE: &str = "allow updating entries outside of the sparse-checkout cone";
pub const HELP_CHMOD: &str = "override the executable bit of the listed files";
pub const HELP_PATHSPEC_FROM_FILE: &str = "read pathspec from file";
pub const HELP_PATHSPEC_FILE_NUL: &str =
    "with --pathspec-from-file, pathspec elements are separated with NUL character";

pub const ADDING_FAILED: &str = "adding files failed";

pub fn invalid_path(path: &str) -> String {
    format!("invalid path '{path}'")
}

pub fn unable_to_add(path: &str) -> String {
    format!("unable to add '{path}' to index")
}
pub const UPDATING_FAILED: &str = "updating files failed";
pub const FROM_FILE_WITH_ARGS: &str =
    "'--pathspec-from-file' and pathspec arguments cannot be used together";

/// `the option '<a>' requires '<b>'`.
#[must_use]
pub fn option_requires(a: &str, b: &str) -> String {
    format!("the option '{a}' requires '{b}'")
}

#[must_use]
pub fn bad_chmod(param: &str) -> String {
    format!("--chmod param '{param}' must be either -x or +x")
}

#[must_use]
pub fn cannot_chmod(flip: char, path: &str) -> String {
    format!("cannot chmod {flip}x '{path}'")
}

#[must_use]
pub fn unable_to_index(path: &str) -> String {
    format!("unable to index file '{path}'")
}

pub const HELP_NO_WARN_EMBEDDED_REPO: &str = "warn when adding an embedded repository";

#[must_use]
pub fn embedded_repo(path: &str) -> String {
    format!("adding embedded git repository: {path}")
}

#[must_use]
pub fn embedded_repo_hint(path: &str) -> String {
    format!(
        "You've added another git repository inside your current repository.
Clones of the outer repository will not contain the contents of
the embedded repository and will not know how to obtain it.
If you meant to add a submodule, use:

\tgit submodule add <url> {path}

If you added this path by mistake, you can remove it from the
index with:

\tgit rm --cached {path}

See \"git help submodule\" for more information."
    )
}

#[must_use]
pub fn no_commit_checked_out(path: &str) -> String {
    format!("'{path}' does not have a commit checked out")
}

/// A nested repository with another object format than the repository's
/// cannot become a gitlink.
pub const DIFFERENT_HASH: &str = "cannot add a submodule of a different hash algorithm";

#[must_use]
pub fn beyond_symlink(item: &str) -> String {
    format!("pathspec '{item}' is beyond a symbolic link")
}

#[must_use]
pub fn could_not_open(path: &str, err: &str) -> String {
    format!("could not open '{path}' for reading: {err}")
}
