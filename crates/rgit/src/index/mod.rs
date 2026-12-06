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
mod reset;

use std::path::{Path, PathBuf};
use std::rc::Rc;

use bstr::{BStr, BString, ByteSlice};
use rgit_config::Environment;
use rgit_fs::{LockFile, LockOptions};
use rgit_hash::ObjectId;
use rgit_index::{Entry, Mode, Stage};
use rgit_object::ObjectKind;
use rgit_pathspec::{Magic, MatchKind, ParseOptions, Pathspec};
use rgit_worktree::ignore::{Excludes, default_excludes_file};
use rgit_worktree::stat::{
    Checker, Status as Checked, index_mtime, mode_from_metadata, smudge_racy_entries, stat_at,
};

pub use commit::{CommitOptions, MessageCleanup};
pub use reset::{ResetMode, RestoreOptions};

use crate::convert::Filter;
use crate::error::{Diagnostic, Level};
use crate::{EntryMode, Error, Repository, Result, messages};

#[cfg(unix)]
fn os_path(top: &Path, rel: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    top.join(std::ffi::OsStr::from_bytes(rel))
}

#[cfg(not(unix))]
fn os_path(top: &Path, rel: &[u8]) -> PathBuf {
    top.join(String::from_utf8_lossy(rel).as_ref())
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
                add_entry(&mut self.index, entry)?;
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

/// Add `entry` to `index`, replacing what is in the way.
fn add_entry(index: &mut rgit_index::Index, entry: Entry) -> Result<()> {
    index
        .add(
            entry,
            rgit_index::AddOptions {
                ok_to_replace: true,
                ..Default::default()
            },
        )
        .map_err(Error::corrupt)
}

/// What a call needs to compare and read the work tree: made once per
/// operation.
pub(crate) struct Work {
    top: PathBuf,
    filter: Rc<Filter>,
    checker: Checker,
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
}

impl AddOptions {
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
}

impl RemoveOptions {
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
        self.git_dir().join("index")
    }

    /// Take `index.lock`.
    pub(crate) fn lock_index(&self) -> Result<LockFile> {
        LockFile::acquire(self.index_file(), &LockOptions::default()).map_err(|e| match e {
            rgit_fs::LockError::Exists { ref lock_path, .. } => Error::Locked {
                path: BString::from(lock_path.as_os_str().as_encoded_bytes()),
                message: e.to_string(),
            },
            e => Error::Io {
                path: e.lock_path().to_path_buf(),
                source: std::io::Error::other(e.to_string()),
            },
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
        let Some(mode) = mode_from_metadata(&meta, work.checker.options(), old_mode) else {
            return Ok(None);
        };
        let data = if meta.file_type().is_symlink() {
            std::fs::read_link(&full)
                .map(|t| t.as_os_str().as_encoded_bytes().to_vec())
                .map_err(|e| Error::io(&full, e))?
        } else {
            let raw = std::fs::read(&full).map_err(|e| Error::io(&full, e))?;
            if mode.is_file() {
                work.filter.to_git_checked(path, raw, notes)?
            } else {
                raw
            }
        };
        let id = if write {
            self.odb
                .write(ObjectKind::Blob, &data)
                .map_err(Error::corrupt)?
        } else {
            rgit_hash::hash_object(self.object_format(), "blob", &data).map_err(Error::corrupt)?
        };
        let mut entry = Entry::new(path.to_vec(), Stage::MERGED, mode, id);
        entry.stat = stat_at(&work.top, path, &meta);
        Ok(Some(entry))
    }

    /// `pathspecs` parsed against the top of the work tree `top` (no
    /// `attr:` magic: the library does not evaluate it yet).
    pub(crate) fn pathspec<I, S>(&self, top: &Path, pathspecs: I) -> Result<Pathspec>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<[u8]>,
    {
        let args: Vec<Vec<u8>> = pathspecs.into_iter().map(|s| s.as_ref().to_vec()).collect();
        let opts = ParseOptions {
            root: Some(top.as_os_str().as_encoded_bytes().to_vec()),
            allowed_magic: Magic::ALL & !Magic::ATTR,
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
        let top = self.require_work_dir()?.to_path_buf();
        let pathspec = self.pathspec(&top, pathspecs)?;
        let (index, lock, mtime) = self.read_index_locked()?;
        let index = Rc::new(index);
        let work = self.work(Rc::clone(&index), mtime)?;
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
                    let _ = pathspec.match_path_seen(path, &mut sparse_seen);
                }
                continue;
            }
            if !pathspec.is_empty() && pathspec.match_path_seen(path, &mut seen).is_none() {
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
                        if rgit_porcelain::submodule::submodule_head(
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
                    Some(seen) => pathspec.match_path_seen(p, seen),
                    None => pathspec.match_path(p),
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
        drop(work);
        let mut index = Rc::try_unwrap(index).unwrap_or_else(|rc| (*rc).clone());
        for path in &removals {
            index.remove_path(path);
        }
        for entry in updates {
            index.remove_path(entry.path());
            add_entry(&mut index, entry)?;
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
    /// changes that would be lost; [`Error::Locked`] when another writer
    /// holds the index.
    pub fn remove<I, S>(&self, pathspecs: I, options: RemoveOptions) -> Result<Vec<BString>>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<[u8]>,
    {
        let top = match self.work_dir() {
            Some(top) => top.to_path_buf(),
            None if options.cached => self.git_dir().to_path_buf(),
            None => return Err(Error::BareRepository),
        };
        let pathspec = self.pathspec(&top, pathspecs)?;
        let (index, lock, mtime) = self.read_index_locked()?;
        let mut seen = vec![false; pathspec.items().len()];
        let mut chosen: Vec<&Entry> = Vec::new();
        for e in index.entries() {
            if chosen.last().is_some_and(|c| c.path() == e.path()) {
                continue;
            }
            match pathspec.match_path_seen(e.path(), &mut seen) {
                None => {}
                Some(MatchKind::Recursive) if !options.recursive => {
                    // Matched through a leading directory.
                    let dir = pathspec
                        .items()
                        .iter()
                        .map(|it| it.original())
                        .find(|o| {
                            let o = o.strip_suffix(b"/").unwrap_or(o);
                            e.path().starts_with(o) && e.path().get(o.len()) == Some(&b'/')
                        })
                        .unwrap_or(e.path());
                    let dir = dir.strip_suffix(b"/").unwrap_or(dir);
                    return Err(Error::Refused {
                        message: messages::not_removing_recursively(dir),
                        diagnostics: Vec::new(),
                    });
                }
                Some(_) => chosen.push(e),
            }
        }
        if !options.ignore_unmatch {
            if let Some(item) = pathspec.unmatched(&seen).next() {
                return Err(Error::InvalidArgument {
                    argument: String::from_utf8_lossy(item.original()).into_owned(),
                    message: rgit_pathspec::messages::did_not_match_any_files(item.original()),
                });
            }
        }

        if !options.force {
            self.check_removable(&index, &chosen, mtime, options.cached)?;
        }
        let removed: Vec<BString> = chosen.iter().map(|e| BString::from(e.path())).collect();
        let gitlinks: Vec<bool> = chosen.iter().map(|e| e.mode.is_gitlink()).collect();
        if options.dry_run {
            return Ok(removed);
        }
        let mut index = index;
        for path in &removed {
            index.remove_path(path);
        }
        self.write_locked_index(&mut index, mtime, lock)?;
        if !options.cached {
            let sink = self.credential_sink();
            for (path, gitlink) in removed.iter().zip(gitlinks) {
                match rgit_unpack::remove_entry(&top, path, gitlink, &sink) {
                    Ok(()) => rgit_unpack::remove_empty_parents(&top, path),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => self.push_diagnostics([Diagnostic::warning(
                        Error::io(os_path(&top, path), e).to_string(),
                    )]),
                }
            }
        }
        Ok(removed)
    }

    /// The up-to-date check of `git rm` for `chosen`.
    fn check_removable(
        &self,
        index: &rgit_index::Index,
        chosen: &[&Entry],
        mtime: Option<rgit_index::Time>,
        cached: bool,
    ) -> Result<()> {
        use rgit_porcelain::messages::{RmProblem, rm_problem};
        let head_tree = match self.head()?.id() {
            Some(id) => Some(self.parse_commit(&id)?.tree),
            None => None,
        };
        let top = self.work_dir();
        let checker = top.map(|top| {
            Checker::new(
                top,
                self.object_format(),
                crate::status::stat_options(self),
                mtime,
            )
        });
        let filter;
        let checker = match checker {
            Some(c) => {
                filter = Rc::new(Filter::new(self, Rc::new(index.clone()))?);
                Some(c.with_filter(filter as Rc<dyn rgit_worktree::stat::ContentFilter>))
            }
            None => None,
        };
        let mut problems: [Vec<BString>; 3] = Default::default();
        for e in chosen {
            if e.stage() != Stage::MERGED {
                continue;
            }
            let in_head = match &head_tree {
                Some(tree) => self.tree_entry(tree, e.path())?,
                None => None,
            };
            let staged = in_head != Some((e.mode.0, e.id)) && !e.flags.intent_to_add;
            let local = match &checker {
                Some(c) if !e.mode.is_gitlink() => !matches!(
                    c.check(e),
                    Ok(Checked::Unchanged | Checked::StatOnly | Checked::Deleted)
                ),
                _ => false,
            };
            let kind = match (staged, local) {
                (true, true) => Some(0),
                (true, false) if !cached => Some(1),
                (false, true) if !cached => Some(2),
                _ => None,
            };
            if let Some(k) = kind {
                problems[k].push(e.path().into());
            }
        }
        for (k, kind) in [RmProblem::Both, RmProblem::Staged, RmProblem::Local]
            .into_iter()
            .enumerate()
        {
            if problems[k].is_empty() {
                continue;
            }
            let shown: Vec<String> = problems[k].iter().map(ToString::to_string).collect();
            return Err(Error::Conflict {
                message: rm_problem(kind, &shown, cached, true),
                paths: std::mem::take(&mut problems[k]),
                diagnostics: Vec::new(),
            });
        }
        Ok(())
    }

    /// The mode and object of `path` in tree `tree`, if it is there.
    pub(crate) fn tree_entry(
        &self,
        tree: &ObjectId,
        path: &[u8],
    ) -> Result<Option<(u32, ObjectId)>> {
        let mut id = *tree;
        let mut rest = path;
        loop {
            let (name, tail) = match rest.iter().position(|&b| b == b'/') {
                Some(i) => (&rest[..i], Some(&rest[i + 1..])),
                None => (rest, None),
            };
            let data = match self.read_kind(&id, ObjectKind::Tree) {
                Ok(data) => data,
                Err(Error::ObjectNotFound { .. }) if id == self.object_format().empty_tree() => {
                    return Ok(None);
                }
                Err(e) => return Err(e),
            };
            let mut found = None;
            for entry in rgit_object::TreeIter::new(self.object_format(), &data) {
                let entry = entry.map_err(|_| Error::corrupt_message(messages::bad_tree(&id)))?;
                if entry.name == name {
                    found = Some((entry.mode_bits, entry.oid, entry.is_tree()));
                    break;
                }
            }
            match (found, tail) {
                (Some((mode, oid, _)), None) => {
                    let mode = rgit_object::EntryMode::from_bits(mode).canonical().bits();
                    return Ok(Some((mode, oid)));
                }
                (Some((_, oid, true)), Some(tail)) => {
                    id = oid;
                    rest = tail;
                }
                _ => return Ok(None),
            }
        }
    }
}
