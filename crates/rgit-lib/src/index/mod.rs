// SPDX-License-Identifier: MIT
//! The index and commits (ADR 0005, "Index and commit"; step 7, #729):
//! reading the index ([`Repository::index`]), editing it under its lock
//! ([`IndexEditor`]), and the operations of `git add`, `git rm`,
//! `git commit`, `git reset` and `git restore`.
//!
//! Writers take `index.lock` as git does, so they exclude each other and
//! any `git` process working on the same repository; a lock held by
//! someone else is [`Error::Locked`], not a wait.

mod commit;
mod recurse;
mod rename;
mod rerere;
mod reset;
mod sparse_checkout;
mod spec;
mod stash;

use std::path::{Path, PathBuf};
use std::rc::Rc;

use bstr::{BStr, BString, ByteSlice};
use rgit_config::Environment;
use rgit_fs::{LockFile, LockOptions};
use rgit_hash::ObjectId;
use rgit_index::{Entry, Mode, Stage};
use rgit_object::ObjectKind;
use rgit_pathspec::{Magic, ParseOptions, Pathspec};
use rgit_worktree::ignore::{Excludes, default_excludes_file};
use rgit_worktree::stat::{
    Checker, Status as Checked, index_mtime, mode_from_metadata, smudge_racy_entries, stat_at,
};

pub use commit::{CommitOptions, CommitSigner, MessageCleanup};
pub use rename::MoveOptions;
pub use reset::{ResetMode, ResetOptions, RestoreOptions};
pub use sparse_checkout::{SparseCheckoutOptions, SparsePatterns};
pub use stash::{
    Stash, StashApplyOptions, StashHunk, StashOptions, StashOutcome, StashShow, StashShowSettings,
};

use crate::convert::Filter;
use crate::error::{Diagnostic, Level};
use crate::{EntryMode, Error, Repository, Result};

#[cfg(unix)]
fn os_path(top: &Path, rel: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    top.join(std::ffi::OsStr::from_bytes(rel))
}

#[cfg(not(unix))]
fn os_path(top: &Path, rel: &[u8]) -> PathBuf {
    top.join(rgit_fs::path::path_from_bytes(rel))
}

/// The index as it was on disk when [`Repository::index`] read it: a
/// snapshot that does not change when the file does.
///
/// ```no_run
/// # fn main() -> rgit::Result<()> {
/// let repo = rgit::Repository::open(".")?;
/// let index = repo.index()?;
/// for entry in index.entries() {
///     println!("{} {} {}\t{}", entry.mode(), entry.id(), entry.stage(), entry.path());
/// }
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone)]
pub struct Index {
    inner: rgit_index::Index,
}

impl Index {
    /// The number of entries (conflicted paths count once per stage).
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner.len()
    }

    /// Whether the index has no entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.inner.len() == 0
    }

    /// The entries in index order: by path, then by stage. Borrowed from
    /// the snapshot, nothing is copied.
    #[must_use]
    pub fn entries(&self) -> IndexEntries<'_> {
        IndexEntries {
            inner: self.inner.entries().iter(),
        }
    }

    /// The entry of `path` at stage 0; `None` if the path is not in the
    /// index or only as a conflict.
    #[must_use]
    pub fn get(&self, path: impl AsRef<[u8]>) -> Option<IndexEntry<'_>> {
        self.inner.get(path.as_ref(), Stage::MERGED).map(IndexEntry)
    }

    /// Whether some path has conflict stages (an unfinished merge).
    #[must_use]
    pub fn has_conflicts(&self) -> bool {
        self.inner.has_conflicts()
    }
}

/// An entry of the index: a path with the object staged for it.
#[derive(Clone, Copy)]
pub struct IndexEntry<'a>(&'a Entry);

impl std::fmt::Debug for IndexEntry<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IndexEntry")
            .field("path", &self.path())
            .field("mode", &self.mode())
            .field("id", &self.id())
            .field("stage", &self.stage())
            .finish()
    }
}

impl<'a> IndexEntry<'a> {
    /// The path from the top of the work tree, with `/` between
    /// directories.
    #[must_use]
    pub fn path(&self) -> &'a BStr {
        self.0.path().as_bstr()
    }

    /// The object: a blob, or for a submodule a commit.
    #[must_use]
    pub fn id(&self) -> ObjectId {
        self.0.id
    }

    /// The mode (regular file, executable, link, submodule; a directory
    /// for the directory entries of a sparse index).
    #[must_use]
    pub fn mode(&self) -> EntryMode {
        EntryMode::from_bits(self.0.mode.0)
    }

    /// The stage: 0 for a normal entry, 1 to 3 for the base, "ours" and
    /// "theirs" side of a conflict.
    #[must_use]
    pub fn stage(&self) -> u8 {
        self.0.stage().get()
    }

    /// Whether the entry was added with `git add --intent-to-add`: the
    /// path is known, its content not staged yet.
    #[must_use]
    pub fn is_intent_to_add(&self) -> bool {
        self.0.flags.intent_to_add
    }

    /// Whether the path is outside the sparse checkout (not in the work
    /// tree).
    #[must_use]
    pub fn is_skip_worktree(&self) -> bool {
        self.0.flags.skip_worktree
    }

    /// The size of the file when it was last staged or refreshed (its
    /// lower 32 bits, as the index keeps it).
    #[must_use]
    pub fn file_size(&self) -> u32 {
        self.0.stat.size
    }
}

/// The iterator of [`Index::entries`] and [`IndexEditor::entries`].
#[derive(Debug, Clone)]
pub struct IndexEntries<'a> {
    inner: std::slice::Iter<'a, Entry>,
}

impl<'a> Iterator for IndexEntries<'a> {
    type Item = IndexEntry<'a>;

    fn next(&mut self) -> Option<IndexEntry<'a>> {
        self.inner.next().map(IndexEntry)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
}

impl ExactSizeIterator for IndexEntries<'_> {}

/// The index, locked for changes: `index.lock` is held from
/// [`Repository::index_editor`] until [`IndexEditor::write`] replaces
/// the index with the edited one, or until the editor is dropped (then
/// nothing changes).
///
/// ```no_run
/// # fn main() -> rgit::Result<()> {
/// let repo = rgit::Repository::open("/path/to/checkout")?;
/// let mut editor = repo.index_editor()?;
/// editor.add_path("README.md")?; // stage the file as it is in the work tree
/// editor.remove("old.txt");
/// let blob = repo.write_blob(b"generated\n")?;
/// editor.add_entry("gen/data.txt", rgit::EntryMode::BLOB, blob)?;
/// editor.write()?;
/// # Ok(())
/// # }
/// ```
pub struct IndexEditor<'r> {
    repo: &'r Repository,
    index: rgit_index::Index,
    lock: IndexLock,
    mtime: Option<rgit_index::Time>,
    work: Option<Work>,
}

impl std::fmt::Debug for IndexEditor<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IndexEditor")
            .field("lock", &self.lock.file.target())
            .field("entries", &self.index.len())
            .finish_non_exhaustive()
    }
}

impl IndexEditor<'_> {
    /// The entries as edited so far.
    #[must_use]
    pub fn entries(&self) -> IndexEntries<'_> {
        IndexEntries {
            inner: self.index.entries().iter(),
        }
    }

    /// Stage the work tree file `path` (from the top of the work tree) as
    /// `git add <path>` does for one file: its content is converted
    /// (the `clean` filter driver, `working-tree-encoding`, line endings,
    /// `ident`), written to the object database and entered with its file
    /// data. Conflict stages of the path are resolved. A missing file
    /// removes the path.
    ///
    /// Returns the staged object, `None` when the path was removed.
    ///
    /// # Errors
    /// [`Error::BareRepository`]; [`Error::Io`] for a file that cannot be
    /// read; [`Error::Conversion`] for a conversion git refuses (a
    /// `required` filter driver failed, `core.safecrlf=true`);
    /// [`Error::Corrupt`] for a path the index does not accept.
    pub fn add_path(&mut self, path: impl AsRef<[u8]>) -> Result<Option<ObjectId>> {
        let path = path.as_ref();
        if self.work.is_none() {
            // The attributes of the index are read from a snapshot.
            let snapshot = Rc::new(self.index.clone());
            self.work = Some(self.repo.work(snapshot, self.mtime)?);
        }
        let work = self.work.as_ref().expect("set above");
        let old_mode = self.index.get(path, Stage::MERGED).map(|e| e.mode);
        let mut notes = Vec::new();
        let entry = self
            .repo
            .worktree_entry(work, path, old_mode, true, &mut notes);
        self.repo.push_diagnostics(notes);
        match entry? {
            Some(entry) => {
                let id = entry.id;
                self.index.remove_path(path);
                add_entry(&mut self.index, entry, self.repo.index_path_options())?;
                Ok(Some(id))
            }
            None => {
                self.index.remove_path(path);
                Ok(None)
            }
        }
    }

    /// Stage object `id` with `mode` at `path` without looking at the work
    /// tree (`git update-index --cacheinfo`). Conflict stages of the path
    /// are resolved. The entry has no file data, so a later comparison
    /// with the work tree reads the file.
    ///
    /// # Errors
    /// [`Error::Corrupt`] for a path the index does not accept (`.git`
    /// components, a file where a directory is, ...).
    pub fn add_entry(
        &mut self,
        path: impl AsRef<[u8]>,
        mode: EntryMode,
        id: ObjectId,
    ) -> Result<()> {
        let path = path.as_ref();
        self.index.remove_path(path);
        add_entry(
            &mut self.index,
            Entry::new(path.to_vec(), Stage::MERGED, Mode(mode.bits()), id),
            self.repo.index_path_options(),
        )
    }

    /// Remove `path` (all its stages) from the index; the work tree is
    /// not touched. Returns whether it was there.
    pub fn remove(&mut self, path: impl AsRef<[u8]>) -> bool {
        !self.index.remove_path(path.as_ref()).is_empty()
    }

    /// Replace the index file with the edited index and release the lock.
    ///
    /// # Errors
    /// [`Error::Io`] when the file cannot be written; [`Error::Config`]
    /// for invalid `index.*` settings.
    pub fn write(mut self) -> Result<()> {
        self.work = None;
        self.repo
            .write_locked_index(&mut self.index, self.mtime, self.lock)
    }
}

/// Add `entry` to `index`, replacing what is in the way; `paths` are the
/// path checks of the repository ([`Repository::index_path_options`]).
fn add_entry(
    index: &mut rgit_index::Index,
    entry: Entry,
    paths: rgit_index::PathOptions,
) -> Result<()> {
    index
        .add(
            entry,
            rgit_index::AddOptions {
                ok_to_replace: true,
                paths,
                ..Default::default()
            },
        )
        .map_err(Error::corrupt)
}

impl Repository {
    /// The path checks of this repository's index: `index.maxPathLen`,
    /// `core.protectNTFS` and `core.protectHFS` from its own
    /// configuration (git's defaults where unset or invalid). Nothing is
    /// shared between handles.
    pub(crate) fn index_path_options(&self) -> rgit_index::PathOptions {
        let mut paths = rgit_index::PathOptions::default();
        let flag = |key: &str| self.config.bool(key).ok().flatten();
        paths.protect_ntfs = flag("core.protectntfs").unwrap_or(paths.protect_ntfs);
        paths.protect_hfs = flag("core.protecthfs").unwrap_or(paths.protect_hfs);
        if let Ok(Some(n)) = self.config.int("index.maxpathlen") {
            paths.max_len = usize::try_from(n).unwrap_or(paths.max_len);
        }
        paths
    }
}

/// What a call needs to compare and read the work tree: made once per
/// operation.
pub(crate) struct Work {
    pub(crate) top: PathBuf,
    pub(crate) filter: Rc<Filter>,
    pub(crate) checker: Checker,
}

/// The options of [`Repository::add`].
///
/// ```
/// let options = rgit::AddOptions::new().update(true);
/// ```
#[derive(Debug, Clone, Default)]
pub struct AddOptions {
    update: bool,
    force: bool,
    intent_to_add: bool,
    dry_run: bool,
    sparse: bool,
    cancel: Option<crate::Cancel>,
}

impl AddOptions {
    /// Stop with [`Error::Cancelled`](crate::Error::Cancelled) once
    /// `cancel` is cancelled. The token is checked before the operation
    /// starts and before it writes, so a cancelled operation leaves the
    /// repository as it was.
    ///
    /// ```
    /// let cancel = rgit::Cancel::new();
    /// let options = rgit::AddOptions::new().cancel(cancel.clone());
    /// // Any thread can stop the operation with `cancel.cancel()`.
    /// cancel.cancel();
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn cancel(mut self, cancel: crate::Cancel) -> AddOptions {
        self.cancel = Some(cancel);
        self
    }

    /// Stage new, modified and deleted files below the pathspecs
    /// (`git add <pathspec>`; `git add -A` without pathspecs).
    #[must_use]
    pub fn new() -> AddOptions {
        AddOptions::default()
    }

    /// Only files the index has already: modified and deleted ones; new
    /// files are left out (`git add -u`).
    #[must_use]
    pub fn update(mut self, yes: bool) -> AddOptions {
        self.update = yes;
        self
    }

    /// Add ignored files too (`git add -f`).
    #[must_use]
    pub fn force(mut self, yes: bool) -> AddOptions {
        self.force = yes;
        self
    }

    /// Record new files without their content (`git add -N`): the path is
    /// known, the content is staged later.
    #[must_use]
    pub fn intent_to_add(mut self, yes: bool) -> AddOptions {
        self.intent_to_add = yes;
        self
    }

    /// Report what would be done, change nothing (`git add -n`).
    #[must_use]
    pub fn dry_run(mut self, yes: bool) -> AddOptions {
        self.dry_run = yes;
        self
    }

    /// Touch paths outside the sparse checkout too (`git add --sparse`).
    /// Without it, files outside the patterns of `core.sparseCheckout`
    /// and skip-worktree entries are left alone; pathspecs that match
    /// only such paths are listed in [`AddOutcome::outside_sparse`].
    #[must_use]
    pub fn sparse(mut self, yes: bool) -> AddOptions {
        self.sparse = yes;
        self
    }
}

/// What [`Repository::add`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct AddOutcome {
    /// Paths staged (new or changed content), in the order git reports
    /// them (`add '<path>'`).
    pub added: Vec<BString>,
    /// Paths removed from the index because their file is gone
    /// (`remove '<path>'`).
    pub removed: Vec<BString>,
    /// Ignored paths a pathspec named, left out (git lists them under
    /// "The following paths are ignored by one of your .gitignore files"
    /// and exits with 1); [`AddOptions::force`] adds them.
    pub ignored: Vec<BString>,
    /// New files outside the sparse checkout, and pathspecs (as given)
    /// that matched only tracked paths outside it, which were left alone
    /// (git lists them under "The
    /// following paths and/or pathspecs matched paths that exist outside
    /// of your sparse-checkout definition" and exits with 1);
    /// [`AddOptions::sparse`] adds them.
    pub outside_sparse: Vec<BString>,
}

/// The options of [`Repository::remove`].
#[derive(Debug, Clone, Default)]
pub struct RemoveOptions {
    cached: bool,
    force: bool,
    recursive: bool,
    ignore_unmatch: bool,
    dry_run: bool,
    cancel: Option<crate::Cancel>,
    sparse: bool,
}

impl RemoveOptions {
    /// Stop with [`Error::Cancelled`](crate::Error::Cancelled) once
    /// `cancel` is cancelled. The token is checked before the operation
    /// starts and before it writes, so a cancelled operation leaves the
    /// repository as it was.
    ///
    /// ```
    /// let cancel = rgit::Cancel::new();
    /// let options = rgit::RemoveOptions::new().cancel(cancel.clone());
    /// // Any thread can stop the operation with `cancel.cancel()`.
    /// cancel.cancel();
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn cancel(mut self, cancel: crate::Cancel) -> RemoveOptions {
        self.cancel = Some(cancel);
        self
    }

    /// Remove the paths from the index and the work tree (`git rm`).
    ///
    /// ```
    /// let options = rgit::RemoveOptions::new().cached(true).recursive(true);
    /// ```
    #[must_use]
    pub fn new() -> RemoveOptions {
        RemoveOptions::default()
    }

    /// Only from the index; the files stay (`git rm --cached`).
    #[must_use]
    pub fn cached(mut self, yes: bool) -> RemoveOptions {
        self.cached = yes;
        self
    }

    /// Also when the file or the index has changes that would be lost
    /// (`git rm -f`).
    #[must_use]
    pub fn force(mut self, yes: bool) -> RemoveOptions {
        self.force = yes;
        self
    }

    /// Remove the files below a directory a pathspec names (`git rm -r`).
    #[must_use]
    pub fn recursive(mut self, yes: bool) -> RemoveOptions {
        self.recursive = yes;
        self
    }

    /// A pathspec that matches nothing is not an error
    /// (`git rm --ignore-unmatch`).
    #[must_use]
    pub fn ignore_unmatch(mut self, yes: bool) -> RemoveOptions {
        self.ignore_unmatch = yes;
        self
    }

    /// Report what would be removed, change nothing (`git rm -n`).
    #[must_use]
    pub fn dry_run(mut self, yes: bool) -> RemoveOptions {
        self.dry_run = yes;
        self
    }

    /// Also remove entries outside the sparse checkout
    /// (`git rm --sparse`). Without it such paths are left alone and
    /// reported in [`Error::OutsideSparse`].
    ///
    /// ```
    /// let options = rgit::RemoveOptions::new().cached(true).sparse(true);
    /// ```
    #[must_use]
    pub fn sparse(mut self, yes: bool) -> RemoveOptions {
        self.sparse = yes;
        self
    }
}

/// `index.lock` held by a writer, with the sparse-index state of the
/// index it read ([`Repository::read_index_locked`]).
pub(crate) struct IndexLock {
    pub(crate) file: LockFile,
    pub(crate) sparse: rgit_porcelain::sparse::SparseIndex,
}

impl Repository {
    /// The index file of the repository.
    pub(crate) fn index_file(&self) -> PathBuf {
        self.repo.index_path()
    }

    /// Take `index.lock`.
    pub(crate) fn lock_index(&self) -> Result<LockFile> {
        LockFile::acquire(self.index_file(), &LockOptions::new(self.repo.shared())).map_err(|e| {
            match e {
                rgit_fs::LockError::Exists { ref lock_path, .. } => Error::Locked {
                    path: BString::from(lock_path.as_os_str().as_encoded_bytes()),
                    message: e.to_string(),
                },
                e => Error::Io {
                    path: e.lock_path().to_path_buf(),
                    source: std::io::Error::other(e.to_string()),
                },
            }
        })
    }

    /// Lock the index and read it: the start of every writer. A sparse
    /// index is read expanded; the returned lock remembers its layout so
    /// that [`Repository::write_locked_index`] writes it sparse again
    /// (`index.sparse`, see [`rgit_porcelain::sparse`]).
    pub(crate) fn read_index_locked(
        &self,
    ) -> Result<(rgit_index::Index, IndexLock, Option<rgit_index::Time>)> {
        let file = self.lock_index()?;
        let path = self.index_file();
        let mtime = index_mtime(&path).map_err(|e| Error::io(&path, e))?;
        let mut sparse = self.sparse_index();
        let index = self.read_index_with(&mut sparse)?;
        Ok((index, IndexLock { file, sparse }, mtime))
    }

    /// Write `index` through the held `lock` (with racy entries smudged,
    /// the settings of `index.*`) and commit it.
    pub(crate) fn write_locked_index(
        &self,
        index: &mut rgit_index::Index,
        mtime: Option<rgit_index::Time>,
        lock: IndexLock,
    ) -> Result<()> {
        if let (Some(reference), Some(top)) = (mtime, self.work_dir()) {
            let checker = Checker::new(
                top,
                self.object_format(),
                crate::status::stat_options(self),
                mtime,
            );
            let _ = smudge_racy_entries(index, reference, &checker);
        }
        let env: &dyn Environment = &*self.env;
        let mut warnings = Vec::new();
        let opts = rgit_porcelain::index::write_options(&self.config, env, index, &mut warnings);
        self.push_diagnostics(warnings.into_iter().map(|w| Diagnostic {
            level: Level::Warning,
            text: w.text,
        }));
        let opts = opts.map_err(Error::config)?;
        let IndexLock { mut file, sparse } = lock;
        let path = file.target().to_path_buf();
        rgit_porcelain::sparse::IndexIo::new()
            .sparse(&sparse)
            .write_locked(index, &mut file, &opts)
            .and_then(|()| file.commit())
            .map_err(|e| Error::io(path, e))
    }

    /// What a call needs to read the work tree, for `index` read at
    /// `mtime`.
    pub(crate) fn work(
        &self,
        index: Rc<rgit_index::Index>,
        mtime: Option<rgit_index::Time>,
    ) -> Result<Work> {
        let top = self.require_work_dir()?.to_path_buf();
        let filter = Rc::new(Filter::new(self, index)?);
        let checker = Checker::new(
            &top,
            self.object_format(),
            crate::status::stat_options(self),
            mtime,
        )
        .with_filter(Rc::clone(&filter) as Rc<dyn rgit_worktree::stat::ContentFilter>);
        Ok(Work {
            top,
            filter,
            checker,
        })
    }

    /// The stage-0 entry for the work tree file `path`: its content
    /// converted and (with `write`) stored, its file data. `None` when
    /// there is no file (or nothing git can track there).
    pub(crate) fn worktree_entry(
        &self,
        work: &Work,
        path: &[u8],
        old_mode: Option<Mode>,
        write: bool,
        notes: &mut Vec<Diagnostic>,
    ) -> Result<Option<Entry>> {
        let full = os_path(&work.top, path);
        let Some(meta) = work.checker.lstat(path).map_err(|e| Error::io(&full, e))? else {
            return Ok(None);
        };
        if meta.is_dir() {
            // A submodule: the commit checked out there.
            return Ok(
                rgit_porcelain::submodule::submodule_head(&full, self.object_format()).map(
                    |head| {
                        let mut entry =
                            Entry::new(path.to_vec(), Stage::MERGED, Mode::GITLINK, head);
                        entry.stat = stat_at(&work.top, path, &meta);
                        entry
                    },
                ),
            );
        }
        work.filter.worktree_entry(
            &self.odb,
            &work.checker,
            &work.top,
            path,
            old_mode,
            write,
            notes,
        )
    }

    /// `pathspecs` parsed against the top of the work tree `top`; match
    /// through [`Repository::spec_match`] so that `attr:` magic is
    /// evaluated.
    pub(crate) fn pathspec<I, S>(&self, top: &Path, pathspecs: I) -> Result<Pathspec>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<[u8]>,
    {
        let args: Vec<Vec<u8>> = pathspecs.into_iter().map(|s| s.as_ref().to_vec()).collect();
        let opts = ParseOptions {
            root: Some(top.as_os_str().as_encoded_bytes().to_vec()),
            allowed_magic: Magic::ALL,
            implicit_base: rgit_pathspec::ImplicitBase::Top,
            ..ParseOptions::default()
        };
        Pathspec::parse(&args, &opts).map_err(|e| Error::InvalidArgument {
            argument: args
                .iter()
                .map(|a| String::from_utf8_lossy(a))
                .collect::<Vec<_>>()
                .join(" "),
            message: e.to_string(),
        })
    }

    /// The ignore rules of the work tree `top` (`.gitignore`,
    /// `.git/info/exclude`, `core.excludesFile`).
    pub(crate) fn index_excludes(&self, top: &Path) -> Excludes {
        let env: &dyn Environment = &*self.env;
        let mut excludes = Excludes::new(top);
        excludes.set_ignore_case(self.ignore_case());
        excludes.set_per_directory(b".gitignore".to_vec());
        let file = match self.config.path("core.excludesfile", env) {
            Ok(Some(path)) => Some(path),
            _ => default_excludes_file(|name| env.var(name)),
        };
        let info = self.common_dir().join("info").join("exclude");
        excludes.add_standard(
            file.as_deref()
                .map(|p| (p, p.as_os_str().as_encoded_bytes().to_vec())),
            (&info, info.as_os_str().as_encoded_bytes().to_vec()),
        );
        excludes
    }

    fn ignore_case(&self) -> bool {
        self.config
            .bool("core.ignorecase")
            .ok()
            .flatten()
            .unwrap_or(false)
    }

    /// The index as it is on disk now: a snapshot to read entries from.
    ///
    /// # Errors
    /// [`Error::Corrupt`] for an index file that cannot be read.
    pub fn index(&self) -> Result<Index> {
        Ok(Index {
            inner: self.read_index()?,
        })
    }

    /// Lock the index for changes; see [`IndexEditor`].
    ///
    /// # Errors
    /// [`Error::Locked`] when another writer holds `index.lock`;
    /// [`Error::Corrupt`] for an index that cannot be read.
    pub fn index_editor(&self) -> Result<IndexEditor<'_>> {
        let (index, lock, mtime) = self.read_index_locked()?;
        Ok(IndexEditor {
            repo: self,
            index,
            lock,
            mtime,
            work: None,
        })
    }

    /// Stage changes of the work tree as `git add` does: new and modified
    /// files below `pathspecs` are added, deleted ones removed; ignored
    /// files are left out unless [`AddOptions::force`] says otherwise. No
    /// pathspecs means the whole work tree (`git add -A`).
    ///
    /// Pathspecs count from the top of the work tree and take git's
    /// syntax (`*.rs`, `:(glob)src/**`, `:!vendor`; `attr:` magic is not
    /// supported yet).
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open("/path/to/checkout")?;
    /// let done = repo.add(["src", "README.md"], rgit::AddOptions::new())?;
    /// for path in &done.added {
    ///     println!("add '{path}'");
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::BareRepository`]; [`Error::InvalidArgument`] for an invalid
    /// pathspec or one that matches no file (git's "did not match any
    /// files"); [`Error::Locked`] when another writer holds the index;
    /// [`Error::Io`] for a file that cannot be read;
    /// [`Error::Conversion`] for a conversion git refuses (a `required`
    /// filter driver failed, `core.safecrlf=true`).
    pub fn add<I, S>(&self, pathspecs: I, options: AddOptions) -> Result<AddOutcome>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<[u8]>,
    {
        crate::cancel::check(options.cancel.as_ref())?;
        let top = self.require_work_dir()?.to_path_buf();
        let pathspec = self.pathspec(&top, pathspecs)?;
        let (index, lock, mtime) = self.read_index_locked()?;
        let index = Rc::new(index);
        let work = self.work(Rc::clone(&index), mtime)?;
        let matcher = self.spec_match(&pathspec, &index);
        let write = !options.dry_run;
        let mut out = AddOutcome::default();
        let mut seen = vec![false; pathspec.items().len()];
        let mut updates: Vec<Entry> = Vec::new();
        let mut removals: Vec<Vec<u8>> = Vec::new();
        let mut notes = Vec::new();
        let empty_blob = self.object_format().empty_blob();
        // Paths outside the sparse checkout are left alone; pathspecs that
        // only match such paths are reported.
        let outside = rgit_porcelain::sparse::Outside::new(
            if options.sparse {
                None
            } else {
                self.sparse_patterns()
            },
            options.sparse,
        );
        let mut sparse_seen = vec![false; seen.len()];
        let mut outside_paths: Vec<BString> = Vec::new();

        // Tracked paths, in index order.
        let entries = index.entries();
        for (pos, e) in entries.iter().enumerate() {
            let path = e.path();
            if outside.entry(e) {
                if !pathspec.is_empty() {
                    let _ = matcher.match_path_seen(path, &mut sparse_seen);
                }
                continue;
            }
            if !pathspec.is_empty() && matcher.match_path_seen(path, &mut seen).is_none() {
                continue;
            }
            if e.flags.skip_worktree && e.stage() == Stage::MERGED {
                continue;
            }
            if pos > 0 && entries[pos - 1].path() == path {
                continue;
            }
            if e.stage() != Stage::MERGED {
                // A conflicted path: the work tree file resolves it.
                let ours = index
                    .entries_for_path(path)
                    .iter()
                    .find(|s| s.stage() == Stage::OURS)
                    .unwrap_or(e);
                match self.worktree_entry(&work, path, Some(ours.mode), write, &mut notes)? {
                    Some(entry) => {
                        out.added.push(path.into());
                        updates.push(entry);
                    }
                    None => out.removed.push(path.into()),
                }
                removals.push(path.to_vec());
                continue;
            }
            if options.intent_to_add && e.flags.intent_to_add {
                continue;
            }
            let checked = if e.mode.is_gitlink() {
                let full = os_path(&top, path);
                match std::fs::symlink_metadata(&full) {
                    Err(_) => Checked::Deleted,
                    Ok(m) if !m.is_dir() => Checked::TypeChanged,
                    Ok(_)
                        if rgit_porcelain::submodule::submodule_head_or_other(
                            &full,
                            self.object_format(),
                        )
                        .is_some_and(|h| h != e.id) =>
                    {
                        Checked::Modified
                    }
                    Ok(_) => Checked::Unchanged,
                }
            } else {
                work.checker
                    .check(e)
                    .map_err(|err| Error::io(os_path(&top, path), err))?
            };
            match checked {
                Checked::Unchanged | Checked::StatOnly => {}
                Checked::Deleted => {
                    out.removed.push(path.into());
                    removals.push(path.to_vec());
                }
                Checked::Modified | Checked::TypeChanged if options.intent_to_add => {}
                Checked::Modified | Checked::TypeChanged => {
                    if let Some(mut entry) =
                        self.worktree_entry(&work, path, Some(e.mode), write, &mut notes)?
                    {
                        entry.flags = e.flags;
                        entry.flags.intent_to_add = false;
                        out.added.push(path.into());
                        removals.push(path.to_vec());
                        updates.push(entry);
                    }
                }
            }
        }

        // New files, in directory order.
        if !options.update {
            let precompose = rgit_worktree::precompose::Precompose::new(
                rgit_worktree::precompose::supported()
                    && self
                        .config
                        .bool("core.precomposeunicode")
                        .ok()
                        .flatten()
                        .unwrap_or(false),
            );
            let names = self
                .ignore_case()
                .then(|| rgit_index::NameHash::new(&index));
            let mut walk = rgit_porcelain::add::Walk {
                root: top.clone(),
                index: &index,
                pathspec: &pathspec,
                matcher: |p: &[u8], seen: Option<&mut [bool]>| match seen {
                    Some(seen) => matcher.match_path_seen(p, seen),
                    None => matcher.match_path(p),
                },
                excludes: self.index_excludes(&top),
                force: options.force,
                seen,
                found: Vec::new(),
                ignored: Vec::new(),
                names: names.as_ref(),
                precompose,
                is_main_git_dir: &|dot_git: &Path| {
                    std::fs::canonicalize(dot_git)
                        .is_ok_and(|real| Some(real) == std::fs::canonicalize(self.git_dir()).ok())
                },
                unreadable: Vec::new(),
            };
            if walk.names.is_some() {
                walk.walk_typed_directories();
            }
            walk.walk(b"", false);
            notes.extend(
                walk.excludes
                    .take_warnings()
                    .into_iter()
                    .map(Diagnostic::warning),
            );
            seen = walk.seen;
            let mut found = walk.found;
            // New files outside the sparse patterns are not added either;
            // git names each of them.
            if found.iter().any(|(p, _)| outside.path(p)) {
                let (left, kept): (Vec<_>, Vec<_>) =
                    found.into_iter().partition(|(p, _)| outside.path(p));
                found = kept;
                outside_paths = left.into_iter().map(|(p, _)| BString::from(p)).collect();
            }
            out.ignored = walk.ignored.into_iter().map(BString::from).collect();
            for (path, _repository) in found {
                let entry = if options.intent_to_add {
                    let Some(meta) = work
                        .checker
                        .lstat(&path)
                        .map_err(|e| Error::io(os_path(&top, &path), e))?
                    else {
                        continue;
                    };
                    let Some(mode) = mode_from_metadata(&meta, work.checker.options(), None) else {
                        continue;
                    };
                    let mut entry = Entry::new(path.clone(), Stage::MERGED, mode, empty_blob);
                    entry.flags.intent_to_add = true;
                    Some(entry)
                } else {
                    self.worktree_entry(&work, &path, None, write, &mut notes)?
                };
                if let Some(entry) = entry {
                    out.added.push(path.as_slice().into());
                    updates.push(entry);
                }
            }
        }
        if options.intent_to_add && write && updates.iter().any(|e| e.flags.intent_to_add) {
            self.odb
                .write(ObjectKind::Blob, b"")
                .map_err(Error::corrupt)?;
        }
        self.push_diagnostics(notes);
        matcher.finish(self);
        work.filter.finish(self)?;

        out.outside_sparse = pathspec
            .items()
            .iter()
            .zip(seen.iter().zip(&sparse_seen))
            .filter(|(_, (dense, sparse))| **sparse && !**dense)
            .map(|(item, _)| BString::from(item.original()))
            .collect();
        for p in outside_paths {
            if !out.outside_sparse.contains(&p) {
                out.outside_sparse.push(p);
            }
        }
        for (s, sparse) in seen.iter_mut().zip(&sparse_seen) {
            *s |= *sparse;
        }
        // A pathspec that matches nothing is an error unless it names an
        // existing (ignored) path.
        for item in pathspec.unmatched(&seen) {
            let pattern = item.pattern();
            if std::fs::symlink_metadata(os_path(&top, pattern)).is_ok() {
                continue;
            }
            let message = if options.update {
                rgit_pathspec::messages::did_not_match_known_to_git(item.original())
            } else {
                rgit_pathspec::messages::did_not_match_any_files(item.original())
            };
            return Err(Error::InvalidArgument {
                argument: String::from_utf8_lossy(item.original()).into_owned(),
                message,
            });
        }

        if options.dry_run {
            return Ok(out);
        }
        crate::cancel::check(options.cancel.as_ref())?;
        drop(work);
        let mut index = Rc::try_unwrap(index).unwrap_or_else(|rc| (*rc).clone());
        for path in &removals {
            index.remove_path(path);
        }
        let paths = self.index_path_options();
        for entry in updates {
            index.remove_path(entry.path());
            add_entry(&mut index, entry, paths)?;
        }
        self.write_locked_index(&mut index, mtime, lock)?;
        Ok(out)
    }

    /// Remove files from the index and the work tree as `git rm` does.
    /// Returns the paths removed (`rm '<path>'`), in index order.
    ///
    /// Unless [`RemoveOptions::force`] is set, a path whose file or staged
    /// content differs (so that the change would be lost) stops the call
    /// before anything is removed.
    ///
    /// A submodule's embedded `.git` directory is first moved to
    /// `.git/modules/<name>`; its directory then goes, and its section
    /// leaves `.gitmodules`, which is staged. Pathspecs may use `attr:`
    /// magic.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open("/path/to/checkout")?;
    /// let removed = repo.remove(["build/"], rgit::RemoveOptions::new().recursive(true))?;
    /// println!("{} files removed", removed.len());
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::BareRepository`] (unless [`RemoveOptions::cached`]);
    /// [`Error::InvalidArgument`] for a pathspec that matches no file in the
    /// index; [`Error::Refused`] for a directory without
    /// [`RemoveOptions::recursive`]; [`Error::Conflict`] for files with
    /// changes that would be lost; [`Error::Refused`] for a submodule
    /// while `.gitmodules` has unstaged changes; [`Error::OutsideSparse`]
    /// (after removing the other paths) for paths outside the sparse
    /// checkout without [`RemoveOptions::sparse`]; [`Error::Locked`] when
    /// another writer holds the index.
    pub fn remove<I, S>(&self, pathspecs: I, options: RemoveOptions) -> Result<Vec<BString>>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<[u8]>,
    {
        crate::cancel::check(options.cancel.as_ref())?;
        let top = match self.work_dir() {
            Some(top) => top.to_path_buf(),
            None if options.cached => self.git_dir().to_path_buf(),
            None => return Err(Error::BareRepository),
        };
        let pathspec = self.pathspec(&top, pathspecs)?;
        let (mut index, lock, mtime) = self.read_index_locked()?;
        let outside = rgit_porcelain::sparse::Outside::new(
            if options.sparse {
                None
            } else {
                self.sparse_patterns()
            },
            options.sparse,
        );
        let matcher = self.spec_match(&pathspec, &index);
        let selection = rgit_porcelain::rm::select_with(
            &index,
            &pathspec,
            &outside,
            options.recursive,
            options.ignore_unmatch,
            &mut |p, spec| matcher.attrs_met(p, spec),
        );
        matcher.finish(self);
        let selection = selection.map_err(|e| match e {
            rgit_porcelain::rm::SelectError::NotRecursive(_) => Error::Refused {
                message: e.message(),
                diagnostics: Vec::new(),
            },
            rgit_porcelain::rm::SelectError::Unmatched(ref item) => Error::InvalidArgument {
                argument: String::from_utf8_lossy(item).into_owned(),
                message: e.message(),
            },
        })?;
        let chosen = selection.chosen;
        let gitlinks: Vec<Vec<u8>> = chosen
            .iter()
            .filter(|p| {
                index
                    .entries_for_path(p)
                    .iter()
                    .any(|e| e.mode.is_gitlink())
            })
            .cloned()
            .collect();
        // Submodules leave the work tree with their git directories
        // absorbed into `.git/modules`, and their sections leave
        // `.gitmodules`, as `git rm` does.
        if !gitlinks.is_empty() {
            self.check_gitmodules_staged(&index, &top, mtime)?;
        }
        let gitmodules = if gitlinks.is_empty() || options.cached {
            None
        } else {
            Some(self.gitmodules(&top))
        };
        if let Some(gm) = &gitmodules {
            for p in &gitlinks {
                if os_path(&top, p).join(".git").is_dir()
                    && gm.name_for_path(&String::from_utf8_lossy(p)).is_none()
                {
                    return Err(Error::Refused {
                        message: crate::messages::no_submodule_name(p),
                        diagnostics: Vec::new(),
                    });
                }
            }
            crate::cancel::check(options.cancel.as_ref())?;
            for p in &gitlinks {
                if let Some(name) = gm.name_for_path(&String::from_utf8_lossy(p)) {
                    // git's "Migrating git directory" lines are progress
                    // text; the library does not report them.
                    rgit_porcelain::submodule_dirs::absorb_git_dir(
                        &self.repo,
                        &os_path(&top, p),
                        name.as_bytes(),
                        Some(p),
                        &mut |_| {},
                    )
                    .map_err(|e| Error::Refused {
                        message: e.to_string(),
                        diagnostics: Vec::new(),
                    })?;
                }
            }
        }
        if !options.force {
            self.check_removable(&index, &chosen, &top, mtime, options.cached)?;
        }
        let removed: Vec<BString> = chosen.iter().map(|p| BString::from(p.as_slice())).collect();
        let outside_sparse: Vec<BString> = if options.ignore_unmatch {
            Vec::new()
        } else {
            selection
                .outside_sparse
                .into_iter()
                .map(BString::from)
                .collect()
        };
        let finish = |removed: Vec<BString>| {
            if outside_sparse.is_empty() {
                Ok(removed)
            } else {
                Err(Error::OutsideSparse {
                    paths: outside_sparse.clone(),
                    done: removed,
                })
            }
        };
        if options.dry_run || chosen.is_empty() {
            return finish(removed);
        }
        rgit_porcelain::rm::remove_from_index(&mut index, &chosen);
        // Nothing has changed yet: a cancelled removal stops here.
        crate::cancel::check(options.cancel.as_ref())?;
        if let Some(gm) = &gitmodules {
            let gitmodules_removed = chosen.iter().any(|p| p.as_slice() == b".gitmodules");
            let mut changed = false;
            let mut notes = Vec::new();
            for p in &gitlinks {
                let dir = os_path(&top, p);
                if let Some(name) = gm.name_for_path(&String::from_utf8_lossy(p)) {
                    if !gitmodules_removed {
                        changed |=
                            rgit_porcelain::submodule_dirs::remove_section(&top, name.as_bytes());
                    }
                } else if top.join(".gitmodules").exists() {
                    notes.push(Diagnostic::warning(
                        rgit_porcelain::submodule_dirs::no_gitmodules_section(
                            &String::from_utf8_lossy(p),
                        ),
                    ));
                }
                if dir.join(".git").exists() {
                    let _ = std::fs::remove_dir_all(&dir);
                } else {
                    let _ = std::fs::remove_dir(&dir);
                }
            }
            self.push_diagnostics(notes);
            if changed {
                let entry = rgit_porcelain::submodule_dirs::gitmodules_entry(&self.odb, &top)
                    .map_err(|e| Error::Refused {
                        message: e.to_string(),
                        diagnostics: Vec::new(),
                    })?;
                index.remove_path(b".gitmodules");
                add_entry(&mut index, entry, self.index_path_options())?;
                index.invalidate_path(b".gitmodules");
            }
        }
        if !options.cached {
            if let Err((p, e)) = rgit_porcelain::rm::remove_files(&top, &chosen, None) {
                return Err(Error::io(os_path(&top, &p), e));
            }
        }
        self.write_locked_index(&mut index, mtime, lock)?;
        finish(removed)
    }

    /// `git rm` refuses to remove a submodule while `.gitmodules` has
    /// unstaged changes (its section would be staged with them).
    pub(super) fn check_gitmodules_staged(
        &self,
        index: &rgit_index::Index,
        top: &Path,
        mtime: Option<rgit_index::Time>,
    ) -> Result<()> {
        let Some(e) = index.get(b".gitmodules", Stage::MERGED) else {
            return Ok(());
        };
        if std::fs::symlink_metadata(top.join(".gitmodules")).is_err() {
            return Ok(());
        }
        let checker = Checker::new(
            top,
            self.object_format(),
            crate::status::stat_options(self),
            mtime,
        );
        if matches!(
            checker.check(e),
            Ok(Checked::Modified | Checked::TypeChanged)
        ) {
            return Err(Error::Refused {
                message: crate::messages::GITMODULES_MODIFIED.into(),
                diagnostics: Vec::new(),
            });
        }
        Ok(())
    }

    /// The up-to-date check of `git rm` for `chosen`
    /// ([`rgit_porcelain::rm::check`]).
    fn check_removable(
        &self,
        index: &rgit_index::Index,
        chosen: &[Vec<u8>],
        top: &Path,
        mtime: Option<rgit_index::Time>,
        cached: bool,
    ) -> Result<()> {
        use rgit_porcelain::messages::rm_problem;
        let hash = self.object_format();
        let head = match self.head()?.id() {
            Some(id) => {
                let tree = self.parse_commit(&id)?.tree;
                let mut read = |id: &ObjectId| {
                    let data = self.read_kind(id, ObjectKind::Tree).ok()?;
                    rgit_object::Tree::parse(hash, &data).ok()
                };
                Some(rgit_porcelain::rm::tree_files(&mut read, &tree))
            }
            None => None,
        };
        let mut head_lookup = head.as_ref().map(|h| move |p: &[u8]| h.get(p).copied());
        let filter = Rc::new(Filter::new(self, Rc::new(index.clone()))?);
        let checker = Checker::new(top, hash, crate::status::stat_options(self), mtime)
            .with_filter(filter as Rc<dyn rgit_worktree::stat::ContentFilter>);
        let mut submodule_changed = |path: &[u8], id: &ObjectId| {
            rgit_porcelain::submodule::submodule_head_or_other(&os_path(top, path), hash)
                .is_some_and(|h| h != *id)
        };
        let problems = rgit_porcelain::rm::check(
            &mut rgit_porcelain::rm::CheckContext {
                root: top,
                head: head_lookup
                    .as_mut()
                    .map(|f| f as &mut dyn FnMut(&[u8]) -> Option<ObjectId>),
                checker: &checker,
                cached,
                submodule_changed: &mut submodule_changed,
            },
            index,
            chosen,
        )
        .map_err(|e| Error::Refused {
            message: e.to_string(),
            diagnostics: Vec::new(),
        })?;
        if let Some((kind, paths)) = problems.into_iter().next() {
            return Err(Error::Conflict {
                message: rm_problem(kind, &paths, cached, true),
                paths: paths.into_iter().map(BString::from).collect(),
                diagnostics: Vec::new(),
            });
        }
        Ok(())
    }
}
