// SPDX-License-Identifier: MIT
//! Reference transactions: several updates that happen all or not at all
//! (`git update-ref --stdin`).

use bstr::BString;
use rgit_hash::ObjectId;
use rgit_refs::RefUpdate;

use crate::refs::backend_name;
use crate::{Repository, Result};

/// What a reference must hold for an update of a
/// [`ReferenceTransaction`] to go ahead.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Expected {
    /// Anything, or nothing: no check.
    #[default]
    Any,
    /// The reference must not exist.
    Absent,
    /// The reference must exist and hold this object.
    Value(ObjectId),
}

impl Expected {
    fn old(self, hash: rgit_hash::HashKind) -> Option<ObjectId> {
        match self {
            Expected::Any => None,
            Expected::Absent => Some(ObjectId::null(hash)),
            Expected::Value(id) => Some(id),
        }
    }
}

/// Updates of several references that are made all together or not at
/// all (`git update-ref --stdin` with `start` and `commit`); made by
/// [`Repository::transaction`].
///
/// Every reference is locked first and its expected value checked; only
/// when all locks are held and all checks pass are the new values written.
/// Each change gets a reflog entry with the [message](Self::message),
/// where git would write one (`core.logAllRefUpdates`). Dropping a
/// transaction without [committing](Self::commit) it changes nothing.
///
/// ```no_run
/// # fn main() -> rgit::Result<()> {
/// use rgit::{Expected, Repository};
///
/// let repo = Repository::open(".")?;
/// let main = repo.rev_parse("refs/heads/main")?;
/// let next = repo.rev_parse("refs/heads/next")?;
/// repo.transaction()
///     .update("refs/heads/main", next, Expected::Value(main))
///     .update("refs/heads/next", main, Expected::Value(next))
///     .message("swap main and next")
///     .commit()?;
/// # Ok(())
/// # }
/// ```
#[derive(Debug)]
#[must_use = "a transaction does nothing until it is committed"]
pub struct ReferenceTransaction<'r> {
    repo: &'r Repository,
    updates: Vec<Update>,
    message: Option<String>,
    run_hooks: bool,
}

#[derive(Debug)]
enum Update {
    Set {
        name: BString,
        new: ObjectId,
        expected: Expected,
    },
    Delete {
        name: BString,
        expected: Expected,
    },
    Symbolic {
        name: BString,
        target: BString,
    },
}

impl Repository {
    /// Starts a [`ReferenceTransaction`].
    pub fn transaction(&self) -> ReferenceTransaction<'_> {
        ReferenceTransaction {
            repo: self,
            updates: Vec::new(),
            message: None,
            run_hooks: false,
        }
    }
}

impl ReferenceTransaction<'_> {
    /// Sets reference `name` (full name, `refs/heads/main`; `HEAD` is
    /// updated where it points) to `new` if it holds what `expected`
    /// says.
    pub fn update(mut self, name: impl AsRef<[u8]>, new: ObjectId, expected: Expected) -> Self {
        self.updates.push(Update::Set {
            name: name.as_ref().into(),
            new,
            expected,
        });
        self
    }

    /// Creates reference `name` at `new`; it must not exist yet.
    pub fn create(self, name: impl AsRef<[u8]>, new: ObjectId) -> Self {
        self.update(name, new, Expected::Absent)
    }

    /// Deletes reference `name` (and its reflog) if it holds what
    /// `expected` says ([`Expected::Absent`] makes no sense here and fails
    /// the transaction).
    pub fn delete(mut self, name: impl AsRef<[u8]>, expected: Expected) -> Self {
        self.updates.push(Update::Delete {
            name: name.as_ref().into(),
            expected,
        });
        self
    }

    /// Makes `name` a symbolic reference to `target`
    /// (`git symbolic-ref`), whatever it held before. Moving `HEAD` may
    /// be combined with deleting or updating the branch it pointed to in
    /// the same transaction (`git update-ref --stdin` refuses that with
    /// "multiple updates"); `HEAD` then gets one reflog entry, for the
    /// move.
    pub fn symbolic(mut self, name: impl AsRef<[u8]>, target: impl AsRef<[u8]>) -> Self {
        self.updates.push(Update::Symbolic {
            name: name.as_ref().into(),
            target: target.as_ref().into(),
        });
        self
    }

    /// The message of the reflog entries (`update-ref -m`).
    pub fn message(mut self, message: impl Into<String>) -> Self {
        self.message = Some(message.into());
        self
    }

    /// Runs the `reference-transaction` hook as `git update-ref --stdin`
    /// does (default: no hooks): once per phase, and a hook that fails
    /// while the transaction is prepared aborts it. What it writes goes to
    /// [`Repository::take_diagnostics`](crate::Repository::take_diagnostics).
    pub fn run_hooks(mut self, yes: bool) -> Self {
        self.run_hooks = yes;
        self
    }

    /// Makes all updates, or none.
    ///
    /// # Errors
    /// [`Error::InvalidRefName`](crate::Error::InvalidRefName) for a bad
    /// name; [`Error::Conflict`](crate::Error::Conflict) when a reference
    /// does not hold the expected value, a reference is named twice, a
    /// name clashes with an existing one (`refs/heads/a` and
    /// `refs/heads/a/b`), or a new value is no object (or no commit for a
    /// branch); [`Error::Locked`](crate::Error::Locked) when another
    /// writer holds a lock. In every case no reference was changed.
    pub fn commit(self) -> Result<()> {
        let repo = self.repo;
        let hash = repo.object_format();
        let mut updates = Vec::with_capacity(self.updates.len());
        let mut symbolic = Vec::new();
        for u in &self.updates {
            let update = match u {
                Update::Set {
                    name,
                    new,
                    expected,
                } => RefUpdate::update(backend_name(name), *new, expected.old(hash)),
                Update::Delete { name, expected } => {
                    RefUpdate::delete(backend_name(name), hash, expected.old(hash))
                }
                Update::Symbolic { name, target } => {
                    let name = backend_name(name);
                    symbolic.push(name.clone());
                    // Unlike `git update-ref --stdin`, the library lets
                    // `HEAD` move in the transaction that deletes or
                    // updates the branch it pointed to.
                    RefUpdate::symref_update(name, backend_name(target), None)
                        .no_deref(true)
                        .head_moves_with_branch(true)
                }
            };
            updates.push(match &self.message {
                Some(m) => update.message(m.as_str()),
                None => update,
            });
        }
        let store = repo.ref_store()?;
        let symbolic: Vec<&str> = symbolic.iter().map(|n| &**n).collect();
        let hooks = repo.ref_hooks(self.run_hooks)?;
        repo.run_updates_with(&store, updates, &symbolic, hooks.as_ref())
    }
}
