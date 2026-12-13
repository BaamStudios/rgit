// SPDX-License-Identifier: MIT
//! Local ref updates of a fetch: the fast-forward and tag rules, writing
//! through reference transactions with reflog entries, and pruning.

use bstr::{BStr, BString, ByteSlice};
use rgit_hash::ObjectId;
use rgit_object::ObjectKind;
use rgit_protocol::v2::RemoteRef;
use rgit_refs::{RefHooks, RefStore, RefUpdate, Transaction};
use rgit_remote::RefspecSet;

use crate::refmap::Entry;
use crate::repo::LocalRepo;
use crate::{graph, messages};

/// What happened (or would happen) to one local ref.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// Created; the remote ref is a branch (`[new branch]`).
    NewBranch,
    /// Created; the remote ref is a tag (`[new tag]`).
    NewTag,
    /// Created; any other remote ref (`[new ref]`).
    NewRef,
    /// Fast-forwarded from `old`.
    FastForward(ObjectId),
    /// Forced (non-fast-forward) update from `old`.
    Forced(ObjectId),
    /// A tag moved from `old` (forced).
    TagUpdate(ObjectId),
    /// Already pointing at the new object.
    UpToDate,
    /// Not updated: not a fast-forward and not forced.
    RejectedNonFastForward,
    /// Not updated: an existing tag would change.
    RejectedTag,
    /// Not updated: a branch would point to a non-commit object.
    NotCommit(Box<Status>),
    /// The update was attempted but writing the ref failed.
    Failed(Box<Status>),
    /// Stored in `FETCH_HEAD` only.
    FetchHead,
    /// Deleted by `--prune`.
    Deleted,
}

impl Status {
    /// Whether the local ref was (or would be) changed.
    pub fn changes_ref(&self) -> bool {
        matches!(
            self,
            Status::NewBranch
                | Status::NewTag
                | Status::NewRef
                | Status::FastForward(_)
                | Status::Forced(_)
                | Status::TagUpdate(_)
        )
    }

    /// Whether the update was refused or failed (exit code 1).
    pub fn is_error(&self) -> bool {
        matches!(
            self,
            Status::RejectedNonFastForward
                | Status::RejectedTag
                | Status::Failed(_)
                | Status::NotCommit(_)
        )
    }

    fn reflog_message(&self) -> &'static str {
        match self {
            Status::NewBranch => messages::LOG_STORING_HEAD,
            Status::NewTag => messages::LOG_STORING_TAG,
            Status::NewRef => messages::LOG_STORING_REF,
            Status::FastForward(_) => messages::LOG_FAST_FORWARD,
            Status::Forced(_) => messages::LOG_FORCED_UPDATE,
            Status::TagUpdate(_) => messages::LOG_UPDATING_TAG,
            _ => "",
        }
    }
}

/// One line of the fetch summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefLine {
    /// The remote ref (full name); `None` for a pruned ref.
    pub remote: Option<BString>,
    /// The local ref (full name); `None` for `FETCH_HEAD` only.
    pub local: Option<BString>,
    /// The new object (the old one for a pruned ref).
    pub new: ObjectId,
    /// The value of the local ref before the fetch.
    pub old: Option<ObjectId>,
    /// The outcome.
    pub status: Status,
}

/// Decide the update of `entry` without writing anything.
pub fn decide(repo: &LocalRepo, entry: &Entry, force: bool) -> Status {
    decide_with(repo, entry, force, true)
}

/// [`decide`]; without `check_forced` a forced update is not checked and
/// counts as a fast-forward (`--no-show-forced-updates`).
pub fn decide_with(repo: &LocalRepo, entry: &Entry, force: bool, check_forced: bool) -> Status {
    let Some(local) = &entry.local else {
        return Status::FetchHead;
    };
    let local = rgit_bstr::from_bytes(local);
    let Some(old) = repo.resolve(&local) else {
        return if entry.remote.starts_with(b"refs/tags/") {
            Status::NewTag
        } else if entry.remote.starts_with(b"refs/heads/") {
            Status::NewBranch
        } else {
            Status::NewRef
        };
    };
    if old == entry.oid {
        return Status::UpToDate;
    }
    let forced = force || entry.force;
    if local.starts_with("refs/tags/") {
        return if forced {
            Status::TagUpdate(old)
        } else {
            Status::RejectedTag
        };
    }
    if forced && !check_forced {
        return Status::FastForward(old);
    }
    // Tags are peeled for the check, as in git: an annotated tag of a
    // descendant is a fast-forward (and then fails on a branch, which must
    // point to a commit).
    let commit = |id: &ObjectId| {
        graph::peel(&repo.odb, id).filter(|p| repo.kind(p) == Some(ObjectKind::Commit))
    };
    let fast_forward = match (commit(&old), commit(&entry.oid)) {
        (Some(o), Some(n)) => graph::is_ancestor(&repo.odb, &o, &n),
        _ => false,
    };
    if fast_forward {
        Status::FastForward(old)
    } else if forced {
        Status::Forced(old)
    } else {
        Status::RejectedNonFastForward
    }
}

/// Write the update `status` of `local` to `new`, with the reflog message
/// `<action>: <what>`. A failure turns the status into
/// [`Status::Failed`] (and the error is printed, as git does).
pub fn apply(
    repo: &LocalRepo,
    local: &BStr,
    new: ObjectId,
    status: Status,
    action: &str,
) -> Status {
    let msg = format!("{action}: {}", status.reflog_message());
    apply_with_message(repo, local, new, status, &msg)
}

/// [`apply`] with a complete reflog message (`clone: from <url>`).
pub fn apply_with_message(
    repo: &LocalRepo,
    local: &BStr,
    new: ObjectId,
    status: Status,
    msg: &str,
) -> Status {
    if !status.changes_ref() {
        return status;
    }
    // A branch must point to a commit.
    if local.starts_with(b"refs/heads/") && repo.kind(&new) != Some(ObjectKind::Commit) {
        repo.sink.error(&messages::non_commit_to_branch(
            &new.to_hex(),
            &rgit_bstr::from_bytes(local),
        ));
        return Status::NotCommit(Box::new(status));
    }
    let old = match &status {
        Status::FastForward(o) | Status::Forced(o) | Status::TagUpdate(o) => *o,
        _ => repo.hash.null(),
    };
    let update =
        RefUpdate::update(rgit_bstr::from_bytes(local).into_owned(), new, Some(old)).message(msg);
    match write(repo, update) {
        Ok(()) => status,
        Err(e) => {
            repo.sink.error(&e.to_string());
            Status::Failed(Box::new(status))
        }
    }
}

/// [`apply`] for several updates at once, as git writes a fetch without
/// `--atomic`: one transaction for all of them (in a reftable repository
/// one table). When that transaction fails on a single reference (a
/// lock, a name conflict), the updates are written one by one, so that
/// only the failing ones fail; a transaction refused as a whole (by the
/// `reference-transaction` hook) fails every update.
pub fn apply_all(
    repo: &LocalRepo,
    items: Vec<(BString, ObjectId, Status)>,
    action: &str,
) -> Vec<Status> {
    let mut out: Vec<Option<Status>> = Vec::with_capacity(items.len());
    let mut batch = Vec::new();
    for (i, (local, new, status)) in items.iter().enumerate() {
        if !status.changes_ref() {
            out.push(Some(status.clone()));
        } else if local.starts_with(b"refs/heads/") && repo.kind(new) != Some(ObjectKind::Commit) {
            repo.sink.error(&messages::non_commit_to_branch(
                &new.to_hex(),
                &rgit_bstr::from_bytes(local),
            ));
            out.push(Some(Status::NotCommit(Box::new(status.clone()))));
        } else {
            out.push(None);
            batch.push(i);
        }
    }
    let result = loop {
        let result = match batch.len() {
            0 => Ok(()),
            _ => {
                let mut hooks = FetchHooks {
                    reflog: repo.reflog_hooks(),
                    transaction: repo.transaction_hook.as_deref(),
                    odb: &repo.odb,
                };
                let store: &dyn RefStore = &repo.refs;
                let mut tx = Transaction::new(store);
                batch
                    .iter()
                    .map(|&i| {
                        let (local, new, status) = &items[i];
                        ref_update(local.as_bstr(), *new, status, action)
                    })
                    .try_for_each(|u| tx.push(u))
                    .and_then(|()| tx.commit(&mut hooks))
            }
        };
        // On a case-insensitive file system two names of the batch can
        // be one directory and one file; only the file's update fails.
        if let Err(rgit_refs::TransactionError::CannotProcessBoth { name, other }) = &result
            && repo.refs.options().ignore_case
            && let Some(pos) = batch
                .iter()
                .position(|&i| items[i].0.to_string().eq_ignore_ascii_case(name))
        {
            repo.sink
                .error(&rgit_refs::messages::cannot_process_both(name, other));
            let i = batch.remove(pos);
            out[i] = Some(Status::Failed(Box::new(items[i].2.clone())));
            continue;
        }
        break result;
    };
    match result {
        Ok(()) => {}
        Err(rgit_refs::TransactionError::Rejected(e)) => {
            repo.sink.error(&e.to_string());
            for &i in &batch {
                out[i] = Some(Status::Failed(Box::new(items[i].2.clone())));
            }
        }
        Err(e) if !rgit_fs::permission_failures(&e).is_empty() => {
            // The transaction cannot lock a ref and its permission bits
            // cannot be fixed: git says so as it happens, shows the refs
            // as updated and reports the error after the table.
            for p in rgit_fs::permission_failures(&e) {
                repo.sink
                    .error(&format!("cannot fix permission bits on {}", p.display()));
            }
            if let Ok(mut late) = repo.late_errors.lock() {
                late.push(e.to_string());
            }
        }
        Err(_) => {
            if repo.refs.options().ignore_case && !repo.refs.uses_reftable() {
                let names: Vec<String> = batch
                    .iter()
                    .map(|&i| items[i].0.to_string().to_ascii_lowercase())
                    .collect();
                let mut sorted = names.clone();
                sorted.sort();
                sorted.dedup();
                let distinct: std::collections::HashSet<_> =
                    batch.iter().map(|&i| items[i].0.to_string()).collect();
                if sorted.len() < distinct.len() {
                    repo.sink.error(messages::CASE_INSENSITIVE_FS);
                }
            }
            for &i in &batch {
                let (local, new, status) = &items[i];
                out[i] = Some(apply(repo, local.as_bstr(), *new, status.clone(), action));
            }
        }
    }
    out.into_iter()
        .zip(items)
        .map(|(done, (_, _, status))| done.unwrap_or(status))
        .collect()
}

/// The [`RefUpdate`] that [`apply`] would write for `status`.
pub fn ref_update(local: &BStr, new: ObjectId, status: &Status, action: &str) -> RefUpdate {
    let old = match status {
        Status::FastForward(o) | Status::Forced(o) | Status::TagUpdate(o) => Some(*o),
        _ => None,
    };
    let msg = format!("{action}: {}", status.reflog_message());
    let old = old.unwrap_or_else(|| new.kind().null());
    RefUpdate::update(rgit_bstr::from_bytes(local).into_owned(), new, Some(old)).message(msg)
}

/// The reflog writer and the caller's `reference-transaction` hook.
struct FetchHooks<'a> {
    reflog: Option<rgit_refs::reflog::ReflogWriter>,
    transaction: Option<&'a crate::repo::TransactionHook>,
    /// For the peeled value of tags (stored by the reftable backend).
    odb: &'a rgit_odb::ObjectDatabase,
}

impl RefHooks for FetchHooks<'_> {
    fn reflog_append(&mut self, update: &rgit_refs::ReflogUpdate) -> Result<(), String> {
        match &mut self.reflog {
            Some(w) => w.reflog_append(update),
            None => Ok(()),
        }
    }

    fn reflog_delete(&mut self, name: &str) {
        if let Some(w) = &mut self.reflog {
            w.reflog_delete(name);
        }
    }

    fn peel(&mut self, oid: &ObjectId) -> Option<ObjectId> {
        match crate::graph::peel(self.odb, oid) {
            Some(p) if p != *oid => Some(p),
            _ => None,
        }
    }

    fn reference_transaction(
        &mut self,
        state: rgit_refs::HookState,
        updates: &[(String, String, String)],
    ) -> Result<(), String> {
        match self.transaction {
            Some(hook) if !updates.is_empty() => hook(state, updates),
            _ => Ok(()),
        }
    }
}

/// Run several reference updates in one transaction (`--atomic`).
pub fn write_all(repo: &LocalRepo, updates: Vec<RefUpdate>) -> Result<(), String> {
    if updates.is_empty() {
        return Ok(());
    }
    let mut hooks = FetchHooks {
        reflog: repo.reflog_hooks(),
        transaction: repo.transaction_hook.as_deref(),
        odb: &repo.odb,
    };
    let hooks: &mut dyn RefHooks = &mut hooks;
    let store: &dyn RefStore = &repo.refs;
    let mut tx = Transaction::new(store);
    for u in updates {
        tx.push(u).map_err(|e| e.to_string())?;
    }
    tx.commit(hooks).map_err(|e| e.to_string())
}

/// Run one reference update (any [`RefUpdate`], e.g. a symref creation)
/// with the repository's reflog hooks.
pub fn write(repo: &LocalRepo, update: RefUpdate) -> Result<(), String> {
    let mut hooks = FetchHooks {
        reflog: repo.reflog_hooks(),
        transaction: repo.transaction_hook.as_deref(),
        odb: &repo.odb,
    };
    let hooks: &mut dyn RefHooks = &mut hooks;
    let store: &dyn RefStore = &repo.refs;
    let mut tx = Transaction::new(store);
    tx.push(update).map_err(|e| e.to_string())?;
    tx.commit(hooks).map_err(|e| e.to_string())
}

/// Local refs that a pattern refspec of `specs` would update but whose
/// remote ref no longer exists in `refs`, with their current object.
pub fn stale_refs(
    repo: &LocalRepo,
    specs: &RefspecSet,
    refs: &[RemoteRef],
) -> Vec<(BString, ObjectId)> {
    let mut out: Vec<(BString, ObjectId)> = Vec::new();
    for spec in specs.positive() {
        if !spec.pattern {
            continue;
        }
        let Some(dst) = &spec.dst else { continue };
        let prefix = rgit_bstr::from_bytes(dst.split_str("*").next().unwrap_or(b"")).into_owned();
        // Only directories: `refs/remotes/origin/` lists below it.
        let list_prefix = match prefix.rfind('/') {
            Some(i) => &prefix[..=i],
            None => "",
        };
        for (name, oid) in repo.list_refs(list_prefix) {
            // Symbolic refs (`refs/remotes/<name>/HEAD`) are not pruned.
            if matches!(
                repo.refs.read_raw(&name),
                Ok(Some(rgit_refs::Target::Symbolic(_)))
            ) {
                continue;
            }
            // Names that are not UTF-8 are escaped; match their bytes.
            let raw = rgit_bstr::to_bytes(&name).into_owned();
            let Some(src) = spec.map_dst(&raw) else {
                continue;
            };
            if specs.is_excluded(&src) {
                continue;
            }
            if refs.iter().any(|r| r.name == src.as_slice()) {
                continue;
            }
            let name = BString::from(raw);
            if !out.iter().any(|(n, _)| n == &name) {
                out.push((name, oid));
            }
        }
    }
    // git goes through the local refs once, in name order.
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Delete a pruned ref (and its reflog).
pub fn delete(repo: &LocalRepo, name: &BStr, old: ObjectId) -> Result<(), String> {
    write(
        repo,
        RefUpdate::delete(
            rgit_bstr::from_bytes(name).into_owned(),
            repo.hash,
            Some(old),
        )
        .no_deref(true),
    )
}
