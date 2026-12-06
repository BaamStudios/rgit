// SPDX-License-Identifier: MIT
//! Making a commit (ADR 0005, step 7, #729): the parts of `git commit`
//! that do not depend on the command line. The commit object
//! ([`prepare`]), the encoding header ([`commit_encoding`]), the
//! `Signed-off-by` line ([`signoff_line`]) and the reflog message of the
//! `HEAD` update ([`reflog_message`] with one of the `REFLOG_*` kinds).

use rgit_commit::NewCommit;
use rgit_config::ConfigSet;
use rgit_object::{Commit, Signature};

use crate::error::{Diagnostic, Error, Result};
use crate::messages as msg;

/// The reflog kind of an ordinary commit.
pub const REFLOG_COMMIT: &str = "commit";
/// The reflog kind of the first commit of a branch.
pub const REFLOG_INITIAL: &str = "commit (initial)";
/// The reflog kind of `commit --amend`.
pub const REFLOG_AMEND: &str = "commit (amend)";
/// The reflog kind of a commit that concludes a merge.
pub const REFLOG_MERGE: &str = "commit (merge)";
/// The reflog kind of a commit that concludes a cherry-pick.
pub const REFLOG_CHERRY_PICK: &str = "commit (cherry-pick)";

/// The reflog message of the `HEAD` update: `<kind>: <first line>`.
///
/// ```
/// use rgit_porcelain::commit::{REFLOG_INITIAL, reflog_message};
/// assert_eq!(reflog_message(REFLOG_INITIAL, "first"), "commit (initial): first");
/// ```
pub fn reflog_message(kind: &str, first_line: &str) -> String {
    format!("{kind}: {first_line}")
}

/// The `encoding` header for new commits: `i18n.commitEncoding` unless it
/// names UTF-8.
pub fn commit_encoding(config: &ConfigSet) -> Option<Vec<u8>> {
    config
        .get("i18n.commitencoding")
        .and_then(|e| e.value.as_ref())
        .map(|v| v.as_slice())
        .filter(|e| !e.eq_ignore_ascii_case(b"utf-8") && !e.eq_ignore_ascii_case(b"utf8"))
        .map(<[u8]>::to_vec)
}

/// The `Signed-off-by` line of `committer` (without a line feed).
///
/// ```
/// let me = rgit_object::SignatureRef::parse(b"A U Thor <a@example.com> 0 +0000")
///     .and_then(|s| s.to_owned())
///     .unwrap();
/// assert_eq!(rgit_porcelain::commit::signoff_line(&me), b"Signed-off-by: A U Thor <a@example.com>");
/// ```
pub fn signoff_line(committer: &Signature) -> Vec<u8> {
    // Bytes as they are (the name may be in the commit encoding).
    let mut v = b"Signed-off-by: ".to_vec();
    v.extend_from_slice(&committer.name);
    v.extend_from_slice(b" <");
    v.extend_from_slice(&committer.email);
    v.push(b'>');
    v
}

/// The commit object for `new`, ready to be signed and written.
pub struct Prepared {
    /// The object.
    pub commit: Commit,
    /// The message is not UTF-8 and there is no `encoding` header: git
    /// prints [`rgit_commit::messages::NOT_UTF8_WARNING`] (it has no
    /// prefix) and stores the message with invalid bytes read as
    /// ISO-8859-1.
    pub not_utf8: bool,
}

/// Check `new` and build its commit object.
///
/// # Errors
/// A message with a NUL byte (`failed to write commit object`, after the
/// diagnostic `error: a NUL byte in commit log message not allowed.`).
pub fn prepare(new: &NewCommit<'_>) -> Result<Prepared> {
    if new.message.contains(&0) {
        return Err(
            Error::fatal(msg::FAILED_TO_WRITE_COMMIT).with_diagnostics(vec![Diagnostic::error(
                rgit_commit::messages::NUL_IN_MESSAGE,
            )]),
        );
    }
    Ok(Prepared {
        not_utf8: !new.conforms(),
        commit: new.to_commit(),
    })
}

/// The reflog kind of a commit that concludes a pick of `git rebase`.
pub const REFLOG_REBASE: &str = "commit (rebase)";

/// What a new commit concludes: picks the reflog kind
/// ([`Concludes::reflog_kind`]) and the state files removed after it
/// ([`Concludes::clean_up`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Concludes {
    /// `commit --amend`.
    pub amend: bool,
    /// A merge in progress (`MERGE_HEAD`).
    pub merge: bool,
    /// A cherry-pick in progress (`CHERRY_PICK_HEAD`).
    pub cherry_pick: bool,
    /// A revert in progress (`REVERT_HEAD`).
    pub revert: bool,
    /// A rebase in progress (with `cherry_pick`: a pick of the rebase).
    pub rebase: bool,
    /// The first commit of the branch.
    pub initial: bool,
}

impl Concludes {
    /// The kind for [`reflog_message`].
    ///
    /// ```
    /// use rgit_porcelain::commit::Concludes;
    /// let c = Concludes { initial: true, ..Concludes::default() };
    /// assert_eq!(c.reflog_kind(), "commit (initial)");
    /// ```
    #[must_use]
    pub fn reflog_kind(&self) -> &'static str {
        if self.amend {
            REFLOG_AMEND
        } else if self.merge {
            REFLOG_MERGE
        } else if self.cherry_pick && self.rebase {
            REFLOG_REBASE
        } else if self.cherry_pick {
            REFLOG_CHERRY_PICK
        } else if self.initial {
            REFLOG_INITIAL
        } else {
            REFLOG_COMMIT
        }
    }

    /// Removes the state files the commit concludes from `git_dir`, as
    /// `git commit` does after the ref update: the merge state
    /// (`MERGE_HEAD`, `MERGE_MSG`, `MERGE_MODE`, `AUTO_MERGE`), after a
    /// cherry-pick or revert (or a left-over `MERGE_MSG`) its pick heads
    /// and a finished sequencer, and a `SQUASH_MSG`. Files that cannot be
    /// removed stay.
    pub fn clean_up(&self, git_dir: &std::path::Path) {
        use rgit_refs::remove_root_ref_file;
        if self.merge {
            for f in ["MERGE_HEAD", "MERGE_MSG", "MERGE_MODE", "AUTO_MERGE"] {
                let _ = remove_root_ref_file(git_dir, f);
            }
        }
        if self.cherry_pick || self.revert || git_dir.join("MERGE_MSG").exists() {
            for f in ["MERGE_MSG", "AUTO_MERGE"] {
                let _ = remove_root_ref_file(git_dir, f);
            }
            crate::sequencer::post_commit_cleanup(git_dir);
        }
        if git_dir.join("SQUASH_MSG").exists() {
            for f in ["SQUASH_MSG", "MERGE_MSG", "AUTO_MERGE"] {
                let _ = remove_root_ref_file(git_dir, f);
            }
        }
    }
}
