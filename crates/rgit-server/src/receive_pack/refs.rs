// SPDX-License-Identifier: MIT
//! Reference updates of a push, shared by the command line's backend and
//! the library backend: reading the references of a [`RefStore`], applying
//! the updates of a push in one transaction or one by one, and finding the
//! work tree that has a branch checked out.

use std::path::{Path, PathBuf};

use rgit_hash::{HashKind, ObjectId};
use rgit_refs::{
    IterItem, IterOptions, LockReason, RefHooks, RefStore, RefUpdate, Target, Transaction,
    TransactionError,
};

use super::messages as m;
use super::{RefChange, RefFailure};

/// Reads of the references of a [`RefStore`], the way a push needs them.
#[derive(Clone, Copy)]
pub struct RefsView<'a>(pub &'a dyn RefStore);

impl RefsView<'_> {
    /// The object `name` resolves to, following symbolic references.
    pub fn resolve(&self, name: &str) -> Option<ObjectId> {
        self.0.resolve_oid(name).ok().flatten()
    }

    /// All references below `prefix` with their ids, sorted by name;
    /// dangling symbolic references are left out.
    pub fn list(&self, prefix: &str) -> Vec<(String, ObjectId)> {
        let items = self
            .0
            .iter(&IterOptions::prefix(prefix))
            .unwrap_or_default();
        items
            .into_iter()
            .filter_map(|item| match item {
                IterItem::Ref(r) => {
                    let oid = self.resolve(&r.name)?;
                    Some((r.name, oid))
                }
                _ => None,
            })
            .collect()
    }

    /// The reference `HEAD` points to, if it is symbolic.
    pub fn head_target(&self) -> Option<String> {
        match self.0.read_raw("HEAD").ok()?? {
            Target::Symbolic(t) => Some(t),
            Target::Object(_) => None,
        }
    }

    /// The target of the symbolic reference `name`.
    pub fn symref_target(&self, name: &str) -> Option<String> {
        match self.0.read_raw(name).ok()? {
            Some(Target::Symbolic(t)) => Some(t),
            _ => None,
        }
    }
}

/// The target of the symbolic `HEAD` in the git directory `dir` (the file,
/// or in a reftable repository the value in the stack).
pub fn symbolic_head(dir: &Path) -> Option<String> {
    let head = rgit_refs::read_head_text(dir).ok()?;
    head.strip_prefix("ref: ").map(|t| t.trim_end().to_string())
}

/// The work tree that has the branch `name` checked out, as a key for
/// [`super::Backend::update_worktree`]: the empty string for the main work
/// tree of a non-bare repository (whose `HEAD` is `head`), else the git
/// directory `worktrees/<id>` of a linked one. `git_dir` is the common
/// directory.
pub fn checked_out(git_dir: &Path, bare: bool, head: Option<&str>, name: &str) -> Option<String> {
    if !bare && head == Some(name) {
        return Some(String::new());
    }
    let dir = git_dir.join("worktrees");
    let mut ids: Vec<PathBuf> = std::fs::read_dir(&dir)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    ids.sort();
    ids.into_iter()
        .find(|wt| symbolic_head(wt).as_deref() == Some(name))
        .map(|wt| wt.to_string_lossy().into_owned())
}

/// The `ng` reason for a failed reference update.
pub fn failure_reason(e: &TransactionError) -> &'static str {
    use LockReason as L;
    match e {
        TransactionError::CannotLock { reason, .. } => match reason {
            L::Unresolvable(_) | L::MissingButExpected(_) => m::REASON_REF_NOT_EXIST,
            L::IsAt { .. } => m::REASON_REF_OLD_VALUE,
            L::AlreadyExists | L::DanglingSymrefExists => m::REASON_REF_EXISTS,
            L::BlockingDirectory { .. } | L::NameConflict { .. } | L::CannotProcessBoth { .. } => {
                m::REASON_REF_CONFLICT
            }
            L::ExpectedSymref(_) => m::REASON_REF_EXPECTED_SYMREF,
            _ => m::REASON_FAILED_REF,
        },
        TransactionError::NameConflict { .. } | TransactionError::CannotProcessBoth { .. } => {
            m::REASON_REF_CONFLICT
        }
        // The object checks of the update (missing object, non-commit on
        // a branch).
        TransactionError::Rejected(msg) if msg.starts_with("trying to write ") => {
            m::REASON_REF_NEW_VALUE
        }
        _ => m::REASON_FAILED_REF,
    }
}

/// Makes the hooks of one transaction (object checks, reflog entries, the
/// `reference-transaction` hook); asked once for each transaction.
pub type MakeHooks<'a> = dyn FnMut() -> Box<dyn RefHooks + 'a> + 'a;

fn update_one(
    store: &dyn RefStore,
    hash: HashKind,
    make_hooks: &mut MakeHooks<'_>,
    changes: &[RefChange],
) -> Result<(), TransactionError> {
    let mut hooks = make_hooks();
    let mut tx = Transaction::new(store);
    for c in changes {
        let u = if c.new.is_null() {
            RefUpdate::delete(c.name.clone(), hash, c.old)
        } else {
            match c.old {
                Some(o) if o.is_null() => RefUpdate::create(c.name.clone(), c.new),
                old => RefUpdate::update(c.name.clone(), c.new, old),
            }
        };
        tx.push(u.message("push"))?;
    }
    tx.commit(&mut *hooks)
}

/// Applies the reference changes of a push to `store`. With `atomic` all
/// or nothing (an `Err` with the message fails all); otherwise one result
/// per change.
///
/// # Errors
/// With `atomic`, the message of the failed transaction.
pub fn update_refs(
    store: &dyn RefStore,
    hash: HashKind,
    make_hooks: &mut MakeHooks<'_>,
    changes: &[RefChange],
    atomic: bool,
) -> Result<Vec<Result<(), RefFailure>>, String> {
    if atomic {
        return update_one(store, hash, make_hooks, changes)
            .map(|()| changes.iter().map(|_| Ok(())).collect())
            .map_err(|e| e.to_string());
    }
    // Like git's transaction that rejects single updates: the expected old
    // values are checked first, the rest goes into one transaction. Should
    // that fail (a conflict found while locking), each update is tried on
    // its own.
    let refs = RefsView(store);
    let mut results: Vec<Result<(), RefFailure>> = Vec::new();
    let mut good = Vec::new();
    for c in changes {
        let current = refs.resolve(&c.name);
        let reason = match (c.old, current) {
            (Some(o), Some(_)) if o.is_null() && !c.new.is_null() => {
                Some(LockReason::AlreadyExists)
            }
            (Some(o), None) if !o.is_null() => Some(LockReason::Unresolvable(c.name.clone())),
            (Some(o), Some(cur)) if !o.is_null() && o != cur => Some(LockReason::IsAt {
                actual: cur.to_hex(),
                expected: o.to_hex(),
            }),
            _ => None,
        };
        match reason {
            Some(reason) => {
                let e = TransactionError::CannotLock {
                    name: c.name.clone(),
                    reason,
                };
                results.push(Err(RefFailure {
                    reason: failure_reason(&e).to_string(),
                    message: e.to_string(),
                }));
            }
            None => {
                good.push(c.clone());
                results.push(Ok(()));
            }
        }
    }
    if good.is_empty() || update_one(store, hash, make_hooks, &good).is_ok() {
        return Ok(results);
    }
    let mut k = 0;
    for (i, c) in changes.iter().enumerate() {
        if results[i].is_err() {
            continue;
        }
        debug_assert_eq!(&good[k], c);
        k += 1;
        results[i] =
            update_one(store, hash, make_hooks, std::slice::from_ref(c)).map_err(|e| RefFailure {
                reason: failure_reason(&e).to_string(),
                message: e.to_string(),
            });
    }
    Ok(results)
}
