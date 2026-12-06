// SPDX-License-Identifier: MIT
//! `git stash` ([`Repository::stash_push`], [`Repository::stashes`],
//! [`Repository::stash_apply`], [`Repository::stash_pop`],
//! [`Repository::stash_drop`]), built from the stash layout of
//! [`rgit_porcelain::stash`], the merge of the facade and
//! [`Repository::restore`].

use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use bstr::{BString, ByteSlice};
use rgit_hash::ObjectId;
use rgit_index::{AddOptions as IndexAddOptions, Index, Stage};
use rgit_merge::MergeResult;
use rgit_object::ObjectKind;
use rgit_porcelain::messages::stash as msg;
use rgit_porcelain::stash as ps;
use rgit_progress::callback::Sink;
use rgit_refs::reflog::FilesReflog;
use rgit_worktree::stat::index_mtime;

use super::RestoreOptions;
use super::reset::{Collect, Smudge};
use crate::error::Diagnostic;
use crate::merge::{MergeConflict, Move};
use crate::status::{Change, State, StatusOptions, UntrackedFiles};
use crate::{Error, Head, Repository, Result};

// The code of the guides is compiled with the doc tests.
#[cfg(doctest)]
#[doc = include_str!("../../../../docs/library/stash.md")]
struct StashGuide;

#[cfg(doctest)]
#[doc = include_str!("../../../../docs/library/index-and-commit.md")]
struct IndexAndCommitGuide;

/// The options of [`Repository::stash_push`].
///
/// ```
/// // `git stash push --keep-index -m "wip" -- src`
/// let options = rgit::StashOptions::new()
///     .message("wip")
///     .keep_index(true)
///     .paths(["src"]);
/// ```
#[derive(Debug, Clone, Default)]
pub struct StashOptions {
    message: Option<String>,
    keep_index: bool,
    include_untracked: bool,
    staged: bool,
    paths: Vec<BString>,
}

impl StashOptions {
    /// Stash the changes of the index and of the tracked files, as
    /// `git stash` does.
    #[must_use]
    pub fn new() -> StashOptions {
        StashOptions::default()
    }

    /// The message of the entry (`-m`): `On <branch>: <message>`
    /// instead of `WIP on <branch>: <commit> <subject>`.
    #[must_use]
    pub fn message(mut self, message: impl Into<String>) -> StashOptions {
        self.message = Some(message.into());
        self
    }

    /// Leave the staged changes in the index and the work tree
    /// (`--keep-index`).
    #[must_use]
    pub fn keep_index(mut self, yes: bool) -> StashOptions {
        self.keep_index = yes;
        self
    }

    /// Stash the untracked (not ignored) files too and remove them
    /// (`--include-untracked`).
    #[must_use]
    pub fn include_untracked(mut self, yes: bool) -> StashOptions {
        self.include_untracked = yes;
        self
    }

    /// Stash only the staged changes (`--staged`).
    #[must_use]
    pub fn staged(mut self, yes: bool) -> StashOptions {
        self.staged = yes;
        self
    }

    /// Stash only the changes below these pathspecs (from the top of the
    /// work tree).
    #[must_use]
    pub fn paths<I, S>(mut self, pathspecs: I) -> StashOptions
    where
        I: IntoIterator<Item = S>,
        S: AsRef<[u8]>,
    {
        self.paths = pathspecs
            .into_iter()
            .map(|s| BString::from(s.as_ref()))
            .collect();
        self
    }
}

/// The options of [`Repository::stash_apply`] and
/// [`Repository::stash_pop`].
#[derive(Debug, Clone, Copy, Default)]
pub struct StashApplyOptions {
    index: bool,
}

impl StashApplyOptions {
    /// Apply the stashed changes to the work tree; files the stash added
    /// are staged, other staged changes are not restored.
    #[must_use]
    pub fn new() -> StashApplyOptions {
        StashApplyOptions::default()
    }

    /// Restore the stashed index too (`--index`).
    #[must_use]
    pub fn index(mut self, yes: bool) -> StashApplyOptions {
        self.index = yes;
        self
    }
}

/// One entry of the stash ([`Repository::stashes`]).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Stash {
    /// Its stash commit (`stash@{n}`); its first parent is the commit
    /// `HEAD` was at, its tree the stashed work tree.
    pub id: ObjectId,
    /// The message (`WIP on main: 1234567 subject`, `On main: <message>`).
    pub message: BString,
}

/// How [`Repository::stash_apply`] ended.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum StashOutcome {
    /// The changes are applied.
    Applied,
    /// The changes are applied with conflicts, recorded in the index and
    /// marked in the files; a pop keeps the entry.
    Conflicts {
        /// The conflicted paths.
        conflicts: Vec<MergeConflict>,
    },
}

fn refused(message: impl Into<String>) -> Error {
    Error::Refused {
        message: message.into(),
        diagnostics: Vec::new(),
    }
}

fn conflict(message: impl Into<String>, paths: Vec<BString>) -> Error {
    Error::Conflict {
        message: message.into(),
        paths,
        diagnostics: Vec::new(),
    }
}

/// `path` as a pathspec that matches only itself.
fn literal(path: &[u8]) -> BString {
    let mut s = BString::from(":(literal)");
    s.extend_from_slice(path);
    s
}

/// Removes the empty directories from the parent of `path` up to (not
/// including) `top`.
fn remove_empty_parents(top: &Path, path: &[u8]) {
    let mut rel = path;
    while let Some(slash) = rel.rfind_byte(b'/') {
        rel = &rel[..slash];
        if std::fs::remove_dir(super::os_path(top, rel)).is_err() {
            break;
        }
    }
}

impl Repository {
    /// The stash reflog of the repository.
    fn stash_reflog(&self) -> FilesReflog {
        FilesReflog::new(self.git_dir(), self.common_dir(), self.object_format())
    }

    /// Save the local changes as a new stash entry (`stash@{0}`) and
    /// remove them from the index and the work tree, as `git stash push`
    /// does. Returns the stash commit, `None` when there is nothing to
    /// save ("No local changes to save").
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open("/path/to/checkout")?;
    /// if let Some(id) = repo.stash_push(rgit::StashOptions::new().message("wip"))? {
    ///     println!("stashed as {id}");
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::BareRepository`]; [`Error::Refused`] before the first
    /// commit ("You do not have the initial commit yet") and for
    /// [`StashOptions::staged`] without staged changes;
    /// [`Error::InvalidArgument`] for `staged` with `include_untracked`
    /// or a bad pathspec; [`Error::Conflict`] with unmerged paths, and
    /// for `staged` when a path with staged changes has unstaged ones
    /// too (they would be lost); [`Error::Locked`] when another writer
    /// holds the index.
    pub fn stash_push(&self, options: StashOptions) -> Result<Option<ObjectId>> {
        let top = self.require_work_dir()?.to_path_buf();
        if options.staged && options.include_untracked {
            return Err(Error::InvalidArgument {
                argument: "staged".into(),
                message: msg::STAGED_WITH_UNTRACKED.into(),
            });
        }
        let head = self.head()?;
        let Some(head_id) = head.id() else {
            return Err(refused(msg::NO_INITIAL_COMMIT));
        };
        let branch = match &head {
            Head::Branch { name, .. } => name
                .strip_prefix(b"refs/heads/")
                .unwrap_or(name)
                .to_str_lossy()
                .into_owned(),
            Head::Detached(_) => msg::NO_BRANCH.to_owned(),
        };
        let pathspec = self.pathspec(&top, &options.paths)?;
        let wanted = |p: &[u8]| pathspec.is_empty() || pathspec.match_path(p).is_some();

        let index = self.read_index()?;
        if index.has_conflicts() {
            let mut paths: Vec<BString> = Vec::new();
            for e in index.entries() {
                if e.stage() != Stage::MERGED && paths.last().is_none_or(|p| p != e.path()) {
                    paths.push(e.path().into());
                }
            }
            return Err(conflict("Cannot save the current index state", paths));
        }
        let status = self.status(StatusOptions::new().untracked_files(
            if options.include_untracked {
                UntrackedFiles::All
            } else {
                UntrackedFiles::No
            },
        ))?;
        // (path, staged change, unstaged change)
        let mut tracked: Vec<(Vec<u8>, Change, Change)> = Vec::new();
        let mut untracked: Vec<Vec<u8>> = Vec::new();
        for e in &status.entries {
            if !wanted(&e.path) {
                continue;
            }
            match e.state {
                State::Tracked { index, worktree } => {
                    tracked.push((e.path.to_vec(), index, worktree));
                }
                // A nested repository is not stashed.
                State::Untracked if !e.path.ends_with(b"/") => untracked.push(e.path.to_vec()),
                _ => {}
            }
        }
        if tracked.is_empty() && untracked.is_empty() {
            return Ok(None);
        }

        let write_tree = |index: &Index| {
            rgit_commit::write_tree(&self.odb, index, &Default::default())
                .map_err(|e| Error::corrupt_message(e.to_string()))
        };
        let i_tree = write_tree(&index)?;
        let head_commit = self.parse_commit(&head_id)?;
        if options.staged {
            if head_commit.tree == i_tree {
                return Err(refused(msg::NO_STAGED_CHANGES));
            }
            let both: Vec<BString> = tracked
                .iter()
                .filter(|t| t.1 != Change::Unmodified && t.2 != Change::Unmodified)
                .map(|t| t.0.as_slice().into())
                .collect();
            if !both.is_empty() {
                return Err(conflict(
                    "staged paths with unstaged changes cannot be stashed with --staged",
                    both,
                ));
            }
        }

        let index_path = self.index_file();
        let mtime = index_mtime(&index_path).map_err(|e| Error::io(&index_path, e))?;
        let work = self.work(Rc::new(index.clone()), mtime)?;
        let mut notes = Vec::new();
        let add = IndexAddOptions {
            ok_to_replace: true,
            ..Default::default()
        };
        let w_tree = if options.staged {
            i_tree
        } else {
            let mut w = index.clone();
            for (path, _, unstaged) in &tracked {
                if *unstaged == Change::Unmodified {
                    continue;
                }
                let old = w.get(path, Stage::MERGED).map(|e| e.mode);
                match self.worktree_entry(&work, path, old, true, &mut notes)? {
                    Some(e) => w.add(e, add).map_err(Error::corrupt)?,
                    None => {
                        w.remove_path(path);
                    }
                }
            }
            write_tree(&w)?
        };
        let u_tree = if options.include_untracked {
            let mut u = Index::new(self.object_format());
            for path in &untracked {
                if let Some(e) = self.worktree_entry(&work, path, None, true, &mut notes)? {
                    u.add(e, add).map_err(Error::corrupt)?;
                }
            }
            Some(write_tree(&u)?)
        } else {
            None
        };
        work.filter.finish(self)?;
        drop(work);
        self.push_diagnostics(notes);

        // The commits, with git's fallback identity when none is set.
        use rgit_ident::ident::{IdentConfig, Resolver, Role};
        let ident_config = IdentConfig::from_config(&self.config)
            .map_err(|p| Error::config(p.stderr_text().trim_end()))?;
        let resolver = Resolver::new(&ident_config, &*self.env);
        let signature = |role| {
            ps::signature(&resolver, role).map_err(|e| match e {
                ps::SignatureError::Date(t) | ps::SignatureError::Invalid(t) => {
                    Error::config(t.trim_end().trim_start_matches("fatal: "))
                }
            })
        };
        let author = signature(Role::Author)?;
        let committer = signature(Role::Committer)?;
        let subject = rgit_commit::message::subject(&head_commit.message);
        let base = ps::base_message(
            &branch,
            &self.abbrev(&head_id),
            &String::from_utf8_lossy(&subject),
        );
        let mut write = |tree: ObjectId, parents: &[ObjectId], message: &[u8]| {
            let new = rgit_commit::NewCommit {
                tree,
                parents,
                author: &author,
                committer: &committer,
                encoding: None,
                message,
            };
            rgit_commit::create_commit(&self.odb, &new)
        };
        let created = ps::write_commits(
            &mut write,
            head_id,
            &base,
            &branch,
            options.message.as_deref(),
            ps::Trees {
                i_tree,
                u_tree,
                w_tree,
            },
        )
        .map_err(Error::corrupt)?;
        let kinds = crate::branch::Kinds(&self.odb);
        let mut hooks = self.update_hooks(&kinds, None)?;
        ps::store(&self.ref_store()?, &mut hooks, created.w, &created.message).map_err(refused)?;

        // Remove what was stashed.
        let restore = |paths: Vec<BString>, source: String| {
            if paths.is_empty() {
                return Ok(());
            }
            self.restore(
                RestoreOptions::new(paths)
                    .source(source)
                    .staged(true)
                    .worktree(true),
            )
        };
        if options.staged {
            let staged = tracked.iter().filter(|t| t.1 != Change::Unmodified);
            restore(staged.map(|t| literal(&t.0)).collect(), "HEAD".into())?;
        } else if options.keep_index {
            let unstaged = tracked.iter().filter(|t| t.2 != Change::Unmodified);
            restore(unstaged.map(|t| literal(&t.0)).collect(), i_tree.to_hex())?;
        } else {
            restore(
                tracked.iter().map(|t| literal(&t.0)).collect(),
                "HEAD".into(),
            )?;
        }
        for path in &untracked {
            let full = super::os_path(&top, path);
            if std::fs::remove_file(&full).is_ok() {
                remove_empty_parents(&top, path);
            }
        }
        Ok(Some(created.w))
    }

    /// The stash entries, newest (`stash@{0}`) first, as `git stash list`
    /// shows them.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// for (n, stash) in repo.stashes()?.iter().enumerate() {
    ///     println!("stash@{{{n}}}: {}", stash.message);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// None so far: an unreadable stash reflog counts as empty.
    pub fn stashes(&self) -> Result<Vec<Stash>> {
        Ok(ps::entries(&self.stash_reflog())
            .into_iter()
            .map(|e| Stash {
                id: e.new,
                message: e.message.into(),
            })
            .collect())
    }

    /// The parts of `stash@{n}`.
    fn stash_parts(&self, n: usize) -> Result<ps::Parts> {
        let name = format!("{}@{{{n}}}", ps::STASH_REF);
        let entries = ps::entries(&self.stash_reflog());
        let Some(entry) = entries.get(n) else {
            return Err(if entries.is_empty() {
                refused(msg::NO_ENTRIES)
            } else {
                Error::RevisionNotFound { spec: name.into() }
            });
        };
        let hash = self.object_format();
        let read_commit = |id: &ObjectId| {
            let data = self.read_kind(id, ObjectKind::Commit).ok()?;
            rgit_object::Commit::parse(hash, &data).ok()
        };
        ps::parts(&read_commit, entry.new)
            .ok_or_else(|| Error::corrupt_message(msg::not_stash_like(&name)))
    }

    /// The merge of the stash: `theirs` onto `ours` from `base`, with
    /// git's labels.
    fn stash_merge(&self, base: ObjectId, ours: ObjectId, theirs: ObjectId) -> Result<MergeResult> {
        let opts = self.engine_options(
            &[],
            [
                msg::LABEL_BASE.as_bytes(),
                msg::LABEL_OURS.as_bytes(),
                msg::LABEL_THEIRS.as_bytes(),
            ],
            true,
        )?;
        rgit_merge::merge_trees(&*self.odb, &base, &ours, &theirs, &opts)
            .map_err(crate::merge::merge_error)
    }

    /// Apply `stash@{n}` to the index and the work tree, as
    /// `git stash apply` does: the stashed changes are merged into the
    /// current ones (with "Updated upstream" and "Stashed changes" as the
    /// labels of conflicts), the stashed untracked files are written
    /// back, and the entry stays.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open("/path/to/checkout")?;
    /// match repo.stash_apply(0, rgit::StashApplyOptions::new().index(true))? {
    ///     rgit::StashOutcome::Applied => {}
    ///     rgit::StashOutcome::Conflicts { conflicts } => {
    ///         for c in conflicts {
    ///             println!("CONFLICT in {}", c.path);
    ///         }
    ///     }
    ///     _ => {}
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::BareRepository`]; [`Error::Refused`] without stash
    /// entries; [`Error::RevisionNotFound`] for a missing `n`;
    /// [`Error::Conflict`] with unmerged paths ("Cannot apply a stash in
    /// the middle of a merge"), for local changes the application would
    /// overwrite, a stashed untracked file that exists, and with
    /// [`StashApplyOptions::index`] when the index does not merge
    /// cleanly ("Conflicts in index. Try without --index."); nothing is
    /// changed then. [`Error::Locked`] when another writer holds the
    /// index.
    pub fn stash_apply(&self, n: usize, options: StashApplyOptions) -> Result<StashOutcome> {
        let top = self.require_work_dir()?.to_path_buf();
        let p = self.stash_parts(n)?;
        let index = self.read_index()?;
        if index.has_conflicts() {
            return Err(conflict(msg::IN_MIDDLE_OF_MERGE, Vec::new()));
        }
        let c_tree = rgit_commit::write_tree(&self.odb, &index, &Default::default())
            .map_err(|e| Error::corrupt_message(e.to_string()))?;
        let untracked = match &p.u_tree {
            Some(u) => rgit_unpack::tree_entries(&*self.odb, u)
                .map_err(|e| Error::corrupt_message(e.to_string()))?,
            None => Vec::new(),
        };
        let existing: Vec<BString> = untracked
            .iter()
            .filter(|e| std::fs::symlink_metadata(super::os_path(&top, e.path())).is_ok())
            .map(|e| e.path().into())
            .collect();
        if !existing.is_empty() {
            return Err(conflict(msg::COULD_NOT_RESTORE_UNTRACKED, existing));
        }

        let mut index_target = None;
        if options.index {
            if p.b_tree == p.i_tree || c_tree == p.i_tree {
                index_target = Some(c_tree);
            } else {
                let r = self.stash_merge(p.b_tree, c_tree, p.i_tree)?;
                if !r.clean {
                    return Err(conflict(msg::CONFLICTS_IN_INDEX, Vec::new()));
                }
                index_target = Some(r.tree);
            }
        }

        let mut conflicts = Vec::new();
        if p.w_tree != p.b_tree {
            let result = self.stash_merge(p.b_tree, c_tree, p.w_tree)?;
            self.move_to(c_tree, result.tree, Some(&result), Move::Keep)?;
            let _ = rgit_refs::write_root_ref_file(
                self.git_dir(),
                "AUTO_MERGE",
                format!("{}\n", result.tree.to_hex()).as_bytes(),
            );
            self.push_diagnostics(
                result
                    .messages
                    .iter()
                    .map(|m| Diagnostic::warning(m.text.to_str_lossy().into_owned())),
            );
            conflicts = crate::merge::conflicts_of(&result);
        }
        if !untracked.is_empty() {
            self.write_untracked(&top, untracked)?;
        }
        if !conflicts.is_empty() {
            return Ok(StashOutcome::Conflicts { conflicts });
        }
        let (current, lock, mtime) = self.read_index_locked()?;
        let mut new = match index_target {
            Some(tree) => {
                let entries = rgit_unpack::tree_entries(&*self.odb, &tree)
                    .map_err(|e| Error::corrupt_message(e.to_string()))?;
                let mut new = current.clone();
                new.clear_entries();
                for mut e in entries {
                    if let Some(old) = current
                        .get(e.path(), Stage::MERGED)
                        .filter(|o| o.mode == e.mode && o.id == e.id)
                    {
                        e = old.clone();
                    }
                    new.add(
                        e,
                        IndexAddOptions {
                            ok_to_replace: true,
                            ..Default::default()
                        },
                    )
                    .map_err(Error::corrupt)?;
                }
                new.set_cache_tree(None);
                new
            }
            None => {
                let old = rgit_unpack::tree_entries(&*self.odb, &c_tree)
                    .map_err(|e| Error::corrupt_message(e.to_string()))?
                    .into_iter()
                    .map(|e| (e.path().to_vec(), e.mode.0, e.id))
                    .collect();
                ps::keep_new(&current, old, rgit_index::PathOptions::default())
                    .map_err(|e| Error::corrupt_message(e.to_string()))?
            }
        };
        self.write_locked_index(&mut new, mtime, lock)?;
        Ok(StashOutcome::Applied)
    }

    /// Writes the stashed untracked files `entries` into the work tree.
    fn write_untracked(&self, top: &Path, entries: Vec<rgit_index::Entry>) -> Result<()> {
        let mut tmp = Index::new(self.object_format());
        let mut paths = Vec::with_capacity(entries.len());
        for e in entries {
            paths.push(e.path().to_vec());
            tmp.add(
                e,
                IndexAddOptions {
                    ok_to_replace: true,
                    ..Default::default()
                },
            )
            .map_err(Error::corrupt)?;
        }
        let tmp = Rc::new(tmp);
        let work = self.work(Rc::clone(&tmp), None)?;
        let mut tmp = (*tmp).clone();
        let collected = Arc::new(Mutex::new(Vec::new()));
        let sink = Sink::new(Arc::new(Collect(Arc::clone(&collected))));
        let smudge = Smudge::new(&work.filter);
        let symlinks = crate::status::stat_options(self).symlinks;
        rgit_porcelain::mv::write_entries(
            top, &mut tmp, &self.odb, &paths, &&smudge, symlinks, &sink,
        );
        self.push_diagnostics(smudge.notes.into_inner());
        if let Some(e) = smudge.failed.into_inner() {
            return Err(e);
        }
        work.filter.finish(self)?;
        let said = std::mem::take(&mut *collected.lock().unwrap_or_else(|e| e.into_inner()));
        if let Some(first) = said.first() {
            return Err(refused(first.text.clone()));
        }
        Ok(())
    }

    /// [`Repository::stash_apply`], then drop the entry unless the
    /// application stopped at conflicts (`git stash pop`).
    ///
    /// # Errors
    /// As [`Repository::stash_apply`] and [`Repository::stash_drop`].
    pub fn stash_pop(&self, n: usize, options: StashApplyOptions) -> Result<StashOutcome> {
        let outcome = self.stash_apply(n, options)?;
        if outcome == StashOutcome::Applied {
            self.stash_drop(n)?;
        }
        Ok(outcome)
    }

    /// Remove `stash@{n}` from the stash (`git stash drop`); returns its
    /// stash commit. The entries after it move up by one.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let dropped = repo.stash_drop(0)?;
    /// println!("Dropped stash@{{0}} ({dropped})");
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::Refused`] without stash entries or when the reference
    /// cannot be updated; [`Error::RevisionNotFound`] for a missing `n`;
    /// [`Error::Locked`] when another writer holds `refs/stash`.
    pub fn stash_drop(&self, n: usize) -> Result<ObjectId> {
        let logs = self.stash_reflog();
        let entries = ps::entries(&logs);
        let Some(id) = entries.get(n).map(|e| e.new) else {
            return Err(if entries.is_empty() {
                refused(msg::NO_ENTRIES)
            } else {
                Error::RevisionNotFound {
                    spec: format!("{}@{{{n}}}", ps::STASH_REF).into(),
                }
            });
        };
        let kinds = crate::branch::Kinds(&self.odb);
        let mut hooks = self.update_hooks(&kinds, None)?.without_reflogs();
        ps::drop_entry(
            &self.ref_store()?,
            &mut hooks,
            &logs,
            self.object_format(),
            entries,
            n,
        )
        .map_err(refused)?;
        Ok(id)
    }
}
