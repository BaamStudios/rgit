// SPDX-License-Identifier: MIT
//! The library's side of [`rgit_porcelain::stash::push`] and
//! [`rgit_porcelain::stash::apply`]: the same steps as `git stash`, on
//! the facade's own status, restore, reset and merge. What git prints on
//! the way becomes the diagnostics of the error (or of the repository).

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use bstr::{BString, ByteSlice};
use rgit_hash::ObjectId;
use rgit_index::{AddOptions as IndexAddOptions, Index, Stage};
use rgit_merge::MergeResult;
use rgit_porcelain::messages::stash as msg;
use rgit_porcelain::stash::{self as ps, Failure, Out, Untracked};
use rgit_progress::callback::Sink;
use rgit_worktree::stat::index_mtime;

use super::super::RestoreOptions;
use super::super::reset::{Collect, Smudge};
use super::{conflict, literal, refused};
use crate::error::Diagnostic;
use crate::merge::{MergeConflict, Move};
use crate::status::{Change, State, StatusOptions, UntrackedFiles};
use crate::{Error, Head, Repository, ResetMode, Result};

/// [`ps::PushSteps`] of the library.
pub(super) struct Push<'a> {
    pub(super) repo: &'a Repository,
    pub(super) top: PathBuf,
    /// The user's pathspecs (empty: everything).
    pub(super) paths: &'a [BString],
    pub(super) run_hooks: bool,
    /// What the steps said on standard error, for the error.
    said: Vec<String>,
    /// Unmerged paths found by the refresh.
    unmerged: Vec<BString>,
    /// The subject of `HEAD`.
    subject: String,
    /// Tracked files whose work tree version is saved.
    changed: Vec<Vec<u8>>,
    /// `-p`: the hunk selection.
    pub(super) patch: Option<super::HunkSelector>,
    /// `-p`: the files whose picked hunks leave the work tree, with what
    /// stays of them (path, mode, blob).
    reverts: Vec<(Vec<u8>, rgit_index::Mode, ObjectId)>,
}

impl<'a> Push<'a> {
    pub(super) fn new(repo: &'a Repository, paths: &'a [BString], run_hooks: bool) -> Result<Self> {
        Ok(Push {
            top: repo.require_work_dir()?.to_path_buf(),
            repo,
            paths,
            run_hooks,
            said: Vec::new(),
            unmerged: Vec::new(),
            subject: String::new(),
            changed: Vec::new(),
            patch: None,
            reverts: Vec::new(),
        })
    }

    fn pathspec(&self) -> Result<rgit_pathspec::Pathspec> {
        self.repo.pathspec(&self.top, self.paths)
    }

    /// The said lines as error diagnostics.
    fn diagnostics(&mut self) -> Vec<Diagnostic> {
        std::mem::take(&mut self.said)
            .into_iter()
            .map(|text| Diagnostic {
                level: crate::Level::Error,
                text,
            })
            .collect()
    }

    /// Tracked paths (in the index or in `HEAD`) the pathspecs select,
    /// as literal pathspecs; only those in `index` or `source` when
    /// given.
    fn tracked_matches(&self, head: &ObjectId, source: Option<&ObjectId>) -> Result<Vec<BString>> {
        let spec = self.pathspec()?;
        let index = self.repo.read_index()?;
        let matcher = self.repo.spec_match(&spec, &index);
        let entries = |tree: &ObjectId| {
            rgit_unpack::tree_entries(&*self.repo.odb, tree)
                .map_err(|e| Error::corrupt_message(e.to_string()))
        };
        let head_tree = self.repo.parse_commit(head)?.tree;
        let mut paths = std::collections::BTreeSet::new();
        for e in index.entries() {
            paths.insert(e.path().to_vec());
        }
        let mut keep = paths.clone();
        for e in entries(&head_tree)? {
            paths.insert(e.path().to_vec());
        }
        if let Some(source) = source {
            let source = self.repo.parse_commit(source)?.tree;
            keep.extend(entries(&source)?.iter().map(|e| e.path().to_vec()));
        } else {
            keep = paths.clone();
        }
        Ok(paths
            .into_iter()
            .filter(|p| keep.contains(p) && (spec.is_empty() || matcher.match_path(p).is_some()))
            .map(|p| literal(&p))
            .collect())
    }
}

impl ps::PushSteps for Push<'_> {
    type Error = Error;

    fn say(&mut self, to: Out, text: &str) {
        if to != Out::Stdout {
            self.said.push(text.to_owned());
        }
    }

    fn fail(&mut self, failure: Failure) -> Error {
        let diagnostics = self.diagnostics();
        match failure {
            Failure::CouldNotWriteIndex | Failure::CannotSaveIndex => Error::Conflict {
                message: msg::CANNOT_SAVE_INDEX.to_owned(),
                paths: std::mem::take(&mut self.unmerged),
                diagnostics,
            },
            f => Error::Refused {
                message: f.text().to_owned(),
                diagnostics,
            },
        }
    }

    fn refresh(&mut self) -> Result<bool> {
        let index = self.repo.read_index()?;
        for e in index.entries() {
            if e.stage() != Stage::MERGED && self.unmerged.last().is_none_or(|p| p != e.path()) {
                self.unmerged.push(e.path().into());
            }
        }
        Ok(self.unmerged.is_empty())
    }

    fn head(&mut self) -> Result<Option<ps::Head>> {
        let head = self.repo.head()?;
        let Some(commit) = head.id() else {
            return Ok(None);
        };
        let branch = match &head {
            Head::Branch { name, .. } => {
                rgit_bstr::from_bytes(name.strip_prefix(b"refs/heads/").unwrap_or(name))
                    .into_owned()
            }
            Head::Detached(_) => msg::NO_BRANCH.to_owned(),
        };
        let parsed = self.repo.parse_commit(&commit)?;
        let subject = rgit_commit::message::subject(&parsed.message);
        self.subject = rgit_bstr::from_bytes(&subject).into_owned();
        Ok(Some(ps::Head {
            commit,
            tree: parsed.tree,
            branch,
        }))
    }

    fn check_pathspec(&mut self) -> Result<()> {
        // Every pathspec must match a file of the index.
        let spec = self.pathspec()?;
        let index = self.repo.read_index()?;
        let matcher = self.repo.spec_match(&spec, &index);
        let mut seen = vec![false; spec.items().len()];
        for e in index.entries() {
            let _ = matcher.match_path_seen(e.path(), &mut seen);
        }
        if let Some(item) = spec.unmatched(&seen).next() {
            let item = item.original();
            return Err(Error::InvalidArgument {
                argument: String::from_utf8_lossy(item).into_owned(),
                message: rgit_pathspec::messages::did_not_match_known_to_git(item),
            });
        }
        Ok(())
    }

    fn changes(&mut self, untracked: Untracked) -> Result<ps::Changes> {
        let spec = self.pathspec()?;
        // `attr:` magic reads `.gitattributes` with the index as fall-back.
        let index = if spec.items().iter().any(|i| i.attr().is_some()) {
            self.repo.read_index()?
        } else {
            rgit_index::Index::new(self.repo.object_format())
        };
        let matcher = self.repo.spec_match(&spec, &index);
        let wanted = |p: &[u8]| spec.is_empty() || matcher.match_path(p).is_some();
        let status = self
            .repo
            .status(StatusOptions::new().untracked_files(UntrackedFiles::No))?;
        let mut out = ps::Changes::default();
        for e in &status.entries {
            let State::Tracked { index, worktree } = e.state else {
                continue;
            };
            if !wanted(&e.path) {
                continue;
            }
            out.staged |= index != Change::Unmodified;
            out.unstaged |= worktree != Change::Unmodified;
            // The work tree state records the modified files and the
            // files removed from the index that are still in `HEAD`.
            if worktree != Change::Unmodified || index == Change::Deleted {
                self.changed.push(e.path.to_vec());
            }
        }
        self.changed.sort();
        self.changed.dedup();
        if untracked != Untracked::None {
            out.untracked = self.untracked_files(&spec, untracked == Untracked::All)?;
        }
        Ok(out)
    }

    fn base(&mut self, head: &ps::Head) -> String {
        ps::base_message(&head.branch, &self.repo.abbrev(&head.commit), &self.subject)
    }

    fn index_tree(&mut self) -> Option<ObjectId> {
        let index = self.repo.read_index().ok()?;
        rgit_commit::write_tree(&self.repo.odb, &index, &Default::default()).ok()
    }

    fn untracked_tree(&mut self, files: &[Vec<u8>]) -> Option<ObjectId> {
        let mut notes = Vec::new();
        let tree = self.entries_tree(Index::new(self.repo.object_format()), files, &mut notes);
        self.repo.push_diagnostics(notes);
        tree.ok()
    }

    fn worktree_tree(&mut self) -> Result<ObjectId> {
        let index = self.repo.read_index()?;
        for p in &self.changed {
            if index
                .get(p, Stage::MERGED)
                .is_some_and(|e| e.flags.intent_to_add)
            {
                self.said
                    .push(msg::entry_not_uptodate(&String::from_utf8_lossy(p)));
                return Err(Error::Refused {
                    message: msg::CANNOT_SAVE_WORKTREE.to_owned(),
                    diagnostics: self.diagnostics(),
                });
            }
        }
        let changed = std::mem::take(&mut self.changed);
        let mut notes = Vec::new();
        let tree = self.entries_tree(index, &changed, &mut notes);
        self.changed = changed;
        self.repo.push_diagnostics(notes);
        tree
    }

    fn patch_tree(&mut self, head: &ps::Head) -> Result<ObjectId> {
        let select = self.patch.clone().ok_or_else(no_patch)?;
        self.picked_tree(head, &select)
    }

    fn write_commit(
        &mut self,
        tree: ObjectId,
        parents: &[ObjectId],
        message: &[u8],
    ) -> Result<ObjectId> {
        use rgit_ident::ident::{IdentConfig, Resolver, Role};
        let repo = self.repo;
        let ident_config = IdentConfig::from_config(&repo.config)
            .map_err(|p| Error::config(p.stderr_text().trim_end()))?;
        let resolver = Resolver::new(&ident_config, &*repo.env);
        let signature = |role| {
            ps::signature(&resolver, role).map_err(|e| match e {
                ps::SignatureError::Date(t) | ps::SignatureError::Invalid(t) => {
                    Error::config(t.trim_end().trim_start_matches("fatal: "))
                }
            })
        };
        let author = signature(Role::Author)?;
        let committer = signature(Role::Committer)?;
        let encoding = rgit_porcelain::commit::commit_encoding(&repo.config);
        let new = rgit_commit::NewCommit {
            tree,
            parents,
            author: &author,
            committer: &committer,
            encoding: encoding.as_deref(),
            message,
        };
        if !new.conforms() {
            repo.push_diagnostics([Diagnostic::warning(
                rgit_commit::messages::NOT_UTF8_WARNING
                    .trim_start_matches("Warning: ")
                    .to_string(),
            )]);
        }
        rgit_commit::create_commit(&repo.odb, &new).map_err(Error::corrupt)
    }

    fn store(&mut self, w: ObjectId, message: &str) -> Result<()> {
        store(self.repo, w, message, self.run_hooks)
    }

    fn reset_hard(&mut self) -> Result<()> {
        self.repo
            .reset(b"HEAD", ResetMode::Hard, Vec::<&[u8]>::new())
    }

    fn clean(&mut self, _untracked: Untracked, files: &[Vec<u8>]) -> Result<()> {
        ps::remove_untracked(&self.top, files);
        ps::remove_empty_dirs(&self.top, &self.repo.read_index()?);
        Ok(())
    }

    fn reset_to_index(&mut self, i: ObjectId) -> Result<()> {
        // `read-tree --reset -u <I>`: from the clean `HEAD` to the index.
        let head = self
            .repo
            .head()?
            .id()
            .ok_or_else(|| refused(msg::NO_INITIAL_COMMIT))?;
        let old = self.repo.parse_commit(&head)?.tree;
        let new = self.repo.parse_commit(&i)?.tree;
        self.repo.move_to(old, new, None, Move::Keep)
    }

    fn restore(&mut self, source: ObjectId, head: ObjectId) -> Result<()> {
        let paths = self.tracked_matches(&head, Some(&source))?;
        if paths.is_empty() {
            return Ok(());
        }
        self.repo.restore(
            RestoreOptions::new(paths)
                .source(source.to_hex())
                .staged(true)
                .worktree(true),
        )
    }

    fn remove_untracked(&mut self, files: &[Vec<u8>]) -> Result<()> {
        ps::remove_untracked(&self.top, files);
        Ok(())
    }

    fn revert_staged(&mut self, created: &ps::Created) -> Result<()> {
        let repo = self.repo;
        let head_tree = repo.parse_commit(&created.head)?.tree;
        let i_tree = repo.parse_commit(&created.i)?.tree;
        let top = self.top.clone();
        let mut read = |p: &[u8]| std::fs::read(super::super::os_path(&top, p)).ok();
        let changes = match ps::unapply_staged(&repo.odb, &head_tree, &i_tree, &mut read) {
            Ok(c) => c,
            Err(e) => {
                self.said.extend(e.lines);
                return Err(Error::Conflict {
                    message: msg::CANNOT_REMOVE_WORKTREE.to_owned(),
                    paths: Vec::new(),
                    diagnostics: self.diagnostics(),
                });
            }
        };
        for change in changes {
            match change {
                ps::WorktreeChange::Write { path, data, mode } => {
                    let full = super::super::os_path(&top, &path);
                    if let Some(dir) = full.parent() {
                        let _ = std::fs::create_dir_all(dir);
                    }
                    std::fs::write(&full, data).map_err(|e| Error::io(&full, e))?;
                    set_executable(&full, mode);
                }
                ps::WorktreeChange::Remove(path) => {
                    let full = super::super::os_path(&top, &path);
                    std::fs::remove_file(&full).map_err(|e| Error::io(&full, e))?;
                    rgit_unpack::remove_empty_parents(&top, &path);
                }
            }
        }
        if self.paths.is_empty() {
            return repo.reset(b"HEAD", ResetMode::Mixed, Vec::<&[u8]>::new());
        }
        let paths = self.tracked_matches(&created.head, None)?;
        if paths.is_empty() {
            return Ok(());
        }
        repo.restore(
            RestoreOptions::new(paths)
                .source(created.head.to_hex())
                .staged(true)
                .worktree(false),
        )
    }

    fn revert_patch(&mut self, created: &ps::Created, keep_index: bool) -> Result<()> {
        // The picked hunks leave the work tree: the files are restored
        // from a tree that has what stays of them.
        if !self.reverts.is_empty() {
            let head_tree = self.repo.parse_commit(&created.head)?.tree;
            let mut index = Index::new(self.repo.object_format());
            for e in rgit_unpack::tree_entries(&*self.repo.odb, &head_tree)
                .map_err(|e| Error::corrupt_message(e.to_string()))?
            {
                index
                    .add(e, IndexAddOptions::default())
                    .map_err(Error::corrupt)?;
            }
            let add = IndexAddOptions {
                ok_to_replace: true,
                ..Default::default()
            };
            for (path, mode, id) in &self.reverts {
                index.remove_path(path);
                index
                    .add(
                        rgit_index::Entry::new(path.clone(), Stage::MERGED, *mode, *id),
                        add,
                    )
                    .map_err(Error::corrupt)?;
            }
            let tree = rgit_commit::write_tree(&self.repo.odb, &index, &Default::default())
                .map_err(|e| Error::corrupt_message(e.to_string()))?;
            let paths: Vec<BString> = self.reverts.iter().map(|(p, _, _)| literal(p)).collect();
            self.repo
                .restore(RestoreOptions::new(&paths).source(tree.to_hex()))
                .map_err(|e| Error::Refused {
                    message: msg::CANNOT_REMOVE_WORKTREE.to_owned(),
                    diagnostics: vec![Diagnostic {
                        level: crate::Level::Error,
                        text: e.to_string(),
                    }],
                })?;
        }
        if !keep_index {
            self.repo.reset("HEAD", ResetMode::Mixed, self.paths)?;
        }
        Ok(())
    }

    fn refresh_after(&mut self) {}
}

impl Push<'_> {
    /// `-p`: the tree of `HEAD` with the hunks `select` picks
    /// (`rgit_porcelain::stash::file_hunks`, `apply_selected`); records
    /// what stays of each file for [`ps::PushSteps::revert_patch`].
    fn picked_tree(&mut self, head: &ps::Head, select: &super::HunkSelector) -> Result<ObjectId> {
        let repo = self.repo;
        let spec = self.pathspec()?;
        let current = repo.read_index()?;
        let matcher = repo.spec_match(&spec, &current);
        let status = repo.status(StatusOptions::new().untracked_files(UntrackedFiles::No))?;
        let head_entries = rgit_unpack::tree_entries(&*repo.odb, &head.tree)
            .map_err(|e| Error::corrupt_message(e.to_string()))?;
        let index_path = repo.index_file();
        let mtime = index_mtime(&index_path).map_err(|e| Error::io(&index_path, e))?;
        let work = repo.work(Rc::new(current.clone()), mtime)?;
        let mut tree = Index::new(repo.object_format());
        for e in &head_entries {
            tree.add(e.clone(), IndexAddOptions::default())
                .map_err(Error::corrupt)?;
        }
        let blob = |id: &ObjectId| repo.read_kind(id, rgit_object::ObjectKind::Blob);
        let add = IndexAddOptions {
            ok_to_replace: true,
            ..Default::default()
        };
        let mut notes = Vec::new();
        for e in &status.entries {
            let State::Tracked { index, worktree } = e.state else {
                continue;
            };
            if index == Change::Unmodified && worktree == Change::Unmodified {
                continue;
            }
            let path: &[u8] = e.path.as_ref();
            if !spec.is_empty() && matcher.match_path(path).is_none() {
                continue;
            }
            let Some(old) = head_entries
                .binary_search_by(|h| h.path().cmp(path))
                .ok()
                .map(|i| &head_entries[i])
                .filter(|h| h.mode.is_file())
            else {
                continue;
            };
            match repo.worktree_entry(&work, path, Some(old.mode), true, &mut notes)? {
                None => {
                    if select.select(path, b"") {
                        tree.remove_path(path);
                        self.reverts.push((path.to_vec(), old.mode, old.id));
                    }
                }
                Some(new) if new.id == old.id || new.mode != old.mode => {}
                Some(new) => {
                    let (before, after) = (blob(&old.id)?, blob(&new.id)?);
                    if rgit_diff::is_binary(&before) || rgit_diff::is_binary(&after) {
                        continue;
                    }
                    let hunks = ps::file_hunks(path, &before, &after);
                    let picked: Vec<bool> =
                        hunks.iter().map(|h| select.select(path, &h.raw)).collect();
                    if !picked.contains(&true) {
                        continue;
                    }
                    let failed = || Error::Refused {
                        message: msg::CANNOT_SAVE_WORKTREE.to_owned(),
                        diagnostics: Vec::new(),
                    };
                    let stashed =
                        ps::apply_selected(&before, &hunks, &picked, false).ok_or_else(failed)?;
                    let left =
                        ps::apply_selected(&after, &hunks, &picked, true).ok_or_else(failed)?;
                    let write = |data: &[u8]| {
                        repo.odb
                            .write(rgit_object::ObjectKind::Blob, data)
                            .map_err(Error::corrupt)
                    };
                    let id = write(&stashed)?;
                    tree.remove_path(path);
                    tree.add(
                        rgit_index::Entry::new(path.to_vec(), Stage::MERGED, old.mode, id),
                        add,
                    )
                    .map_err(Error::corrupt)?;
                    self.reverts.push((path.to_vec(), old.mode, write(&left)?));
                }
            }
        }
        work.filter.finish(repo)?;
        matcher.finish(repo);
        repo.push_diagnostics(notes);
        let id = rgit_commit::write_tree(&repo.odb, &tree, &Default::default())
            .map_err(|e| Error::corrupt_message(e.to_string()))?;
        if id == head.tree {
            self.said.push(msg::NO_CHANGES_SELECTED.to_owned());
            return Err(Error::Refused {
                message: msg::NO_CHANGES_SELECTED.to_owned(),
                diagnostics: Vec::new(),
            });
        }
        Ok(id)
    }

    /// The untracked files below the pathspecs (`ls-files --others`,
    /// with the ignored ones when `all`), sorted; an embedded repository
    /// as `<path>/`.
    fn untracked_files(&self, spec: &rgit_pathspec::Pathspec, all: bool) -> Result<Vec<Vec<u8>>> {
        let repo = self.repo;
        let index = repo.read_index()?;
        let names = repo
            .ignore_case()
            .then(|| rgit_index::NameHash::new(&index));
        let precompose = rgit_worktree::precompose::Precompose::new(
            rgit_worktree::precompose::supported()
                && repo
                    .config
                    .bool("core.precomposeunicode")
                    .ok()
                    .flatten()
                    .unwrap_or(false),
        );
        let git_dir = std::fs::canonicalize(repo.git_dir()).ok();
        let matcher = repo.spec_match(spec, &index);
        let mut walk = rgit_porcelain::add::Walk {
            root: self.top.clone(),
            index: &index,
            pathspec: spec,
            matcher: |p: &[u8], seen: Option<&mut [bool]>| match seen {
                Some(seen) => matcher.match_path_seen(p, seen),
                None => matcher.match_path(p),
            },
            excludes: repo.index_excludes(&self.top),
            force: all,
            seen: vec![false; spec.items().len()],
            found: Vec::new(),
            ignored: Vec::new(),
            names: names.as_ref(),
            precompose,
            is_main_git_dir: &|dot_git: &std::path::Path| {
                std::fs::canonicalize(dot_git).is_ok_and(|real| Some(real) == git_dir)
            },
            unreadable: Vec::new(),
        };
        if walk.names.is_some() {
            walk.walk_typed_directories();
        }
        walk.walk(b"", false);
        let mut files: Vec<Vec<u8>> = walk
            .found
            .into_iter()
            .map(|(mut p, repository)| {
                if repository {
                    p.push(b'/');
                }
                p
            })
            .collect();
        files.sort();
        Ok(files)
    }

    /// The tree of `index` with the work tree versions of `files`
    /// (removed when gone); embedded repositories (`<path>/`) are left
    /// out with git's note.
    fn entries_tree(
        &self,
        mut index: Index,
        files: &[Vec<u8>],
        notes: &mut Vec<Diagnostic>,
    ) -> Result<ObjectId> {
        let repo = self.repo;
        let index_path = repo.index_file();
        let mtime = index_mtime(&index_path).map_err(|e| Error::io(&index_path, e))?;
        let work = repo.work(Rc::new(index.clone()), mtime)?;
        let add = IndexAddOptions {
            ok_to_replace: true,
            ..Default::default()
        };
        for path in files {
            if path.ends_with(b"/") {
                notes.push(Diagnostic::warning(msg::ignoring_path(
                    &String::from_utf8_lossy(path),
                )));
                continue;
            }
            let old = index.get(path, Stage::MERGED).map(|e| e.mode);
            match repo.worktree_entry(&work, path, old, true, notes)? {
                Some(e) => index.add(e, add).map_err(Error::corrupt)?,
                None => {
                    index.remove_path(path);
                }
            }
        }
        work.filter.finish(repo)?;
        // The index tree (`I`) already checked that the blobs of the
        // index exist; the others were just written.
        let opts = rgit_commit::WriteTreeOptions {
            missing_ok: true,
            prefix: None,
        };
        rgit_commit::write_tree(&repo.odb, &index, &opts)
            .map_err(|e| Error::corrupt_message(e.to_string()))
    }
}

/// `-p` needs the user; the library never asks for it.
fn no_patch() -> Error {
    Error::InvalidArgument {
        argument: "patch".into(),
        message: "the library has no interactive stash".into(),
    }
}

/// Stores `w` in `refs/stash` with `message` (the
/// `reference-transaction` hook with `run_hooks`).
pub(super) fn store(repo: &Repository, w: ObjectId, message: &str, run_hooks: bool) -> Result<()> {
    let ref_hooks = repo.ref_hooks(run_hooks)?;
    let kinds = crate::branch::Kinds(&repo.odb);
    let mut hooks = repo.update_hooks(&kinds, ref_hooks.as_ref())?;
    ps::store(&repo.ref_store()?, &mut hooks, w, message).map_err(refused)
}

#[cfg(unix)]
fn set_executable(path: &std::path::Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = std::fs::metadata(path) {
        let mut perms = meta.permissions();
        let old = perms.mode();
        let new = if mode == 0o100755 {
            old | ((old & 0o444) >> 2)
        } else {
            old & !0o111
        };
        if new != old {
            perms.set_mode(new);
            let _ = std::fs::set_permissions(path, perms);
        }
    }
}

#[cfg(not(unix))]
fn set_executable(_path: &std::path::Path, _mode: u32) {}

/// [`ps::ApplySteps`] of the library.
pub(super) struct Apply<'a> {
    pub(super) repo: &'a Repository,
    pub(super) top: PathBuf,
    /// The error of a step that stopped with a code.
    pub(super) error: Option<Error>,
    /// The conflicts of the merge.
    pub(super) conflicts: Vec<MergeConflict>,
    /// Stashed untracked files that are in the way.
    existing: Vec<BString>,
}

impl<'a> Apply<'a> {
    pub(super) fn new(repo: &'a Repository) -> Result<Self> {
        Ok(Apply {
            top: repo.require_work_dir()?.to_path_buf(),
            repo,
            error: None,
            conflicts: Vec::new(),
            existing: Vec::new(),
        })
    }

    /// The error of an application that failed with a code.
    pub(super) fn failure(&mut self, said_index: bool) -> Error {
        if let Some(e) = self.error.take() {
            return e;
        }
        if said_index {
            return conflict(msg::CONFLICTS_IN_INDEX, Vec::new());
        }
        conflict(
            msg::COULD_NOT_RESTORE_UNTRACKED,
            std::mem::take(&mut self.existing),
        )
    }

    /// Writes the stashed untracked files `entries` into the work tree.
    fn write_untracked(&self, entries: Vec<rgit_index::Entry>) -> Result<()> {
        let repo = self.repo;
        let mut tmp = Index::new(repo.object_format());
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
        let work = repo.work(Rc::clone(&tmp), None)?;
        let mut tmp = (*tmp).clone();
        let collected = Arc::new(Mutex::new(Vec::new()));
        let sink = Sink::new(Arc::new(Collect(Arc::clone(&collected))));
        let smudge = Smudge::new(&work.filter);
        let symlinks = crate::status::stat_options(repo).symlinks;
        rgit_porcelain::mv::write_entries(
            &self.top, &mut tmp, &repo.odb, &paths, &&smudge, symlinks, &sink,
        );
        repo.push_diagnostics(smudge.notes.into_inner());
        if let Some(e) = smudge.failed.into_inner() {
            return Err(e);
        }
        work.filter.finish(repo)?;
        let said = std::mem::take(&mut *collected.lock().unwrap_or_else(|e| e.into_inner()));
        if let Some(first) = said.first() {
            return Err(refused(first.text.clone()));
        }
        Ok(())
    }
}

impl ps::ApplySteps for Apply<'_> {
    type Error = Error;

    fn say(&mut self, _to: Out, _text: &[u8]) {}

    fn refresh(&mut self) -> Result<bool> {
        let index = self.repo.read_index()?;
        if index.has_conflicts() {
            let mut paths: Vec<BString> = Vec::new();
            for e in index.entries() {
                if e.stage() != Stage::MERGED && paths.last().is_none_or(|p| p != e.path()) {
                    paths.push(e.path().into());
                }
            }
            return Err(conflict(msg::IN_MIDDLE_OF_MERGE, paths));
        }
        Ok(true)
    }

    fn index_tree(&mut self) -> Result<Option<ObjectId>> {
        let index = self.repo.read_index()?;
        Ok(rgit_commit::write_tree(&self.repo.odb, &index, &Default::default()).ok())
    }

    fn merge(
        &mut self,
        base: &ObjectId,
        ours: &ObjectId,
        theirs: &ObjectId,
    ) -> Result<MergeResult> {
        self.repo.stash_merge(*base, *ours, *theirs)
    }

    fn log_head_reset(&mut self) {
        let Ok(Some(head)) = self.repo.head().map(|h| h.id()) else {
            return;
        };
        let kinds = crate::branch::Kinds(&self.repo.odb);
        if let Ok(hooks) = self.repo.update_hooks(&kinds, None) {
            hooks.log("HEAD", head, head, "reset: moving to HEAD", false);
        }
    }

    fn checkout(&mut self, c_tree: &ObjectId, result: &MergeResult) -> Result<Option<i32>> {
        match self
            .repo
            .move_to(*c_tree, result.tree, Some(result), Move::Keep)
        {
            Ok(()) => {
                self.repo.push_diagnostics(
                    result
                        .messages
                        .iter()
                        .map(|m| Diagnostic::warning(m.text.to_str_lossy().into_owned())),
                );
                self.conflicts = crate::merge::conflicts_of(result);
                Ok(None)
            }
            Err(e @ Error::Conflict { .. }) => {
                self.error = Some(e);
                Ok(Some(1))
            }
            Err(e) => Err(e),
        }
    }

    fn auto_merge(&mut self, tree: &ObjectId) {
        let _ = rgit_refs::write_root_ref_file(
            self.repo.git_dir(),
            "AUTO_MERGE",
            format!("{}\n", tree.to_hex()).as_bytes(),
            self.repo.repo.shared(),
        );
    }

    fn rerere(&mut self) -> Result<()> {
        self.repo.rerere_auto()
    }

    fn restore_untracked(&mut self, u: &ObjectId) -> Result<bool> {
        let entries = rgit_unpack::tree_entries(&*self.repo.odb, u)
            .map_err(|e| Error::corrupt_message(e.to_string()))?;
        let top = self.top.clone();
        let existing = std::cell::RefCell::new(Vec::new());
        let exists = |p: &[u8]| {
            let there = std::fs::symlink_metadata(super::super::os_path(&top, p)).is_ok();
            if there {
                existing.borrow_mut().push(BString::from(p));
            }
            there
        };
        let ok = ps::restore_untracked(entries, &exists, &mut |_| {}, &mut |e| {
            self.write_untracked(e)
        })?;
        self.existing = existing.into_inner();
        Ok(ok)
    }

    fn set_index(&mut self, tree: &ObjectId) -> Result<()> {
        let repo = self.repo;
        let (current, lock, mtime) = repo.read_index_locked()?;
        let entries = rgit_unpack::tree_entries(&*repo.odb, tree)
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
        repo.write_locked_index(&mut new, mtime, lock)
    }

    fn reset_index_keep_new(&mut self, c_tree: &ObjectId) -> Result<()> {
        let repo = self.repo;
        let (current, lock, mtime) = repo.read_index_locked()?;
        let old = rgit_unpack::tree_entries(&*repo.odb, c_tree)
            .map_err(|e| Error::corrupt_message(e.to_string()))?
            .into_iter()
            .map(|e| (e.path().to_vec(), e.mode.0, e.id))
            .collect();
        let mut new = ps::keep_new(&current, old, rgit_index::PathOptions::default())
            .map_err(|e| Error::corrupt_message(e.to_string()))?;
        repo.write_locked_index(&mut new, mtime, lock)
    }

    fn refresh_after(&mut self) {}

    fn status(&mut self) -> Result<()> {
        Ok(())
    }
}
