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

/// `git restore` without `--worktree` and `--staged`... (both off).
pub const RESTORE_NOTHING: &str = "you must specify path(s) to restore";

/// `git commit --amend` on an unborn branch.
pub const NOTHING_TO_AMEND: &str = "You have nothing to amend.";

/// `git bisect` before `git bisect start`.
pub const BISECT_NEED_START: &str = "You need to start by \"git bisect start\"";

/// `git bisect <word>` with more than one revision where one is allowed.
pub fn bisect_one_argument(word: &str) -> String {
    format!("'git bisect {word}' can take only one argument.")
}

/// `git prune` in a repository whose objects must not be deleted.
pub const PRUNE_PRECIOUS: &str = "cannot prune in a precious-objects repo";

/// `git repack -d` in a repository whose objects must not be deleted.
pub const REPACK_PRECIOUS: &str = "cannot delete packs in a precious-objects repo";

/// `git gc` that leaves too many loose objects behind.
pub const GC_TOO_MANY_LOOSE: &str =
    "There are too many unreachable loose objects; run 'git prune' to remove them.";

/// `git gc` while another one holds its lock.
pub fn gc_running(host: &str, pid: u32) -> String {
    format!("gc is already running on machine '{host}' pid {pid} (use --force if not)")
}

/// `git merge` with an index that has conflicts.
pub const MERGING_UNMERGED: &str = "Merging is not possible because you have unmerged files.";

/// `git merge` that would overwrite local changes.
pub const MERGE_LOCAL_CHANGES: &str =
    "Your local changes to the following files would be overwritten by merge";

/// `git merge --no-ff` into an unborn branch.
pub const NO_FF_INTO_EMPTY_HEAD: &str =
    "Non-fast-forward commit does not make sense into an empty head";

/// The first line of `SQUASH_MSG`.
pub const SQUASHED_COMMITS: &str = "Squashed commit of the following:\n";

/// A merge, cherry-pick or revert while a merge is in progress.
pub const MERGE_IN_PROGRESS: &str = "You have not concluded your merge (MERGE_HEAD exists).";

/// A merge, cherry-pick or revert while a cherry-pick is in progress.
pub const CHERRY_PICK_IN_PROGRESS: &str = "a cherry-pick is already in progress";

/// A rebase with changes in the work tree.
pub const REBASE_UNSTAGED: &str = "cannot rebase: You have unstaged changes.";

/// Continuing a sequence with staged changes it cannot commit.
pub const STAGED_CHANGES: &str = "you have staged changes in your working tree";

/// Aborting a sequence after `HEAD` moved.
pub const HEAD_MOVED: &str = "You seem to have moved HEAD. Not rewinding, check your HEAD!";

/// A pick or revert that would overwrite local changes (`action`:
/// `cherry-pick`, `revert`).
pub fn pick_local_changes(action: &str) -> String {
    format!("your local changes would be overwritten by {action}.")
}

/// The format of `git for-each-ref` without `--format`.
pub const FOR_EACH_REF_FORMAT: &str = "%(objectname) %(objecttype)\t%(refname)";

/// `git push --atomic` to a receiver without the capability.
pub const NO_ATOMIC_PUSH: &str = "the receiving end does not support --atomic push";

/// `git push -o` to a receiver without the capability.
pub const NO_PUSH_OPTIONS: &str = "the receiving end does not support push options";

/// `git clone` into a directory that has files.
pub fn clone_destination_exists(path: &std::path::Path) -> String {
    format!(
        "destination path '{}' already exists and is not an empty directory.",
        path.display()
    )
}

/// `git rm`/`git add` about paths outside the sparse checkout, followed
/// by the paths, one per line.
pub fn outside_sparse(paths: &[bstr::BString]) -> String {
    let mut text = String::from(
        "The following paths and/or pathspecs matched paths that exist\noutside of your sparse-checkout definition, so will not be\nupdated in the index:",
    );
    for p in paths {
        text.push('\n');
        text.push_str(&String::from_utf8_lossy(p));
    }
    text
}

/// A task of the automatic maintenance was skipped: the configured
/// `gc.recentObjectsHook` would have to run, and hooks do not.
pub fn auto_task_skipped_hook(task: &str) -> String {
    format!(
        "skipping maintenance task '{task}': gc.recentObjectsHook is configured, but hooks do not run"
    )
}

/// A task of the automatic maintenance failed (git: `error: task '<task>'
/// failed`).
pub fn auto_task_failed(task: &str) -> String {
    format!("task '{task}' failed")
}

/// `git rm` of a submodule that has no name in `.gitmodules`.
pub fn no_submodule_name(path: &[u8]) -> String {
    format!("could not lookup name for submodule '{}'", BStr::new(path))
}

/// `git rm` of a submodule while `.gitmodules` has unstaged changes.
pub const GITMODULES_MODIFIED: &str =
    "please stage your changes to .gitmodules or stash them to proceed";

/// A submodule path that is a symbolic link.
pub fn submodule_path_is_symlink(path: &str) -> String {
    format!("expected submodule path '{path}' not to be a symbolic link")
}

/// A leading directory `dir` of the submodule path `path` that is a
/// symbolic link.
pub fn submodule_dir_is_symlink(dir: &str, path: &str) -> String {
    format!("expected '{dir}' in submodule path '{path}' not to be a symbolic link")
}

/// `git am` with an index that differs from `HEAD`.
pub const AM_DIRTY_INDEX: &str = "Dirty index: cannot apply patches";

/// The first line of a mail made from the commit `id` (mbox format).
pub fn mbox_from_line(id: &ObjectId) -> String {
    format!("From {} Mon Sep 17 00:00:00 2001\n", id.to_hex())
}

/// A rebase onto `<upstream>...<branch>` when the two sides do not have
/// exactly one merge base.
pub fn need_one_merge_base(name: &str) -> String {
    format!("'{name}': need exactly one merge base with branch")
}
