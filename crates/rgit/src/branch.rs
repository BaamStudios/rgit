// SPDX-License-Identifier: MIT
//! Branches, tags, switching, reference transactions and worktrees
//! (ADR 0005, step 8, #730).
//!
//! The logic shared with the command line lives in `rgit-porcelain`
//! (`branch`, `switch`, `worktrees`, `ref_update`) and in the plumbing
//! (`rgit-refs` transactions, the two-way merge of `rgit-unpack`); this
//! module turns it into the API of the facade.

// The code of the guide is compiled with the doc tests.
#[cfg(doctest)]
#[doc = include_str!("../../../docs/library/branches.md")]
struct BranchesGuide;

mod switch;
mod tag;
mod transaction;
mod worktree;

pub use switch::{SwitchOptions, SwitchOutcome};
pub use tag::{TagOptions, TagReference, Tags};
pub use transaction::{Expected, ReferenceTransaction};
pub use worktree::{Worktree, WorktreeAddOptions};

use bstr::{BStr, BString, ByteSlice};
use rgit_hash::ObjectId;
use rgit_object::ObjectKind;
use rgit_odb::ObjectDatabase;
use rgit_porcelain::ref_update::{ObjectInfo, UpdateHooks};
use rgit_refs::files::FilesStore;
use rgit_refs::{IterItem, RefStore, RefUpdate, Transaction, TransactionError};
use rgit_remote::{BranchConfig, Remotes};

use crate::refs::{api_name, api_name_owned, backend_name};
use crate::{Diagnostic, Error, Level, Repository, Result};

/// Object lookups for the hooks of a reference transaction.
pub(crate) struct Kinds<'r>(pub(crate) &'r ObjectDatabase);

impl ObjectInfo for Kinds<'_> {
    fn kind(&self, id: &ObjectId) -> Option<ObjectKind> {
        self.0.header(id).ok().flatten().map(|h| h.kind)
    }

    fn peel_tag(&self, id: &ObjectId) -> Option<ObjectId> {
        let mut id = *id;
        // git gives up on chains of tags deeper than this, too.
        for _ in 0..64 {
            let raw = self.0.read(&id).ok().flatten()?;
            if raw.kind != ObjectKind::Tag {
                return Some(id);
            }
            id = rgit_object::Tag::parse(id.kind(), &raw.data)
                .ok()?
                .object()
                .ok()?;
        }
        None
    }
}

/// The facade's error for an error of a reference transaction.
pub(crate) fn transaction_error(e: TransactionError) -> Error {
    use rgit_fs::LockError;
    use rgit_refs::LockReason;
    let message = rgit_bstr::lossy(&e.to_string()).into_owned();
    match e {
        TransactionError::CannotLock {
            reason: LockReason::Lock(LockError::Exists { lock_path, .. }),
            ..
        }
        | TransactionError::PackedLock(LockError::Exists { lock_path, .. }) => Error::Locked {
            path: lock_path.as_os_str().as_encoded_bytes().into(),
            message,
        },
        TransactionError::BadName(name) => Error::InvalidRefName {
            name: api_name_owned(name),
        },
        TransactionError::Io { path, source } => Error::Io { path, source },
        TransactionError::Read(e) => Error::corrupt(e),
        TransactionError::CannotLock { .. }
        | TransactionError::NameConflict { .. }
        | TransactionError::CannotProcessBoth { .. }
        | TransactionError::SymrefMismatch { .. }
        | TransactionError::Duplicate(_)
        | TransactionError::DuplicateViaSymref { .. }
        | TransactionError::DuplicateViaReferent { .. }
        | TransactionError::Rejected(_) => Error::Conflict {
            message,
            paths: Vec::new(),
            diagnostics: Vec::new(),
        },
        _ => Error::corrupt_message(message),
    }
}

/// A diagnostic of `rgit-porcelain` as this API gives it out.
pub(crate) fn diagnostic(d: rgit_porcelain::Diagnostic) -> Diagnostic {
    let level = match d.level {
        rgit_porcelain::Level::Hint => Level::Hint,
        rgit_porcelain::Level::Warning => Level::Warning,
        _ => Level::Error,
    };
    Diagnostic {
        level,
        text: d.text,
    }
}

/// An error of `rgit-porcelain`: the operation was refused.
pub(crate) fn conflict(e: rgit_porcelain::Error) -> Error {
    match e.kind() {
        rgit_porcelain::ErrorKind::Config(_) => Error::config(&e),
        _ => {
            // Names that are not UTF-8 come escaped from the porcelain.
            let message = rgit_bstr::lossy(&e.to_string()).into_owned();
            let (_, diagnostics) = e.into_parts();
            Error::Conflict {
                message,
                paths: Vec::new(),
                diagnostics: diagnostics.into_iter().map(diagnostic).collect(),
            }
        }
    }
}

/// `refs/heads/<name>` for a short branch name, checked.
fn branch_ref(name: &[u8]) -> Result<(String, String)> {
    let short = backend_name(name);
    if !rgit_porcelain::branch::is_valid_name(&short) {
        return Err(Error::InvalidRefName { name: name.into() });
    }
    let full = format!("refs/heads/{short}");
    Ok((short.into_owned(), full))
}

impl Repository {
    /// The reference store with the settings of the configuration
    /// (reflogs, locks, `core.sharedRepository`).
    pub(crate) fn ref_store(&self) -> Result<FilesStore> {
        rgit_porcelain::ref_update::ref_store(
            &self.setup,
            &self.config,
            rgit_refs::reftable::stack::ReftableOptions::default(),
        )
        .map_err(|message| Error::Config { message })
    }

    /// Hooks for one reference transaction: object checks and reflog
    /// entries by the committer of the configuration and environment.
    /// The `reference-transaction` hook is not run by the library.
    pub(crate) fn update_hooks<'a>(
        &self,
        kinds: &'a Kinds<'a>,
    ) -> Result<UpdateHooks<'a, Kinds<'a>>> {
        let writer =
            rgit_porcelain::ref_update::reflog_writer(&self.setup, &self.config, &*self.env);
        Ok(UpdateHooks::new(kinds, self.ref_store()?, writer))
    }

    /// Runs `updates` in one transaction of `store`.
    pub(crate) fn run_updates(
        &self,
        store: &FilesStore,
        updates: Vec<RefUpdate>,
        symbolic: &[&str],
    ) -> Result<()> {
        let kinds = Kinds(&self.odb);
        let mut hooks = self.update_hooks(&kinds)?;
        for name in symbolic {
            hooks.mark_symbolic(name);
        }
        let mut tx = Transaction::new(store);
        for u in updates {
            tx.push(u).map_err(transaction_error)?;
        }
        tx.commit(&mut hooks).map_err(transaction_error)
    }

    /// The commit `spec` names (a tag is peeled).
    pub(crate) fn resolve_commit(&self, spec: &[u8]) -> Result<ObjectId> {
        let id = self.rev_parse(spec)?;
        Kinds(&self.odb)
            .peel_tag(&id)
            .filter(|id| Kinds(&self.odb).kind(id) == Some(ObjectKind::Commit))
            .ok_or_else(|| Error::Revision {
                spec: spec.into(),
                message: crate::messages::not_a_commit(spec.as_bstr()),
                diagnostics: Vec::new(),
            })
    }

    /// The short name of the branch `HEAD` points to, also when unborn.
    pub(crate) fn current_branch(&self, store: &FilesStore) -> Option<String> {
        match store.read_raw("HEAD") {
            Ok(Some(rgit_refs::Target::Symbolic(r))) => {
                r.strip_prefix("refs/heads/").map(str::to_owned)
            }
            _ => None,
        }
    }
}

/// Which branches [`Repository::branches`] lists.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum BranchFilter {
    /// Local branches (`refs/heads/`, `git branch`).
    #[default]
    Local,
    /// Remote-tracking branches (`refs/remotes/`, `git branch -r`).
    Remote,
    /// Both, local first (`git branch -a`).
    All,
}

/// Whether a [`Branch`] is local or remote-tracking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum BranchKind {
    /// Below `refs/heads/`.
    Local,
    /// Below `refs/remotes/`.
    Remote,
}

/// A branch, as [`Repository::branches`] lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Branch {
    /// The full name (`refs/heads/main`, `refs/remotes/origin/main`).
    pub name: BString,
    /// Local or remote-tracking.
    pub kind: BranchKind,
    /// The commit it points to; `None` for a symbolic reference that
    /// leads nowhere.
    pub id: Option<ObjectId>,
    /// The reference it points to when it is symbolic
    /// (`refs/remotes/origin/HEAD`).
    pub symbolic: Option<BString>,
    /// `HEAD` of this worktree is on it.
    pub is_head: bool,
    /// The full name of its upstream's remote-tracking branch
    /// (`refs/remotes/origin/main`, or `refs/heads/main` for a local
    /// upstream) when `branch.<name>.remote` and `.merge` are set; local
    /// branches only.
    pub upstream: Option<BString>,
}

impl Branch {
    /// The name without `refs/heads/` or `refs/remotes/` (`main`,
    /// `origin/main`), as `git branch` shows it.
    #[must_use]
    pub fn shorthand(&self) -> &BStr {
        let prefix: &[u8] = match self.kind {
            BranchKind::Local => b"refs/heads/",
            BranchKind::Remote => b"refs/remotes/",
        };
        self.name
            .strip_prefix(prefix)
            .unwrap_or(&self.name)
            .as_bstr()
    }
}

/// The branches of [`Repository::branches`], sorted by full name (local
/// before remote-tracking): an iterator of [`Branch`].
pub struct Branches<'r> {
    repo: &'r Repository,
    local: std::vec::IntoIter<IterItem>,
    remote: std::vec::IntoIter<IterItem>,
    head: Option<String>,
    remotes: Option<Remotes>,
}

impl std::fmt::Debug for Branches<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Branches")
            .field("head", &self.head)
            .finish_non_exhaustive()
    }
}

impl Branches<'_> {
    fn upstream(&self, short: &str) -> Option<BString> {
        let remotes = self.remotes.as_ref()?;
        let b = BranchConfig::from_config(&self.repo.config, &rgit_bstr::to_bytes(short)).ok()?;
        b.merge.first()?;
        rgit_remote::upstream_ref(remotes, Some(&self.repo.setup.git_dir), Some(&b)).ok()
    }
}

impl Iterator for Branches<'_> {
    type Item = Branch;

    fn next(&mut self) -> Option<Branch> {
        let (r, kind) = loop {
            let (item, kind) = match self.local.next() {
                Some(item) => (item, BranchKind::Local),
                None => (self.remote.next()?, BranchKind::Remote),
            };
            if let IterItem::Ref(r) = item {
                break (r, kind);
            }
        };
        let is_head = kind == BranchKind::Local && self.head.as_deref() == Some(r.name.as_str());
        let upstream = match kind {
            BranchKind::Local => self.upstream(&r.name["refs/heads/".len()..]),
            BranchKind::Remote => None,
        };
        let symbolic = match &r.target {
            rgit_refs::Target::Symbolic(to) => Some(api_name(to)),
            rgit_refs::Target::Object(_) => None,
        };
        Some(Branch {
            name: api_name_owned(r.name),
            kind,
            id: r.oid,
            symbolic,
            is_head,
            upstream,
        })
    }
}

impl std::iter::FusedIterator for Branches<'_> {}

impl Repository {
    /// The branches selected by `filter` (`git branch`, `-r`, `-a`), with
    /// the commit, whether `HEAD` is on it, and the upstream of local
    /// branches.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// use rgit::{BranchFilter, Repository};
    ///
    /// let repo = Repository::open(".")?;
    /// for branch in repo.branches(BranchFilter::Local)? {
    ///     let mark = if branch.is_head { '*' } else { ' ' };
    ///     match &branch.upstream {
    ///         Some(up) => println!("{mark} {} -> {up}", branch.shorthand()),
    ///         None => println!("{mark} {}", branch.shorthand()),
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::Corrupt`] if the references cannot be listed.
    pub fn branches(&self, filter: BranchFilter) -> Result<Branches<'_>> {
        let empty = || Vec::new().into_iter();
        let local = match filter {
            BranchFilter::Local | BranchFilter::All => self.reference_items(b"refs/heads/")?,
            BranchFilter::Remote => empty(),
        };
        let remote = match filter {
            BranchFilter::Remote | BranchFilter::All => self.reference_items(b"refs/remotes/")?,
            BranchFilter::Local => empty(),
        };
        let head = match self.refs.read_raw("HEAD") {
            Ok(Some(rgit_refs::Target::Symbolic(r))) => Some(r),
            _ => None,
        };
        let remotes = (filter != BranchFilter::Remote)
            .then(|| Remotes::from_config(&self.config).ok())
            .flatten();
        Ok(Branches {
            repo: self,
            local,
            remote,
            head,
            remotes,
        })
    }

    /// Creates branch `name` (short, `topic`) at the commit `start` names
    /// (any revision expression; a tag is peeled), like
    /// `git branch <name> <start>`. With `force` an existing branch is
    /// moved (`git branch -f`), unless a worktree has it checked out.
    /// The reflog says `branch: Created from <start>` (or `Reset to`).
    /// No upstream is configured; see [`Repository::set_upstream`].
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let id = repo.create_branch("topic", "HEAD~2", false)?;
    /// println!("topic is at {id}");
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::InvalidRefName`] for a name that is not a valid branch
    /// name, [`Error::RevisionNotFound`] and [`Error::Revision`] for a
    /// start point that names no commit, [`Error::Conflict`] if the branch
    /// exists (without `force`) or is checked out, [`Error::Locked`].
    pub fn create_branch(
        &self,
        name: impl AsRef<[u8]>,
        start: impl AsRef<[u8]>,
        force: bool,
    ) -> Result<ObjectId> {
        use rgit_porcelain::messages::branch as msg;
        let (short, full) = branch_ref(name.as_ref())?;
        let start = start.as_ref();
        let store = self.ref_store()?;
        let existing = match store.read_raw(&full) {
            Ok(Some(_)) if !force => {
                return Err(Error::Conflict {
                    message: msg::already_exists(&rgit_bstr::lossy(&short)),
                    paths: Vec::new(),
                    diagnostics: Vec::new(),
                });
            }
            Ok(Some(_)) => store.resolve_oid(&full).ok().flatten(),
            _ => None,
        };
        if existing.is_some() {
            let here = self.current_branch(&store).as_deref() == Some(short.as_str())
                && self.work_dir().is_some();
            let used = if here {
                self.work_dir().map(|p| p.display().to_string())
            } else {
                rgit_porcelain::worktrees::checked_out_elsewhere(&self.setup, &self.config, &full)
                    .map(|p| p.display().to_string())
            };
            if let Some(path) = used {
                return Err(Error::Conflict {
                    message: msg::cannot_force_update_checked_out(&rgit_bstr::lossy(&short), &path),
                    paths: Vec::new(),
                    diagnostics: Vec::new(),
                });
            }
        }
        let id = self.resolve_commit(start)?;
        // Reflog messages carry raw bytes the escaped way.
        let shown = backend_name(start);
        let update = match existing {
            Some(old) => {
                RefUpdate::update(full.as_str(), id, Some(old)).message(msg::reset_to(&shown))
            }
            None => RefUpdate::create(full.as_str(), id).message(msg::created_from(&shown)),
        };
        self.run_updates(&store, vec![update], &[])?;
        Ok(id)
    }

    /// Deletes branch `name` (short) and its `branch.<name>`
    /// configuration, like `git branch -d`; with `force` also when it is
    /// not merged (`-D`). Returns the commit it pointed to.
    ///
    /// Without `force` the branch must be merged into its upstream, or
    /// into `HEAD` when it has none.
    ///
    /// # Errors
    /// [`Error::ReferenceNotFound`] if there is no such branch,
    /// [`Error::Conflict`] if a worktree has it checked out or it is not
    /// fully merged, [`Error::Locked`].
    pub fn delete_branch(&self, name: impl AsRef<[u8]>, force: bool) -> Result<ObjectId> {
        use rgit_porcelain::messages::branch as msg;
        let name = name.as_ref();
        let short = &*backend_name(name);
        let full = format!("refs/heads/{short}");
        let shown = &*name.to_str_lossy();
        let store = self.ref_store()?;
        let refuse = |message: String| Error::Conflict {
            message,
            paths: Vec::new(),
            diagnostics: Vec::new(),
        };
        let here = self.work_dir().map(|p| p.display().to_string());
        if self.current_branch(&store).as_deref() == Some(short) && !self.is_bare() {
            return Err(refuse(msg::cannot_delete_checked_out(
                shown,
                here.as_deref().unwrap_or_default(),
            )));
        }
        if let Some(busy) = rgit_porcelain::worktrees::busy_here(&self.setup, &full) {
            let path = here.as_deref().unwrap_or_default();
            return Err(refuse(match busy {
                rgit_porcelain::worktrees::Busy::Bisect => {
                    msg::cannot_delete_for_bisect(shown, path)
                }
                _ => msg::cannot_delete_checked_out(shown, path),
            }));
        }
        let Ok(Some(rgit_refs::Target::Object(id))) = store.read_raw(&full) else {
            return Err(Error::ReferenceNotFound {
                name: name.into(),
                message: msg::not_found(shown),
            });
        };
        if let Some(path) =
            rgit_porcelain::worktrees::checked_out_elsewhere(&self.setup, &self.config, &full)
        {
            return Err(refuse(msg::cannot_delete_checked_out(
                shown,
                &path.display().to_string(),
            )));
        }
        if !force && !self.merged(short, &id)? {
            return Err(refuse(msg::not_fully_merged(shown)));
        }
        let update =
            RefUpdate::delete(full.as_str(), self.object_format(), Some(id)).no_deref(true);
        self.run_updates(&store, vec![update], &[])?;
        rgit_porcelain::branch::remove_config(&self.setup.common_dir.join("config"), short);
        Ok(id)
    }

    /// Whether branch `short` at `id` is merged into its upstream (or
    /// `HEAD` without one), as `git branch -d` requires.
    fn merged(&self, short: &str, id: &ObjectId) -> Result<bool> {
        let upstream = Remotes::from_config(&self.config).ok().and_then(|remotes| {
            let b = BranchConfig::from_config(&self.config, &rgit_bstr::to_bytes(short)).ok()?;
            let up =
                rgit_remote::upstream_ref(&remotes, Some(&self.setup.git_dir), Some(&b)).ok()?;
            self.refs.resolve_oid(&backend_name(&up)).ok().flatten()
        });
        let into = match upstream {
            Some(up) => Some(up),
            None => self.head()?.id(),
        };
        let Some(into) = into else {
            return Ok(false);
        };
        Ok(self
            .with_resolver(|r| r.is_ancestor(id, &into))
            .unwrap_or(false))
    }

    /// Renames branch `old` to `new` (short names) like `git branch -m`:
    /// the reference with its reflog, the `branch.<old>` configuration,
    /// and `HEAD` of every worktree on it follow. With `force` an existing
    /// `new` is replaced (`-M`), unless a worktree has it checked out.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// repo.rename_branch("master", "main", false)?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::ReferenceNotFound`] if `old` does not exist,
    /// [`Error::InvalidRefName`] for an invalid `new`, [`Error::Conflict`]
    /// if `new` exists or is checked out, `old` is being rebased or
    /// bisected, or a step of the rename failed (with git's messages).
    pub fn rename_branch(
        &self,
        old: impl AsRef<[u8]>,
        new: impl AsRef<[u8]>,
        force: bool,
    ) -> Result<()> {
        use rgit_porcelain::messages::branch as msg;
        let old_name = old.as_ref();
        let old = &*backend_name(old_name);
        let new_name = new.as_ref();
        let new = &*backend_name(new_name);
        let store = self.ref_store()?;
        let current = self.current_branch(&store);
        let full = format!("refs/heads/{old}");
        let exists = matches!(
            store.read_raw(&full),
            Ok(Some(rgit_refs::Target::Object(_)))
        ) || current.as_deref() == Some(old)
            || rgit_porcelain::worktrees::list(&self.setup, false)
                .iter()
                .any(|w| w.head_ref.as_deref() == Some(full.as_str()));
        if !exists {
            return Err(Error::ReferenceNotFound {
                name: old_name.into(),
                message: msg::no_branch_named(&old_name.to_str_lossy()),
            });
        }
        let kinds = Kinds(&self.odb);
        let writer =
            || rgit_porcelain::ref_update::reflog_writer(&self.setup, &self.config, &*self.env);
        let make = || UpdateHooks::new(&kinds, store.clone(), writer());
        let c = rgit_porcelain::branch::Context {
            setup: &self.setup,
            config: &self.config,
            store: &store,
            objects: &kinds,
            current: current.as_deref(),
            hooks: &make,
        };
        rgit_porcelain::branch::rename_or_copy(&c, old, new, false, force, |_| {
            Wrapped(Error::InvalidRefName {
                name: new_name.into(),
            })
        })
        .map_err(|Wrapped(e)| e)
    }

    /// Sets the upstream of local branch `branch` (short) to `upstream`,
    /// like `git branch --set-upstream-to`: a remote-tracking branch
    /// (`origin/main`, `refs/remotes/origin/main`) or a local branch
    /// (`main`). With `None` the upstream is removed
    /// (`--unset-upstream`). Writes `branch.<branch>.remote` and `.merge`
    /// to the repository's configuration file and returns the warnings
    /// git would print.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// repo.set_upstream("main", Some("origin/main"))?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::ReferenceNotFound`] if `branch` does not exist,
    /// [`Error::RevisionNotFound`] if `upstream` names no branch,
    /// [`Error::Config`] if the configuration cannot be written.
    pub fn set_upstream(
        &self,
        branch: impl AsRef<[u8]>,
        upstream: Option<&str>,
    ) -> Result<Vec<Diagnostic>> {
        self.set_upstream_bytes(branch, upstream.map(str::as_bytes))
    }

    /// [`Repository::set_upstream`] for an upstream name that is not
    /// UTF-8 (any bytes a reference name may hold).
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// repo.set_upstream_bytes(b"caf\xe9", Some(&b"origin/caf\xe9"[..]))?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// As [`Repository::set_upstream`].
    pub fn set_upstream_bytes(
        &self,
        branch: impl AsRef<[u8]>,
        upstream: Option<&[u8]>,
    ) -> Result<Vec<Diagnostic>> {
        use rgit_porcelain::messages::branch as msg;
        let name = branch.as_ref();
        let short = &*backend_name(name);
        let config = self.setup.common_dir.join("config");
        let to_config = |e: rgit_porcelain::Error| Error::config(&e);
        let Some(upstream) = upstream else {
            rgit_porcelain::branch::unset_upstream(&config, short).map_err(to_config)?;
            return Ok(Vec::new());
        };
        if self
            .refs
            .resolve_oid(&format!("refs/heads/{short}"))
            .ok()
            .flatten()
            .is_none()
        {
            return Err(Error::ReferenceNotFound {
                name: name.into(),
                message: msg::not_found(&name.to_str_lossy()),
            });
        }
        let not_found = || Error::RevisionNotFound {
            spec: upstream.into(),
        };
        let upstream = backend_name(upstream);
        let heads = format!("refs/heads/{upstream}");
        let remotes = format!("refs/remotes/{upstream}");
        let candidates = [upstream.into_owned(), heads, remotes];
        let full = candidates
            .into_iter()
            .filter(|c| c.starts_with("refs/heads/") || c.starts_with("refs/remotes/"))
            .find(|c| self.refs.resolve_oid(c).ok().flatten().is_some())
            .ok_or_else(not_found)?;
        let mapped =
            rgit_porcelain::branch::remotes_mapping(&self.config, &self.setup.git_dir, &full)
                .map_err(to_config)?;
        let (remote, merge) = match mapped.into_iter().next() {
            Some((remote, merge)) => (remote, merge),
            None if full.starts_with("refs/heads/") => (".".to_owned(), full),
            None => return Err(not_found()),
        };
        let warnings =
            rgit_porcelain::branch::write_upstream(&config, short, &remote, &[merge], false)
                .map_err(to_config)?;
        Ok(warnings.into_iter().map(diagnostic).collect())
    }
}

/// The error type of [`rgit_porcelain::branch::rename_or_copy`] here.
struct Wrapped(Error);

impl From<rgit_porcelain::Error> for Wrapped {
    fn from(e: rgit_porcelain::Error) -> Self {
        Wrapped(conflict(e))
    }
}
