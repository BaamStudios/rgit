// SPDX-License-Identifier: MIT

//! User-visible messages of this crate, verbatim as git prints them (see
//! CLEANROOM.md, "User-visible messages"). Callers add the `error: `
//! prefix where git prints one.

/// A merge (`-m`) with unmerged entries in the index (`fatal: `).
pub const RESOLVE_INDEX_FIRST: &str = "You need to resolve your current index first";

/// Printed by porcelain commands after the grouped refusal messages.
pub const ABORTING: &str = "Aborting";

/// The directory of a removed submodule is not empty (`warning: `).
pub fn unable_to_rmdir(path: &str, reason: &str) -> String {
    format!("unable to rmdir '{path}': {reason}")
}

/// A tree that cannot be read (`fatal: `).
pub fn failed_to_unpack(id: &str) -> String {
    format!("failed to unpack tree object {id}")
}

/// A subtree that cannot be read while reading a tree (`fatal: `).
pub fn unable_to_read_tree(id: &str) -> String {
    format!("unable to read tree ({id})")
}

/// A tree entry whose path may not be checked out (`error: `).
pub fn invalid_path(path: &str) -> String {
    format!("invalid path '{path}'")
}

/// Plumbing (`read-tree`): the index entry differs from the old and the new
/// tree.
pub fn would_overwrite(path: &str) -> String {
    format!("Entry '{path}' would be overwritten by merge. Cannot merge.")
}

/// Plumbing: the work tree file differs from its index entry.
pub fn not_uptodate_file(path: &str) -> String {
    format!("Entry '{path}' not uptodate. Cannot merge.")
}

/// Plumbing: a directory to be replaced by a file holds untracked files.
pub fn not_uptodate_dir(path: &str) -> String {
    format!("Updating '{path}' would lose untracked files in it")
}

/// Plumbing: the directory the command was started in would have to go.
pub fn cwd_removed(path: &str) -> String {
    format!("Refusing to remove '{path}' since it is the current working directory.")
}

/// Porcelain: the directory the command was started in would have to go.
pub const CWD_IN_THE_WAY: (&str, &str) =
    ("Refusing to remove the current working directory:\n", "");

/// Plumbing: an untracked file stands where a tracked one is written.
pub fn untracked_overwritten(path: &str) -> String {
    format!("Untracked working tree file '{path}' would be overwritten by merge.")
}

/// Porcelain `checkout`/`switch`: local changes (header, list, trailer).
pub const CHECKOUT_LOCAL_CHANGES: (&str, &str) = (
    "Your local changes to the following files would be overwritten by checkout:\n",
    "Please commit your changes or stash them before you switch branches.",
);

/// Porcelain `merge`: local changes.
pub const MERGE_LOCAL_CHANGES: (&str, &str) = (
    "Your local changes to the following files would be overwritten by merge:\n",
    "Please commit your changes or stash them before you merge.",
);

/// Porcelain: directories with untracked files (no trailer; git ends the
/// block with an empty line).
pub const DIRS_WITH_UNTRACKED: (&str, &str) = (
    "Updating the following directories would lose untracked files in them:\n",
    "",
);

/// Porcelain: submodules that cannot be moved (no trailer).
pub const CANNOT_UPDATE_SUBMODULE: (&str, &str) = ("Cannot update submodule:\n", "");

/// Plumbing, and failures while updating: a submodule could not be moved.
pub fn submodule_new_head(path: &str) -> String {
    format!("Submodule '{path}' cannot checkout new HEAD.")
}

/// Porcelain `checkout`: untracked files in the way.
pub const CHECKOUT_UNTRACKED_OVERWRITTEN: (&str, &str) = (
    "The following untracked working tree files would be overwritten by checkout:\n",
    "Please move or remove them before you switch branches.",
);

/// Porcelain `merge`: untracked files in the way.
pub const MERGE_UNTRACKED_OVERWRITTEN: (&str, &str) = (
    "The following untracked working tree files would be overwritten by merge:\n",
    "Please move or remove them before you merge.",
);

/// Porcelain sparse checkout warning: a modified file outside the sparse
/// patterns stays (`warning: `, then the paths).
pub const SPARSE_NOT_UPTODATE: &str =
    "The following paths are not up to date and were left despite sparse patterns:\n";

/// Porcelain sparse checkout warning: a conflicted path outside the
/// sparse patterns stays.
pub const SPARSE_UNMERGED: &str =
    "The following paths are unmerged and were left despite sparse patterns:\n";

/// Porcelain sparse checkout warning: a file in the way of a path that
/// becomes present.
pub const SPARSE_ALREADY_PRESENT: &str =
    "The following paths were already present and thus not updated despite sparse patterns:\n";

/// Printed after the sparse checkout warnings.
pub const SPARSE_AFTER_FIXING: &str =
    "After fixing the above paths, you may want to run `git sparse-checkout reapply`.";

/// Plumbing (`read-tree`) form of [`SPARSE_NOT_UPTODATE`] (`error: `).
pub fn sparse_not_uptodate(path: &str) -> String {
    format!("Path '{path}' not uptodate; will not remove from working tree.")
}

/// Plumbing form of [`SPARSE_UNMERGED`] (`error: `).
pub fn sparse_unmerged(path: &str) -> String {
    format!("Path '{path}' unmerged; will not remove from working tree.")
}

/// Plumbing form of [`SPARSE_ALREADY_PRESENT`] (`error: `).
pub fn sparse_already_present(path: &str) -> String {
    format!("Path '{path}' already present; will not overwrite with sparse update.")
}

/// Plumbing: an untracked file stands where a file of the old tree goes
/// away.
pub fn untracked_removed(path: &str) -> String {
    format!("Untracked working tree file '{path}' would be removed by merge.")
}

/// Porcelain `checkout`: untracked files that would be removed.
pub const CHECKOUT_UNTRACKED_REMOVED: (&str, &str) = (
    "The following untracked working tree files would be removed by checkout:\n",
    "Please move or remove them before you switch branches.",
);

/// Porcelain `merge`: untracked files that would be removed.
pub const MERGE_UNTRACKED_REMOVED: (&str, &str) = (
    "The following untracked working tree files would be removed by merge:\n",
    "Please move or remove them before you merge.",
);

/// `checkout-index`: the path has no index entry.
pub fn not_in_cache(path: &str) -> String {
    format!("git checkout-index: {path} is not in the cache")
}

/// `checkout-index`: the path only has conflict stages.
pub fn unmerged(path: &str) -> String {
    format!("git checkout-index: {path} is unmerged")
}

/// `checkout-index`: a different file exists and `-f` was not given.
pub fn already_exists(path: &str) -> String {
    format!("{path} already exists, no checkout")
}

/// A leading directory cannot be created because a file is there
/// (`fatal: `).
pub fn cannot_create_directory(path: &str, err: &str) -> String {
    format!("cannot create directory at '{path}': {err}")
}

/// Writing a file failed (`error: `).
pub fn unable_to_create_file(path: &str, err: &str) -> String {
    format!("unable to create file {path}: {err}")
}

/// Removing the file in the way of a checkout failed (`error: `).
pub fn unable_to_unlink_old(path: &str, err: &str) -> String {
    format!("unable to unlink old '{path}': {err}")
}

/// Creating a symbolic link failed (`error: `).
pub fn unable_to_create_symlink(path: &str, err: &str) -> String {
    format!("unable to create symlink {path}: {err}")
}

/// Removing a file failed (`warning: `).
pub fn unable_to_unlink(path: &str, err: &str) -> String {
    format!("unable to unlink '{path}': {err}")
}

/// A blob to be checked out is missing (`error: `).
pub fn unable_to_read_sha1(id: &str) -> String {
    format!("unable to read sha1 file of {id}")
}

/// A blob to be checked out at `path` is missing (`error: `).
pub fn unable_to_read_sha1_of(path: &str, id: &str) -> String {
    format!("unable to read sha1 file of {path} ({id})")
}

/// A checkout worker could not read the blob of `path` (`error: `).
pub fn cannot_read_object(id: &str, path: &str) -> String {
    format!("cannot read object {id} '{path}'")
}

/// Progress title while the work tree is updated (shown after
/// `GIT_PROGRESS_DELAY` seconds).
pub const PROGRESS_UPDATING_FILES: &str = "Updating files";

/// Progress title while `process` filters deliver the delayed paths
/// (shown after `GIT_PROGRESS_DELAY` seconds).
pub const PROGRESS_FILTERING: &str = "Filtering content";
