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

    /// `--dirty` or `--broken` given with commits to describe.
    pub fn option_and_commitishes(opt: &str) -> String {
        format!("option '{opt}' and commit-ishes cannot be used together")
    }

    /// `describe <blob>`: no commit reachable from `HEAD` holds the blob.
    pub fn blob_unreachable(hex: &str) -> String {
        format!("blob '{hex}' not reachable from HEAD")
    }

    /// `describe <blob>` without a commit on `HEAD`.
    pub fn blob_unborn(hex: &str) -> String {
        format!("cannot search for blob '{hex}' on an unborn branch")
    }

    /// `describe --contains`: no reference leads to the commit.
    pub fn cannot_describe(hex: &str) -> String {
        format!("cannot describe '{hex}'")
    }

    /// `describe <name>`: `name` is neither a commit nor a blob.
    pub fn neither_commit_nor_blob(name: &str) -> String {
        format!("{name} is neither a commit nor blob")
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

    /// Neither the index nor `HEAD` has the file to blame.
    pub fn no_such_path_in_head(path: &str) -> String {
        format!("no such path '{path}' in HEAD")
    }

    /// An ignore-revs file cannot be read.
    pub fn cannot_open_revs_file(path: &str) -> String {
        format!("could not open object name list: {path}")
    }

    /// A line of an ignore-revs file is not an object name.
    pub fn invalid_object_name(name: &str) -> String {
        format!("invalid object name: {name}")
    }

    /// `--ignore-rev` names no commit.
    pub fn cannot_find_ignored(rev: &str) -> String {
        format!("cannot find revision {rev} to ignore")
    }

    /// `--contents` with `--reverse`.
    pub const CONTENTS_AND_REVERSE: &str = "--contents and --reverse do not blend well.";

    /// `--reverse` with the same commit as start and end.
    pub fn more_than_one_to_dig(a: &str, b: &str) -> String {
        format!("More than one commit to dig up from, {a} and {b}?")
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
    /// A worktree registered twice for one path.
    pub const PRUNE_DUPLICATE: &str = "duplicate entry";
    pub const PRUNE_NO_GITDIR: &str = "gitdir file does not exist";
    pub const PRUNE_UNREADABLE_GITDIR: &str = "unable to read gitdir file";
    pub const PRUNE_INVALID_GITDIR: &str = "invalid gitdir file";
    pub const PRUNE_NONEXISTENT: &str = "gitdir file points to non-existent location";

    /// A branch another worktree has checked out.
    pub fn already_used_by(branch: &str, path: &str) -> String {
        format!("'{branch}' is already used by worktree at '{path}'")
    }

    /// A branch or commit that does not exist.
    pub fn invalid_reference(name: &str) -> String {
        format!("invalid reference: {name}")
    }

    pub const LOCKED_BY_ADD: &str = "added with --lock";
    pub const INITIALIZING: &str = "initializing";
    pub fn already_exists(path: &str) -> String {
        format!("'{path}' already exists")
    }
    pub fn missing_locked(path: &str, cmd: &str) -> String {
        format!(
            "'{path}' is a missing but locked worktree;\nuse '{cmd} -f -f' to override, or 'unlock' and 'prune' or 'remove' to clear"
        )
    }
    pub fn missing_registered(path: &str, cmd: &str) -> String {
        format!(
            "'{path}' is a missing but already registered worktree;\nuse '{cmd} -f' to override, or 'prune' or 'remove' to clear"
        )
    }
    pub fn not_a_working_tree(arg: &str) -> String {
        format!("'{arg}' is not a working tree")
    }
    pub fn is_main(arg: &str) -> String {
        format!("'{arg}' is a main working tree")
    }
    pub const CONTAINS_SUBMODULES: &str =
        "working trees containing submodules cannot be moved or removed";
    pub fn cannot_locked(cmd: &str, reason: &str) -> String {
        if reason.is_empty() {
            format!(
                "cannot {cmd} a locked working tree;\nuse '{cmd} -f -f' to override or unlock first"
            )
        } else {
            format!(
                "cannot {cmd} a locked working tree, lock reason: {reason}\nuse '{cmd} -f -f' to override or unlock first"
            )
        }
    }
    pub fn dirty(arg: &str) -> String {
        format!("'{arg}' contains modified or untracked files, use --force to delete it")
    }
    pub fn failed_to_delete(path: &str, err: &str) -> String {
        format!("failed to delete '{path}': {err}")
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
    pub fn unable_to_delete_old(refname: &str) -> String {
        format!("unable to delete old {refname}")
    }
    pub fn unable_to_lock_for_rollback(refname: &str, reason: &str) -> String {
        format!("unable to lock {refname} for rollback: {reason}")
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
    pub fn not_valid_object_name(name: &str) -> String {
        format!("not a valid object name: '{name}'")
    }

    pub fn deleted(name: &str, abbrev: &str) -> String {
        format!("Deleted branch {name} (was {abbrev}).")
    }

    pub fn remote_not_found(name: &str) -> String {
        format!("remote-tracking branch '{name}' not found")
    }

    pub fn deleted_remote(name: &str, abbrev: &str) -> String {
        format!("Deleted remote-tracking branch {name} (was {abbrev}).")
    }

    /// Advice `forceDeleteBranch`.
    pub fn hint_force_delete(name: &str) -> String {
        format!("If you are sure you want to delete it, run 'git branch -D {name}'")
    }

    pub fn merged_to_upstream_not_head(name: &str, upstream: &str) -> String {
        format!(
            "deleting branch '{name}' that has been merged to\n         '{upstream}', but not yet merged to HEAD"
        )
    }

    pub fn merged_to_head_not_upstream(name: &str, upstream: &str) -> String {
        format!(
            "not deleting branch '{name}' that is not yet merged to\n         '{upstream}', even though it is merged to HEAD"
        )
    }

    pub fn ignoring_dangling_symref(name: &str) -> String {
        format!("ignoring dangling symref {name}")
    }
    pub const MULTIPLE_REFS_REBASE: &str = "cannot inherit upstream tracking configuration of multiple refs when rebasing is requested";
}

/// Messages of upstream tracking of new branches ([`crate::tracking`]).
pub mod tracking {
    pub fn refname_ambiguous(name: &str) -> String {
        format!("refname '{name}' is ambiguous.")
    }
    pub fn ambiguous_object_name(name: &str) -> String {
        format!("ambiguous object name: '{name}'")
    }
    pub fn not_a_branch(name: &str) -> String {
        format!("cannot set up tracking information; starting point '{name}' is not a branch")
    }
    pub fn upstream_does_not_exist(name: &str) -> String {
        format!("the requested upstream branch '{name}' does not exist")
    }
    pub fn inherit_no_remote(name: &str) -> String {
        format!("asked to inherit tracking from '{name}', but no remote is set")
    }
    pub fn inherit_no_merge(name: &str) -> String {
        format!("asked to inherit tracking from '{name}', but no merge configuration is set")
    }
    pub fn ambiguous_tracking(full: &str) -> String {
        format!("not tracking: ambiguous information for ref '{full}'")
    }
    pub fn set_up_to_track(branch: &str, upstream: &str, rebase: bool) -> String {
        if rebase {
            format!("branch '{branch}' set up to track '{upstream}' by rebasing.")
        } else {
            format!("branch '{branch}' set up to track '{upstream}'.")
        }
    }
    /// Several upstreams: a header line followed by one indented line each.
    pub fn set_up_to_track_many(branch: &str, upstreams: &[String]) -> String {
        let mut s = format!("branch '{branch}' set up to track:");
        for u in upstreams {
            s.push_str("\n  ");
            s.push_str(u);
        }
        s
    }
}

/// Messages of `git update-ref --stdin` ([`crate::update_ref`]).
pub mod update_ref {
    pub const EMPTY_COMMAND: &str = "empty command in input";
    pub const PREPARED_ONLY_CLOSE: &str = "prepared transactions can only be closed";
    pub const CANNOT_RESTART: &str = "cannot restart ongoing transaction";
    pub const TRANSACTION_CLOSED: &str = "transaction is closed";

    /// `--batch-updates`: one update that was left out of the batch.
    pub fn rejected(name: &str, new: &str, old: &str, reason: &str) -> String {
        format!("rejected {name} {new} {old} {reason}")
    }

    /// A value that was not given, in a `rejected` line (as git prints it).
    pub const REJECT_NO_VALUE: &str = "(null)";

    // Rejection reasons of `--batch-updates`.
    pub const REJECT_INVALID_NEW: &str = "invalid new value provided";
    pub const REJECT_MISSING: &str = "reference does not exist";
    pub const REJECT_EXISTS: &str = "reference already exists";
    pub const REJECT_INCORRECT_OLD: &str = "incorrect old value provided";
    pub const REJECT_EXPECTED_SYMREF: &str = "expected symref but found regular ref";
    pub const REJECT_NAME_CONFLICT: &str = "refname conflict";
    pub const REJECT_CASE_CONFLICT: &str = "reference conflict due to case-insensitive filesystem";

    pub fn whitespace_before_command(line: &str) -> String {
        format!("whitespace before command: {line}")
    }

    pub fn unknown_command(line: &str) -> String {
        format!("unknown command: {line}")
    }

    pub fn badly_quoted(arg: &str) -> String {
        format!("badly quoted argument: {arg}")
    }

    pub fn junk_after_quoted(arg: &str) -> String {
        format!("unexpected character after quoted argument: {arg}")
    }

    pub fn missing_ref(cmd: &str) -> String {
        format!("{cmd}: missing <ref>")
    }

    pub fn invalid_ref_format(name: &str) -> String {
        format!("invalid ref format: {name}")
    }

    pub fn missing_field(cmd: &str, name: &str, field: &str) -> String {
        format!("{cmd} {name}: missing {field}")
    }

    pub fn missing_treat_zero(cmd: &str, name: &str, field: &str) -> String {
        format!("{cmd} {name}: missing {field}, treating as zero")
    }

    pub fn unexpected_eof(cmd: &str, name: &str, field: &str) -> String {
        format!("{cmd} {name}: unexpected end of input when reading {field}")
    }

    pub fn invalid_field(cmd: &str, name: &str, field: &str, value: &str) -> String {
        format!("{cmd} {name}: invalid {field}: {value}")
    }

    pub fn zero_field(cmd: &str, name: &str, field: &str) -> String {
        format!("{cmd} {name}: zero {field}")
    }

    pub fn extra_input(cmd: &str, name: &str, rest: &str) -> String {
        format!("{cmd} {name}: extra input: {rest}")
    }

    pub fn invalid_old_arg(cmd: &str, name: &str, arg: &str) -> String {
        format!("{cmd} {name}: invalid arg '{arg}' for old value")
    }

    pub fn invalid_oid(cmd: &str, name: &str, arg: &str) -> String {
        format!("{cmd} {name}: invalid oid: {arg}")
    }

    pub fn deref_mode(cmd: &str) -> String {
        format!("{cmd}: cannot operate with deref mode")
    }

    pub fn option_unknown(rest: &str) -> String {
        format!("option unknown: {rest}")
    }

    pub fn ok(cmd: &str) -> String {
        format!("{cmd}: ok")
    }

    /// `--stdin`: the transaction step `cmd` (`prepare`, `commit`) failed.
    pub fn step_failed(cmd: &str, reason: &str) -> String {
        format!("{cmd}: {reason}")
    }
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

/// Messages of tags (`git tag`, the library's tag operations).
pub mod tag {
    pub fn already_exists(name: &str) -> String {
        format!("tag '{name}' already exists")
    }
    pub fn not_found(name: &str) -> String {
        format!("tag '{name}' not found.")
    }
    /// The commented instructions of the editor template (`strip` cleanup).
    pub fn template_strip(name: &str, comment: &str) -> String {
        format!(
            "\nWrite a message for tag:\n  {name}\nLines starting with '{comment}' will be ignored.\n"
        )
    }
    /// The commented instructions of the editor template (other cleanups).
    pub fn template_keep(name: &str, comment: &str) -> String {
        format!(
            "\nWrite a message for tag:\n  {name}\nLines starting with '{comment}' will be kept; you may remove them yourself if you want to.\n"
        )
    }
    pub fn failed_to_resolve(name: &str) -> String {
        format!("Failed to resolve '{name}' as a valid ref.")
    }
    pub fn invalid_name(name: &str) -> String {
        format!("'{name}' is not a valid tag name.")
    }
    pub fn deleted(name: &str, abbrev: &str) -> String {
        format!("Deleted tag '{name}' (was {abbrev})")
    }
    pub fn updated(name: &str, abbrev: &str) -> String {
        format!("Updated tag '{name}' (was {abbrev})")
    }
    pub fn invalid_cleanup(mode: &str) -> String {
        format!("Invalid cleanup mode {mode}")
    }
    /// Reflog message of a tag creation or update.
    pub fn reflog_tagging(abbrev: &str, what: &str) -> String {
        format!("tag: tagging {abbrev} ({what})")
    }
    pub fn reflog_commit(subject: &str, date: &str) -> String {
        format!("{subject}, {date}")
    }
    pub const NO_TAG_MESSAGE: &str = "no tag message?";
    pub const REFLOG_TREE: &str = "tree object";
    pub const REFLOG_BLOB: &str = "blob object";
    pub const REFLOG_TAG: &str = "other tag object";
}

/// `GIT_INDEX_VERSION` is not 2, 3 or 4.
pub fn invalid_index_version_env(using: u32) -> String {
    format!("GIT_INDEX_VERSION set, but the value is invalid.\nUsing version {using}")
}

/// `index.version` is not 2, 3 or 4.
pub fn invalid_index_version_config(using: u32) -> String {
    format!("index.version set, but the value is invalid.\nUsing version {using}")
}

/// `splitIndex.maxPercentChange` outside 0..100.
pub fn max_percent_change_range(n: i64) -> String {
    format!("splitIndex.maxPercentChange value '{n}' should be between 0 and 100")
}

/// A tree to reset the index to cannot be read.
pub fn failed_to_resolve_tree(arg: &str) -> String {
    format!("Failed to resolve '{arg}' as a valid tree.")
}

/// A path the index does not accept.
pub fn invalid_path(path: &str) -> String {
    format!("invalid path '{path}'")
}

/// The `fatal: ` line after [`invalid_path`].
pub fn make_cache_entry_failed(path: &str) -> String {
    format!("make_cache_entry failed for path '{path}'")
}

/// The commit object could not be written (a NUL in the message, signing
/// failed).
pub const FAILED_TO_WRITE_COMMIT: &str = "failed to write commit object";

/// Kinds of the up-to-date check failure of `git rm`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RmProblem {
    /// The index differs from both the file and `HEAD`.
    Both,
    /// The index differs from `HEAD`.
    Staged,
    /// The file differs from the index.
    Local,
}

/// The up-to-date check failure of `git rm` for `paths`; `hints` adds
/// the `(use ...)` line (advice `rmHints`).
#[must_use]
pub fn rm_problem(kind: RmProblem, paths: &[String], cached: bool, hints: bool) -> String {
    let many = paths.len() > 1;
    let head = match (kind, many) {
        (RmProblem::Both, false) => {
            "the following file has staged content different from both the\nfile and the HEAD:"
        }
        (RmProblem::Both, true) => {
            "the following files have staged content different from both the\nfile and the HEAD:"
        }
        (RmProblem::Staged, false) => "the following file has changes staged in the index:",
        (RmProblem::Staged, true) => "the following files have changes staged in the index:",
        (RmProblem::Local, false) => "the following file has local modifications:",
        (RmProblem::Local, true) => "the following files have local modifications:",
    };
    let hint = if kind == RmProblem::Both || cached {
        "(use -f to force removal)"
    } else {
        "(use --cached to keep the file, or -f to force removal)"
    };
    let mut s = head.to_string();
    for p in paths {
        s.push_str("\n    ");
        s.push_str(p);
    }
    if hints {
        s.push('\n');
        s.push_str(hint);
    }
    s
}

/// The texts of `git rm`.
pub mod rm {
    /// A pathspec names a directory and `-r` is missing.
    #[must_use]
    pub fn not_recursive(path: &str) -> String {
        format!("not removing '{path}' recursively without -r")
    }
}

/// The texts of the path checkout of `git restore` and `git checkout`.
pub mod restore {
    /// An unmerged path that cannot be restored (or is left alone).
    #[must_use]
    pub fn path_unmerged(path: &str) -> String {
        format!("path '{path}' is unmerged")
    }

    /// `--ours`/`--theirs` for a path without that side.
    #[must_use]
    pub fn no_version(path: &str, side: &str) -> String {
        format!("path '{path}' does not have {side} version")
    }

    /// `--merge` for a path without both sides.
    #[must_use]
    pub fn not_all_versions(path: &str) -> String {
        format!("path '{path}' does not have all necessary versions")
    }
}

/// The texts of `git mv`.
pub mod mv {
    pub const BAD_SOURCE: &str = "bad source";
    pub const INTO_ITSELF: &str = "can not move directory into itself";
    pub const DIR_EMPTY: &str = "source directory is empty";
    pub const DIR_DEST_EXISTS: &str = "destination already exists";
    pub const NOT_TRACKED: &str = "not under version control";
    pub const CONFLICTED: &str = "conflicted";
    pub const DEST_EXISTS: &str = "destination exists";
    pub const CANNOT_OVERWRITE: &str = "Cannot overwrite";
    pub const DEST_DIR_MISSING: &str = "destination directory does not exist";
    pub const DEST_NOT_DIR: &str = "destination is not a directory";
    pub const DEST_BEYOND_SYMLINK: &str = "destination is beyond a symbolic link";
    pub const MULTIPLE_SOURCES: &str = "multiple sources for the same target";
    /// The destination is a skip-worktree entry (no file, but in the index).
    pub const DEST_IN_INDEX: &str = "destination exists in the index";

    /// Files moved out of the sparse checkout with local changes (then the
    /// paths, one per line, and [`DIRTY_OUTSIDE_HINT`]).
    pub const DIRTY_OUTSIDE_HEADER: &str = "The following paths have been moved outside the\nsparse-checkout definition but are not sparse due to local\nmodifications.";

    /// Advice `updateSparsePath` after [`DIRTY_OUTSIDE_HEADER`].
    pub const DIRTY_OUTSIDE_HINT: &str = "To correct the sparsity of these paths, do the following:\n* Use \"git add --sparse <paths>\" to update the index\n* Use \"git sparse-checkout reapply\" to apply the sparsity rules";

    /// A failed check of one move: `<what>, source=<src>, destination=<dst>`.
    #[must_use]
    pub fn bad_move(what: &str, src: &str, dst: &str) -> String {
        format!("{what}, source={src}, destination={dst}")
    }

    #[must_use]
    pub fn not_a_directory(dest: &str) -> String {
        format!("destination '{dest}' is not a directory")
    }

    #[must_use]
    pub fn both_and_parent(path: &str, parent: &str) -> String {
        format!("cannot move both '{path}' and its parent directory '{parent}'")
    }

    #[must_use]
    pub fn checking(src: &str, dst: &str) -> String {
        format!("Checking rename of '{src}' to '{dst}'")
    }

    #[must_use]
    pub fn renaming(src: &str, dst: &str) -> String {
        format!("Renaming {src} to {dst}")
    }

    #[must_use]
    pub fn overwriting(dst: &str) -> String {
        format!("overwriting '{dst}'")
    }

    #[must_use]
    pub fn rename_failed(src: &str, dst: &str, err: &str) -> String {
        format!("renaming '{src}' to '{dst}' failed: {err}")
    }

    #[must_use]
    pub fn invalid_path(path: &str) -> String {
        format!("invalid path '{path}'")
    }
}

/// The texts of `git stash`.
pub mod stash {
    pub const NO_INITIAL_COMMIT: &str = "You do not have the initial commit yet";
    pub const NO_LOCAL_CHANGES: &str = "No local changes to save";
    pub const NO_STAGED_CHANGES: &str = "No staged changes";
    pub const NO_ENTRIES: &str = "No stash entries found.";
    pub const IN_MIDDLE_OF_MERGE: &str = "Cannot apply a stash in the middle of a merge";
    pub const CONFLICTS_IN_INDEX: &str = "Conflicts in index. Try without --index.";
    pub const COULD_NOT_RESTORE_UNTRACKED: &str = "could not restore untracked files from stash";
    pub const LABEL_OURS: &str = "Updated upstream";
    pub const LABEL_THEIRS: &str = "Stashed changes";
    pub const LABEL_BASE: &str = "Stash base";
    pub const STAGED_WITH_UNTRACKED: &str =
        "Can't use --staged and --include-untracked or --all at the same time";
    pub const NO_BRANCH: &str = "(no branch)";
    /// The identity of stash commits when none is configured.
    pub const FALLBACK_NAME: &str = "git stash";
    pub const FALLBACK_EMAIL: &str = "git@stash";
    pub fn wip_on(base: &str) -> String {
        format!("WIP on {base}")
    }

    pub fn on_branch(branch: &str, msg: &str) -> String {
        format!("On {branch}: {msg}")
    }

    pub fn index_on(base: &str) -> String {
        format!("index on {base}\n")
    }

    pub fn untracked_on(base: &str) -> String {
        format!("untracked files on {base}\n")
    }

    pub fn not_stash_like(rev: &str) -> String {
        format!("'{rev}' is not a stash-like commit")
    }

    pub const COULD_NOT_WRITE_INDEX: &str = "could not write index";
    pub const CANNOT_SAVE_INDEX: &str = "Cannot save the current index state";
    pub const CANNOT_SAVE_UNTRACKED: &str = "Cannot save the untracked files";
    pub const CANNOT_SAVE_WORKTREE: &str = "Cannot save the current worktree state";
    pub const CANNOT_RECORD_WORKTREE: &str = "Cannot record working tree state";
    pub const CANNOT_SAVE_STATUS: &str = "Cannot save the current status";
    pub const CANNOT_REMOVE_WORKTREE: &str = "Cannot remove worktree changes";
    pub const NO_CHANGES_SELECTED: &str = "No changes selected";
    pub const ALREADY_UP_TO_DATE: &str = "Already up to date.";
    /// The reflog message of `git stash store` without `-m`.
    pub const STORE_DEFAULT_MSG: &str = "Created via \"git stash store\".";

    pub fn saved(msg: &str) -> String {
        format!("Saved working directory and index state {msg}")
    }

    pub fn already_exists(path: &str) -> String {
        format!("{path} already exists, no checkout")
    }

    pub fn ignoring_path(path: &str) -> String {
        format!("Ignoring path {path}")
    }

    pub fn entry_not_uptodate(path: &str) -> String {
        format!("Entry '{path}' not uptodate. Cannot merge.")
    }
}

/// The words of merge messages (`merge`, `fmt-merge-msg`, the conflict
/// list of `MERGE_MSG`).
pub mod merge {
    /// The heading of the conflicted paths in `MERGE_MSG`.
    pub const CONFLICTS: &str = "Conflicts:";

    /// The title line names a local branch.
    pub const KIND_BRANCH: &str = "branch";
    /// The title line names a tag.
    pub const KIND_TAG: &str = "tag";
    /// The title line names a remote-tracking branch.
    pub const KIND_REMOTE: &str = "remote-tracking branch";
    /// The title line names a commit.
    pub const KIND_COMMIT: &str = "commit";
    /// [`KIND_BRANCH`], several.
    pub const KIND_BRANCHES: &str = "branches";
    /// [`KIND_TAG`], several.
    pub const KIND_TAGS: &str = "tags";
    /// [`KIND_REMOTE`], several.
    pub const KIND_REMOTES: &str = "remote-tracking branches";
    /// [`KIND_COMMIT`], several.
    pub const KIND_COMMITS: &str = "commits";
    /// After a branch named `<branch>~<n>` that is not its tip.
    pub const EARLY_PART: &str = "(early part)";

    // The merge session (`merge::session`).

    /// Nothing to merge.
    pub const ALREADY_UP_TO_DATE: &str = "Already up to date.";
    /// A fast-forward (also its reflog subject).
    pub const FAST_FORWARD: &str = "Fast-forward";
    /// A fast-forward with `-m`: no commit is made to carry the message.
    pub const FAST_FORWARD_MESSAGE_IGNORED: &str =
        "Fast-forward (no commit created; -m option ignored)";
    /// `--squash` leaves `HEAD` where it is.
    pub const SQUASH_NOT_UPDATING: &str = "Squash commit -- not updating HEAD";
    /// The merge stopped on conflicts.
    pub const AUTOMATIC_FAILED: &str =
        "Automatic merge failed; fix conflicts and then commit the result.";
    /// `--no-commit` or `--squash` after a clean merge.
    pub const WENT_WELL: &str = "Automatic merge went well; stopped before committing as requested";
    /// A hook, the editor or an empty message stopped the merge commit.
    pub const NOT_COMMITTING: &str =
        "Not committing merge; use 'git commit' to complete the merge.";
    /// The edited message is empty.
    pub const EMPTY_MESSAGE: &str = "Empty commit message.";
    /// Before a fast-forward.
    pub fn updating(from: &str, to: &str) -> String {
        format!("Updating {from}..{to}")
    }
    /// Staged changes found before a merge (`error: `, paths follow
    /// indented by two spaces).
    pub const LOCAL_CHANGES: &str =
        "Your local changes to the following files would be overwritten by merge:";
    /// `--ff-only` without a fast-forward.
    pub const NOT_POSSIBLE_FF: &str = "Not possible to fast-forward, aborting.";
    /// Advice `diverging`.
    pub const DIVERGING_HINT: &str = "\
Diverging branches can't be fast-forwarded, you need to either:

\tgit merge --no-ff

or:

\tgit rebase
";
    /// Trying several strategies: the next one.
    pub fn trying_strategy(name: &str) -> String {
        format!("Trying merge strategy {name}...")
    }
    /// Trying several strategies: back to `HEAD`.
    pub const REWINDING: &str = "Rewinding the tree to pristine...";
    /// Reflog message of putting saved local changes back.
    pub const UPDATING_HEAD: &str = "updating HEAD";
    /// Trying several strategies: the best one is used again.
    pub fn using_strategy(name: &str) -> String {
        format!("Using the {name} strategy to prepare resolving by hand.")
    }
    /// Trying several strategies: none worked.
    pub const NO_STRATEGY_HANDLED: &str = "No merge strategy handled the merge.";
    /// The trivial in-index merge starts.
    pub const TRYING_TRIVIAL: &str = "Trying really trivial in-index merge...";
    /// The trivial in-index merge worked.
    pub const WONDERFUL: &str = "Wonderful.";
    /// The trivial in-index merge did not work.
    pub const NOPE: &str = "Nope.";
    /// The trivial in-index merge needs a file merge.
    pub const FILE_LEVEL_MERGING: &str = "Merge requires file-level merging";
    /// The `resolve` strategy refuses local changes.
    pub fn resolve_local_changes(paths: &[String]) -> String {
        let mut s =
            "Error: Your local changes to the following files would be overwritten by merge"
                .to_owned();
        for p in paths {
            s.push_str("\n    ");
            s.push_str(p);
        }
        s
    }
    /// Histories without a merge base.
    pub const UNRELATED_HISTORIES: &str = "refusing to merge unrelated histories";
    /// Several heads into an unborn branch.
    pub const ONLY_ONE_INTO_EMPTY: &str = "Can merge only exactly one commit into empty head";
    /// `--squash` into an unborn branch.
    pub const SQUASH_INTO_EMPTY: &str = "Squash commit into empty head not supported yet";
    /// Reflog message of a merge into an unborn branch.
    pub const REFLOG_INITIAL: &str = "initial pull";
    /// A reflog message `<action>: <what>`.
    pub fn reflog(action: &str, what: &str) -> String {
        format!("{action}: {what}")
    }
    /// Reflog message of `ORIG_HEAD`.
    pub const UPDATING_ORIG_HEAD: &str = "updating ORIG_HEAD";
    /// The template below the message when the merge commit is edited.
    pub fn edit_template(c: &str) -> String {
        format!(
            "{c} Please enter a commit message to explain why this merge is necessary,\n\
             {c} especially if it merges an updated upstream into a topic branch.\n\
             {c}\n\
             {c} Lines starting with '{c}' will be ignored, and an empty message aborts\n\
             {c} the commit.\n"
        )
    }
    /// The explanation below the scissors line.
    pub const SCISSORS_HELP: &str =
        "Do not modify or remove the line above.\nEverything below it will be ignored.\n";
    /// `--autostash`: the merge stopped before its commit.
    pub const APPLY_STASH_WHEN_FINISHED: &str =
        "When finished, apply stashed changes with `git stash pop`";
    /// An unknown `-X` option.
    pub fn unknown_strategy_option(opt: &str) -> String {
        format!("unknown strategy option: -X{opt}")
    }
    /// rgit's own message for an option it does not support yet.
    pub fn option_not_supported(name: &str) -> String {
        format!("rgit merge: {name} is not supported yet")
    }

    /// The credit line of a shortlog with one other author.
    pub fn credit_by_one(name: &str) -> String {
        format!("By {name}")
    }
    /// The credit line of a shortlog with two authors.
    pub fn credit_by_two(a: &str, an: usize, b: &str, bn: usize) -> String {
        format!("By {a} ({an}) and {b} ({bn})")
    }
    /// The credit line of a shortlog with more than two authors.
    pub fn credit_by_many(a: &str, an: usize) -> String {
        format!("By {a} ({an}) and others")
    }
    /// The credit line naming another committer.
    pub fn credit_via(name: &str) -> String {
        format!("Via {name}")
    }
    /// After the heading of a shortlog cut short.
    pub fn commits_count(n: usize) -> String {
        format!(" ({n} commits)")
    }

    /// The octopus strategy merges a head.
    pub fn octopus_trying(name: &str) -> String {
        format!("Trying simple merge with {name}\n")
    }
    /// The octopus strategy fast-forwards to a head.
    pub fn octopus_fast_forward(name: &str) -> String {
        format!("Fast-forwarding to: {name}\n")
    }
    /// The octopus strategy finds a head already merged.
    pub fn octopus_up_to_date(name: &str) -> String {
        format!("Already up to date with {name}\n")
    }
    /// The octopus strategy stops at a conflict before the last head.
    pub const OCTOPUS_STOP: &str = "Should not be doing an octopus.\n";
    /// A strategy failed.
    pub const MERGE_PROGRAM_FAILED: &str = "merge program failed";

    /// The `resolve` strategy starts.
    pub const TRYING_SIMPLE: &str = "Trying simple merge.";
    /// The `resolve` strategy merges file by file.
    pub const SIMPLE_FAILED: &str = "Simple merge failed, trying Automatic merge.";
    /// `resolve` without the empty blob.
    pub fn resolve_unreadable_blob(id: &str) -> String {
        format!("unable to read blob object {id}")
    }
    /// `resolve` without the empty blob, second line.
    pub const RESOLVE_COULD_NOT_STAT: &str = "Could not stat : No such file or directory";
    /// `resolve`: a path added on both sides.
    pub fn added_differently(path: &str) -> String {
        format!("Added {path} in both, but differently.")
    }
    /// `resolve`: a content merge.
    pub fn resolve_auto_merging(path: &str) -> String {
        format!("Auto-merging {path}")
    }
    /// `resolve`: a content conflict.
    pub fn resolve_content_conflict(path: &str) -> String {
        format!("ERROR: content conflict in {path}")
    }
    /// `resolve`: a case it does not merge.
    pub fn resolve_not_handling(path: &str, base: &str, ours: &str, theirs: &str) -> String {
        format!("ERROR: {path}: Not handling case {base} -> {ours} -> {theirs}")
    }
    /// `resolve`: a symbolic link changed on both sides.
    pub fn resolve_symlink(path: &str) -> String {
        format!("ERROR: {path}: Not merging symbolic link changes.")
    }
    /// A content conflict and a permissions conflict on the same path.
    pub fn resolve_content_and_permissions(
        path: &str,
        base: &str,
        ours: &str,
        theirs: &str,
    ) -> String {
        format!("ERROR: content conflict, permissions conflict: {base}->{ours},{theirs} in {path}")
    }
    /// `resolve`: a permissions conflict.
    pub fn resolve_permissions(path: &str, base: &str, ours: &str, theirs: &str) -> String {
        format!("ERROR: permissions conflict: {base}->{ours},{theirs} in {path}")
    }

    /// An invalid `conflict-marker-size` attribute.
    pub fn invalid_marker_size(v: &str) -> String {
        format!("invalid marker-size '{v}', expecting an integer")
    }
    /// The reflog subject of a merge commit.
    pub fn made_by(strategy: &str) -> String {
        format!("Merge made by the '{strategy}' strategy.")
    }
    /// [`made_by`] for the trivial in-index merge.
    pub const IN_INDEX_MERGE: &str = "In-index merge";
    /// A strategy could not merge.
    pub fn strategy_failed(strategy: &str) -> String {
        format!("Merge with strategy {strategy} failed.")
    }

    /// A custom merge driver could not be run.
    pub const FAILED_INTERNAL_MERGE: &str = "failed to execute internal merge";
}

pub mod notes {
    //! Messages of notes.

    #[must_use]
    pub fn invalid_display_ref(refname: &str) -> String {
        format!("notes ref {refname} is invalid")
    }

    #[must_use]
    pub fn cannot_add(hex: &str) -> String {
        format!(
            "Cannot add notes. Found existing notes for object {hex}. Use '-f' to overwrite existing notes"
        )
    }

    #[must_use]
    pub fn cannot_copy(hex: &str) -> String {
        format!(
            "Cannot copy notes. Found existing notes for object {hex}. Use '-f' to overwrite existing notes"
        )
    }

    #[must_use]
    pub fn missing_source(hex: &str) -> String {
        format!("missing notes on source object {hex}. Cannot copy.")
    }

    #[must_use]
    pub fn cannot_use_ref(refname: &str) -> String {
        format!("Cannot use notes ref {refname}")
    }

    /// The commit message (and reflog message) of a notes change.
    #[must_use]
    pub fn added_by(cmd: &str) -> String {
        format!("Notes added by 'git {cmd}'")
    }

    /// An invalid `notes.rewriteMode` or `GIT_NOTES_REWRITE_MODE`.
    #[must_use]
    pub fn bad_value(what: &str, value: &str) -> String {
        format!("Bad {what} value: '{value}'")
    }

    /// A `notes.rewriteRef` outside of `refs/notes/`.
    #[must_use]
    pub fn refusing_rewrite(refname: &str) -> String {
        format!("Refusing to rewrite notes in {refname} (outside of refs/notes/)")
    }

    #[must_use]
    pub fn removed_by(cmd: &str) -> String {
        format!("Notes removed by 'git {cmd}'")
    }
}

pub mod pretty {
    //! Messages of the pretty formats, the mailmap and the decorations.

    #[must_use]
    pub fn mailmap_not_a_blob(spec: &str) -> String {
        format!("mailmap is not a blob: {spec}")
    }

    #[must_use]
    pub fn missing_value(name: &str) -> String {
        format!("missing value for '{name}'")
    }

    #[must_use]
    pub fn invalid_pretty(name: &str) -> String {
        format!("invalid --pretty format: {name}")
    }

    #[must_use]
    pub fn pretty_alias_loop(name: &str) -> String {
        format!("invalid --pretty format: '{name}' references an alias which points to itself")
    }

    #[must_use]
    pub fn number_too_large(n: usize) -> String {
        format!("number too large to represent as int on this platform: {n}")
    }

    pub const UNABLE_TO_PARSE_PRETTY: &str = "unable to parse --pretty format";

    #[must_use]
    pub fn invalid_color(value: &str) -> String {
        format!("invalid color value: {value}")
    }
}

pub mod reflog {
    //! Messages of reflog expiry.

    pub const KEEP: &str = "keep";
    pub const PRUNE: &str = "prune";
    pub const WOULD_PRUNE: &str = "would prune";

    #[must_use]
    pub fn invalid_timestamp(value: &str, name: &str) -> String {
        format!("'{value}' for '{name}' is not a valid timestamp")
    }
}

pub mod shortlog {
    //! Messages of shortlog.

    /// The description of a commit without one.
    pub const NONE: &str = "<none>";

    #[must_use]
    pub fn unknown_group(kind: &str) -> String {
        format!("unknown group type: {kind}")
    }
}

pub mod signing {
    //! Messages of signing and signature verification.

    use crate::{Diagnostic, Level};

    /// A program that cannot be started: `fatal: cannot exec` (Git for
    /// Windows starts programs without fork: `error: cannot spawn`).
    #[must_use]
    pub fn cannot_exec(program: &str, reason: &str) -> Diagnostic {
        if cfg!(windows) {
            return Diagnostic::error(format!("cannot spawn {program}: {reason}"));
        }
        Diagnostic {
            level: Level::Fatal,
            text: format!("cannot exec '{program}': {reason}"),
            permission_path: None,
        }
    }

    #[must_use]
    pub fn bad_format(value: &str) -> String {
        format!("invalid value for 'gpg.format': '{value}'")
    }

    #[must_use]
    pub fn bad_min_trust(value: &str) -> String {
        format!("invalid value for 'gpg.mintrustlevel': '{value}'")
    }

    #[must_use]
    pub fn cannot_create_temp(reason: &str) -> String {
        format!("could not create temporary file: {reason}")
    }

    pub const ALLOWED_SIGNERS_NEEDED: &str = "gpg.ssh.allowedSignersFile needs to be configured and exist for ssh signature verification";

    #[must_use]
    pub fn revocation_file_missing(path: &str) -> String {
        format!("ssh signing revocation file configured but not found: {path}")
    }

    /// The first words of `ssh-keygen -Y verify` for a trusted signature.
    pub const SSH_GOOD_PREFIX: &str = "Good \"git\" signature for ";
    /// The first words of `ssh-keygen -Y check-novalidate`.
    pub const SSH_GOOD_UNTRUSTED_PREFIX: &str = "Good \"git\" signature with ";

    /// Shown instead of the signing program's standard error when it printed
    /// nothing.
    pub const NO_GPG_OUTPUT: &str = "(no gpg output)";
    /// `gpg.format=ssh` without a key.
    pub const SSH_KEY_NEEDED: &str =
        "either user.signingkey or gpg.ssh.defaultKeyCommand needs to be configured";
    /// `user.signingKey` set but empty with `gpg.format=ssh`.
    pub const SSH_SIGNING_KEY_UNSET: &str = "user.signingKey needs to be set for ssh signing";
    /// An `ssh-keygen` without `-Y sign`.
    pub const SSH_SIGN_NEEDED: &str =
        "ssh-keygen -Y sign is needed for ssh signing (available in openssh version 8.2p1+)";

    /// `git tag -s` could not sign the tag object.
    pub const UNABLE_TO_SIGN_TAG: &str = "unable to sign the tag";

    /// The signing program failed; `stderr` is its standard error.
    #[must_use]
    pub fn sign_failed(stderr: &str) -> String {
        format!("gpg failed to sign the data:\n{stderr}")
    }

    /// `gpg.ssh.defaultKeyCommand` failed.
    #[must_use]
    pub fn default_key_command_failed(stderr: &str, stdout: &str) -> String {
        format!("gpg.ssh.defaultKeyCommand failed: {stderr} {stdout}")
    }

    /// `gpg.ssh.defaultKeyCommand` printed no `key::` line.
    #[must_use]
    pub fn default_key_command_no_keys(stderr: &str, stdout: &str) -> String {
        format!("gpg.ssh.defaultKeyCommand succeeded but returned no keys: {stderr} {stdout}")
    }

    /// The signature file of `ssh-keygen` could not be read.
    #[must_use]
    pub fn failed_reading_ssh_signature(path: &str, reason: &str) -> String {
        format!("failed reading ssh signing data buffer from '{path}': {reason}")
    }
}

/// The words of the sequencer (`cherry-pick`, `revert`, `rebase`).
pub mod sequencer {
    /// The reflog message of a commit made by the sequencer.
    pub fn reflog(action: &str, subject: &str) -> String {
        format!("{action}: {subject}")
    }

    /// The reflog subject of a fast-forward pick.
    pub const FAST_FORWARD: &str = "fast-forward";

    /// The label of a missing parent (a root commit).
    pub const EMPTY_TREE_LABEL: &str = "(empty tree)";

    /// The label of the merge base of a pick: the parent of `label`.
    pub fn parent_of(label: &str) -> String {
        format!("parent of {label}")
    }

    /// The line `-x` appends.
    pub fn cherry_picked_from(id: &str) -> String {
        format!("(cherry picked from commit {id})")
    }

    /// The subject of a revert.
    pub fn revert_subject(subject: &[u8]) -> Vec<u8> {
        [b"Revert \"".as_slice(), subject, b"\""].concat()
    }

    /// Replaces "Revert " at the start of the subject of a revert of a
    /// revert.
    pub const REAPPLY: &str = "Reapply ";

    /// The body of a revert.
    pub fn this_reverts(id: &str) -> String {
        format!("This reverts commit {id}")
    }

    /// The body of a revert of a merge, after [`this_reverts`].
    pub fn reversing_changes(parent: &str) -> String {
        format!(", reversing\nchanges made to {parent}")
    }

    /// A todo line with an unknown command.
    pub fn invalid_command(word: &str) -> String {
        format!("invalid command '{word}'")
    }

    /// The line number and text of a todo line that could not be parsed.
    pub fn invalid_line(n: usize, line: &str) -> String {
        format!("invalid line {n}: {line}")
    }

    /// A todo line naming no commit.
    pub fn could_not_parse(word: &str) -> String {
        format!("could not parse '{word}'")
    }

    /// `break` or `noop` with an argument.
    pub fn does_not_accept_arguments(cmd: &str, rest: &str) -> String {
        format!("{cmd} does not accept arguments: '{rest}'")
    }

    /// A todo command without its argument.
    pub fn missing_arguments(cmd: &str) -> String {
        format!("missing arguments for {cmd}")
    }

    /// `label` with a name that is not a valid ref name.
    pub fn invalid_label(label: &str) -> String {
        format!("'{label}' is not a valid label")
    }

    /// `update-ref` with a name that is not a valid ref name.
    pub fn invalid_refname(name: &str) -> String {
        format!("'{name}' is not a valid refname")
    }

    /// `update-ref` with a short name.
    pub fn update_ref_needs_full_name(name: &str) -> String {
        format!("update-ref requires a fully qualified refname e.g. refs/heads/{name}")
    }

    /// A todo command that does not take a merge commit.
    pub fn no_merge_commits(cmd: &str) -> String {
        format!("'{cmd}' does not accept merge commits")
    }

    /// Advice after `pick` of a merge commit.
    pub const PICK_MERGE_HINT: &str = "'pick' does not take a merge commit. If you wanted to
replay the merge, use 'merge -C' on the commit.";

    /// Advice after `reword` of a merge commit.
    pub const REWORD_MERGE_HINT: &str = "'reword' does not take a merge commit. If you wanted to
replay the merge and reword the commit message, use
'merge -c' on the commit";

    /// Advice after `edit` of a merge commit.
    pub const EDIT_MERGE_HINT: &str = "'edit' does not take a merge commit. If you wanted to
replay the merge, use 'merge -C' on the commit, and then
'break' to give the control back to you so that you can
do 'git commit --amend && git rebase --continue'.";

    /// `squash`/`fixup` of a merge commit.
    pub const CANNOT_SQUASH_MERGE: &str = "cannot squash merge commit into another commit";

    /// A file (or `HEAD`) the sequencer could not read.
    pub fn could_not_read(path: &str) -> String {
        format!("could not read '{path}'.")
    }

    /// A commit whose author could not be read.
    pub fn cannot_get_message(abbrev: &str) -> String {
        format!("cannot get commit message for {abbrev}")
    }

    /// The reflog message of a rebase step: `<action> (<what>): <rest>`.
    pub fn step_reflog(action: &str, what: &str, rest: &str) -> String {
        format!("{action} ({what}): {rest}")
    }

    /// The first line of the message of a `squash`/`fixup` chain.
    pub fn combination(n: usize) -> String {
        format!("This is a combination of {n} commits.")
    }

    /// The header of the first message of a chain.
    pub const FIRST_MESSAGE: &str = "This is the 1st commit message:";
    /// The header of the first message of a chain when it is left out.
    pub const FIRST_SKIPPED: &str = "The 1st commit message will be skipped:";

    /// The header of message `n` of a chain.
    pub fn nth_message(n: usize) -> String {
        format!("This is the commit message #{n}:")
    }

    /// The header of message `n` of a chain when it is left out.
    pub fn nth_skipped(n: usize) -> String {
        format!("The commit message #{n} will be skipped:")
    }

    /// The name of a label in the reflog message of `reset`.
    pub fn reset_label(label: &str) -> String {
        format!("'{label}'")
    }

    /// A cherry-pick that stopped (conflicts, a failed strategy).
    pub fn could_not_apply(abbrev: &str, subject: &str) -> String {
        format!("could not apply {abbrev}... {subject}")
    }

    /// A revert that stopped.
    pub fn could_not_revert(abbrev: &str, subject: &str) -> String {
        format!("could not revert {abbrev}... {subject}")
    }

    /// A pick of a merge commit without `-m`.
    pub fn merge_without_mainline(id: &str) -> String {
        format!("commit {id} is a merge but no -m option was given.")
    }

    /// `-m <n>` with a parent the commit does not have.
    pub fn no_such_parent(id: &str, n: usize) -> String {
        format!("commit {id} does not have parent {n}")
    }

    /// The first line of a `--reference` revert, after the comment string.
    pub const SAY_WHY: &str = " *** SAY WHY WE ARE REVERTING ON THE TITLE LINE ***";

    /// The message of a new `merge` of several labels.
    pub fn merge_branches(labels: &str) -> String {
        format!("Merge branches '{labels}'")
    }

    /// The message of a new `merge` of one label.
    pub fn merge_branch(label: &str) -> String {
        format!("Merge branch '{label}'")
    }
}

/// Messages of `grep` ([`crate::grep`]).
pub mod grep {
    /// No pattern was given.
    pub const NO_PATTERN: &str = "no pattern given";
    /// `--and` at the start of an expression.
    pub const AND_NOT_PRECEDED: &str = "--and not preceded by pattern expression";
    /// `--and` at the end of an expression.
    pub const AND_NOT_FOLLOWED: &str = "--and not followed by pattern expression";
    /// `--not` at the end of an expression.
    pub const NOT_NOT_FOLLOWED: &str = "--not not followed by pattern expression";
    /// `(` without `)`.
    pub const UNMATCHED_PAREN: &str = "unmatched ( for expression group";
    /// An operator where a pattern belongs.
    pub const NOT_A_PATTERN: &str = "not a pattern expression";
    /// A pattern with a NUL byte outside `-P`.
    pub const NUL_IN_PATTERN: &str = "given pattern contains NULL byte (via -f <file>). This is only supported with -P under PCRE v2";

    /// What is left after a complete expression (`)` without `(`).
    pub fn incomplete_group(token: &str) -> String {
        format!("incomplete pattern expression group: {token}")
    }

    /// A `-P` pattern the JIT cannot compile. Starts with U+0001: the
    /// message stands as it is, without the pattern prefix.
    pub fn pcre_jit_failed(pattern: &str, code: i32) -> String {
        format!(
            "\u{1}Couldn't JIT the PCRE2 pattern '{pattern}', got '{code}'\nPerhaps prefix (*NO_JIT) to your pattern?"
        )
    }

    /// The pattern that did not compile, as git reports it (`origin`:
    /// `command line`, `-e option` or `In '<file>' at <n>`).
    pub fn bad_pattern(origin: &str, pattern: &str, reason: &str) -> String {
        if let Some(raw) = reason.strip_prefix('\u{1}') {
            return raw.to_string();
        }
        format!("{origin}, '{pattern}': {reason}")
    }

    /// `--untracked` (or `--no-index`) with revisions.
    pub const NO_INDEX_WITH_REVS: &str = "--no-index or --untracked cannot be used with revs";

    /// `--untracked` with `--recurse-submodules`.
    pub const UNTRACKED_WITH_SUBMODULES: &str =
        "--untracked not supported with --recurse-submodules";

    /// Two options that exclude each other.
    #[must_use]
    pub fn options_together(a: &str, b: &str) -> String {
        format!("options '{a}' and '{b}' cannot be used together")
    }

    /// A textconv filter failed (`--textconv`).
    #[must_use]
    pub fn textconv_failed(cmd: &str) -> String {
        format!("unable to read files to diff: textconv {cmd} failed")
    }

    /// A tree that cannot be read.
    pub fn unable_to_read(path: &str) -> String {
        format!("unable to read {path}")
    }
}

/// Messages of object names ([`crate::object_name`]).
pub mod object_name {
    use rgit_object::ObjectKind;

    pub fn invalid_object_name(rev: &str) -> String {
        format!("invalid object name '{rev}'.")
    }
    pub fn path_not_in_rev(path: &str, rev: &str) -> String {
        format!("path '{path}' does not exist in '{rev}'")
    }
    pub fn path_on_disk_not_in_rev(path: &str, rev: &str) -> String {
        format!("path '{path}' exists on disk, but not in '{rev}'")
    }
    pub fn path_not_in_index(path: &str) -> String {
        format!("path '{path}' does not exist (neither on disk nor in the index)")
    }
    pub fn path_on_disk_not_in_index(path: &str) -> String {
        format!("path '{path}' exists on disk, but not in the index")
    }
    /// Two lines: the error and a hint naming the stage that exists.
    pub fn path_not_at_stage(path: &str, stage: u8, have: u8) -> String {
        format!(
            "path '{path}' is in the index, but not at stage {stage}\n\
             hint: Did you mean ':{have}:{path}'?"
        )
    }
    pub fn peel_mismatch(name: &str, want: ObjectKind, got: ObjectKind) -> String {
        format!("{name}: expected {want} type, but the object dereferences to {got} type")
    }
    /// git: a commit walked back from is not there (`error:`).
    pub fn could_not_read(id: &str) -> String {
        format!("Could not read {id}")
    }
    pub fn reflog_too_short(name: &str, n: usize) -> String {
        format!("log for '{name}' only has {n} entries")
    }
    pub fn short_id_ambiguous(short: &str) -> String {
        format!("short object ID {short} is ambiguous")
    }
    pub const CANDIDATES_ARE: &str = "The candidates are:";
    pub fn candidate_tag(abbrev: &str, date: &str, name: &str) -> String {
        format!("{abbrev} tag {date} - {name}")
    }
    pub fn candidate_commit(abbrev: &str, date: &str, subject: &str) -> String {
        format!("{abbrev} commit {date} - {subject}")
    }
    pub fn candidate_other(abbrev: &str, kind: &str) -> String {
        format!("{abbrev} {kind}")
    }
    pub fn candidate_bad(abbrev: &str) -> String {
        format!("{abbrev} [bad object]")
    }
    pub fn ignoring_dangling_symref(name: &str) -> String {
        format!("ignoring dangling symref {name}")
    }
}

/// Messages of `clone`.
pub mod clone {
    /// `--revision` resolves to an object that is not a commit.
    pub fn object_not_a_commit(oid: &str, kind: &str) -> String {
        format!("object {oid} is a {kind}, not a commit")
    }
    /// Two options that exclude each other.
    pub fn incompatible(a: &str, b: &str) -> String {
        format!("options '{a}' and '{b}' cannot be used together")
    }
    /// The clone's destination exists and is not an empty directory.
    pub fn destination_exists(dir: &str) -> String {
        format!("destination path '{dir}' already exists and is not an empty directory.")
    }
    /// The parents of the destination cannot be created.
    pub fn cannot_create_leading(dir: &str) -> String {
        format!("could not create leading directories of '{dir}'")
    }
    /// The destination cannot be created.
    pub fn cannot_create_work_tree(dir: &str) -> String {
        format!("could not create work tree dir '{dir}'")
    }
    /// The separate git directory exists and is not an empty directory.
    pub fn repository_path_exists(path: &str) -> String {
        format!("repository path '{path}' already exists and is not an empty directory.")
    }
    /// A local clone found a symbolic link inside the source's object store.
    pub fn symlink_in_objects(rel: &str) -> String {
        format!("symlink '{rel}' exists, refusing to clone with --local")
    }
    /// A local clone's source object directory is a symbolic link.
    pub fn objects_is_symlink(path: &str) -> String {
        format!("'{path}' is a symlink, refusing to clone with --local")
    }
    /// A file of a local clone could not be copied.
    pub fn failed_to_copy(path: &str, reason: &str) -> String {
        format!("failed to copy file to '{path}': {reason}")
    }
    /// A directory of a local clone could not be created.
    pub fn failed_to_create_directory(path: &str) -> String {
        format!("failed to create directory '{path}'")
    }

    /// The server advertised a reference with an invalid name (`warning: `).
    pub fn invalid_advertised_ref(name: &str) -> String {
        format!("remote advertised invalid ref name '{name}', ignoring")
    }

    /// The server advertised an invalid symref target (`warning: `).
    pub fn invalid_symref_target(target: &str) -> String {
        format!("remote advertised invalid symref-target '{target}', ignoring")
    }

    /// `--branch` names nothing the remote has.
    pub fn remote_branch_not_found(branch: &str, remote: &str) -> String {
        format!("Remote branch {branch} not found in upstream {remote}")
    }

    /// `--revision` names nothing the remote has.
    pub fn remote_revision_not_found(rev: &str, remote: &str) -> String {
        format!("Remote revision {rev} not found in upstream {remote}")
    }

    /// A `--reference` that is not a local repository.
    pub fn reference_not_local(path: &str) -> String {
        format!("reference repository '{path}' is not a local repository.")
    }

    /// A shallow `--reference` repository.
    pub fn reference_shallow(path: &str) -> String {
        format!("reference repository '{path}' is shallow")
    }

    /// A `--reference` repository with grafts.
    pub fn reference_grafted(path: &str) -> String {
        format!("reference repository '{path}' is grafted")
    }

    /// A `--reference` that is a linked work tree.
    pub fn reference_linked_checkout(path: &str) -> String {
        format!("reference repository '{path}' as a linked checkout is not supported yet.")
    }

    /// `--reference-if-able` that cannot be used (printed after `info: `).
    pub fn could_not_add_alternate(path: &str, reason: &str) -> String {
        format!("Could not add alternate for '{path}': {reason}")
    }

    /// Writing a file (`objects/info/alternates`) failed.
    pub fn unable_to_write(path: &str, reason: &str) -> String {
        format!("unable to write {path}: {reason}")
    }

    /// A `--revision` that does not parse as a refspec.
    pub fn invalid_refspec(spec: &str) -> String {
        format!("invalid refspec '{spec}'")
    }

    /// The initial checkout wrote several paths to the same file (`warning: `),
    /// followed by the paths as `  '<path>'`.
    pub const PATHS_COLLIDED: &str = "the following paths have collided (e.g. case-sensitive paths\n\
    on a case-insensitive filesystem) and only one from the same\n\
    colliding group is in the working tree:\n";

    /// The fetched objects are not connected.
    pub const REMOTE_DID_NOT_SEND_ALL: &str = "remote did not send all necessary objects";

    /// `--reject-shallow` and the source is shallow.
    pub const SOURCE_SHALLOW: &str = "source repository is shallow, reject to clone.";
}

/// Messages of `ls-remote`.
pub mod ls_remote {
    /// The service ended without a word (no repository, a failing
    /// upload-pack).
    pub const READ_FAILED: &str = "Could not read from remote repository.

Please make sure you have the correct access rights
and the repository exists.";

    /// No transport or remote helper for the URL's scheme.
    pub fn no_remote_helper(scheme: &str) -> String {
        format!("unable to find remote helper for '{scheme}'")
    }
}

/// Messages of `submodule`.
pub mod submodule {
    /// A submodule was deinitialised.
    pub fn unregistered(name: &str, url: &str, path: &str) -> String {
        format!("Submodule '{name}' ({url}) unregistered for path '{path}'")
    }
    /// The work tree of a deinitialised submodule was emptied.
    pub fn cleared_directory(path: &str) -> String {
        format!("Cleared directory '{path}'")
    }
    /// The work tree of a submodule could not be removed.
    pub fn could_not_remove_work_tree(path: &str) -> String {
        format!("could not remove submodule work tree '{path}'")
    }
    /// `deinit` without force on a modified submodule.
    pub fn local_modifications(path: &str) -> String {
        format!(
            "Submodule work tree '{path}' contains local modifications; use '-f' to discard them"
        )
    }
    /// `sync` updates the URL of a submodule.
    pub fn synchronizing(path: &str) -> String {
        format!("Synchronizing submodule url for '{path}'")
    }
    /// `foreach` enters a submodule.
    pub fn entering(path: &str) -> String {
        format!("Entering '{path}'")
    }
    /// A submodule could not be rebased.
    pub fn unable_to_rebase(oid: &str, path: &str) -> String {
        format!("Unable to rebase '{oid}' in submodule path '{path}'")
    }
    /// A submodule could not be merged.
    pub fn unable_to_merge(oid: &str, path: &str) -> String {
        format!("Unable to merge '{oid}' in submodule path '{path}'")
    }
    /// The update command of a submodule failed.
    pub fn custom_failed(cmd: &str, oid: &str, path: &str) -> String {
        format!("Execution of '{cmd} {oid}' failed in submodule path '{path}'")
    }
    /// `update --remote` found no remote-tracking branch.
    pub fn no_current_revision(remote: &str, path: &str) -> String {
        format!("Unable to find current {remote} revision in submodule path '{path}'")
    }
    /// An `ignore` setting or `--ignore-submodules` value git does not
    /// know.
    pub fn bad_ignore_argument(value: &str) -> String {
        format!("bad --ignore-submodules argument: {value}")
    }

    /// No `.gitmodules` entry has the path.
    pub fn no_mapping(path: &str) -> String {
        format!("no submodule mapping found in .gitmodules for path '{path}'")
    }

    /// `.gitmodules` has no URL for the submodule.
    pub fn no_url_found(path: &str) -> String {
        format!("No url found for submodule path '{path}' in .gitmodules")
    }

    /// A relative URL without a default remote URL (`warning: `).
    pub fn no_remote_url(remote: &str) -> String {
        format!(
            "could not look up configuration 'remote.{remote}.url'. Assuming this repository is its own authoritative upstream."
        )
    }

    /// A command as update mode in `.gitmodules`.
    pub fn invalid_update_value(name: &str) -> String {
        format!("invalid value for 'submodule.{name}.update'")
    }
    /// Neither the configuration nor `.gitmodules` has a URL.
    pub fn cannot_clone_without_url(name: &str) -> String {
        format!("cannot clone submodule '{name}' without a URL")
    }

    /// The recorded commit is missing after fetching.
    pub fn fetched_but_missing(path: &str, oid: &str) -> String {
        format!(
            "Fetched in submodule path '{path}', but it did not contain {oid}. Direct fetching of that commit failed."
        )
    }

    /// An unknown `submodule.<name>.update`.
    pub fn invalid_update_mode(mode: &str, path: &str) -> String {
        format!("Invalid update mode '{mode}' configured for submodule path '{path}'")
    }

    /// `Migrating git directory of '<path>' from\n'<from>' to\n'<to>'`.
    #[must_use]
    pub fn migrating_message(path: &str, from: &str, to: &str) -> String {
        format!("Migrating git directory of '{path}' from\n'{from}' to\n'{to}'")
    }

    /// The warning for a submodule without a section in `.gitmodules`.
    #[must_use]
    pub fn no_gitmodules_section(path: &str) -> String {
        format!("Could not find section in .gitmodules where path={path}")
    }

    /// The embedded git directory of a submodule could not be moved.
    #[must_use]
    pub fn could_not_migrate(from: &str, to: &str, reason: &str) -> String {
        format!("could not migrate git directory from '{from}' to '{to}': {reason}")
    }
}

/// Messages of `pull`.
pub mod pull {
    /// A configuration value or option value that is not valid.
    pub fn invalid_option_value(option: &str, value: &str) -> String {
        format!("invalid value for '{option}': '{value}'")
    }

    /// `fatal:` for several heads pulled into an unborn branch.
    pub const MULTIPLE_INTO_EMPTY: &str = "Cannot merge multiple branches into empty head.";
    /// `fatal:` for a rebasing pull of several heads.
    pub const REBASE_MULTIPLE: &str = "Cannot rebase onto multiple branches.";
    /// `fatal:` for a fast-forward-only pull of several heads.
    pub const FF_MULTIPLE: &str = "Cannot fast-forward to multiple branches.";
    /// `fatal:` for a rebasing pull into an unborn branch with staged files.
    pub const UNBORN_WITH_STAGED: &str =
        "Updating an unborn branch with changes added to the index.";
    /// Reflog message of a pull into an unborn branch.
    pub const REFLOG_INITIAL: &str = "initial pull";
    /// The message of the entry an automatic stash leaves in the stash
    /// list (`--autostash`).
    pub const AUTOSTASH: &str = "autostash";
    /// rgit: the library's pull stopped (a conflict, an error) with
    /// local changes in the automatic stash, which stays in the stash list.
    pub const AUTOSTASH_PENDING: &str = "Your local changes are safe in the stash (stash@{0}).\n\
You can run \"git stash pop\" when the pull is finished.";
    /// The automatic stash was applied again.
    pub const APPLIED_AUTOSTASH: &str = "Applied autostash.";
    /// The autostash was applied with conflicts, which are left in the index
    /// and work tree; the stash is kept too.
    pub const AUTOSTASH_APPLIED_WITH_CONFLICTS: &str = "Your local changes are stashed, however \
applying them\nresulted in conflicts.  You can either resolve the conflicts\nand then discard \
the stash with \"git stash drop\", or, if you\ndo not want to resolve them now, run \"git reset \
--hard\" and\napply the local changes later by running \"git stash pop\".";
}

/// Messages of `bisect` ([`crate::bisect`]).
pub mod bisect {
    /// `bisect replay`: a command of the log it does not know.
    pub fn what_are_you_talking_about(word: &str) -> String {
        format!("'{word}'?? what are you talking about?")
    }
    /// `bisect`: need both.
    pub fn need_both(new: &str, old: &str) -> String {
        format!(
            "You need to give me at least one {new} and {old} revision.\nYou can use \"git bisect {new}\" and \"git bisect {old}\" for that."
        )
    }

    /// `bisect`: not a valid term.
    pub fn not_a_valid_term(term: &str) -> String {
        format!("'{term}' is not a valid term")
    }

    /// `bisect`: builtin as term.
    pub fn builtin_as_term(term: &str) -> String {
        format!("can't use the builtin command '{term}' as a term")
    }

    /// `bisect`: change meaning.
    pub fn change_meaning(term: &str) -> String {
        format!("can't change the meaning of the term '{term}'")
    }

    /// `bisect`: waiting both.
    pub fn waiting_both(old: &str, new: &str) -> String {
        format!("status: waiting for both '{old}' and '{new}' commits")
    }

    /// `bisect`: waiting old.
    pub fn waiting_old(old: &str, new: &str) -> String {
        format!("status: waiting for '{old}' commit(s), '{new}' commit known")
    }

    /// `bisect`: waiting new.
    pub fn waiting_new(new: &str, count: usize, old: &str) -> String {
        let commits = if count == 1 { "commit" } else { "commits" };
        format!("status: waiting for '{new}' commit, {count} '{old}' {commits} known")
    }

    /// `bisect`: bisecting.
    pub fn bisecting(nr: i64, steps: usize) -> String {
        let revs = if nr == 1 { "revision" } else { "revisions" };
        let step = if steps == 1 { "step" } else { "steps" };
        format!("Bisecting: {nr} {revs} left to test after this (roughly {steps} {step})")
    }

    /// `bisect`: first bad.
    pub fn first_bad(hex: &str, term: &str) -> String {
        format!("{hex} is the first '{term}' commit")
    }

    /// `bisect`: first bad log.
    pub fn first_bad_log(term: &str, hex: &str, subject: &str) -> String {
        format!("# first '{term}' commit: [{hex}] {subject}")
    }

    /// `bisect`: possible first bad log.
    pub fn possible_first_bad_log(term: &str, hex: &str, subject: &str) -> String {
        format!("# possible first '{term}' commit: [{hex}] {subject}")
    }

    /// `bisect`: only skipped.
    pub fn only_skipped(term: &str) -> String {
        format!(
            "There are only 'skip'ped commits left to test.\nThe first '{term}' commit could be any of:"
        )
    }

    /// `bisect`: both good and bad.
    pub fn both_good_and_bad(hex: &str, old: &str, new: &str) -> String {
        format!("{hex} was both '{old}' and '{new}'")
    }

    /// `bisect`: not ancestors.
    pub fn not_ancestors(old: &str, new: &str) -> String {
        format!(
            "Some '{old}' revs are not ancestors of the '{new}' rev.\ngit bisect cannot work properly in this case.\nMaybe you mistook '{old}' and '{new}' revs?"
        )
    }

    /// The merge base `mb` was found bad (or new): the change happened on the
    /// other side.
    pub fn merge_base_is_bad(mb: &str, new: &str, old: &str, goods: &str) -> String {
        if new == "bad" {
            format!(
                "The merge base {mb} is bad.\nThis means the bug has been fixed between {mb} and [{goods}]."
            )
        } else if new == "new" {
            format!(
                "The merge base {mb} is new.\nThe property has changed between {mb} and [{goods}]."
            )
        } else {
            format!(
                "The merge base {mb} is '{new}'.\nThis means the first '{old}' commit is between {mb} and [{goods}]."
            )
        }
    }

    /// `bisect`: skipped merge base.
    pub fn skipped_merge_base(bad: &str, goods: &str, new: &str, mb: &str) -> String {
        format!(
            "the merge base between {bad} and [{goods}] must be skipped.\nSo we cannot be sure the first '{new}' commit is between {mb} and {bad}.\nWe continue anyway."
        )
    }

    /// `bisect`: could not write.
    pub fn could_not_write(path: &str, err: &str) -> String {
        format!("could not write '{path}': {err}")
    }

    /// `bisect`: invalid reset when found.
    pub fn invalid_reset_when_found(value: &str) -> String {
        format!("invalid value for '--reset-when-found': '{value}'")
    }

    /// `bisect`: current terms.
    pub fn current_terms(old: &str, new: &str) -> String {
        format!("Your current terms are '{old}' for the old state\nand '{new}' for the new state.")
    }

    /// `bisect`: two terms.
    pub const TWO_TERMS: &str = "please use two different terms";

    /// `bisect`: merge base must be tested.
    pub const MERGE_BASE_MUST_BE_TESTED: &str = "Bisecting: a merge base must be tested";

    /// `bisect`: no testable.
    pub const NO_TESTABLE: &str =
        "No testable commit found.\nMaybe you started with bad path arguments?";

    /// `bisect`: only skipped log.
    pub const ONLY_SKIPPED_LOG: &str = "# only skipped commits left to test";

    /// `bisect`: cannot bisect more.
    pub const CANNOT_BISECT_MORE: &str = "We cannot bisect more!";

    /// `bisect`: reset when found no checkout.
    pub const RESET_WHEN_FOUND_NO_CHECKOUT: &str =
        "options '--reset-when-found' and '--no-checkout' cannot be used together";

    /// `bisect`: bad head.
    pub const BAD_HEAD: &str = "bad HEAD - I need a HEAD";

    /// `bisect`: only bad.
    pub const ONLY_BAD: &str = "bisecting only with a bad commit";

    /// `bisect`: not bisecting.
    pub const NOT_BISECTING: &str = "We are not bisecting.";

    /// `bisect`: no terms.
    pub const NO_TERMS: &str = "no terms defined";
}

/// Messages of applying patches (`git apply`), shared by the command
/// and the library.
pub mod apply {
    /// `apply`: removal leaves contents.
    pub const REMOVAL_LEAVES_CONTENTS: &str = "removal patch leaves file contents";

    /// `apply`: patch failed.
    pub fn patch_failed(name: &str, line: usize) -> String {
        format!("patch failed: {name}:{line}")
    }

    /// `apply`: does not apply.
    pub fn does_not_apply(name: &str) -> String {
        format!("{name}: patch does not apply")
    }

    /// `apply`: exists in worktree.
    pub fn exists_in_worktree(name: &str) -> String {
        format!("{name}: already exists in working directory")
    }

    /// `apply`: exists in index.
    pub fn exists_in_index(name: &str) -> String {
        format!("{name}: already exists in index")
    }

    /// `apply`: not in index.
    pub fn not_in_index(name: &str) -> String {
        format!("{name}: does not exist in index")
    }

    /// `apply`: does not match index.
    pub fn does_not_match_index(name: &str) -> String {
        format!("{name}: does not match index")
    }

    /// `apply`: renamed or deleted.
    pub fn renamed_or_deleted(name: &str) -> String {
        format!("path {name} has been renamed/deleted")
    }

    /// `apply`: path error.
    pub fn path_error(name: &str, err: &str) -> String {
        format!("{name}: {err}")
    }

    /// `apply`: beyond symlink.
    pub fn beyond_symlink(name: &str) -> String {
        format!("affected file '{name}' is beyond a symbolic link")
    }

    /// `apply`: invalid path.
    pub fn invalid_path(name: &str) -> String {
        format!("invalid path '{name}'")
    }

    /// `apply`: binary without index.
    pub fn binary_without_index(name: &str) -> String {
        format!("cannot apply binary patch to '{name}' without full index line")
    }

    /// `apply`: binary preimage mismatch.
    pub fn binary_preimage_mismatch(name: &str, have: &str) -> String {
        format!(
            "the patch applies to '{name}' ({have}), which does not match the current contents."
        )
    }

    /// `apply`: binary wrong result.
    pub fn binary_wrong_result(name: &str, expected: &str, got: &str) -> String {
        format!(
            "binary patch to '{name}' creates incorrect result (expecting {expected}, got {got})"
        )
    }

    /// `apply`: binary delta failed.
    pub fn binary_delta_failed(name: &str) -> String {
        format!("binary patch does not apply to '{name}'")
    }

    /// `apply`: ws lines add.
    pub fn ws_lines_add(n: usize) -> String {
        if n == 1 {
            "1 line adds whitespace errors.".to_string()
        } else {
            format!("{n} lines add whitespace errors.")
        }
    }

    /// `apply`: ws lines fixed.
    pub fn ws_lines_fixed(n: usize) -> String {
        if n == 1 {
            "1 line applied after fixing whitespace errors.".to_string()
        } else {
            format!("{n} lines applied after fixing whitespace errors.")
        }
    }

    /// `apply`: applied 3way cleanly.
    pub fn applied_3way_cleanly(name: &str) -> String {
        format!("Applied patch to '{name}' cleanly.")
    }

    /// `apply`: applied 3way conflicts.
    pub fn applied_3way_conflicts(name: &str) -> String {
        format!("Applied patch to '{name}' with conflicts.")
    }

    /// `apply --3way`: a binary file changed on both sides.
    pub fn cannot_merge_binary(name: &str) -> String {
        format!("Cannot merge binary files: {name} (ours vs. theirs)")
    }

    /// Our own message: `--3way` is not implemented yet.
    pub const LACKS_BLOB: &str = "repository lacks the necessary blob to perform 3-way merge.";

    /// Whitespace error: trailing whitespace.
    pub const WS_TRAILING: &str = "trailing whitespace";
    /// Whitespace error: a space before a tab in the indent.
    pub const WS_SPACE_BEFORE_TAB: &str = "space before tab in indent";
    /// Whitespace error: indent with spaces.
    pub const WS_INDENT_WITH_SPACES: &str = "indent with spaces";
    /// Whitespace error: a tab in the indent.
    pub const WS_TAB_IN_INDENT: &str = "tab in indent";
    /// Whitespace error: new blank line at the end of the file.
    pub const WS_BLANK_AT_EOF: &str = "new blank line at EOF";
    /// Whitespace error: no final line feed.
    pub const WS_INCOMPLETE: &str = "no newline at the end of file";

    /// No patches in the input.
    pub const NO_VALID_PATCHES: &str = "No valid patches in input (allow with \"--allow-empty\")";

    /// `apply`: reject and 3way.
    pub const REJECT_AND_3WAY: &str = "options '--reject' and '--3way' cannot be used together";

    /// `apply`: wrong mode.
    pub fn wrong_mode(name: &str, actual: u32, expected: u32) -> String {
        format!("{name} has type {actual:o}, expected {expected:o}")
    }

    /// `apply`: unable to add.
    pub fn unable_to_add(name: &str) -> String {
        format!("unable to add cache entry for {name}")
    }

    /// `apply`: bad gitlink.
    pub fn bad_gitlink(path: &str) -> String {
        format!("invalid submodule commit in the patch for '{path}'")
    }

    /// `apply --verbose`: before the preimage of a hunk that failed.
    pub const WHILE_SEARCHING: &str = "while searching for:";
    /// `apply --3way`: the merge starts.
    pub const PERFORMING_3WAY: &str = "Performing three-way merge...";
    /// `apply --3way`: no merge possible.
    pub const FALLING_BACK: &str = "Falling back to direct application...";
    /// `apply --verbose`: a patch is checked.
    pub fn checking(name: &str) -> String {
        format!("Checking patch {name}...")
    }
    /// `apply --verbose`: a patch applied.
    pub fn applied_cleanly(name: &str) -> String {
        format!("Applied patch {name} cleanly.")
    }
    /// `apply --verbose`: a patch left out by `--include`/`--exclude`.
    pub fn skipped(name: &str) -> String {
        format!("Skipped patch '{name}'.")
    }
    /// `apply --verbose`: a hunk applied elsewhere.
    pub fn hunk_offset(n: usize, line: usize, offset: i64) -> String {
        let s = if offset == 1 { "" } else { "s" };
        format!("Hunk #{n} succeeded at {line} (offset {offset} line{s}).")
    }
    /// `apply --verbose`: a hunk applied with less context.
    pub fn context_reduced(leading: usize, trailing: usize, line: usize) -> String {
        format!("Context reduced to ({leading}/{trailing}) to apply fragment at {line}")
    }
    /// `apply --reject`: a patch with rejected hunks.
    pub fn applying_with_rejects(name: &str, n: usize) -> String {
        let s = if n == 1 { "" } else { "s" };
        format!("Applying patch {name} with {n} reject{s}...")
    }
    /// `apply --reject`: a hunk applied.
    pub fn hunk_applied(n: usize) -> String {
        format!("Hunk #{n} applied cleanly.")
    }
    /// `apply --reject`: a hunk rejected.
    pub fn hunk_rejected(n: usize) -> String {
        format!("Rejected hunk #{n}.")
    }
    /// A file could not be written.
    pub fn unable_to_write(name: &str, mode: u32, err: &str) -> String {
        format!("unable to write file '{name}' mode {mode:o}: {err}")
    }
    /// `--build-fake-ancestor` without the preimage.
    pub fn sha1_lacking(name: &str) -> String {
        format!("sha1 information is lacking or useless ({name}).")
    }
    /// The header of a `.rej` file.
    pub fn rej_header(name: &str) -> String {
        format!("diff a/{name} b/{name}\t(rejected hunks)\n")
    }
    /// Whitespace errors not shown.
    pub fn ws_squelched(n: usize) -> String {
        format!(
            "squelched {n} whitespace error{}",
            if n == 1 { "" } else { "s" }
        )
    }
    /// A submodule directory could not be removed.
    pub fn unable_to_rmdir(path: &str, err: &str) -> String {
        format!("unable to rmdir '{path}': {err}")
    }
}

/// Messages of `remote add`, `rename` and `remove`.
pub mod remote {
    /// `remote add` / `rename` to a name that is taken.
    pub fn already_exists(name: &str) -> String {
        format!("remote {name} already exists.")
    }

    /// A name that cannot be part of `refs/remotes/<name>/`.
    pub fn invalid_name(name: &str) -> String {
        format!("'{name}' is not a valid remote name")
    }

    /// A new name inside the ref namespace of another remote.
    pub fn subset_of(name: &str, other: &str) -> String {
        format!("remote name '{name}' is a subset of existing remote '{other}'")
    }

    /// A new name whose ref namespace holds another remote's.
    pub fn superset_of(name: &str, other: &str) -> String {
        format!("remote name '{name}' is a superset of existing remote '{other}'")
    }

    /// `rename` and `remove` of a remote that does not exist.
    /// `rename` of a legacy remote to another name (git refuses it).
    pub fn could_not_rename_section(old: &str, new: &str) -> String {
        format!("Could not rename config section 'remote.{old}' to 'remote.{new}'")
    }
    pub fn no_such_remote_colon(name: &str) -> String {
        format!("No such remote: '{name}'")
    }

    /// A fetch refspec `rename` leaves alone.
    pub fn not_updating_refspec(spec: &str) -> String {
        format!(
            "Not updating non-default fetch refspec\n\t{spec}\n\tPlease update the configuration manually if necessary."
        )
    }
}

/// Messages of the revision machinery.
pub mod revision {
    /// A commit the commit-graph lists that the object database lacks
    /// (`core.commitGraph` paranoia).
    pub fn exists_in_graph_only(hex: &str) -> String {
        format!("commit {hex} exists in commit-graph but not in the object database")
    }
}

/// Messages of `add`.
pub mod add {
    /// The last line of a refused blob of the work tree file `path`.
    pub fn failed_to_insert(path: &str) -> String {
        format!("{path}: failed to insert into database")
    }
}

/// The words of `git sparse-checkout` shared by the command line and the
/// library.
pub mod sparse_checkout {
    /// `extensions.worktreeConfig` could not be written.
    pub const SET_WORKTREE_CONFIG_FAILED: &str = "failed to set extensions.worktreeConfig setting";
    /// The worktree configuration could not be set up.
    pub const INIT_WORKTREE_CONFIG_FAILED: &str = "failed to initialize worktree config";

    pub const NOT_SPARSE: &str = "this worktree is not sparse";
    pub const NOT_SPARSE_NO_FILE: &str =
        "this worktree is not sparse (sparse-checkout file may not exist)";
    pub const NO_SPARSE_TO_ADD: &str = "no sparse-checkout to add to";
    pub const MUST_BE_SPARSE_REAPPLY: &str =
        "must be in a sparse-checkout to reapply sparsity patterns";
    pub const NOT_CONE_PATTERNS: &str = "existing sparse-checkout patterns do not use cone mode";
    pub const TOPLEVEL_IN_NON_CONE: &str =
        "please run from the toplevel directory in non-cone mode";

    #[must_use]
    pub fn not_a_directory(arg: &str) -> String {
        format!(
            "'{arg}' is not a directory; to treat it as a directory anyway, rerun with --skip-checks"
        )
    }

    #[must_use]
    pub fn pass_leading_slash(arg: &str) -> String {
        format!(
            "pass a leading slash before paths such as '{arg}' if you want a single file (see NON-CONE PROBLEMS in the git-sparse-checkout manual)."
        )
    }

    #[must_use]
    pub fn untracked_outside_cone(dir: &str) -> String {
        format!(
            "directory '{dir}' contains untracked files, but is not in the sparse-checkout cone"
        )
    }
}

/// `git am` and the `apply` back end of `git rebase`.
pub mod am {
    pub const NOT_RESUMING: &str = "Resolve operation not in progress, we are not resuming.";
    pub const FORMAT_DETECTION_FAILED: &str = "Patch format detection failed.";
    pub const PATCH_IS_EMPTY: &str = "Patch is empty.";
    pub const ALREADY_APPLIED: &str = "No changes -- Patch already applied.";
    pub const NO_CHANGES: &str = "No changes - did you forget to use 'git add'?\n\
    If there is nothing left to stage, chances are that something else\n\
    already introduced the same changes; you might want to skip this patch.";
    pub const UNMERGED: &str = "You still have unmerged paths in your index.\n\
    You should 'git add' each file with resolved conflicts to mark them as such.\n\
    You might run `git rm` on a file to accept \"deleted by them\" for it.";
    pub const RECORDED_EMPTY: &str = "No changes - recorded it as an empty commit.";
    pub const USING_INDEX_INFO: &str = "Using index info to reconstruct a base tree...";
    pub const FALLING_BACK: &str = "Falling back to patching base and 3-way merge...";
    /// First line of an stgit series file (format detection).
    pub const STGIT_SERIES_MARK: &str = "# This series applies on GIT commit";
    /// First line of an hg export (format detection).
    pub const HG_MARK: &str = "# HG changeset patch";
    /// The subject of the message Pine keeps its folder data in (skipped).
    pub const PINE_INTERNAL_DATA: &str = "DON'T DELETE THIS MESSAGE -- FOLDER INTERNAL DATA";
    pub const NUL_IN_MESSAGE: &str = "a NUL byte in commit log message not allowed.";
    /// The label of the constructed base in conflict markers.
    pub const FAKE_ANCESTOR_LABEL: &str = "constructed fake ancestor";
    pub const NO_FAKE_ANCESTOR: &str = "could not build fake ancestor";
    pub const FAILED_TO_MERGE: &str = "Failed to merge in the changes.";
    pub const MOVED_HEAD: &str =
        "You seem to have moved HEAD since the last 'am' failure.\nNot rewinding to ORIG_HEAD";
    pub const FORMAT_FLOWED: &str =
        "Patch sent with format=flowed; space at the end of lines might be lost.";
    pub const BINARY_NOOP: &str = "The -b/--binary option has been a no-op for long time, and\n\
    it will be removed. Please do not use it anymore.";
    pub const HINT_SHOW_PATCH: &str =
        "Use 'git am --show-current-patch=diff' to see the failed patch";
    /// The hints after a failed patch; `cmd` is `git am` or `git am -i`.
    pub fn hint_continue(cmd: &str) -> String {
        format!("When you have resolved this problem, run \"{cmd} --continue\".")
    }
    pub fn hint_skip(cmd: &str) -> String {
        format!("If you prefer to skip this patch, run \"{cmd} --skip\" instead.")
    }
    pub fn hint_allow_empty(cmd: &str) -> String {
        format!("To record the empty patch as an empty commit, run \"{cmd} --allow-empty\".")
    }
    pub fn hint_abort(cmd: &str) -> String {
        format!("To restore the original branch and stop patching, run \"{cmd} --abort\".")
    }

    /// `--interactive`.
    pub const COMMIT_BODY_IS: &str = "Commit Body is:";
    pub const BODY_RULE: &str = "--------------------------";
    pub const APPLY_PROMPT: &str = "Apply? [y]es/[n]o/[e]dit/[v]iew patch/[a]ccept all: ";
    pub const CANNOT_READ_STDIN: &str = "unable to read from stdin; aborting";

    pub fn previous_dir_exists(dir: &str) -> String {
        format!("previous rebase directory {dir} still exists but mbox given.")
    }

    pub fn dirty_index(paths: &str) -> String {
        format!("Dirty index: cannot apply patches (dirty: {paths})")
    }

    pub fn applying(subject: &str) -> String {
        format!("Applying: {subject}")
    }

    pub fn patch_failed(num: &str, subject: &str) -> String {
        format!("Patch failed at {num} {subject}")
    }

    pub fn skipping(subject: &str) -> String {
        format!("Skipping: {subject}")
    }

    pub fn creating_empty(subject: &str) -> String {
        format!("Creating an empty commit: {subject}")
    }

    pub fn invalid_value(option: &str, value: &str) -> String {
        format!("invalid value for '{option}': '{value}'")
    }

    pub fn cannot_be_used_together(a: &str, b: &str) -> String {
        format!("options '{a}' and '{b}' cannot be used together")
    }

    pub fn invalid_patch_format(value: &str) -> String {
        format!("Invalid value for --patch-format: {value}")
    }

    pub fn could_not_open(path: &str, reason: &str) -> String {
        format!("could not open '{path}' for reading: {reason}")
    }

    pub fn could_not_parse(path: &str) -> String {
        format!("could not parse {path}")
    }
}

/// Fatal text when a submodule of another hash algorithm is added.
pub fn submodule_other_hash(path: &str) -> String {
    format!("cannot add a submodule of a different hash algorithm: cannot hash {path}")
}
