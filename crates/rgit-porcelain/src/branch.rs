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
use rgit_hash::ObjectId;
use rgit_refs::files::FilesStore;
use rgit_refs::name::check_branch_name;
use rgit_refs::{RefStore, RefUpdate, Target, Transaction};
use rgit_remote::Remotes;
use rgit_repo::Setup;

use crate::messages::branch as msg;
use crate::ref_update::{ObjectInfo, UpdateHooks};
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
    let remotes = Remotes::from_config(config).map_err(|e| Error::fatal(e.to_string()))?;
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
    match config_write::set_in_file(path, &Default::default(), &req) {
        Ok(()) => Ok(None),
        Err(e) => match e.edit_error() {
            Some(EditError::NothingToUnset) => Ok(None),
            Some(err @ EditError::MultipleValues { .. }) => {
                Ok(Some(Diagnostic::warning(err.to_string())))
            }
            _ => Err(Error::fatal(e.to_string())),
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
        warnings.extend(config_edit(path, &key, value, add)?);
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
pub fn unset_upstream(path: &Path, branch: &str) -> Result<()> {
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
        match config_write::set_in_file(path, &Default::default(), &req) {
            Ok(()) => {}
            Err(e) if e.exit_code() == 5 => {}
            Err(e) => return Err(Error::fatal(e.to_string())),
        }
    }
    Ok(())
}

/// Removes the section `branch.<branch>` from the configuration file
/// `path`, if there is one (after deleting the branch).
pub fn remove_config(path: &Path, branch: &str) {
    let _ = config_write::rename_section_in_file(
        path,
        &Default::default(),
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
    /// Its reference store.
    pub store: &'a FilesStore,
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

    /// Runs one update in its own transaction.
    ///
    /// # Errors
    /// The transaction failed; the text is git's message.
    pub fn run_tx(&self, update: RefUpdate, hooks: &mut UpdateHooks<'_, O>) -> Result<()> {
        let mut tx = Transaction::new(self.store);
        tx.push(update)
            .and_then(|()| tx.commit(hooks))
            .map_err(|e| Error::fatal(e.to_string()))
    }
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
        let problems = move_other_heads(&others, &new_ref, |_| {});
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
                        .map_err(|e| Error::fatal(e.to_string()))?;
                }
            } else {
                logs.rename(&old_ref, &new_ref)
                    .map_err(|e| Error::fatal(e.to_string()))?;
            }
        }
        if !is_copy && old != new {
            // Deleting the old branch notes the change in HEAD's log when
            // HEAD is on it.
            let mut h = (c.hooks)();
            c.run_tx(
                RefUpdate::delete(old_ref.as_str(), hash, Some(oid))
                    .no_deref(true)
                    .message(message.as_str()),
                &mut h,
            )?;
            // Its log was moved above; the delete must not take it along.
        }
        if old != new {
            let mut silent = (c.hooks)().without_reflogs();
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
        let problems = move_other_heads(&others, &new_ref, |w| {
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
                &Default::default(),
                &old_section,
                &new_section,
            )
        } else {
            config_write::rename_section_in_file(
                &path,
                &Default::default(),
                &old_section,
                Some(&new_section),
            )
        };
        if let Err(e) = r {
            if !matches!(e.edit_error(), Some(EditError::NoSuchSection(_))) {
                return Err(Error::fatal(e.to_string()).into());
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
            Ok(false) => rgit_fs::LockFile::acquire(&head, &rgit_fs::LockOptions::new())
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
