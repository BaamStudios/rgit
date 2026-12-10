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
    /// The first line of the message as given: the reflog entry names it
    /// even where the object holds the message converted to UTF-8.
    pub subject: Vec<u8>,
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
        subject: rgit_commit::message::first_line(new.message).to_vec(),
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

/// Signs the bytes of a commit object: returns the signature for its
/// `gpgsig` header (`gpgsig-sha256` in a SHA-256 repository).
pub type Sign<'a, E> = &'a mut dyn FnMut(&[u8]) -> std::result::Result<Vec<u8>, E>;

/// Adds `signature` (trailing line feeds dropped) to `commit` as its
/// `gpgsig` header (`gpgsig-sha256` for SHA-256).
pub fn add_signature(commit: &mut Commit, hash: rgit_hash::HashKind, mut signature: Vec<u8>) {
    while signature.last() == Some(&b'\n') {
        signature.pop();
    }
    let name: &[u8] = match hash {
        rgit_hash::HashKind::Sha256 => b"gpgsig-sha256",
        _ => b"gpgsig",
    };
    commit
        .block_mut()
        .headers
        .push(rgit_object::Header::new(name, signature));
}

/// Why [`record`] failed.
#[derive(Debug)]
pub enum RecordError<E> {
    /// The signing callback failed (git: `failed to write commit
    /// object`).
    Sign(E),
    /// The object could not be written.
    Write(rgit_odb::Error),
    /// The `HEAD` update failed (a lock, a changed `HEAD`, the
    /// `reference-transaction` hook refused).
    Ref(rgit_refs::TransactionError),
}

/// What [`record`] records.
pub struct Record<'a, E> {
    /// The git directory (the state files the commit concludes are
    /// removed there).
    pub git_dir: &'a std::path::Path,
    /// `HEAD` before the commit (`None` on an unborn branch): the update
    /// fails if it moved since.
    pub head: Option<rgit_hash::ObjectId>,
    /// What the commit concludes.
    pub concludes: Concludes,
    /// Replaces [`Concludes::reflog_kind`] in the reflog message (the
    /// command line passes `GIT_REFLOG_ACTION`).
    pub reflog_kind: Option<&'a str>,
    /// The subject of the reflog message ([`Prepared::subject`]); without
    /// it the first line of the commit's message.
    pub subject: Option<&'a [u8]>,
    /// Signs the commit.
    pub sign: Option<Sign<'a, E>>,
}

/// Writes `commit` (signed by [`Record::sign`]), moves `HEAD` (or its
/// branch) to it in one transaction of `store` run with `hooks` (reflog
/// entry `<kind>: <subject>`, object checks, the `reference-transaction`
/// hook if the caller's hooks run it) and removes the state files the
/// commit concludes. Returns the new commit's id.
///
/// What follows a commit (`rerere`, the `post-commit` hook, notes and
/// `post-rewrite` after an amend, `gc --auto`) is [`after_commit`].
///
/// # Errors
/// [`RecordError`]; the object is written before the reference fails.
pub fn record<E>(
    odb: &rgit_odb::ObjectDatabase,
    store: &dyn rgit_refs::RefStore,
    hooks: &mut dyn rgit_refs::RefHooks,
    commit: Commit,
    rec: Record<'_, E>,
) -> std::result::Result<rgit_hash::ObjectId, RecordError<E>> {
    let kind = rec.reflog_kind.unwrap_or(rec.concludes.reflog_kind());
    let subject = rec
        .subject
        .unwrap_or_else(|| rgit_commit::message::first_line(commit.message()));
    let reflog = reflog_message(kind, &rgit_bstr::from_bytes(subject));
    let id = record_head(odb, store, hooks, commit, rec.head, reflog, rec.sign)?;
    rec.concludes.clean_up(rec.git_dir);
    Ok(id)
}

/// The part of [`record`] that leaves the state files alone: writes
/// `commit` (signed by `sign`) and moves `HEAD` from `head` to it with
/// the reflog message `reflog`, in one transaction of `store` run with
/// `hooks`. The sequencer uses it for the commits of a rebase, whose
/// state it manages itself.
///
/// # Errors
/// [`RecordError`]; the object is written before the reference fails.
pub fn record_head<E>(
    odb: &rgit_odb::ObjectDatabase,
    store: &dyn rgit_refs::RefStore,
    hooks: &mut dyn rgit_refs::RefHooks,
    mut commit: Commit,
    head: Option<rgit_hash::ObjectId>,
    reflog: String,
    sign: Option<Sign<'_, E>>,
) -> std::result::Result<rgit_hash::ObjectId, RecordError<E>> {
    if let Some(sign) = sign {
        let signature = sign(&commit.serialize()).map_err(RecordError::Sign)?;
        add_signature(&mut commit, odb.hash_kind(), signature);
    }
    write_and_move_head(odb, store, hooks, &commit, head, reflog)
}

/// The part of [`record`] after signing: writes `commit` and moves
/// `HEAD` (or its branch) from `head` to it with the reflog message
/// `reflog`, removing no state files. `git merge` uses it: its reflog
/// entry names the strategy, not the subject, and it cleans up its own
/// state.
///
/// # Errors
/// [`RecordError::Write`] or [`RecordError::Ref`].
pub fn write_and_move_head<E>(
    odb: &rgit_odb::ObjectDatabase,
    store: &dyn rgit_refs::RefStore,
    hooks: &mut dyn rgit_refs::RefHooks,
    commit: &Commit,
    head: Option<rgit_hash::ObjectId>,
    reflog: String,
) -> std::result::Result<rgit_hash::ObjectId, RecordError<E>> {
    use rgit_refs::{RefUpdate, Transaction};
    let id = odb
        .write(rgit_object::ObjectKind::Commit, &commit.serialize())
        .map_err(RecordError::Write)?;
    let update = match head {
        Some(h) => RefUpdate::update("HEAD", id, Some(h)),
        None => RefUpdate::create("HEAD", id),
    }
    .message(reflog);
    let mut tx = Transaction::new(store);
    tx.push(update)
        .and_then(|()| tx.commit(hooks))
        .map_err(RecordError::Ref)?;
    Ok(id)
}

/// The steps after a commit, in the order `git commit` takes them
/// ([`after_commit`]).
pub trait AfterCommit {
    /// What a step can fail with.
    type Error;
    /// Records the resolutions of the conflicts the commit concludes
    /// (`rerere`).
    ///
    /// # Errors
    /// The caller's.
    fn rerere(&mut self) -> std::result::Result<(), Self::Error>;
    /// Runs the `post-commit` hook.
    ///
    /// # Errors
    /// The caller's.
    fn post_commit(&mut self) -> std::result::Result<(), Self::Error>;
    /// After `--amend`: copies the notes of `old` to `new`
    /// (`notes.rewrite.amend`, `notes.rewriteRef`).
    ///
    /// # Errors
    /// The caller's.
    fn copy_notes(
        &mut self,
        old: &rgit_hash::ObjectId,
        new: &rgit_hash::ObjectId,
    ) -> std::result::Result<(), Self::Error>;
    /// After `--amend`: runs the `post-rewrite` hook with argument
    /// `amend` and `input` (`<old> <new>\n`) on its standard input.
    ///
    /// # Errors
    /// The caller's.
    fn post_rewrite(&mut self, input: &[u8]) -> std::result::Result<(), Self::Error>;
    /// Hands over to `gc --auto` (failures are not the commit's).
    fn auto_gc(&mut self);
}

/// Runs the steps that follow the commit `new`: `rerere`, the
/// `post-commit` hook, after an amend of `amended` (unless
/// `no_post_rewrite`) the notes copy and the `post-rewrite` hook, then
/// `gc --auto`.
///
/// # Errors
/// The first step that fails; the steps after it do not run.
pub fn after_commit<E>(
    steps: &mut dyn AfterCommit<Error = E>,
    amended: Option<rgit_hash::ObjectId>,
    new: rgit_hash::ObjectId,
    no_post_rewrite: bool,
) -> std::result::Result<(), E> {
    steps.rerere()?;
    steps.post_commit()?;
    if let (Some(old), false) = (amended, no_post_rewrite) {
        steps.copy_notes(&old, &new)?;
        // githooks(5): `<old> <new>` lines on standard input.
        let input = format!("{} {}\n", old.to_hex(), new.to_hex());
        steps.post_rewrite(input.as_bytes())?;
    }
    steps.auto_gc();
    Ok(())
}
