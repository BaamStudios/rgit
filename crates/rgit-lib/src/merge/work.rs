// SPDX-License-Identifier: MIT
//! The pieces every merge-like operation of the facade uses: identities,
//! commits, `HEAD`, state files, and moving the index and the work tree to
//! a merge result.

use std::path::PathBuf;
use std::rc::Rc;

use bstr::BString;
use rgit_attr::Order;
use rgit_fs::{LockFile, LockOptions};
use rgit_hash::ObjectId;
use rgit_index::{Index, Stage, WriteOptions};
use rgit_merge::MergeResult;
use rgit_object::{ObjectKind, Signature};
use rgit_refs::reflog::{Committer, FilesReflog, ReflogWriter};
use rgit_refs::{RefHooks, RefStore, RefUpdate, ReflogUpdate, Transaction};
use rgit_unpack::{Merge, Porcelain, Worktree};
use rgit_worktree::stat::{Checker, index_mtime, smudge_racy_entries};

use crate::convert::Filter;
use crate::{Error, Repository, Result};

/// How [`Repository::move_to`] treats local changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Move {
    /// A two-way merge from the old tree: local changes stay, or the
    /// move is refused (git-read-tree(1), "Two Tree Merge").
    Keep,
    /// `reset --merge`: conflicted paths take the new tree's version,
    /// other local changes stay or the move is refused.
    DiscardUnmerged,
}

pub(super) fn odb_error(e: rgit_odb::Error) -> Error {
    Error::corrupt(e)
}

fn refs_error(e: impl std::error::Error + Send + Sync + 'static) -> Error {
    Error::corrupt(e)
}

pub(super) fn conflict(message: impl Into<String>) -> Error {
    Error::Conflict {
        message: message.into(),
        paths: Vec::new(),
        diagnostics: Vec::new(),
    }
}

impl Repository {
    /// `.git/<name>`.
    pub(super) fn state_path(&self, name: &str) -> PathBuf {
        self.git_dir().join(name)
    }

    /// Writes the state file `name` (a root reference such as
    /// `CHERRY_PICK_HEAD` goes where the reference backend keeps those).
    pub(super) fn write_state(&self, name: &str, data: &[u8]) -> Result<()> {
        rgit_refs::write_root_ref_file(self.git_dir(), name, data, self.repo.shared())
            .map_err(|e| Error::io(self.state_path(name), e))?;
        // A stopped pick or revert leaves `MERGE_MSG` with the shared
        // permissions (a stopped merge does not).
        if name == "MERGE_MSG" {
            self.repo
                .shared()
                .apply(&self.state_path(name))
                .map_err(|e| Error::io(self.state_path(name), e))?;
        }
        Ok(())
    }

    /// Removes the state file `name`, if there is one.
    pub(super) fn remove_state(&self, name: &str) {
        let _ = rgit_refs::remove_root_ref_file(self.git_dir(), name);
    }

    /// The object id in the state file `name`.
    pub(super) fn state_id(&self, name: &str) -> Option<ObjectId> {
        let text = rgit_refs::read_root_ref_text(self.git_dir(), name).ok()?;
        let line = text.lines().next()?.trim();
        ObjectId::from_hex(self.object_format(), line.as_bytes()).ok()
    }

    /// The commit `HEAD` points to (`None` on an unborn branch) and the
    /// branch it is on (`None` when detached).
    pub(super) fn head_state(&self) -> Result<(Option<ObjectId>, Option<String>)> {
        match self.refs.read_raw("HEAD").map_err(refs_error)? {
            Some(rgit_refs::Target::Object(id)) => Ok((Some(id), None)),
            Some(rgit_refs::Target::Symbolic(name)) => {
                let id = self.refs.resolve_oid(&name).map_err(refs_error)?;
                Ok((id, Some(name)))
            }
            None => Err(Error::corrupt_message("HEAD cannot be read")),
        }
    }

    /// The commit object `id`.
    pub(super) fn commit_object(&self, id: &ObjectId) -> Result<rgit_object::Commit> {
        let data = self.read_kind(id, ObjectKind::Commit)?;
        rgit_object::Commit::parse(self.object_format(), &data).map_err(Error::corrupt)
    }

    /// The tree of commit `id`.
    pub(super) fn merge_commit_tree(&self, id: &ObjectId) -> Result<ObjectId> {
        self.commit_object(id)?.tree().map_err(Error::corrupt)
    }

    /// The commits of the repository as the merge engine reads them.
    pub(super) fn engine_commits(&self) -> rgit_merge::ObjectCommits<'_> {
        rgit_merge::ObjectCommits {
            objects: &*self.odb,
            shallow: self.repo.history().shallow().clone(),
            label: Box::new(|id| self.abbrev(id).into_bytes()),
            graph: self.repo.merge_graph(),
        }
    }

    /// The unique abbreviation of `id` (at least seven digits).
    pub(crate) fn abbrev(&self, id: &ObjectId) -> String {
        let hex = id.to_hex();
        let mut len = 7;
        while len < hex.len() {
            let unique = rgit_hash::Prefix::new(*id, len)
                .ok()
                .and_then(|p| self.odb.resolve_prefix(&p).ok())
                .is_none_or(|m| !matches!(m, rgit_odb::PrefixMatch::Ambiguous(_)));
            if unique {
                break;
            }
            len += 1;
        }
        hex[..len.min(hex.len())].to_owned()
    }

    /// The identity of `role` from the configuration and the environment.
    pub(super) fn identity(&self, role: rgit_ident::ident::Role) -> Result<Signature> {
        use rgit_ident::ident::{IdentConfig, Resolver, Strictness};
        let config = IdentConfig::from_config(&self.config)
            .map_err(|p| Error::config(p.stderr_text().trim_end()))?;
        let ident = Resolver::new(&config, &*self.env)
            .ident(role, Strictness::Strict)
            .map_err(|e| Error::config(e.stderr_text().trim_end()))?;
        let raw = ident.to_bstring();
        rgit_object::SignatureRef::parse(&raw)
            .and_then(|s| s.to_owned())
            .ok_or_else(|| Error::config(String::from_utf8_lossy(&raw)))
    }

    /// `core.commentString` or `core.commentChar` (the last one set), `#`
    /// by default and for `auto`.
    pub(super) fn comment_string(&self) -> String {
        let v = self
            .config
            .entries()
            .iter()
            .rev()
            .find(|e| e.name == "core.commentchar" || e.name == "core.commentstring")
            .and_then(|e| e.value.as_ref())
            .map(|v| String::from_utf8_lossy(v).into_owned());
        match v.as_deref() {
            Some(s) if !s.is_empty() && s != "auto" => s.to_owned(),
            _ => "#".into(),
        }
    }

    /// Writes a commit.
    pub(super) fn write_commit(
        &self,
        tree: ObjectId,
        parents: &[ObjectId],
        author: &Signature,
        committer: &Signature,
        message: &[u8],
    ) -> Result<ObjectId> {
        let new = rgit_commit::NewCommit {
            tree,
            parents,
            author,
            committer,
            encoding: None,
            message,
        };
        rgit_commit::create_commit(&self.odb, &new).map_err(odb_error)
    }

    /// Runs one reference update with the reflog message `message`; the
    /// reflog entries name the committer.
    pub(super) fn merge_update_ref(&self, update: RefUpdate, message: &str) -> Result<()> {
        let symbolic = matches!(update.new, Some(rgit_refs::NewValue::Symbolic(_)))
            .then(|| update.name.clone());
        let mut hooks = self.log_hooks(symbolic);
        let mut tx = Transaction::new(&self.refs);
        tx.push(update.message(message.to_owned()))
            .and_then(|()| tx.commit(&mut hooks))
            .map_err(refs_error)
    }

    /// The reflog writer of [`Repository::merge_update_ref`]; `symbolic`
    /// names the reference the update makes symbolic.
    fn log_hooks(&self, symbolic: Option<String>) -> LogHooks<'_> {
        use rgit_ident::ident::{IdentConfig, Resolver, Role, Strictness};
        let committer = IdentConfig::from_config(&self.config)
            .ok()
            .and_then(|ic| {
                Resolver::new(&ic, &*self.env)
                    .ident(Role::Committer, Strictness::Lenient)
                    .ok()
            })
            .map(|id| Committer::new(&id.name, &id.email, id.time, id.tz));
        LogHooks {
            writer: committer.map(|c| {
                ReflogWriter::new(
                    FilesReflog::new(self.git_dir(), self.common_dir(), self.object_format())
                        .with_shared(self.repo.shared()),
                    c,
                )
            }),
            store: &self.refs,
            symbolic,
        }
    }

    /// Writes `commit` and moves `HEAD` from `head` to it with the reflog
    /// message `reflog` ([`rgit_porcelain::commit::record_head`]).
    pub(super) fn record_commit(
        &self,
        commit: rgit_object::Commit,
        head: Option<ObjectId>,
        reflog: String,
    ) -> Result<ObjectId> {
        use rgit_porcelain::commit::{RecordError, record_head};
        let mut hooks = self.log_hooks(None);
        record_head::<std::convert::Infallible>(
            &self.odb, &self.refs, &mut hooks, commit, head, reflog, None,
        )
        .map_err(|e| match e {
            RecordError::Write(e) => odb_error(e),
            RecordError::Ref(e) => refs_error(e),
            RecordError::Sign(never) => match never {},
        })
    }

    /// Runs `f` with the reference store and the hooks
    /// [`Repository::merge_update_ref`] uses (reflog entries naming the
    /// committer), for updates that do not make a reference symbolic.
    pub(super) fn with_merge_refs<R>(
        &self,
        f: impl FnOnce(&dyn RefStore, &mut dyn RefHooks) -> R,
    ) -> R {
        use rgit_ident::ident::{IdentConfig, Resolver, Role, Strictness};
        let committer = IdentConfig::from_config(&self.config)
            .ok()
            .and_then(|ic| {
                Resolver::new(&ic, &*self.env)
                    .ident(Role::Committer, Strictness::Lenient)
                    .ok()
            })
            .map(|id| Committer::new(&id.name, &id.email, id.time, id.tz));
        let mut hooks = LogHooks {
            writer: committer.map(|c| {
                ReflogWriter::new(
                    FilesReflog::new(self.git_dir(), self.common_dir(), self.object_format())
                        .with_shared(self.repo.shared()),
                    c,
                )
            }),
            store: &self.refs,
            symbolic: None,
        };
        f(&self.refs, &mut hooks)
    }

    /// The first of `paths` (all merged entries when `None`) whose work
    /// tree file differs from its index entry.
    pub(super) fn first_changed(&self, paths: Option<&[Vec<u8>]>) -> Result<Option<Vec<u8>>> {
        use rgit_worktree::stat::Status;
        let top = self.require_work_dir()?.to_path_buf();
        let index_path = self.repo.index_path();
        let mtime = index_mtime(&index_path).map_err(|e| Error::io(&index_path, e))?;
        let index = self.index_now()?;
        let content = Rc::new(Filter::new(self, Rc::new(index.clone()))?);
        let checker = Checker::new(
            &top,
            self.object_format(),
            crate::status::stat_options(self),
            mtime,
        )
        .with_filter(Rc::clone(&content) as Rc<dyn rgit_worktree::stat::ContentFilter>);
        let changed = |e: &rgit_index::Entry| {
            e.stage() == Stage::MERGED
                && !e.mode.is_gitlink()
                && !matches!(checker.check(e), Ok(Status::Unchanged | Status::StatOnly))
        };
        let found = match paths {
            None => index
                .entries()
                .iter()
                .find(|e| changed(e))
                .map(|e| e.path().to_vec()),
            Some(paths) => paths
                .iter()
                .find(|p| {
                    index
                        .entries()
                        .iter()
                        .find(|e| e.path() == p.as_slice() && e.stage() == Stage::MERGED)
                        .is_some_and(changed)
                })
                .cloned(),
        };
        content.finish(self)?;
        Ok(found)
    }

    /// Moves `HEAD` (its branch, if it is on one) from `old` to `new`.
    pub(super) fn move_head(
        &self,
        new: ObjectId,
        old: Option<ObjectId>,
        message: &str,
    ) -> Result<()> {
        let update = match old {
            Some(o) => RefUpdate::update("HEAD", new, Some(o)),
            None => RefUpdate::create("HEAD", new),
        };
        self.merge_update_ref(update, message)
    }

    /// Detaches `HEAD` at `new`.
    pub(super) fn detach_head(&self, new: ObjectId, message: &str) -> Result<()> {
        self.merge_update_ref(RefUpdate::update("HEAD", new, None).no_deref(true), message)
    }

    /// Points `HEAD` at the branch `full`.
    pub(super) fn attach_head(&self, full: &str, message: &str) -> Result<()> {
        self.merge_update_ref(RefUpdate::symref_update("HEAD", full, None), message)
    }

    /// Records `ORIG_HEAD`.
    pub(super) fn write_orig_head(&self, id: ObjectId) -> Result<()> {
        self.merge_update_ref(
            RefUpdate::update("ORIG_HEAD", id, None).no_deref(true),
            "updating ORIG_HEAD",
        )
    }

    /// The index file as it is now.
    pub(super) fn index_now(&self) -> Result<Index> {
        self.read_index()
    }

    /// Refuses an index with unmerged paths.
    pub(super) fn require_merged_index(&self, message: &str) -> Result<Index> {
        let index = self.index_now()?;
        if index.has_conflicts() {
            let mut paths: Vec<BString> = Vec::new();
            for e in index.entries() {
                if e.stage() != Stage::MERGED && paths.last().is_none_or(|p| p != e.path()) {
                    paths.push(e.path().into());
                }
            }
            return Err(Error::Conflict {
                message: message.to_owned(),
                paths,
                diagnostics: Vec::new(),
            });
        }
        Ok(index)
    }

    /// Refuses an index that differs from `tree` (staged changes).
    pub(super) fn require_index_at(
        &self,
        index: &Index,
        tree: &ObjectId,
        message: &str,
    ) -> Result<()> {
        let same = rgit_porcelain::merge::index_matches_tree(&*self.odb, index, tree)
            .map_err(Error::corrupt)?;
        if same {
            return Ok(());
        }
        let entries = rgit_unpack::tree_entries(&*self.odb, tree).map_err(Error::corrupt)?;
        let mut paths: Vec<BString> = Vec::new();
        let mut t = entries.iter().peekable();
        for e in index.entries() {
            while t.peek().is_some_and(|x| x.path() < e.path()) {
                paths.push(t.next().map(|x| x.path().into()).unwrap_or_default());
            }
            match t.peek() {
                Some(x) if x.path() == e.path() => {
                    if x.mode != e.mode || x.id != e.id || e.stage() != Stage::MERGED {
                        paths.push(e.path().into());
                    }
                    t.next();
                }
                _ => paths.push(e.path().into()),
            }
        }
        paths.extend(t.map(|x| x.path().into()));
        paths.dedup();
        Err(Error::Conflict {
            message: message.to_owned(),
            paths,
            diagnostics: Vec::new(),
        })
    }

    /// Moves the index and the work tree from the tree `old` to the tree
    /// `new`, then records the conflicted paths of `result`. Refuses
    /// (changing nothing) when local changes or untracked files would be
    /// lost.
    pub(crate) fn move_to(
        &self,
        old: ObjectId,
        new: ObjectId,
        result: Option<&MergeResult>,
        how: Move,
    ) -> Result<()> {
        let top = self.require_work_dir()?.to_path_buf();
        let index_path = self.repo.index_path();
        let mut lock = LockFile::acquire(&index_path, &LockOptions::new(self.repo.shared()))
            .map_err(|e| Error::io(&index_path, std::io::Error::other(e.to_string())))?;
        let mtime = index_mtime(&index_path).map_err(|e| Error::io(&index_path, e))?;
        let mut sparse = self.sparse_index();
        let mut index = self.read_index_with(&mut sparse)?;
        let patterns = self.sparse_patterns();
        let content = Rc::new(Filter::new(self, Rc::new(index.clone()))?);
        let checker = Checker::new(
            &top,
            self.object_format(),
            crate::status::stat_options(self),
            mtime,
        )
        .with_filter(Rc::clone(&content) as Rc<dyn rgit_worktree::stat::ContentFilter>);
        rgit_porcelain::merge::refresh_stat(&mut index, &checker);
        let sink = self.credential_sink();
        let wt = Worktree {
            root: &top,
            checker: &checker,
            sink: &sink,
        };
        let mut excludes = self.excludes(&top);
        let mut visible: Vec<Vec<u8>> = result
            .map(|r| r.conflicts.iter().map(|c| c.path.clone()).collect())
            .unwrap_or_default();
        visible.sort();
        let paths = rgit_unpack::PathOptions {
            ignore_case: self
                .config
                .bool("core.ignorecase")
                .ok()
                .flatten()
                .unwrap_or(false),
            protect_ntfs: self
                .config
                .bool("core.protectntfs")
                .ok()
                .flatten()
                .unwrap_or(rgit_unpack::PathOptions::default().protect_ntfs),
            protect_hfs: self
                .config
                .bool("core.protecthfs")
                .ok()
                .flatten()
                .unwrap_or(rgit_unpack::PathOptions::default().protect_hfs),
            ..rgit_unpack::PathOptions::default()
        };
        let (merge, discard_unmerged) = match how {
            Move::Keep => (Merge::TwoWay { old, new }, false),
            Move::DiscardUnmerged => (Merge::OneWay(new), true),
        };
        let mut opts = rgit_unpack::Options {
            sparse: patterns.as_ref(),
            visible: &visible,
            update: true,
            show_all_errors: true,
            discard_unmerged,
            keep_folded_directory_entries: result.is_some(),
            paths,
            excludes: Some(&mut excludes),
            ..rgit_unpack::Options::default()
        };
        let plan = match rgit_unpack::plan(&*self.odb, &index, &merge, Some(&wt), &mut opts) {
            Ok(p) => p,
            Err(rgit_unpack::Error::Rejected(r)) => {
                return Err(Error::Conflict {
                    message: r.porcelain_messages(Porcelain::Merge).join("\n"),
                    paths: r
                        .problems()
                        .iter()
                        .map(|(_, p)| p.as_slice().into())
                        .collect(),
                    diagnostics: Vec::new(),
                });
            }
            Err(rgit_unpack::Error::Unmerged) => {
                return Err(conflict(rgit_unpack::messages::RESOLVE_INDEX_FIRST));
            }
            Err(e) => return Err(Error::corrupt(e)),
        };
        // Attributes come from the new index, so that a `.gitattributes`
        // the result brings applies to its own files.
        let filter = Filter::with_order(self, Rc::new(plan.index().clone()), Order::IndexFirst)?;
        sparse.unpacked();
        let applied = plan.apply(&*self.odb, &wt, &filter);
        self.push_sparse_warnings(&applied.sparse_warnings);
        let converted = filter.finish(self);
        let mut index = applied.index;
        if let Some(result) = result {
            rgit_porcelain::merge::add_conflicts(
                &mut index,
                result,
                rgit_index::PathOptions::DEFAULT,
            )
            .map_err(Error::corrupt)?;
        }
        if let Some(reference) = mtime {
            let _ = smudge_racy_entries(&mut index, reference, &checker);
        }
        rgit_porcelain::sparse::IndexIo::new()
            .sparse(&sparse)
            .write_locked(&index, &mut lock, &WriteOptions::default())
            .map_err(|e| Error::io(&index_path, e))?;
        lock.commit()
            .map_err(|e| Error::io(&index_path, std::io::Error::other(e.to_string())))?;
        converted?;
        content.finish(self)?;
        if let Some(first) = applied.errors.first() {
            return Err(Error::io(&top, std::io::Error::other(first.clone())));
        }
        Ok(())
    }
}

/// Writes the reflog entries of an update the way the command line does:
/// none for a dangling value or an unchanged one (unless the reference
/// becomes symbolic).
struct LogHooks<'a> {
    writer: Option<ReflogWriter>,
    store: &'a rgit_refs::files::FilesStore,
    /// The reference the update makes symbolic.
    symbolic: Option<String>,
}

impl RefHooks for LogHooks<'_> {
    fn reflog_append(&mut self, update: &ReflogUpdate) -> std::result::Result<(), String> {
        let symbolic = self.symbolic.as_deref() == Some(update.name.as_str());
        if update.new.is_null() && (update.old.is_null() || symbolic) {
            return Ok(());
        }
        if update.old == update.new
            && !symbolic
            && matches!(self.store.read_raw(&update.name), Ok(Some(rgit_refs::Target::Object(o))) if o == update.old)
        {
            return Ok(());
        }
        match &mut self.writer {
            Some(w) => w.reflog_append(update),
            None => Ok(()),
        }
    }

    fn reflog_delete(&mut self, name: &str) {
        if let Some(w) = &mut self.writer {
            w.reflog_delete(name);
        }
    }
}
