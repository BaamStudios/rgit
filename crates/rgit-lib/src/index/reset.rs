// SPDX-License-Identifier: MIT
//! `git reset` and `git restore` ([`Repository::reset`],
//! [`Repository::restore`]), and the `HEAD` update they share with
//! [`Repository::commit`].

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use rgit_progress::callback::Sink;

use bstr::BString;
use rgit_hash::ObjectId;
use rgit_object::{ObjectKind, Tree};
use rgit_refs::reflog::{Committer, FilesReflog, ReflogWriter};
use rgit_refs::{RefUpdate, Transaction, TransactionError};

use crate::convert::Filter;
use crate::error::Diagnostic;
use crate::{Error, Repository, Result, messages};

/// How far [`Repository::reset`] goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ResetMode {
    /// Move `HEAD` (the current branch) only; index and work tree stay
    /// (`git reset --soft`).
    Soft,
    /// Move `HEAD` and make the index match the commit; the work tree
    /// stays (`git reset`, `--mixed`). The only mode that goes with paths.
    Mixed,
    /// Move `HEAD` and make index and work tree match the commit; local
    /// changes to tracked files are lost (`git reset --hard`).
    Hard,
}

impl ResetMode {
    fn name(self) -> &'static str {
        match self {
            ResetMode::Soft => "soft",
            ResetMode::Mixed => "mixed",
            ResetMode::Hard => "hard",
        }
    }
}

/// The options of [`Repository::reset_with`] beyond the target and the
/// mode.
///
/// ```
/// // `git reset --hard --recurse-submodules HEAD~1`
/// let options = rgit::ResetOptions::new().recurse_submodules(true);
/// # let _ = options;
/// ```
#[derive(Debug, Clone, Default)]
pub struct ResetOptions {
    recurse_submodules: Option<bool>,
    cancel: Option<crate::Cancel>,
}

impl ResetOptions {
    /// The defaults: `submodule.recurse` decides about submodules.
    #[must_use]
    pub fn new() -> ResetOptions {
        ResetOptions::default()
    }

    /// With [`ResetMode::Hard`], check out the active submodules at the
    /// commits the new tree records (`--[no-]recurse-submodules`; unset:
    /// `submodule.recurse`). A submodule that goes away has its git
    /// directory absorbed into `.git/modules/<name>` first.
    #[must_use]
    pub fn recurse_submodules(mut self, yes: bool) -> ResetOptions {
        self.recurse_submodules = Some(yes);
        self
    }

    /// Stop with [`Error::Cancelled`] once `cancel` is cancelled. The
    /// token is checked before the reset starts and again before it
    /// writes the index, the work tree and `HEAD`, so a cancelled reset
    /// leaves the repository as it was.
    ///
    /// ```
    /// let cancel = rgit::Cancel::new();
    /// let options = rgit::ResetOptions::new().cancel(cancel.clone());
    /// // Any thread can stop the reset with `cancel.cancel()`.
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn cancel(mut self, cancel: crate::Cancel) -> ResetOptions {
        self.cancel = Some(cancel);
        self
    }
}

/// The options of [`Repository::restore`]: which paths, from where, and
/// what to restore (the work tree unless said otherwise).
///
/// ```
/// // `git restore --staged src/main.rs`
/// let unstage = rgit::RestoreOptions::new(["src/main.rs"]).staged(true).worktree(false);
/// // `git restore --source=HEAD~2 -- docs/`
/// let older = rgit::RestoreOptions::new(["docs/"]).source("HEAD~2");
/// ```
#[derive(Debug, Clone)]
pub struct RestoreOptions {
    paths: Vec<BString>,
    source: Option<BString>,
    staged: bool,
    worktree: bool,
    cancel: Option<crate::Cancel>,
    recurse_submodules: Option<bool>,
}

impl RestoreOptions {
    /// Stop with [`Error::Cancelled`](crate::Error::Cancelled) once
    /// `cancel` is cancelled. The token is checked before the operation
    /// starts and before it writes, so a cancelled operation leaves the
    /// repository as it was.
    ///
    /// ```
    /// let cancel = rgit::Cancel::new();
    /// let options = rgit::RestoreOptions::new(["README"]).cancel(cancel.clone());
    /// // Any thread can stop the operation with `cancel.cancel()`.
    /// cancel.cancel();
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn cancel(mut self, cancel: crate::Cancel) -> RestoreOptions {
        self.cancel = Some(cancel);
        self
    }

    /// Restore the files of the work tree below `pathspecs` from the
    /// index (`git restore <pathspec>...`).
    #[must_use]
    pub fn new<I, S>(pathspecs: I) -> RestoreOptions
    where
        I: IntoIterator<Item = S>,
        S: AsRef<[u8]>,
    {
        RestoreOptions {
            paths: pathspecs.into_iter().map(|s| s.as_ref().into()).collect(),
            source: None,
            staged: false,
            worktree: true,
            cancel: None,
            recurse_submodules: None,
        }
    }

    /// Take the content from this tree-ish (`--source`); the default is
    /// the index, or `HEAD` when the index is restored.
    #[must_use]
    pub fn source(mut self, revision: impl AsRef<[u8]>) -> RestoreOptions {
        self.source = Some(revision.as_ref().into());
        self
    }

    /// Restore the index (`--staged`).
    #[must_use]
    pub fn staged(mut self, yes: bool) -> RestoreOptions {
        self.staged = yes;
        self
    }

    /// Restore the work tree (`--worktree`; on by default).
    #[must_use]
    pub fn worktree(mut self, yes: bool) -> RestoreOptions {
        self.worktree = yes;
        self
    }

    /// When the work tree is restored, check out the active submodules
    /// the paths name at the recorded commits (`--[no-]recurse-submodules`;
    /// unset: `submodule.recurse`).
    ///
    /// ```
    /// let options = rgit::RestoreOptions::new(["lib"]).recurse_submodules(true);
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn recurse_submodules(mut self, yes: bool) -> RestoreOptions {
        self.recurse_submodules = Some(yes);
        self
    }
}

/// Converts blobs to their work tree form for `rgit-unpack`, keeping the
/// first problem.
pub(super) struct Smudge<'a> {
    filter: &'a Filter,
    pub(super) notes: RefCell<Vec<Diagnostic>>,
    pub(super) failed: RefCell<Option<Error>>,
}

impl<'a> Smudge<'a> {
    pub(super) fn new(filter: &'a Filter) -> Smudge<'a> {
        Smudge {
            filter,
            notes: RefCell::new(Vec::new()),
            failed: RefCell::new(None),
        }
    }
}

impl rgit_unpack::Filter for Smudge<'_> {
    fn to_worktree(&self, path: &[u8], id: &ObjectId, data: Vec<u8>) -> Vec<u8> {
        let mut notes = self.notes.borrow_mut();
        match self.filter.to_worktree(path, id, data, &mut notes) {
            Ok(data) => data,
            Err(e) => {
                self.failed.borrow_mut().get_or_insert(e);
                Vec::new()
            }
        }
    }
}

impl rgit_unpack::Filter for &Smudge<'_> {
    fn to_worktree(&self, path: &[u8], id: &ObjectId, data: Vec<u8>) -> Vec<u8> {
        (**self).to_worktree(path, id, data)
    }
}

fn ref_error(e: TransactionError) -> Error {
    match e {
        TransactionError::CannotLock {
            reason: rgit_refs::LockReason::Lock(ref lock),
            ..
        } => Error::Locked {
            path: BString::from(lock.lock_path().as_os_str().as_encoded_bytes()),
            message: e.to_string(),
        },
        e => Error::Refused {
            message: e.to_string(),
            diagnostics: Vec::new(),
        },
    }
}

impl Repository {
    /// The tree of commit-ish or tree-ish `spec`; `None` for `HEAD` on an
    /// unborn branch (the empty tree).
    fn tree_of_spec(&self, spec: &[u8]) -> Result<Option<ObjectId>> {
        if spec == b"HEAD" && self.head()?.id().is_none() {
            return Ok(None);
        }
        let mut peeled = spec.to_vec();
        peeled.extend_from_slice(b"^{tree}");
        self.rev_parse(peeled).map(Some)
    }

    /// Make the entries of `index` that `wanted` selects match `tree`
    /// (`rgit_porcelain::index::reset_entries`).
    fn reset_index_entries(
        &self,
        index: &mut rgit_index::Index,
        tree: Option<&ObjectId>,
        wanted: &dyn Fn(&[u8]) -> bool,
    ) -> Result<()> {
        let hash = self.object_format();
        let mut read_tree = |id: &ObjectId| -> Option<Tree> {
            if *id == hash.empty_tree() {
                return Some(Tree::default());
            }
            let data = self.read_kind(id, ObjectKind::Tree).ok()?;
            Tree::parse(hash, &data).ok()
        };
        let patterns = self.sparse_patterns();
        let outside = |p: &[u8]| patterns.as_ref().is_some_and(|s| !s.includes(p));
        let mut cx = rgit_porcelain::index::ResetContext {
            hash,
            odb: &self.odb,
            read_tree: &mut read_tree,
            outside_sparse: patterns
                .as_ref()
                .map(|_| &outside as rgit_porcelain::index::PathTest<'_>),
            paths: rgit_index::PathOptions::default(),
        };
        rgit_porcelain::index::reset_entries(&mut cx, index, tree, wanted, false).map_err(|e| {
            let (kind, diagnostics) = e.into_parts();
            let message = rgit_porcelain::Error::new(kind).to_string();
            Error::Refused {
                message,
                diagnostics: diagnostics
                    .into_iter()
                    .map(|d| Diagnostic {
                        level: crate::Level::Error,
                        text: d.text,
                    })
                    .collect(),
            }
        })
    }

    /// Who the reflog entries of this handle's updates are by: the
    /// committer identity of the configuration and environment, as git
    /// takes it for reflogs (leniently).
    pub(crate) fn reflog_committer(&self) -> Option<Committer> {
        let config = rgit_ident::IdentConfig::from_config(&self.config).ok()?;
        let env: &dyn rgit_config::Environment = &*self.env;
        let id = rgit_ident::Resolver::new(&config, env)
            .ident(rgit_ident::Role::Committer, rgit_ident::Strictness::Lenient)
            .ok()?;
        Some(Committer::new(&id.name, &id.email, id.time, id.tz))
    }

    /// Update `name` (following `HEAD` to its branch) from `old` to `new`
    /// with a reflog entry by `committer`.
    pub(crate) fn update_ref(
        &self,
        name: &str,
        new: ObjectId,
        old: Option<ObjectId>,
        message: &str,
        committer: Option<Committer>,
        no_deref: bool,
    ) -> Result<()> {
        let update = match old {
            Some(old) => RefUpdate::update(name, new, Some(old)),
            None if no_deref => RefUpdate::update(name, new, None),
            None => RefUpdate::create(name, new),
        }
        .no_deref(no_deref)
        .message(message.to_owned());
        let mut tx = Transaction::new(&self.refs);
        tx.push(update).map_err(ref_error)?;
        match committer {
            Some(c) => {
                let logs =
                    FilesReflog::new(self.git_dir(), self.common_dir(), self.object_format())
                        .with_shared(self.shared());
                tx.commit(&mut ReflogWriter::new(logs, c))
            }
            None => tx.commit(&mut rgit_refs::NoHooks),
        }
        .map_err(ref_error)
    }

    /// Move `HEAD` (or the branch it is on) to `target` and reset the
    /// index and the work tree as `mode` says (`git reset [--soft |
    /// --mixed | --hard] <target>`); `ORIG_HEAD` keeps the old position.
    /// With `pathspecs`, only the index entries below them are reset to
    /// the tree of `target`, and `HEAD` does not move (`git reset
    /// <target> -- <pathspec>`; only [`ResetMode::Mixed`]).
    ///
    /// The state of a merge, cherry-pick or revert in progress is
    /// forgotten (`MERGE_HEAD`, `CHERRY_PICK_HEAD`, ...).
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open("/path/to/checkout")?;
    /// // Unstage everything below `src/`.
    /// repo.reset("HEAD", rgit::ResetMode::Mixed, ["src/"])?;
    /// // Throw the last commit away, with its changes.
    /// repo.reset("HEAD~1", rgit::ResetMode::Hard, [] as [&str; 0])?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::RevisionNotFound`] and [`Error::Revision`] for `target`;
    /// [`Error::Refused`] for paths with another mode than
    /// [`ResetMode::Mixed`], a soft reset during a merge, or work tree
    /// files that could not be written; [`Error::BareRepository`] for a
    /// mixed or hard reset without a work tree; [`Error::Locked`] when
    /// another writer holds the index or `HEAD`; [`Error::Conversion`]
    /// if a `required` filter driver fails.
    pub fn reset<I, S>(&self, target: impl AsRef<[u8]>, mode: ResetMode, pathspecs: I) -> Result<()>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<[u8]>,
    {
        self.reset_with(target, mode, pathspecs, ResetOptions::new())
    }

    /// [`Repository::reset`] with `options`: a hard reset can recurse
    /// into submodules ([`ResetOptions::recurse_submodules`]); what failed
    /// in a submodule is in the diagnostics.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// use rgit::{ResetMode, ResetOptions};
    /// let repo = rgit::Repository::open("/path/to/checkout")?;
    /// let options = ResetOptions::new().recurse_submodules(true);
    /// repo.reset_with("HEAD", ResetMode::Hard, [] as [&str; 0], options)?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// Those of [`Repository::reset`]; [`Error::Refused`] when a
    /// submodule could not be updated.
    /// [`Error::Cancelled`] once [`ResetOptions::cancel`] is cancelled.
    pub fn reset_with<I, S>(
        &self,
        target: impl AsRef<[u8]>,
        mode: ResetMode,
        pathspecs: I,
        options: ResetOptions,
    ) -> Result<()>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<[u8]>,
    {
        let target = target.as_ref();
        let cancel = options.cancel.as_ref();
        crate::cancel::check(cancel)?;
        let refused = |message: String| Error::Refused {
            message,
            diagnostics: Vec::new(),
        };
        let pathspecs: Vec<Vec<u8>> = pathspecs.into_iter().map(|s| s.as_ref().to_vec()).collect();
        if !pathspecs.is_empty() {
            if mode != ResetMode::Mixed {
                return Err(refused(messages::reset_with_paths(mode.name())));
            }
            let top = self.require_work_dir()?.to_path_buf();
            let pathspec = self.pathspec(&top, &pathspecs)?;
            let tree = self.tree_of_spec(target)?;
            let (mut index, lock, mtime) = self.read_index_locked()?;
            // `attr:` magic reads `.gitattributes` from the index as read.
            let snapshot = if pathspec.items().iter().any(|i| i.attr().is_some()) {
                index.clone()
            } else {
                rgit_index::Index::new(self.object_format())
            };
            let matcher = self.spec_match(&pathspec, &snapshot);
            self.reset_index_entries(&mut index, tree.as_ref(), &|p| {
                matcher.match_path(p).is_some()
            })?;
            matcher.finish(self);
            crate::cancel::check(cancel)?;
            return self.write_locked_index(&mut index, mtime, lock);
        }

        let head = self.head()?.id();
        let commit = if target == b"HEAD" && head.is_none() {
            None
        } else {
            let mut peeled = target.to_vec();
            peeled.extend_from_slice(b"^{commit}");
            Some(self.rev_parse(peeled)?)
        };
        let tree = match &commit {
            Some(c) => Some(self.parse_commit(c)?.tree),
            None => None,
        };
        let git_dir = self.git_dir();
        crate::cancel::check(cancel)?;
        match mode {
            ResetMode::Soft => {
                let merging =
                    git_dir.join("MERGE_HEAD").exists() || self.read_index()?.has_conflicts();
                if merging {
                    return Err(refused(messages::SOFT_RESET_IN_MERGE.to_string()));
                }
            }
            ResetMode::Mixed => {
                self.require_work_dir()?;
                let (mut index, lock, mtime) = self.read_index_locked()?;
                self.reset_index_entries(&mut index, tree.as_ref(), &|_| true)?;
                self.write_locked_index(&mut index, mtime, lock)?;
            }
            ResetMode::Hard => {
                self.reset_hard(tree, self.recurse_submodules(options.recurse_submodules))?;
            }
        }
        if let Some(commit) = commit {
            let committer = self.reflog_committer();
            if let Some(old) = head {
                self.update_ref("ORIG_HEAD", old, None, "updating ORIG_HEAD", None, true)?;
            }
            let message = format!("reset: moving to {}", crate::refs::backend_name(target));
            self.update_ref("HEAD", commit, head, &message, committer, false)?;
        }
        rgit_porcelain::index::remove_branch_state(git_dir, self.object_format(), |_| false);
        Ok(())
    }

    /// The index and work tree of `git reset --hard <tree>`.
    pub(crate) fn reset_hard(&self, tree: Option<ObjectId>, recurse: bool) -> Result<()> {
        let top = self.require_work_dir()?.to_path_buf();
        let submodules = recurse
            .then(|| super::recurse::Recurse::new(self))
            .transpose()?;
        let tree = tree.unwrap_or_else(|| self.object_format().empty_tree());
        let (index, mut lock, mtime) = self.read_index_locked()?;
        let index = Rc::new(index);
        let work = self.work(Rc::clone(&index), mtime)?;
        let mut excludes = self.index_excludes(&top);
        let patterns = self.sparse_patterns();
        let mut opts = rgit_unpack::Options {
            sparse: patterns.as_ref(),
            reset: true,
            update: true,
            excludes: Some(&mut excludes),
            submodules: submodules
                .as_ref()
                .map(|s| s as &dyn rgit_unpack::Submodules),
            ..Default::default()
        };
        let sink = self.credential_sink();
        let wt = rgit_unpack::Worktree {
            root: &top,
            checker: &work.checker,
            sink: &sink,
        };
        let plan = rgit_unpack::plan(
            &*self.odb,
            &index,
            &rgit_unpack::Merge::OneWay(tree),
            Some(&wt),
            &mut opts,
        )
        .map_err(|e| Error::Refused {
            message: e.to_string(),
            diagnostics: Vec::new(),
        })?;
        let smudge = Smudge {
            filter: &work.filter,
            notes: RefCell::new(Vec::new()),
            failed: RefCell::new(None),
        };
        lock.sparse.unpacked();
        let applied = match &submodules {
            Some(s) => plan.apply_submodules(
                &*self.odb,
                &wt,
                &smudge,
                &rgit_progress::Meters::hidden(),
                s,
                true,
            ),
            None => plan.apply(&*self.odb, &wt, &smudge),
        };
        self.push_sparse_warnings(&applied.sparse_warnings);
        self.push_diagnostics(smudge.notes.into_inner());
        if let Some(e) = smudge.failed.into_inner() {
            return Err(e);
        }
        work.filter.finish(self)?;
        if let Some(s) = submodules {
            self.finish_recurse(s);
        }
        let mut new_index = applied.index;
        self.write_locked_index(&mut new_index, mtime, lock)?;
        if let Some((last, rest)) = applied.errors.split_last() {
            return Err(Error::Refused {
                message: last.clone(),
                diagnostics: rest
                    .iter()
                    .map(|text| Diagnostic {
                        level: crate::Level::Error,
                        text: text.clone(),
                    })
                    .collect(),
            });
        }
        Ok(())
    }

    /// Restore files of the index or the work tree as `git restore` does:
    /// from the index into the work tree (the default), from a tree into
    /// the index ([`RestoreOptions::staged`]), or from a tree into both.
    /// Paths a pathspec matches that the source does not have are removed
    /// (git's default `--no-overlay`).
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open("/path/to/checkout")?;
    /// // Throw away the unstaged changes to a file.
    /// repo.restore(rgit::RestoreOptions::new(["src/lib.rs"]))?;
    /// // Unstage it (`git restore --staged`).
    /// repo.restore(rgit::RestoreOptions::new(["src/lib.rs"]).staged(true).worktree(false))?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::InvalidArgument`] without pathspecs, for an invalid one, or for
    /// one that matches nothing; [`Error::Conflict`] for an unmerged path
    /// restored from the index; [`Error::BareRepository`];
    /// [`Error::Locked`] when another writer holds the index;
    /// [`Error::RevisionNotFound`] for a bad source; [`Error::Refused`]
    /// for a file that cannot be written; [`Error::Conversion`] if
    /// a `required` filter driver fails.
    pub fn restore(&self, options: RestoreOptions) -> Result<()> {
        crate::cancel::check(options.cancel.as_ref())?;
        use rgit_porcelain::restore::{self as pr, Restored};
        if options.paths.is_empty() {
            return Err(Error::InvalidArgument {
                argument: String::new(),
                message: messages::RESTORE_NOTHING.to_string(),
            });
        }
        let top = self.require_work_dir()?.to_path_buf();
        let pathspec = self.pathspec(&top, &options.paths)?;
        let (index, lock, mtime) = self.read_index_locked()?;
        // The source: a tree, or the index itself.
        let hash = self.object_format();
        crate::cancel::check(options.cancel.as_ref())?;
        let source = match (&options.source, options.staged) {
            (Some(spec), _) => Some(self.tree_of_spec(spec)?.unwrap_or(hash.empty_tree())),
            (None, true) => Some(self.tree_of_spec(b"HEAD")?.unwrap_or(hash.empty_tree())),
            (None, false) => None,
        };
        let source_entries = match &source {
            Some(t) if *t != hash.empty_tree() => rgit_unpack::tree_entries(&*self.odb, t)
                .map_err(|e| Error::corrupt_message(e.to_string()))?,
            _ => Vec::new(),
        };
        let index = Rc::new(index);
        let work = self.work(Rc::clone(&index), mtime)?;
        let matcher = self.spec_match(&pathspec, &index);
        let attr_check = |p: &[u8], spec: &rgit_pathspec::AttrSpec| matcher.attrs_met(p, spec);
        let mut index = (*index).clone();
        let collected = Arc::new(Mutex::new(Vec::new()));
        let sink = Sink::new(Arc::new(Collect(Arc::clone(&collected))));
        let submodules = (options.worktree && self.recurse_submodules(options.recurse_submodules))
            .then(|| super::recurse::Recurse::new(self))
            .transpose()?;
        let cx = pr::Context {
            root: &top,
            odb: &self.odb,
            checker: &work.checker,
            paths: rgit_index::PathOptions::default(),
            sink: &sink,
            submodules: submodules
                .as_ref()
                .map(|s| s as &dyn rgit_porcelain::restore::Submodules),
            remerge: &pr::text_remerge,
            meters: None,
            attr_check: Some(&attr_check),
        };
        let how = pr::PathCheckout {
            source,
            worktree: options.worktree,
            index: options.staged,
            ..pr::PathCheckout::default()
        };
        let smudge = Smudge {
            filter: &work.filter,
            notes: RefCell::new(Vec::new()),
            failed: RefCell::new(None),
        };
        let restored = pr::checkout_paths(&cx, &mut index, &pathspec, &how, source_entries, |_| {
            Ok::<_, rgit_porcelain::Error>(&smudge)
        })
        .map_err(|e| Error::Refused {
            message: e.to_string(),
            diagnostics: Vec::new(),
        })?;
        self.push_diagnostics(smudge.notes.into_inner());
        if let Some(s) = submodules {
            self.finish_recurse(s);
        }
        let mut said = std::mem::take(&mut *collected.lock().unwrap_or_else(|e| e.into_inner()));
        let out = match restored {
            Restored::Done(out) => out,
            Restored::Refused(refusal) => {
                if let Some(item) = refusal.unmatched.first() {
                    return Err(Error::InvalidArgument {
                        argument: String::from_utf8_lossy(item).into_owned(),
                        message: rgit_pathspec::messages::did_not_match_known_to_git(item),
                    });
                }
                let (paths, texts): (Vec<BString>, Vec<String>) = refusal
                    .errors
                    .into_iter()
                    .map(|(p, t)| (BString::from(p), t))
                    .unzip();
                return Err(Error::Conflict {
                    message: texts.first().cloned().unwrap_or_default(),
                    paths,
                    diagnostics: texts
                        .into_iter()
                        .skip(1)
                        .map(|text| Diagnostic {
                            level: crate::Level::Error,
                            text,
                        })
                        .collect(),
                });
            }
        };
        if let Some(e) = smudge.failed.into_inner() {
            return Err(e);
        }
        work.filter.finish(self)?;
        drop(work);
        if out.write_index {
            self.write_locked_index(&mut index, mtime, lock)?;
        }
        if out.failed {
            let first = said
                .iter()
                .position(|d| d.level == crate::Level::Error)
                .map(|i| said.remove(i));
            return Err(Error::Refused {
                message: first.map(|d| d.text).unwrap_or_default(),
                diagnostics: said,
            });
        }
        self.push_diagnostics(said);
        Ok(())
    }
}

/// Collects the messages of a path checkout as diagnostics.
pub(super) struct Collect(pub(super) Arc<Mutex<Vec<Diagnostic>>>);

impl rgit_progress::callback::Messages for Collect {
    fn message(&self, level: rgit_progress::callback::Level, text: &str) {
        use rgit_progress::callback::Level as L;
        let level = match level {
            L::Fatal | L::Error => crate::Level::Error,
            L::Hint => crate::Level::Hint,
            _ => crate::Level::Warning,
        };
        if let Ok(mut list) = self.0.lock() {
            list.push(Diagnostic {
                level,
                text: text.trim_end_matches('\n').to_owned(),
            });
        }
    }
}
