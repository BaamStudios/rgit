// SPDX-License-Identifier: MIT
//! The texts of [`Error`](crate::Error). Where git has a message for a
//! situation it is used verbatim (taken from the crate that already
//! carries it where possible), so a command line client can print it
//! after `fatal: `.

use bstr::BStr;
use rgit_hash::ObjectId;

/// An operation that needs a work tree in a bare repository.
pub fn must_be_run_in_work_tree() -> String {
    rgit_repo::Error::NoWorkTree.to_string()
}

/// A revision expression that names nothing.
pub fn bad_revision(spec: &[u8]) -> String {
    format!("bad revision '{}'", BStr::new(spec))
}

/// A reference name the rules of `git check-ref-format` reject.
pub fn invalid_ref_name(name: &[u8]) -> String {
    format!("'{}' is not a valid ref name", BStr::new(name))
}

/// An object that is referenced but missing.
pub fn unable_to_read(id: &ObjectId) -> String {
    format!("unable to read {id}")
}

/// A name that is not a valid attribute name (`git check-attr`).
pub fn invalid_attribute(name: &[u8]) -> String {
    format!("{}: not a valid attribute name", BStr::new(name))
}

/// The library's own text (git has no such situation).
pub fn unsupported(feature: &str, detail: &str) -> String {
    format!("not supported by the rgit library yet: {feature} ({detail})")
}

/// The library's own text (git is interrupted by a signal instead).
pub const CANCELLED: &str = "the operation was cancelled";

/// A commit that cannot be parsed.
pub fn bad_commit(id: &ObjectId) -> String {
    format!("could not parse commit {id}")
}

/// An object of another type where a commit, tree or blob is needed.
pub fn not_a(id: &ObjectId, kind: &str) -> String {
    format!("object {id} is not a {kind}")
}

/// A tree that cannot be parsed.
pub fn bad_tree(id: &ObjectId) -> String {
    format!("corrupt tree {id}")
}

/// `git config --global` without a home directory.
pub const HOME_NOT_SET: &str = "$HOME not set";

/// `git config --worktree` in a repository with linked work trees but
/// without `extensions.worktreeConfig`.
pub const WORKTREE_MULTIPLE: &str = "--worktree cannot be used with multiple working trees unless the config\nextension worktreeConfig is enabled. Please read \"CONFIGURATION FILE\"\nsection in \"git help worktree\" for details";

/// The library's own text: a configuration scope that has no file.
pub fn not_a_config_file(scope: &str) -> String {
    format!("the {scope} configuration is not a file that can be changed")
}

/// A tag that cannot be parsed.
pub fn bad_tag(id: &ObjectId) -> String {
    format!("could not parse tag {id}")
}

/// The directory given to `git init` cannot be created.
pub fn cannot_mkdir(dir: &std::path::Path, reason: &str) -> String {
    format!("cannot mkdir {}: {reason}", dir.display())
}

/// A revision that must name a commit (a start point, a commit to
/// switch to) names another kind of object.
pub fn not_a_commit(spec: &bstr::BStr) -> String {
    format!("'{spec}' is not a commit")
}

/// The library's own text: a hook refused (git prints only the hook's
/// output and exits with 1).
pub fn hook_failed(hook: &str, code: i32) -> String {
    format!("the {hook} hook failed (exit code {code})")
}

/// `git commit` with nothing staged.
pub const NOTHING_TO_COMMIT: &str = "nothing to commit";

/// `git commit` with an index that has conflicts.
pub const UNMERGED_FILES: &str = "Committing is not possible because you have unmerged files.";

/// `git commit` whose message is empty after the cleanup.
pub const EMPTY_MESSAGE: &str = "Aborting commit due to empty commit message.";

/// `git reset --soft`/`--hard` with paths.
pub fn reset_with_paths(mode: &str) -> String {
    format!("Cannot do {mode} reset with paths.")
}

/// `git reset --soft` while a merge is going on.
pub const SOFT_RESET_IN_MERGE: &str = "Cannot do a soft reset in the middle of a merge.";

/// `git restore` (or `checkout`) of a conflicted path from the index.
pub fn path_unmerged(path: &[u8]) -> String {
    format!("path '{}' is unmerged", BStr::new(path))
}

/// `git rm` of a directory without `-r`.
pub fn not_removing_recursively(path: &[u8]) -> String {
    format!("not removing '{}' recursively without -r", BStr::new(path))
}

/// `git restore` without `--worktree` and `--staged`... (both off).
pub const RESTORE_NOTHING: &str = "you must specify path(s) to restore";

/// `git commit --amend` on an unborn branch.
pub const NOTHING_TO_AMEND: &str = "You have nothing to amend.";
