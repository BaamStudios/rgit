// SPDX-License-Identifier: MIT
//! Branch operations shared by `git branch`, `git switch` and the library:
//! branch names, the tracking configuration (`branch.<name>.remote` and
//! `.merge`), and renaming or copying a branch with its reflog, its
//! configuration and the `HEAD`s of the worktrees on it (ADR 0005, step 8,
//! #730).

use std::io::Write as _;
use std::path::{Path, PathBuf};

use bstr::ByteSlice;
use rgit_config::write as config_write;
use rgit_config::{ConfigSet, EditError, SetRequest, ValuePattern};
use rgit_fs::{LockOptions, SharedRepository};
use rgit_hash::ObjectId;
use rgit_refs::files::FilesStore;
use rgit_refs::name::check_branch_name;
use rgit_refs::{RefStore, RefUpdate, Target, Transaction};
use rgit_remote::{BranchConfig, Remotes};
use rgit_repo::Setup;
use rgit_revwalk::revision::{Flags, Resolver};

use crate::messages::branch as msg;
use crate::ref_update::{ObjectInfo, UpdateHooks};
use crate::tracking::{Applied, AutoSetup, Track, TrackingError};
use crate::worktrees::{self, Worktree};
use crate::{Diagnostic, Error, Result};

/// Whether `name` can be the short name of a new branch
/// (`git check-ref-format --branch`, and not `HEAD`).
pub fn is_valid_name(name: &str) -> bool {
    name != "HEAD" && check_branch_name(name.as_bytes()).is_ok()
}

/// The configuration key `branch.<name>.<var>` as the bytes git uses: a
/// branch name that is not UTF-8 (escaped by [`rgit_bstr`]) is spelled
/// with its raw bytes in the section header. An empty `var` gives the
/// section name.
pub fn config_key(name: &str, var: &str) -> Vec<u8> {
    let mut key = b"branch.".to_vec();
    key.extend_from_slice(&rgit_bstr::to_bytes(name));
    if !var.is_empty() {
        key.push(b'.');
        key.extend_from_slice(var.as_bytes());
    }
    key
}

/// Remotes whose fetch refspecs map the remote-tracking reference `full`
/// back to a reference of the remote: `(remote, remote ref)` in
/// configuration order.
///
/// # Errors
/// An invalid `remote.*` configuration.
pub fn remotes_mapping(
    config: &ConfigSet,
    git_dir: &Path,
    full: &str,
) -> Result<Vec<(String, String)>> {
    let remotes = Remotes::from_config(config).map_err(|e| Error::from_source(&e))?;
    let names: Vec<String> = remotes
        .names()
        .map(|n| n.to_str_lossy().into_owned())
        .collect();
    let mut out = Vec::new();
    for n in names {
        let Ok(r) = remotes.get(n.as_bytes(), Some(git_dir)) else {
            continue;
        };
        if let Some(src) = r.fetch.map_dst(full.as_bytes()) {
            out.push((n, src.to_str_lossy().into_owned()));
        }
    }
    Ok(out)
}

/// Sets (`add` false: replaces a single value), adds or unsets (`value`
/// `None`) one variable in the file `path`. More than one existing value
/// is only warned about (the returned diagnostic).
fn config_edit(
    path: &Path,
    shared: SharedRepository,
    key: &str,
    value: Option<&str>,
    add: bool,
) -> Result<Option<Diagnostic>> {
    let pattern = if add {
        ValuePattern::Never
    } else {
        ValuePattern::Any
    };
    // Names that are not UTF-8 go into the file as their raw bytes.
    let key = rgit_bstr::to_bytes(key);
    let value = value.map(rgit_bstr::to_bytes);
    let req = SetRequest {
        key: &key,
        value: value.as_deref(),
        pattern: &pattern,
        all: false,
        comment: None,
    };
    match config_write::set_in_file(path, &LockOptions::new(shared), &req) {
        Ok(()) => Ok(None),
        Err(e) => match e.edit_error() {
            Some(EditError::NothingToUnset) => Ok(None),
            Some(err @ EditError::MultipleValues { .. }) => {
                Ok(Some(Diagnostic::warning(err.to_string())))
            }
            _ => Err(Error::from_source(&e)),
        },
    }
}

/// Writes the tracking configuration of `branch` into the configuration
/// file `path`: `branch.<branch>.remote` = `remote`, one
/// `branch.<branch>.merge` per entry of `merges` (the old values go), and
/// with `rebase` `branch.<branch>.rebase` = `true`. Returns the warnings
/// (several old values of a variable).
///
/// # Errors
/// `rebase` with more than one merge reference, and a configuration file
/// that cannot be written.
pub fn write_upstream(
    path: &Path,
    shared: SharedRepository,
    branch: &str,
    remote: &str,
    merges: &[String],
    rebase: bool,
) -> Result<Vec<Diagnostic>> {
    if rebase && merges.len() > 1 {
        return Err(Error::fatal(msg::MULTIPLE_REFS_REBASE));
    }
    let mut warnings = Vec::new();
    let mut edit = |key: String, value: Option<&str>, add: bool| -> Result<()> {
        warnings.extend(config_edit(path, shared, &key, value, add)?);
        Ok(())
    };
    edit(format!("branch.{branch}.remote"), Some(remote), false)?;
    edit(format!("branch.{branch}.merge"), None, false)?;
    for m in merges {
        edit(format!("branch.{branch}.merge"), Some(m), true)?;
    }
    if rebase {
        edit(format!("branch.{branch}.rebase"), Some("true"), false)?;
    }
    Ok(warnings)
}

/// Removes `branch.<branch>.remote` and `branch.<branch>.merge` from the
/// configuration file `path` (`git branch --unset-upstream`).
///
/// # Errors
/// A configuration file that cannot be written.
pub fn unset_upstream(path: &Path, shared: SharedRepository, branch: &str) -> Result<()> {
    for var in ["remote", "merge"] {
        let key = config_key(branch, var);
        let pattern = ValuePattern::Any;
        let req = SetRequest {
            key: &key,
            value: None,
            pattern: &pattern,
            all: true,
            comment: None,
        };
        match config_write::set_in_file(path, &LockOptions::new(shared), &req) {
            Ok(()) => {}
            Err(e) if e.exit_code() == 5 => {}
            Err(e) => return Err(Error::from_source(&e)),
        }
    }
    Ok(())
}

/// Removes the section `branch.<branch>` from the configuration file
/// `path`, if there is one (after deleting the branch).
pub fn remove_config(path: &Path, shared: SharedRepository, branch: &str) {
    let _ = config_write::rename_section_in_file(
        path,
        &LockOptions::new(shared),
        &config_key(branch, ""),
        None,
    );
}

/// `core.logAllRefUpdates` as a yes or no (default: there is a work tree).
pub fn log_all_ref_updates(setup: &Setup, config: &ConfigSet) -> bool {
    match config.bool("core.logallrefupdates") {
        Ok(Some(v)) => v,
        _ => setup.work_tree.is_some(),
    }
}

/// What the branch operations work on.
pub struct Context<'a, O: ObjectInfo + ?Sized> {
    /// The repository.
    pub setup: &'a Setup,
    /// Its configuration.
    pub config: &'a ConfigSet,
    /// Its `core.sharedRepository` (`Repo::shared`).
    pub shared: SharedRepository,
    /// Its reference store.
    pub store: &'a FilesStore,
    /// The objects (peeling start points).
    pub objects: &'a O,
    /// The branch `HEAD` points to (short name), also when unborn.
    pub current: Option<&'a str>,
    /// Makes the hooks of one reference transaction.
    pub hooks: &'a dyn Fn() -> UpdateHooks<'a, O>,
}

impl<O: ObjectInfo + ?Sized> Context<'_, O> {
    /// The configuration file of the repository.
    pub fn config_path(&self) -> PathBuf {
        rgit_fs::path::join(&self.setup.common_dir, "config")
    }

    /// The commit of branch `name` (short), if it exists.
    pub fn branch_oid(&self, name: &str) -> Option<ObjectId> {
        match self.store.read_raw(&format!("refs/heads/{name}")) {
            Ok(Some(Target::Object(oid))) => Some(oid),
            _ => None,
        }
    }

    /// The top of this worktree as git shows it (the git directory of a
    /// bare repository).
    pub fn worktree_path(&self) -> String {
        self.setup
            .work_tree
            .as_deref()
            .unwrap_or(&self.setup.git_dir)
            .display()
            .to_string()
    }

    /// The worktree (other than this one) that has branch `name` checked
    /// out, as git shows it.
    pub fn used_elsewhere(&self, name: &str) -> Option<String> {
        worktrees::checked_out_elsewhere(self.setup, self.config, &format!("refs/heads/{name}"))
            .map(|p| p.display().to_string())
    }

    /// Whether `HEAD` is a symbolic reference (not detached).
    pub fn head_attached(&self) -> bool {
        matches!(self.store.read_raw("HEAD"), Ok(Some(Target::Symbolic(_))))
    }

    /// The worktree that has branch `name` checked out (this one, also
    /// when a rebase here works on it, or another one), as git shows it.
    pub fn used_by(&self, name: &str) -> Option<String> {
        if self.current == Some(name) && self.head_attached() {
            return Some(self.worktree_path());
        }
        if worktrees::busy_here(self.setup, &format!("refs/heads/{name}"))
            == Some(worktrees::Busy::Rebase)
        {
            return Some(self.worktree_path());
        }
        self.used_elsewhere(name)
    }

    /// The upstream reference of branch `name` from its configuration.
    pub fn upstream_of(&self, name: &str) -> Option<String> {
        let b = BranchConfig::from_config(self.config, &rgit_bstr::to_bytes(name)).ok()?;
        let remotes = Remotes::from_config(self.config).ok()?;
        rgit_remote::upstream_ref(&remotes, Some(&self.setup.git_dir), Some(&b))
            .ok()
            .map(|r| rgit_bstr::from_vec(r.into()))
    }

    /// Runs one update in its own transaction.
    ///
    /// # Errors
    /// The transaction failed; the text is git's message.
    pub fn run_tx(&self, update: RefUpdate, hooks: &mut UpdateHooks<'_, O>) -> Result<()> {
        let mut tx = Transaction::new(self.store);
        tx.push(update)
            .and_then(|()| tx.commit(hooks))
            .map_err(|e| Error::from_source(&e))
    }
}

/// git's report when the old branch cannot be deleted after the new one
/// was made: the reason, then `unable to delete old <ref>`, then (the
/// branch is put back) the failure to lock it again for the rollback and
/// the fatal `branch rename failed`. Only when a lock failed to fix its
/// permission bits do both lock attempts fail; otherwise the first error is
/// what is reported.
fn rename_rollback(
    shared: rgit_fs::SharedRepository,
    old_ref: &str,
    first: Error,
    failed: &str,
) -> Error {
    let Some(lock_path) = first.permission_failures().first().cloned() else {
        return first;
    };
    let mut diagnostics = Vec::new();
    let (kind, earlier) = first.clone_parts();
    diagnostics.extend(earlier);
    let text = match &kind {
        crate::ErrorKind::Fatal(m) => m.clone(),
        _ => return Error::new(kind).with_diagnostics(diagnostics),
    };
    // The notes of the first failure come before its text.
    let mut notes = Vec::new();
    notes.push(Diagnostic {
        level: rgit_messages::Level::Error,
        text: format!("cannot fix permission bits on {}", lock_path.display()),
        permission_path: Some(lock_path.clone()),
    });
    notes.push(Diagnostic::error(text));
    notes.push(Diagnostic::error(msg::unable_to_delete_old(old_ref)));
    let target = lock_path
        .to_str()
        .and_then(|p| p.strip_suffix(rgit_fs::LOCK_SUFFIX))
        .map(std::path::PathBuf::from);
    if let Some(target) = target {
        if let Err(e) = rgit_fs::LockFile::acquire(&target, &rgit_fs::LockOptions::new(shared)) {
            notes.extend(Diagnostic::permission_notes(&e));
            notes.push(Diagnostic::error(msg::unable_to_lock_for_rollback(
                old_ref,
                &e.to_string(),
            )));
        }
    }
    diagnostics.extend(notes);
    Error::fatal(failed).with_diagnostics(diagnostics)
}

/// The commit `spec` names, quietly (`None` if it names nothing).
fn resolve(r: &Resolver<'_>, spec: &str) -> Option<ObjectId> {
    let flags = Flags {
        quiet: true,
        ..Flags::default()
    };
    r.resolve_with(spec, flags).ok()
}

/// How [`create`] makes a branch.
#[derive(Debug, Clone, Copy, Default)]
#[non_exhaustive]
pub struct CreateOptions {
    /// Move an existing branch (`-f`), unless a worktree has it checked
    /// out.
    pub force: bool,
    /// Create its reflog whatever `core.logAllRefUpdates` says
    /// (`--create-reflog`).
    pub create_reflog: bool,
    /// The tracking asked for (`--track`, `--no-track`).
    pub track: Track,
    /// `branch.autoSetupMerge` and `branch.autoSetupRebase`.
    pub auto: AutoSetup,
}

impl CreateOptions {
    /// Options with the tracking settings `auto`.
    pub fn new(auto: AutoSetup) -> CreateOptions {
        CreateOptions {
            auto,
            ..CreateOptions::default()
        }
    }

    /// [`CreateOptions::force`].
    #[must_use]
    pub fn with_force(mut self, force: bool) -> CreateOptions {
        self.force = force;
        self
    }

    /// [`CreateOptions::create_reflog`].
    #[must_use]
    pub fn with_create_reflog(mut self, yes: bool) -> CreateOptions {
        self.create_reflog = yes;
        self
    }

    /// [`CreateOptions::track`].
    #[must_use]
    pub fn with_track(mut self, track: Track) -> CreateOptions {
        self.track = track;
        self
    }
}

/// What [`create`] did.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Created {
    /// The commit the branch points to.
    pub id: ObjectId,
    /// What the branch pointed to before (a forced create).
    pub previous: Option<ObjectId>,
    /// The tracking set up, if any.
    pub tracking: Option<Applied>,
}

/// `git branch [-f] <name> [<start>]`: creates branch `name` (short) at
/// the commit `start` names (`None`: where `HEAD` is), with the reflog
/// message `branch: Created from <start>` (or `Reset to` when forced), and
/// sets up its tracking (`--track`, `branch.autoSetupMerge`).
///
/// A start point may also be `<a>...<b>` (their single merge base); a tag
/// is peeled.
///
/// # Errors
/// `name` is no valid branch name or exists (without `force`) or is
/// checked out; the start point is ambiguous or names nothing (a
/// dangling symbolic reference of its name is warned about); tracking
/// cannot be set up as asked ([`TrackingError`]); the transaction failed.
pub fn create<O: ObjectInfo + ?Sized>(
    c: &Context<'_, O>,
    resolver: &Resolver<'_>,
    name: &str,
    start: Option<&str>,
    options: &CreateOptions,
) -> std::result::Result<Created, TrackingError> {
    if !is_valid_name(name) {
        return Err(Error::fatal(msg::not_valid_branch_name(name)).into());
    }
    let refname = format!("refs/heads/{name}");
    let existing = match c.store.read_raw(&refname) {
        Ok(Some(_)) if !options.force => {
            return Err(Error::fatal(msg::already_exists(name)).into());
        }
        Ok(Some(_)) => c.store.resolve_oid(&refname).ok().flatten(),
        _ => None,
    };
    if existing.is_some() {
        if let Some(path) = c.used_by(name) {
            return Err(Error::fatal(msg::cannot_force_update_checked_out(name, &path)).into());
        }
    }
    // Without a start point the current branch is looked up by its full
    // name (a tag of the same name must not make it ambiguous).
    let (start, lookup) = match start {
        Some(s) => (s.to_owned(), s.to_owned()),
        None => (
            crate::tracking::default_start(c.store),
            crate::tracking::default_start_ref(c.store),
        ),
    };
    let oid = resolve(resolver, &lookup)
        .or_else(|| merge_base_start(c, resolver, &lookup))
        .map(|id| c.objects.peel_tag(&id).unwrap_or(id));
    let dwim = resolver
        .dwim_ref(&lookup)
        .map_err(|e| Error::from_source(&e))?;
    let plan = crate::tracking::plan(
        c.config,
        &c.setup.git_dir,
        name,
        &lookup,
        dwim,
        oid.is_some(),
        options.track,
        &options.auto,
    )?;
    let Some(oid) = oid else {
        // A name that only matches a symbolic reference pointing nowhere.
        let mut warnings = Vec::new();
        for pattern in ["", "refs/", "refs/tags/", "refs/heads/", "refs/remotes/"] {
            for suffix in ["", "/HEAD"] {
                if suffix == "/HEAD" && pattern != "refs/remotes/" {
                    continue;
                }
                let full = format!("{pattern}{lookup}{suffix}");
                if let Ok(Some(Target::Symbolic(_))) = c.store.read_raw(&full) {
                    if resolve(resolver, &full).is_none() {
                        warnings.push(Diagnostic::warning(msg::ignoring_dangling_symref(&full)));
                    }
                }
            }
        }
        return Err(TrackingError::InvalidStart { start, warnings });
    };
    let mut hooks = (c.hooks)();
    let update = match existing {
        Some(old) => {
            RefUpdate::update(refname.as_str(), oid, Some(old)).message(msg::reset_to(&start))
        }
        None => RefUpdate::create(refname.as_str(), oid).message(msg::created_from(&start)),
    };
    let mut tx = Transaction::new(c.store);
    tx.push(update.create_reflog(options.create_reflog))
        .and_then(|()| tx.commit(&mut hooks))
        .map_err(TrackingError::Transaction)?;
    let tracking = match plan {
        Some(plan) => Some(plan.apply(
            c.config,
            &c.setup.git_dir,
            &c.config_path(),
            c.shared,
            name,
            &options.auto,
        )?),
        None => None,
    };
    Ok(Created {
        id: oid,
        previous: existing,
        tracking,
    })
}

/// `<a>...<b>` as a start point: the single merge base of the two (a
/// missing side is `HEAD`).
fn merge_base_start<O: ObjectInfo + ?Sized>(
    c: &Context<'_, O>,
    resolver: &Resolver<'_>,
    start: &str,
) -> Option<ObjectId> {
    let (a, b) = start.split_once("...")?;
    let side = |s: &str| {
        let s = if s.is_empty() { "HEAD" } else { s };
        resolve(resolver, s).map(|id| c.objects.peel_tag(&id).unwrap_or(id))
    };
    let (a, b) = (side(a)?, side(b)?);
    let bases = resolver.merge_bases(&a, &b).ok()?;
    match bases.as_slice() {
        [one] => Some(*one),
        _ => None,
    }
}

/// What [`delete`] deleted.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Deleted {
    /// The commit the branch pointed to; `None` for a symbolic reference.
    pub id: Option<ObjectId>,
    /// What a symbolic branch pointed to.
    pub target: Option<String>,
    /// Warnings git prints (merged into its upstream but not into `HEAD`).
    pub warnings: Vec<Diagnostic>,
}

/// Why [`delete`] did not delete a branch; [`std::fmt::Display`] gives
/// git's `error: ` text.
#[derive(Debug)]
#[non_exhaustive]
pub enum DeleteError {
    /// A worktree has it checked out, or a bisection or rebase works on it.
    CheckedOut(String),
    /// There is no such branch.
    NotFound(String),
    /// Not merged into its upstream (or `HEAD`); git adds the
    /// `forceDeleteBranch` advice.
    NotMerged {
        /// The text of the error.
        message: String,
        /// Warnings printed before it.
        warnings: Vec<Diagnostic>,
    },
    /// The reference transaction failed.
    Failed(rgit_refs::TransactionError),
}

impl std::fmt::Display for DeleteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DeleteError::CheckedOut(m)
            | DeleteError::NotFound(m)
            | DeleteError::NotMerged { message: m, .. } => f.write_str(m),
            DeleteError::Failed(e) => std::fmt::Display::fmt(e, f),
        }
    }
}

impl std::error::Error for DeleteError {}

/// `git branch -d`/`-D` (`force`) of one branch `name` (short; with
/// `remote` a remote-tracking branch below `refs/remotes/`): the
/// reference, its reflog and (local branches) its `branch.<name>`
/// configuration. A symbolic branch goes by itself, whatever it points
/// to. Without `force` the branch must be merged into its upstream, or
/// into `head` when it has none.
///
/// # Errors
/// [`DeleteError`]; the caller goes on with the next branch.
pub fn delete<O: ObjectInfo + ?Sized>(
    c: &Context<'_, O>,
    resolver: &Resolver<'_>,
    name: &str,
    force: bool,
    remote: bool,
    head: Option<&ObjectId>,
) -> std::result::Result<Deleted, DeleteError> {
    let hash = c.setup.format.object_format;
    let refname = if remote {
        format!("refs/remotes/{name}")
    } else {
        format!("refs/heads/{name}")
    };
    // Checked out here, or a rebase or bisect here works on it.
    let busy = (!remote)
        .then(|| worktrees::busy_here(c.setup, &refname))
        .flatten();
    if busy == Some(worktrees::Busy::Bisect) && c.current != Some(name) {
        return Err(DeleteError::CheckedOut(msg::cannot_delete_for_bisect(
            name,
            &c.worktree_path(),
        )));
    }
    if !remote && ((c.current == Some(name) && !c.setup.is_bare()) || busy.is_some()) {
        return Err(DeleteError::CheckedOut(msg::cannot_delete_checked_out(
            name,
            &c.worktree_path(),
        )));
    }
    let run = |update: RefUpdate| {
        let mut hooks = (c.hooks)();
        let mut tx = Transaction::new(c.store);
        tx.push(update)
            .and_then(|()| tx.commit(&mut hooks))
            .map_err(DeleteError::Failed)
    };
    let oid = match c.store.read_raw(&refname) {
        Ok(Some(Target::Object(oid))) => oid,
        // A symbolic reference goes by itself, whatever it points to.
        Ok(Some(Target::Symbolic(target))) if !remote => {
            run(RefUpdate::symref_delete(refname.as_str(), hash, None).no_deref(true))?;
            return Ok(Deleted {
                id: None,
                target: Some(target),
                warnings: Vec::new(),
            });
        }
        _ if remote => return Err(DeleteError::NotFound(msg::remote_not_found(name))),
        _ => return Err(DeleteError::NotFound(msg::not_found(name))),
    };
    if let Some(path) = (!remote).then(|| c.used_elsewhere(name)).flatten() {
        let bisecting = worktrees::list(c.setup, false).iter().any(|w| {
            w.path.display().to_string() == path
                && std::fs::read_to_string(w.git_dir.join("BISECT_START"))
                    .is_ok_and(|s| s.trim_end() == name)
        });
        if bisecting {
            return Err(DeleteError::CheckedOut(msg::cannot_delete_for_bisect(
                name, &path,
            )));
        }
        return Err(DeleteError::CheckedOut(msg::cannot_delete_checked_out(
            name, &path,
        )));
    }
    let mut warnings = Vec::new();
    if !force && !remote && !merged_enough(c, resolver, name, &oid, head, &mut warnings) {
        return Err(DeleteError::NotMerged {
            message: msg::not_fully_merged(name),
            warnings,
        });
    }
    // As in git, no old value is expected: the hooks see the null id.
    run(RefUpdate::delete(refname.as_str(), hash, None).no_deref(true))?;
    if !remote {
        remove_config(&c.config_path(), c.shared, name);
    }
    Ok(Deleted {
        id: Some(oid),
        target: None,
        warnings,
    })
}

/// `branch -d`: the branch must be merged into its upstream, or into
/// `HEAD` when it has none. Warns when the two answers differ.
fn merged_enough<O: ObjectInfo + ?Sized>(
    c: &Context<'_, O>,
    resolver: &Resolver<'_>,
    name: &str,
    oid: &ObjectId,
    head: Option<&ObjectId>,
    warnings: &mut Vec<Diagnostic>,
) -> bool {
    let ancestor = |a: &ObjectId, b: &ObjectId| resolver.is_ancestor(a, b).unwrap_or(false);
    let upstream = c
        .upstream_of(name)
        .and_then(|r| resolve(resolver, &r).map(|o| (r, o)));
    let head_merged = head.is_some_and(|h| ancestor(oid, h));
    let Some((up_name, up_oid)) = upstream else {
        return head_merged;
    };
    let merged = ancestor(oid, &up_oid);
    if head.is_some() && merged != head_merged {
        warnings.push(Diagnostic::warning(if merged {
            msg::merged_to_upstream_not_head(name, &up_name)
        } else {
            msg::merged_to_head_not_upstream(name, &up_name)
        }));
    }
    merged
}

/// `git branch -m`/`-M` (`is_copy` false) and `-c`/`-C`: renames or
/// copies branch `old` to `new` (short names) with its reflog and its
/// `branch.<name>` configuration; on a rename, the `HEAD`s of the
/// worktrees on `old` follow. With `force` an existing `new` is
/// replaced, unless a worktree has it checked out.
///
/// `invalid_name` makes the error for a `new` that is no valid branch
/// name (the command line prints advice with it).
///
/// # Errors
/// git's messages: `old` does not exist or is being rebased or bisected,
/// `new` exists (without `force`) or is checked out, the reference
/// transaction or the configuration file failed.
pub fn rename_or_copy<O, E>(
    c: &Context<'_, O>,
    old: &str,
    new: &str,
    is_copy: bool,
    force: bool,
    invalid_name: impl FnOnce(&str) -> E,
) -> std::result::Result<(), E>
where
    O: ObjectInfo + ?Sized,
    E: From<Error>,
{
    let old_ref = format!("refs/heads/{old}");
    let new_ref = format!("refs/heads/{new}");
    if !is_copy {
        if let Some(path) = worktrees::rebasing(c.setup, &old_ref) {
            return Err(
                Error::fatal(msg::being_rebased(&old_ref, &path.display().to_string())).into(),
            );
        }
    }
    let bisected = worktrees::list(c.setup, false).into_iter().find(|w| {
        std::fs::read_to_string(w.git_dir.join("BISECT_START")).is_ok_and(|s| s.trim_end() == old)
    });
    if let Some(w) = bisected {
        return Err(
            Error::fatal(msg::being_bisected(&old_ref, &w.path.display().to_string())).into(),
        );
    }
    let is_current = c.current == Some(old);
    // Other worktrees whose HEAD is on the old branch.
    let others: Vec<Worktree> = worktrees::list(c.setup, false)
        .into_iter()
        .filter(|w| !w.current && w.head_ref.as_deref() == Some(old_ref.as_str()))
        .collect();
    let oid = c.branch_oid(old);
    if oid.is_none() {
        // An unborn branch exists as the HEAD of some worktree.
        let unborn = is_current || !others.is_empty();
        if unborn && is_copy {
            return Err(Error::fatal(msg::no_commit_on_branch(old)).into());
        }
        if !unborn {
            return Err(Error::fatal(msg::no_branch_named(old)).into());
        }
    }
    if !is_valid_name(new) {
        return Err(invalid_name(new));
    }
    let target = c.branch_oid(new);
    if target.is_some() && old != new {
        if !force {
            return Err(Error::fatal(msg::already_exists(new)).into());
        }
        let used = if c.current == Some(new) {
            Some(c.worktree_path())
        } else {
            c.used_elsewhere(new)
        };
        if let Some(path) = used {
            return Err(Error::fatal(msg::cannot_force_update_checked_out(new, &path)).into());
        }
    }
    let failed = || {
        if is_copy {
            msg::COPY_FAILED
        } else {
            msg::RENAME_FAILED
        }
    };

    let Some(oid) = oid else {
        // Unborn branch: only the HEADs on it change.
        if is_current {
            let mut hooks = (c.hooks)().without_reflogs();
            hooks.mark_symbolic("HEAD");
            c.run_tx(
                RefUpdate::symref_update("HEAD", new_ref.as_str(), None).no_deref(true),
                &mut hooks,
            )?;
        }
        let problems = move_other_heads(&others, c.shared, &new_ref, |_| {});
        if !problems.is_empty() {
            return Err(Error::fatal(msg::renamed_head_not_updated(new))
                .with_diagnostics(problems)
                .into());
        }
        return Ok(());
    };
    let message = if is_copy {
        msg::copied_reflog(&old_ref, &new_ref)
    } else {
        msg::renamed_reflog(&old_ref, &new_ref)
    };
    let hash = c.setup.format.object_format;
    let hooks = (c.hooks)();
    let logs = hooks.reflogs().cloned();
    // A reflog that is a symbolic link is neither moved nor copied.
    if let Some(l) = logs.as_ref().filter(|_| old != new) {
        if std::fs::symlink_metadata(l.path(&old_ref)).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(Error::fatal(failed())
                .with_diagnostics(vec![Diagnostic::error(msg::reflog_is_symlink(&old_ref))])
                .into());
        }
    }

    if c.store.is_reftable() && old != new {
        // One table holds the whole rename (or copy): references and
        // logs, as git writes it.
        let Some(committer) = hooks.committer().cloned() else {
            return Err(Error::fatal(failed()).into());
        };
        if let Err(e) = c
            .store
            .rename_reftable(&old_ref, &new_ref, &committer, &message, is_copy)
        {
            return Err(Error::fatal(failed())
                .with_diagnostics(vec![Diagnostic::error(e.to_string())])
                .into());
        }
        if !is_copy && is_current {
            let mut h = (c.hooks)();
            h.mark_symbolic("HEAD");
            c.run_tx(
                RefUpdate::symref_update("HEAD", new_ref.as_str(), None)
                    .no_deref(true)
                    .message(message.as_str()),
                &mut h,
            )?;
        }
    } else {
        // A forced target goes away first, with its log.
        if let Some(t) = target {
            if old != new {
                let mut quiet = (c.hooks)();
                c.run_tx(
                    RefUpdate::delete(new_ref.as_str(), hash, Some(t)).no_deref(true),
                    &mut quiet,
                )?;
            }
        }
        if let Some(logs) = &logs {
            if is_copy {
                if old != new {
                    logs.copy(&old_ref, &new_ref)
                        .map_err(|e| Error::from_source(&e))?;
                }
            } else {
                logs.rename(&old_ref, &new_ref)
                    .map_err(|e| Error::from_source(&e))?;
            }
        }
        if !is_copy && old != new {
            // Deleting the old branch notes the change in HEAD's log when
            // HEAD is on it.
            let mut h = (c.hooks)();
            if let Err(first) = c.run_tx(
                RefUpdate::delete(old_ref.as_str(), hash, Some(oid))
                    .no_deref(true)
                    .message(message.as_str()),
                &mut h,
            ) {
                return Err(rename_rollback(c.shared, &old_ref, first, failed()).into());
            }
            // Its log was moved above; the delete must not take it along.
        }
        if old != new {
            // git writes the new name directly, without a transaction:
            // no `reference-transaction` hook.
            let mut silent = (c.hooks)().without_reflogs().with_transaction_hook(None);
            // A dangling symbolic reference of the new name is overwritten.
            let dangling = matches!(c.store.read_raw(&new_ref), Ok(Some(Target::Symbolic(_))));
            let update = if dangling {
                RefUpdate::update(new_ref.as_str(), oid, None)
            } else {
                RefUpdate::create(new_ref.as_str(), oid)
            };
            c.run_tx(update.no_deref(true), &mut silent)?;
        }
        let create_log = logs
            .as_ref()
            .is_some_and(|l| l.exists(&new_ref) || l.exists(&old_ref))
            || log_all_ref_updates(c.setup, c.config);
        hooks.log(&new_ref, oid, oid, &message, create_log);
        if !is_copy && is_current {
            let mut silent = (c.hooks)().without_reflogs();
            silent.mark_symbolic("HEAD");
            c.run_tx(
                RefUpdate::symref_update("HEAD", new_ref.as_str(), None).no_deref(true),
                &mut silent,
            )?;
            if old != new {
                hooks.log("HEAD", ObjectId::null(hash), oid, &message, false);
            }
        }
    }

    if !is_copy && old != new {
        // Other worktrees on the renamed branch follow it.
        let problems = move_other_heads(&others, c.shared, &new_ref, |w| {
            let head = match &w.id {
                Some(id) => format!("worktrees/{id}/HEAD"),
                None => "main-worktree/HEAD".to_owned(),
            };
            hooks.log(&head, ObjectId::null(hash), oid, &message, false);
        });
        if !problems.is_empty() {
            return Err(Error::fatal(msg::renamed_head_not_updated(new))
                .with_diagnostics(problems)
                .into());
        }
    }

    let old_section = config_key(old, "");
    let new_section = config_key(new, "");
    if old != new {
        let path = c.config_path();
        let r = if is_copy {
            config_write::copy_section_in_file(
                &path,
                &LockOptions::new(c.shared),
                &old_section,
                &new_section,
            )
        } else {
            config_write::rename_section_in_file(
                &path,
                &LockOptions::new(c.shared),
                &old_section,
                Some(&new_section),
            )
        };
        if let Err(e) = r {
            if !matches!(e.edit_error(), Some(EditError::NoSuchSection(_))) {
                return Err(Error::from_source(&e).into());
            }
        }
    }
    Ok(())
}

/// Points the `HEAD` of each of `others` at `new_ref` under its lock,
/// calling `done` for each one moved. Returns the problems with the ones
/// that could not be updated (empty when all moved).
fn move_other_heads(
    others: &[Worktree],
    shared: SharedRepository,
    new_ref: &str,
    mut done: impl FnMut(&Worktree),
) -> Vec<Diagnostic> {
    let mut problems = Vec::new();
    for w in others {
        let head = rgit_fs::path::join(&w.git_dir, "HEAD");
        let in_stack = rgit_refs::write_head_symref(&w.git_dir, new_ref).map_err(|e| e.to_string());
        let written = match in_stack {
            Ok(true) => Ok(()),
            Err(e) => Err(e),
            Ok(false) => rgit_fs::LockFile::acquire(&head, &rgit_fs::LockOptions::new(shared))
                .map_err(|e| rgit_refs::messages::cannot_lock("HEAD", e))
                .and_then(|mut lock| {
                    lock.file_mut()
                        .write_all(&rgit_bstr::to_bytes(&format!("ref: {new_ref}\n")))
                        .and_then(|()| lock.commit())
                        .map_err(|e| e.to_string())
                }),
        };
        match written {
            Ok(()) => done(w),
            Err(e) => {
                problems.push(Diagnostic::error(e));
                problems.push(Diagnostic::error(msg::head_of_worktree_not_updated(
                    &w.path.display().to_string(),
                )));
            }
        }
    }
    problems
}
