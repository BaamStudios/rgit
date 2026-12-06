// SPDX-License-Identifier: MIT
//! `git reset` and `git restore` ([`Repository::reset`],
//! [`Repository::restore`]), and the `HEAD` update they share with
//! [`Repository::commit`].

use std::cell::RefCell;
use std::rc::Rc;

use bstr::BString;
use rgit_hash::ObjectId;
use rgit_index::{Entry, Mode, Stage};
use rgit_object::{ObjectKind, Tree};
use rgit_pathspec::Pathspec;
use rgit_refs::reflog::{Committer, FilesReflog, ReflogWriter};
use rgit_refs::{RefUpdate, Transaction, TransactionError};

use super::{Work, os_path};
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
}

impl RestoreOptions {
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
}

/// Converts blobs to their work tree form for `rgit-unpack`, keeping the
/// first problem.
struct Smudge<'a> {
    filter: &'a Filter,
    notes: RefCell<Vec<Diagnostic>>,
    failed: RefCell<Option<Error>>,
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

    /// The entries of `tree` and the trees below it, by full path, in
    /// tree order.
    fn tree_files(
        &self,
        tree: &ObjectId,
        base: &mut Vec<u8>,
        out: &mut Vec<(Vec<u8>, u32, ObjectId)>,
    ) -> Result<()> {
        let hash = self.object_format();
        let data = match self.read_kind(tree, ObjectKind::Tree) {
            Ok(data) => data,
            Err(Error::ObjectNotFound { .. }) if *tree == hash.empty_tree() => return Ok(()),
            Err(e) => return Err(e),
        };
        for entry in rgit_object::TreeIter::new(hash, &data) {
            let entry = entry.map_err(|_| Error::corrupt_message(messages::bad_tree(tree)))?;
            let len = base.len();
            base.extend_from_slice(entry.name);
            if entry.is_tree() {
                base.push(b'/');
                self.tree_files(&entry.oid, base, out)?;
            } else {
                let mode = rgit_object::EntryMode::from_bits(entry.mode_bits)
                    .canonical()
                    .bits();
                out.push((base.clone(), mode, entry.oid));
            }
            base.truncate(len);
        }
        Ok(())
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
                    FilesReflog::new(self.git_dir(), self.common_dir(), self.object_format());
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
        let target = target.as_ref();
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
            self.reset_index_entries(&mut index, tree.as_ref(), &|p| {
                pathspec.match_path(p).is_some()
            })?;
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
            ResetMode::Hard => self.reset_hard(tree)?,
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
    fn reset_hard(&self, tree: Option<ObjectId>) -> Result<()> {
        let top = self.require_work_dir()?.to_path_buf();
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
        let applied = plan.apply(&*self.odb, &wt, &smudge);
        self.push_sparse_warnings(&applied.sparse_warnings);
        self.push_diagnostics(smudge.notes.into_inner());
        if let Some(e) = smudge.failed.into_inner() {
            return Err(e);
        }
        work.filter.finish(self)?;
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

    /// Write the blob of `entry` to its file in the work tree, converted
    /// to its work tree form; returns the file's data for the index.
    fn checkout_file(
        &self,
        work: &Work,
        entry: &mut Entry,
        symlinks: bool,
        notes: &mut Vec<Diagnostic>,
    ) -> Result<()> {
        let path = entry.path().to_vec();
        let data = if entry.mode.is_gitlink() {
            Vec::new()
        } else {
            let blob = self.read_kind(&entry.id, ObjectKind::Blob)?;
            if entry.mode.is_file() {
                work.filter.to_worktree(&path, &entry.id, blob, notes)?
            } else {
                blob
            }
        };
        let meta =
            rgit_unpack::write_entry(&work.top, &path, entry, &data, symlinks).map_err(|e| {
                Error::Refused {
                    message: e.to_string(),
                    diagnostics: Vec::new(),
                }
            })?;
        if let Some(meta) = meta {
            work.checker.refresh(entry, &meta);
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
        let source_tree = match (&options.source, options.staged) {
            (Some(spec), _) => Some(self.tree_of_spec(spec)?),
            (None, true) => Some(self.tree_of_spec(b"HEAD")?),
            (None, false) => None,
        };
        let mut seen = vec![false; pathspec.items().len()];
        for e in index.entries() {
            let _ = pathspec.match_path_seen(e.path(), &mut seen);
        }
        let mut from_tree: Vec<(Vec<u8>, u32, ObjectId)> = Vec::new();
        if let Some(Some(tree)) = &source_tree {
            self.tree_files(tree, &mut Vec::new(), &mut from_tree)?;
            from_tree.retain(|(p, _, _)| pathspec.match_path_seen(p, &mut seen).is_some());
        }
        if let Some(item) = pathspec.unmatched(&seen).next() {
            return Err(Error::InvalidArgument {
                argument: String::from_utf8_lossy(item.original()).into_owned(),
                message: rgit_pathspec::messages::did_not_match_known_to_git(item.original()),
            });
        }

        let index = Rc::new(index);
        let work = self.work(Rc::clone(&index), mtime)?;
        let symlinks = crate::status::stat_options(self).symlinks;
        let mut notes = Vec::new();
        let result = match &source_tree {
            None => self.restore_from_index(&work, &index, &pathspec, symlinks, &mut notes),
            Some(tree) => self.restore_from_tree(
                &work,
                &index,
                &pathspec,
                tree.as_ref(),
                &from_tree,
                (options.staged, options.worktree),
                symlinks,
                &mut notes,
            ),
        };
        self.push_diagnostics(notes);
        let new_index = result?;
        work.filter.finish(self)?;
        drop(work);
        let mut index = match new_index {
            Some(index) => index,
            None => Rc::try_unwrap(index).unwrap_or_else(|rc| (*rc).clone()),
        };
        self.write_locked_index(&mut index, mtime, lock)
    }

    /// `git restore <pathspec>`: the work tree files from the index. The
    /// written entries get fresh file data.
    fn restore_from_index(
        &self,
        work: &Work,
        index: &rgit_index::Index,
        pathspec: &Pathspec,
        symlinks: bool,
        notes: &mut Vec<Diagnostic>,
    ) -> Result<Option<rgit_index::Index>> {
        let unmerged: Vec<BString> = index
            .entries()
            .iter()
            .filter(|e| e.stage() != Stage::MERGED && pathspec.match_path(e.path()).is_some())
            .map(|e| BString::from(e.path()))
            .collect();
        if let Some(first) = unmerged.first() {
            return Err(Error::Conflict {
                message: messages::path_unmerged(first),
                paths: unmerged,
                diagnostics: Vec::new(),
            });
        }
        let mut out = index.clone();
        let mut changed = false;
        for pos in 0..out.len() {
            let e = &out.entries()[pos];
            if e.flags.skip_worktree
                || e.flags.intent_to_add
                || e.mode.is_dir()
                || pathspec.match_path(e.path()).is_none()
            {
                continue;
            }
            if matches!(
                work.checker.check(e),
                Ok(rgit_worktree::stat::Status::Unchanged)
            ) {
                continue;
            }
            let mut entry = e.clone();
            self.checkout_file(work, &mut entry, symlinks, notes)?;
            *out.entry_mut(pos).expect("in range") = entry;
            changed = true;
        }
        Ok(changed.then_some(out))
    }

    /// `git restore --source=<tree>` (with `--staged`, `--worktree` or
    /// both): the selected paths become what `tree` has.
    #[allow(clippy::too_many_arguments)]
    fn restore_from_tree(
        &self,
        work: &Work,
        index: &rgit_index::Index,
        pathspec: &Pathspec,
        tree: Option<&ObjectId>,
        from_tree: &[(Vec<u8>, u32, ObjectId)],
        (staged, worktree): (bool, bool),
        symlinks: bool,
        notes: &mut Vec<Diagnostic>,
    ) -> Result<Option<rgit_index::Index>> {
        let selected = |p: &[u8]| pathspec.match_path(p).is_some();
        let mut out = index.clone();
        if staged {
            self.reset_index_entries(&mut out, tree, &selected)?;
        }
        if worktree {
            // Files the source does not have go (no overlay).
            let sink = self.credential_sink();
            for e in index.entries() {
                if e.stage() == Stage::MERGED
                    && !e.flags.skip_worktree
                    && selected(e.path())
                    && from_tree
                        .binary_search_by(|t| t.0.as_slice().cmp(e.path()))
                        .is_err()
                {
                    match rgit_unpack::remove_entry(&work.top, e.path(), e.mode.is_gitlink(), &sink)
                    {
                        Ok(()) => rgit_unpack::remove_empty_parents(&work.top, e.path()),
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                        Err(err) => return Err(Error::io(os_path(&work.top, e.path()), err)),
                    }
                }
            }
            for (path, mode, id) in from_tree {
                // Outside the sparse checkout the file stays absent.
                if index
                    .entries_for_path(path)
                    .first()
                    .is_some_and(|e| e.flags.skip_worktree)
                {
                    continue;
                }
                let mut entry = Entry::new(path.clone(), Stage::MERGED, Mode(*mode), *id);
                self.checkout_file(work, &mut entry, symlinks, notes)?;
                if staged {
                    let pos = out
                        .entries()
                        .partition_point(|e| e.path() < path.as_slice());
                    if out
                        .entries()
                        .get(pos)
                        .is_some_and(|e| e.path() == path.as_slice() && e.stage() == Stage::MERGED)
                    {
                        let slot = out.entry_mut(pos).expect("in range");
                        if slot.id == entry.id {
                            slot.stat = entry.stat;
                        }
                    }
                }
            }
        }
        Ok(Some(out))
    }
}
