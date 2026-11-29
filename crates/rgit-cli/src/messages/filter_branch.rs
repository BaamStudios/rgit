// SPDX-License-Identifier: MIT
//! Messages and usage of `git filter-branch` (CLEANROOM.md: user-visible
//! strings are reproduced verbatim and collected here). They were taken
//! from Documentation/git-filter-branch.adoc, from the behaviour of the
//! reference `git filter-branch` and from the conformance tests t7003 and
//! t7008.

pub const USAGE: &str = "\
usage: git filter-branch [--setup <command>] [--subdirectory-filter <directory>] [--env-filter <command>]
\t[--tree-filter <command>] [--index-filter <command>]
\t[--parent-filter <command>] [--msg-filter <command>]
\t[--commit-filter <command>] [--tag-name-filter <command>]
\t[--original <namespace>]
\t[-d <directory>] [-f | --force] [--state-branch <branch>]
\t[--] [<rev-list options>...]
";

/// Printed on standard output before anything else unless
/// `FILTER_BRANCH_SQUELCH_WARNING` is set; a pause of ten seconds follows.
pub const WARNING: &str = "\
WARNING: git-filter-branch has a glut of gotchas generating mangled history
\t rewrites.  Hit Ctrl-C before proceeding to abort, then use an
\t alternative filtering tool such as 'git filter-repo'
\t (https://github.com/newren/git-filter-repo/) instead.  See the
\t filter-branch manual page for more details; to squelch this warning,
\t set FILTER_BRANCH_SQUELCH_WARNING=1.
";

pub const UNSUPPORTED: &str =
    "filter-branch needs a POSIX shell and is not supported on this platform";

pub const PROCEEDING: &str = "Proceeding with filter-branch...\n\n";

pub const PRUNE_EMPTY_WITH_COMMIT_FILTER: &str =
    "Cannot set --prune-empty and --commit-filter at the same time";

pub const NOT_TOPLEVEL: &str =
    "You need to run this command from the toplevel of the working tree.";

pub const UNSTAGED: &str = "Cannot rewrite branches: You have unstaged changes.";
pub const UNCOMMITTED: &str = "Cannot rewrite branches: Your index contains uncommitted changes.";
pub const ALSO_UNCOMMITTED: &str = "Additionally, your index contains uncommitted changes.";

pub fn tempdir_exists(dir: &str) -> String {
    format!("{dir} already exists, please remove it")
}

pub fn backup_exists(namespace: &str) -> String {
    format!(
        "Cannot create a new backup.\n\
         A previous backup already exists in {namespace}\n\
         Force overwriting the backup with -f"
    )
}

pub fn state_branch_missing(branch: &str) -> String {
    format!("Branch {branch} does not exist. Will create")
}

pub fn state_populating(branch: &str, commit: &str) -> String {
    format!("Populating map from {branch} ({commit})")
}

pub fn state_saving(branch: &str) -> String {
    format!("Saving rewrite state to {branch}")
}

pub fn not_committish(refname: &str) -> String {
    format!("WARNING: not rewriting '{refname}' (not a committish)")
}

pub const NO_REF: &str = "You must specify a ref to rewrite.";
pub const NOTHING_TO_REWRITE: &str = "Found nothing to rewrite";

/// `<what> filter failed: <command>`; `what` is `env`, `tree`, `index`,
/// `parent`, `msg` or `tag name`.
pub fn filter_failed(what: &str, command: &str) -> String {
    format!("{what} filter failed: {command}")
}

pub fn setup_failed(command: &str) -> String {
    format!("filter setup failed: {command}")
}

pub const CHECKOUT_FAILED: &str = "Could not checkout the index";
pub const COMMIT_FAILED: &str = "could not write rewritten commit";

pub fn progress(commit: &str, count: usize, total: usize, elapsed: u64, remaining: u64) -> String {
    format!(
        "\rRewrite {commit} ({count}/{total}) ({elapsed} seconds passed, remaining {remaining} predicted)    "
    )
}

pub fn ref_deleted(refname: &str) -> String {
    format!("Ref '{refname}' was deleted")
}

pub fn ref_rewritten(refname: &str) -> String {
    format!("Ref '{refname}' was rewritten")
}

pub fn ref_unchanged(refname: &str) -> String {
    format!("WARNING: Ref '{refname}' is unchanged")
}

pub fn could_not_delete(refname: &str) -> String {
    format!("Could not delete {refname}")
}

pub fn could_not_rewrite(refname: &str) -> String {
    format!("Could not rewrite {refname}")
}

pub const TAG_WITHOUT_FILTER: &str = "\
WARNING: You said to rewrite tagged commits, but not the corresponding tag.
WARNING: Perhaps use '--tag-name-filter cat' to rewrite the tag.";

pub fn tag_renamed(old: &str, new: &str, old_commit: &str, new_commit: &str) -> String {
    format!("{old} -> {new} ({old_commit} -> {new_commit})")
}

pub fn signature_stripped(tag: &str) -> String {
    format!("gpg signature stripped from tag object {tag}")
}

pub fn could_not_create_tag(name: &str) -> String {
    format!("Could not create new tag object for {name}")
}

pub fn could_not_write_tag(name: &str) -> String {
    format!("Could not write tag {name}")
}

/// Reflog messages of the ref updates.
pub const REFLOG_REWRITE: &str = "filter-branch: rewrite";
pub const REFLOG_DELETE: &str = "filter-branch: delete";
pub const REFLOG_BACKUP: &str = "filter-branch: backup";
pub const REFLOG_TAG: &str = "filter-branch: tag rewrite";

/// Message of the commits on the `--state-branch`.
pub const STATE_MESSAGE: &str = "Sync\n";
pub const STATE_FILE: &str = "filter.map";
