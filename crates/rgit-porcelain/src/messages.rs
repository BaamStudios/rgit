// SPDX-License-Identifier: MIT
//! The texts of the messages this crate returns, as git words them
//! (CLEANROOM.md: messages live with the code that raises them).

/// Why a gentle setup passes over a repository it cannot handle:
/// `ignoring git dir '<dir>': <reason>`.
pub fn ignoring_git_dir(dir: &str, reason: &str) -> String {
    format!("ignoring git dir '{dir}': {reason}")
}

/// Messages of `describe`.
pub mod describe {
    /// There is no reference that could name a commit.
    pub const NO_NAMES: &str = "No names found, cannot describe anything.";

    /// `--exact-match` and the commit has no name.
    pub fn no_exact_match(hex: &str) -> String {
        format!("no tag exactly matches '{hex}'")
    }

    /// Only lightweight tags could describe the commit, and `--tags` was
    /// not given.
    pub fn no_annotated_tags(hex: &str) -> String {
        format!(
            "No annotated tags can describe '{hex}'.\nHowever, there were unannotated tags: try --tags."
        )
    }

    /// No name can describe the commit.
    pub fn no_tags(hex: &str) -> String {
        format!("No tags can describe '{hex}'.\nTry --always, or create some tags.")
    }

    /// An annotated tag whose own name differs from its reference.
    pub fn externally_known(path: &str, tag: &str) -> String {
        format!("tag '{path}' is externally known as '{tag}'")
    }
}

/// Messages of `blame`.
pub mod blame {
    /// The file to blame is not in the commit `rev`.
    pub fn no_such_path_in(path: &str, rev: &str) -> String {
        format!("no such path {path} in {rev}")
    }

    /// A line range that starts after the end of the file.
    pub fn only_lines(path: &str, n: usize) -> String {
        let unit = if n == 1 { "line" } else { "lines" };
        format!("file {path} has only {n} {unit}")
    }
}

/// A `reference-transaction` hook refused the `prepared` phase.
pub fn transaction_aborted_by_hook(state: &str) -> String {
    format!("in '{state}' phase, update aborted by the reference-transaction hook")
}

/// Messages of the worktree helpers ([`crate::worktrees`]).
pub mod worktree {
    // Prune reasons (`prune -v`, `list -v`).
    pub const PRUNE_NOT_DIR: &str = "not a valid directory";
    pub const PRUNE_NO_GITDIR: &str = "gitdir file does not exist";
    pub const PRUNE_UNREADABLE_GITDIR: &str = "unable to read gitdir file";
    pub const PRUNE_INVALID_GITDIR: &str = "invalid gitdir file";
    pub const PRUNE_NONEXISTENT: &str = "gitdir file points to non-existent location";

    /// A branch another worktree has checked out.
    pub fn already_used_by(branch: &str, path: &str) -> String {
        format!("'{branch}' is already used by worktree at '{path}'")
    }
}

/// Messages of the branch operations ([`crate::branch`]).
pub mod branch {
    pub fn already_exists(name: &str) -> String {
        format!("a branch named '{name}' already exists")
    }
    pub fn not_valid_branch_name(name: &str) -> String {
        format!("'{name}' is not a valid branch name")
    }
    pub fn not_found(name: &str) -> String {
        format!("branch '{name}' not found")
    }
    pub fn cannot_delete_checked_out(name: &str, path: &str) -> String {
        format!("cannot delete branch '{name}' used by worktree at '{path}'")
    }
    /// The branch a bisection in this worktree started from.
    pub fn cannot_delete_for_bisect(name: &str, path: &str) -> String {
        format!("cannot delete branch '{name}' used by worktree at '{path}' for bisect")
    }
    pub fn reset_to(start: &str) -> String {
        format!("branch: Reset to {start}")
    }
    pub fn created_from(start: &str) -> String {
        format!("branch: Created from {start}")
    }
    pub fn not_fully_merged(name: &str) -> String {
        format!("the branch '{name}' is not fully merged")
    }
    pub fn no_branch_named(name: &str) -> String {
        format!("no branch named '{name}'")
    }
    pub fn no_commit_on_branch(name: &str) -> String {
        format!("no commit on branch '{name}' yet")
    }
    pub fn cannot_force_update_checked_out(name: &str, path: &str) -> String {
        format!("cannot force update the branch '{name}' used by worktree at '{path}'")
    }
    pub fn renamed_reflog(old: &str, new: &str) -> String {
        format!("Branch: renamed {old} to {new}")
    }
    pub fn copied_reflog(old: &str, new: &str) -> String {
        format!("Branch: copied {old} to {new}")
    }
    pub fn being_rebased(refname: &str, path: &str) -> String {
        format!("branch {refname} is being rebased at {path}")
    }
    pub fn being_bisected(refname: &str, path: &str) -> String {
        format!("branch {refname} is being bisected at {path}")
    }
    pub fn reflog_is_symlink(refname: &str) -> String {
        format!("reflog for {refname} is a symlink")
    }
    pub const RENAME_FAILED: &str = "branch rename failed";
    pub const COPY_FAILED: &str = "branch copy failed";
    /// A linked worktree whose `HEAD` could not follow a renamed branch.
    pub fn head_of_worktree_not_updated(path: &str) -> String {
        format!("HEAD of working tree {path} is not updated")
    }
    pub fn renamed_head_not_updated(new: &str) -> String {
        format!("branch renamed to {new}, but HEAD is not updated")
    }
    pub const MULTIPLE_REFS_REBASE: &str = "cannot inherit upstream tracking configuration of multiple refs when rebasing is requested";
}

/// Messages of switching branches ([`crate::switch`]).
pub mod switch {
    pub fn reflog_moving(from: &str, to: &str) -> String {
        format!("checkout: moving from {from} to {to}")
    }
    /// `switch` while an operation is in progress: `what` is "while merging"
    /// and the like, `command` the command whose `--quit` ends it.
    pub fn cannot_switch_in_progress(what: &str, command: &str) -> String {
        format!(
            "cannot switch branch {what}\n\
             Consider \"git {command} --quit\" or \"git worktree add\"."
        )
    }
    pub const SWITCHING_WHILE_BISECTING: &str = "you are switching branch while bisecting";
}

/// Messages of the reference store settings ([`crate::ref_update`]).
pub mod refs {
    /// `reftable.blockSize` above the largest block the format can describe.
    pub const REFTABLE_BLOCK_SIZE_TOO_LARGE: &str = "reftable block size cannot exceed 16MB";
    /// `reftable.restartInterval` above 65535 (git's wording names the block
    /// size here as well).
    pub const REFTABLE_RESTART_INTERVAL_TOO_LARGE: &str = "reftable block size cannot exceed 65535";
}
