// SPDX-License-Identifier: MIT
//! The stash as git stores it (ADR 0005, step 7, #729): a stash entry is
//! a commit `W` (the work tree state) with the parents `B` (`HEAD` when it
//! was made), `I` (the index) and, with untracked files, `U`; the entries
//! are the reflog of `refs/stash`, newest first.
//!
//! This module reads entries ([`entries`], [`parts`], [`reflog_position`]),
//! writes them ([`write_commits`], [`store`]) and removes them
//! ([`drop_entry`]); [`keep_new`] is the index after an application
//! without `--index`. The command line and the library build `push`,
//! `apply`, `pop` and `branch` from these.

use rgit_hash::{HashKind, ObjectId};
use rgit_ident::ident::{Resolver, Role, Strictness};
use rgit_index::{AddOptions, Entry, Index, Mode, PathOptions, Stage};
use rgit_object::{Commit, Signature, SignatureRef};
use rgit_odb::ObjectDatabase;
use rgit_refs::reflog::{Entry as ReflogEntry, FilesReflog};
use rgit_refs::{RefHooks, RefStore, RefUpdate, Transaction};

use crate::error::{Error, Result};
use crate::messages::stash as msg;

/// The reference whose reflog holds the stash entries.
pub const STASH_REF: &str = "refs/stash";

/// The parts of a stash entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Parts {
    /// The stash commit `W`.
    pub w: ObjectId,
    /// Its tree: the work tree state.
    pub w_tree: ObjectId,
    /// `B`: the commit `HEAD` was at.
    pub b_commit: ObjectId,
    /// The tree of `B`.
    pub b_tree: ObjectId,
    /// The tree of `I`: the index.
    pub i_tree: ObjectId,
    /// The tree of `U`, the untracked files, if they were stashed.
    pub u_tree: Option<ObjectId>,
}

/// The parts of the stash-like commit `w`, reading commits with
/// `read_commit`; `None` when `w` is not stash-like (`'<rev>' is not a
/// stash-like commit`).
pub fn parts(read_commit: &dyn Fn(&ObjectId) -> Option<Commit>, w: ObjectId) -> Option<Parts> {
    let tree_and_parents = |id: &ObjectId| -> Option<(ObjectId, Vec<ObjectId>)> {
        let c = read_commit(id)?;
        Some((c.tree().ok()?, c.parents().ok()?))
    };
    let (w_tree, parents) = tree_and_parents(&w)?;
    if parents.len() < 2 {
        return None;
    }
    let (b_tree, _) = tree_and_parents(&parents[0])?;
    let (i_tree, _) = tree_and_parents(&parents[1])?;
    let u_tree = match parents.get(2) {
        Some(u) => Some(tree_and_parents(u)?.0),
        None => None,
    };
    Some(Parts {
        w,
        w_tree,
        b_commit: parents[0],
        b_tree,
        i_tree,
        u_tree,
    })
}

/// The entries of the stash reflog in `logs`, newest first
/// (`stash@{0}` first).
#[must_use]
pub fn entries(logs: &FilesReflog) -> Vec<ReflogEntry> {
    let mut v = logs.read(STASH_REF).ok().flatten().unwrap_or_default();
    v.reverse();
    v
}

/// The position (newest first) in `entries` of the entry `rev`
/// (`<ref>@{<n>}` or `<ref>@{<date>}`) names.
#[must_use]
pub fn reflog_position(
    rev: &str,
    entries: &[ReflogEntry],
    date: &rgit_date::DateContext,
) -> Option<usize> {
    let start = rev.find("@{")?;
    let spec = rev[start + 2..].strip_suffix('}')?;
    match rgit_refs::reflog::Selector::parse(spec, date)? {
        rgit_refs::reflog::Selector::Nth(n) => (n < entries.len()).then_some(n),
        sel => {
            let mut oldest_first: Vec<ReflogEntry> = entries.to_vec();
            oldest_first.reverse();
            let target = rgit_refs::reflog::lookup::Target {
                refname: STASH_REF,
                display: STASH_REF,
                current: None,
            };
            let r = rgit_refs::reflog::resolve(&oldest_first, sel, target).ok()?;
            r.index.map(|i| entries.len() - 1 - i)
        }
    }
}

/// Removes the entry at `pos` of `entries` (newest first) from the stash
/// reflog: `refs/stash` moves to the newest remaining entry (or is
/// deleted with its reflog after the last one) and the old values of the
/// remaining entries are rewritten so the chain stays continuous.
/// `hooks` must not write reflog entries of their own.
///
/// # Errors
/// git's text of the failed reference or reflog update.
pub fn drop_entry(
    store: &dyn RefStore,
    hooks: &mut dyn RefHooks,
    logs: &FilesReflog,
    hash: HashKind,
    mut entries: Vec<ReflogEntry>,
    pos: usize,
) -> std::result::Result<(), String> {
    entries.remove(pos);
    entries.reverse();
    let mut prev = hash.null();
    for e in &mut entries {
        e.old = prev;
        prev = e.new;
    }
    let mut tx = Transaction::new(store);
    match entries.last() {
        None => {
            tx.push(RefUpdate::delete(STASH_REF, hash, None))
                .and_then(|()| tx.commit(hooks))
                .map_err(|e| e.to_string())?;
            let _ = logs.delete(STASH_REF);
        }
        Some(newest) => {
            tx.push(RefUpdate::update(STASH_REF, newest.new, None))
                .and_then(|()| tx.commit(hooks))
                .map_err(|e| e.to_string())?;
            logs.write_entries(STASH_REF, &entries)
                .map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

/// Points `refs/stash` at the stash commit `w` with the reflog entry
/// `message` (`git stash store`).
///
/// # Errors
/// git's text of the failed update.
pub fn store(
    store: &dyn RefStore,
    hooks: &mut dyn RefHooks,
    w: ObjectId,
    message: &str,
) -> std::result::Result<(), String> {
    let update = RefUpdate::update(STASH_REF, w, None)
        .message(message)
        .create_reflog(true);
    let mut tx = Transaction::new(store);
    tx.push(update)
        .and_then(|()| tx.commit(hooks))
        .map_err(|e| e.to_string())
}

/// Why [`signature`] failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignatureError {
    /// The date of the environment cannot be parsed: what git prints
    /// (with its `fatal: ` and line feed).
    Date(String),
    /// The identity does not parse as a signature (its text).
    Invalid(String),
}

/// The identity for `role` of a stash commit; without a configured one,
/// git's fallback identity (`git stash <git@stash>`) instead of failing.
///
/// # Errors
/// [`SignatureError`].
pub fn signature(
    resolver: &Resolver<'_>,
    role: Role,
) -> std::result::Result<Signature, SignatureError> {
    let raw = match resolver.ident(role, Strictness::Strict) {
        Ok(ident) => ident.to_bstring().to_vec(),
        Err(_) => {
            let (time, tz) = resolver
                .date(role)
                .map_err(|e| SignatureError::Date(e.stderr_text()))?;
            let sign = if tz < 0 { '-' } else { '+' };
            format!(
                "{} <{}> {time} {sign}{:04}",
                msg::FALLBACK_NAME,
                msg::FALLBACK_EMAIL,
                tz.abs()
            )
            .into_bytes()
        }
    };
    SignatureRef::parse(&raw)
        .and_then(|s| s.to_owned())
        .ok_or_else(|| SignatureError::Invalid(String::from_utf8_lossy(&raw).into_owned()))
}

/// `<branch>: <abbrev> <subject>`, what the messages of a stash entry
/// start with (`branch` is [`crate::messages::stash::NO_BRANCH`] on a
/// detached `HEAD`).
#[must_use]
pub fn base_message(branch: &str, abbrev: &str, subject: &str) -> String {
    format!("{branch}: {abbrev} {subject}")
}

/// The trees of a new stash entry.
#[derive(Debug, Clone, Copy)]
pub struct Trees {
    /// The index.
    pub i_tree: ObjectId,
    /// The untracked files (`--include-untracked`, `--all`).
    pub u_tree: Option<ObjectId>,
    /// The work tree state.
    pub w_tree: ObjectId,
}

/// The commits of a new stash entry.
#[derive(Debug, Clone)]
pub struct Created {
    /// The stash commit.
    pub w: ObjectId,
    /// The index commit.
    pub i: ObjectId,
    /// The untracked commit.
    pub u: Option<ObjectId>,
    /// The message of `W` (also the reflog message of `refs/stash`).
    pub message: String,
}

/// Writes a commit: `(tree, parents, message)` to its id.
pub type WriteCommit<'a, E> =
    &'a mut dyn FnMut(ObjectId, &[ObjectId], &[u8]) -> std::result::Result<ObjectId, E>;

/// Writes the commits of a stash entry on top of `head` with
/// `write(tree, parents, message)`: `I` (`index on <base>`), `U`
/// (`untracked files on <base>`, no parents) and `W` (`WIP on <base>`,
/// or `On <branch>: <message>` when the user gave one).
///
/// # Errors
/// The first failure of `write`.
pub fn write_commits<E>(
    write: WriteCommit<'_, E>,
    head: ObjectId,
    base: &str,
    branch: &str,
    message: Option<&str>,
    trees: Trees,
) -> std::result::Result<Created, E> {
    let i = write(trees.i_tree, &[head], msg::index_on(base).as_bytes())?;
    let u = match trees.u_tree {
        Some(t) => Some(write(t, &[], msg::untracked_on(base).as_bytes())?),
        None => None,
    };
    let message = match message {
        Some(m) => msg::on_branch(branch, m),
        None => msg::wip_on(base),
    };
    let mut parents = vec![head, i];
    parents.extend(u);
    let w = write(trees.w_tree, &parents, message.as_bytes())?;
    Ok(Created { w, i, u, message })
}

/// The index after a stash was applied without `--index`: the entries
/// of `old` (the files of the tree the index had before, with stat data
/// from `merged` where the entry did not change), plus the files the
/// stash added (in `merged` but not in `old`) staged. `merged` is the
/// index after the merge; its version and extensions are kept.
///
/// # Errors
/// An entry the index refuses.
pub fn keep_new(
    merged: &Index,
    mut old: Vec<(Vec<u8>, u32, ObjectId)>,
    paths: PathOptions,
) -> Result<Index> {
    old.sort_by(|a, b| a.0.cmp(&b.0));
    let in_old = |p: &[u8]| old.binary_search_by(|o| o.0.as_slice().cmp(p)).is_ok();
    let added: Vec<Entry> = merged
        .entries()
        .iter()
        .filter(|e| !in_old(e.path()))
        .cloned()
        .collect();
    let opts = AddOptions {
        paths,
        ok_to_replace: true,
        ..Default::default()
    };
    let mut index: Index = merged.clone();
    index.clear_entries();
    for (path, mode, id) in old {
        let keep = merged
            .get(&path, Stage::MERGED)
            .filter(|e| e.mode.0 == mode && e.id == id)
            .cloned();
        let entry = keep.unwrap_or_else(|| Entry::new(path, Stage::MERGED, Mode(mode), id));
        index
            .add(entry, opts)
            .map_err(|e| Error::fatal(e.to_string()))?;
    }
    for e in added {
        index
            .add(e, opts)
            .map_err(|e| Error::fatal(e.to_string()))?;
    }
    index.set_cache_tree(None);
    Ok(index)
}

/// The paths whose entries differ between the trees `a` and `b`, sorted.
///
/// # Errors
/// A tree that cannot be read.
pub fn changed_paths(
    odb: &ObjectDatabase,
    a: &ObjectId,
    b: &ObjectId,
) -> std::result::Result<Vec<Vec<u8>>, rgit_unpack::Error> {
    let a = rgit_unpack::tree_entries(odb, a)?;
    let b = rgit_unpack::tree_entries(odb, b)?;
    let key = |e: &Entry| (e.path().to_vec(), e.mode, e.id);
    let a: std::collections::HashSet<_> = a.iter().map(key).collect();
    let b: std::collections::HashSet<_> = b.iter().map(key).collect();
    let mut out: Vec<Vec<u8>> = a.symmetric_difference(&b).map(|k| k.0.clone()).collect();
    out.sort();
    out.dedup();
    Ok(out)
}
