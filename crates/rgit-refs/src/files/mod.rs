// SPDX-License-Identifier: MIT
//! The files backend: loose reference files below `$GIT_DIR` plus
//! `$GIT_DIR/packed-refs` (`gitrepository-layout`).
//!
//! In a linked worktree ([`FilesStore::with_worktree`]) the per-worktree
//! references (`HEAD`, other root refs, `refs/bisect/`, `refs/worktree/`,
//! `refs/rewritten/`) live in the worktree's own git directory and all
//! others in the common directory; `main-worktree/<ref>` and
//! `worktrees/<id>/<ref>` name another worktree's per-worktree references
//! (`git-worktree(1)`, REFS). Case-insensitive file systems (#183) are not
//! handled yet.
//!
//! A repository in the reftable format (`extensions.refStorage`,
//! recognised by its `reftable/` directory) keeps no reference files:
//! [`FilesStore`] then forwards to [`crate::reftable::backend`], so that
//! callers work with either format through the same type.

mod iter;
mod pack;
mod transaction;

pub use iter::RefIter;
pub use pack::PackFilter;
pub(crate) use transaction::check_old;

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use rgit_fs::{FsyncMethod, SharedRepository, Timeout};
use rgit_hash::{HashKind, ObjectId};

use crate::error::{Error, TransactionError};
use crate::loose;
use crate::name::{RefNameFlags, is_root_ref, is_valid_refname};
use crate::packed::{PackedIndex, PackedRefs};
use crate::reftable::stack::ReftableOptions;
use crate::store::{
    IterItem, IterOptions, LogAllRefUpdates, MAX_SYMREF_DEPTH, PreparedTransaction, RefHooks,
    RefStore, RefUpdate,
};
use crate::target::{Peeled, Reference, Resolved, Source, Target};

/// Settings of the files backend. Reading them from the configuration is
/// the caller's job.
#[derive(Clone, Copy, Debug)]
pub struct FilesOptions {
    /// `core.logAllRefUpdates`.
    pub log_all_ref_updates: LogAllRefUpdates,
    /// `core.filesRefLockTimeout` (default 100 ms).
    pub ref_lock_timeout: Timeout,
    /// `core.packedRefsTimeout` (default 1000 ms).
    pub packed_refs_timeout: Timeout,
    /// `core.sharedRepository`, applied to new files.
    pub shared: SharedRepository,
    /// `core.fsync` includes `reference`: the method to use.
    pub fsync: Option<FsyncMethod>,
    /// `core.ignorecase`: the file system treats names that differ in
    /// case as the same file, so conflicts can arise between them.
    pub ignore_case: bool,
    /// The `reftable.*` settings for a repository in the reftable format.
    /// `Some` hands them to the stacks of the store's repository (the
    /// common directory and the worktree's own directory) when the store
    /// is opened, and to the stack of another worktree when a name like
    /// `worktrees/<id>/HEAD` reaches it; stores opened later with `None`
    /// on the same repository use them too. `None` (the default) leaves
    /// the stacks as they are: the default settings, or those an earlier
    /// store of this process gave the same directory. Ignored for the
    /// files format.
    pub reftable: Option<ReftableOptions>,
    /// The objects of a push are quarantined (git's `GIT_QUARANTINE_PATH`,
    /// set for the hooks of `receive-pack`): every transaction and
    /// `pack_refs` is refused ([`TransactionError::Quarantine`]). Also
    /// true for every store while [`set_process_quarantine`] is on.
    pub quarantine: bool,
}

/// See [`set_process_quarantine`].
static PROCESS_QUARANTINE: AtomicBool = AtomicBool::new(false);

/// Refuse reference updates in every store of this process, as if each
/// had [`FilesOptions::quarantine`]. Library code never calls this and
/// nothing here reads the environment: it is for a host whose whole
/// process runs inside a quarantine, such as the command line started by
/// a `pre-receive` hook with `GIT_QUARANTINE_PATH` set.
pub fn set_process_quarantine(on: bool) {
    PROCESS_QUARANTINE.store(on, Ordering::Relaxed);
}

impl Default for FilesOptions {
    fn default() -> Self {
        Self {
            log_all_ref_updates: LogAllRefUpdates::True,
            ref_lock_timeout: Timeout::FILES_REF_DEFAULT,
            packed_refs_timeout: Timeout::PACKED_REFS_DEFAULT,
            shared: SharedRepository::Umask,
            fsync: None,
            ignore_case: false,
            reftable: None,
            quarantine: false,
        }
    }
}

/// References stored as files.
#[derive(Clone, Debug)]
pub struct FilesStore {
    git_dir: PathBuf,
    /// The git directory of a linked worktree (per-worktree references).
    worktree_dir: Option<PathBuf>,
    kind: HashKind,
    options: FilesOptions,
    /// The last `packed-refs` read for lookups, shared by clones.
    packed_cache: Arc<Mutex<PackedCache>>,
    /// The last `packed-refs` read for single lookups, shared by clones.
    packed_index: Arc<Mutex<PackedIndexCache>>,
    /// The repository keeps its references in a reftable stack
    /// ([`crate::reftable::backend`]); the methods forward to it.
    pub(crate) reftable: bool,
    /// The reftable stacks this store gave its settings to, held so that
    /// they keep them while the store lives (the registry of stacks drops
    /// stacks nobody holds).
    rt_pins: Vec<Arc<crate::reftable::stack::Stack>>,
}

/// The parsed `packed-refs` with the stamp of the file it came from.
type PackedCache = Option<(PackedStamp, Arc<PackedRefs>)>;

/// `packed-refs` as read for single lookups, with the stamp of the file;
/// `None` for a file only [`PackedRefs::parse`] can answer for.
type PackedIndexCache = Option<(PackedStamp, Option<Arc<PackedIndex>>)>;

/// A parsed `packed-refs` shared by the stores of the process.
struct SharedPacked {
    path: PathBuf,
    kind: HashKind,
    stamp: PackedStamp,
    refs: Arc<PackedRefs>,
}

/// The `packed-refs` files parsed last in this process (the stamp decides
/// whether an entry still describes the file on disk, as for a store's own
/// cache).
static SHARED_PACKED: Mutex<Vec<SharedPacked>> = Mutex::new(Vec::new());

/// How many repositories' `packed-refs` [`SHARED_PACKED`] keeps.
const SHARED_PACKED_MAX: usize = 4;

/// What identifies one version of `packed-refs` on disk: a rewrite renames
/// a new file over it, which changes these (as with git's own snapshot of
/// the file, a change that keeps all of them is not noticed).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PackedStamp {
    len: u64,
    modified: Option<std::time::SystemTime>,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    dev: u64,
}

impl PackedStamp {
    fn of(meta: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt as _;
        Self {
            len: meta.len(),
            modified: meta.modified().ok(),
            #[cfg(unix)]
            ino: meta.ino(),
            #[cfg(unix)]
            dev: meta.dev(),
        }
    }
}

/// A loose file read from disk.
enum LooseRead {
    Missing,
    /// A directory or something else that is not a reference file.
    NotAFile,
    Broken,
    Value(Target),
}

impl FilesStore {
    /// Whether reference updates are refused ([`FilesOptions::quarantine`],
    /// [`set_process_quarantine`]).
    pub(crate) fn quarantined(&self) -> bool {
        self.options.quarantine || PROCESS_QUARANTINE.load(Ordering::Relaxed)
    }

    /// A store for the repository at `git_dir`.
    pub fn new(git_dir: impl Into<PathBuf>, kind: HashKind) -> Self {
        Self::with_options(git_dir, kind, FilesOptions::default())
    }

    /// The `core.sharedRepository` setting the store was opened with.
    pub fn shared(&self) -> SharedRepository {
        self.options.shared
    }

    /// A store with explicit options.
    pub fn with_options(
        git_dir: impl Into<PathBuf>,
        kind: HashKind,
        options: FilesOptions,
    ) -> Self {
        let git_dir = crate::location::resolve(&git_dir.into());
        let mut store = Self {
            reftable: crate::reftable::backend::uses_reftable(&git_dir),
            git_dir,
            worktree_dir: None,
            kind,
            options,
            packed_cache: Arc::default(),
            packed_index: Arc::default(),
            rt_pins: Vec::new(),
        };
        if let Some(stack) = store.rt_apply_options(&store.git_dir) {
            store.rt_pins.push(stack);
        }
        store
    }

    /// Per-worktree references of a linked worktree live in `dir` (its git
    /// directory); the store's own directory is the common directory. A
    /// `dir` equal to the common directory changes nothing.
    pub fn with_worktree(mut self, dir: impl Into<PathBuf>) -> Self {
        let dir = crate::location::resolve(&dir.into());
        let same = dir == self.git_dir
            || matches!(
                (dir.canonicalize(), self.git_dir.canonicalize()),
                (Ok(a), Ok(b)) if a == b
            );
        self.worktree_dir = (!same).then_some(dir);
        if let Some(dir) = &self.worktree_dir {
            if let Some(stack) = self.rt_apply_options(dir) {
                self.rt_pins.push(stack);
            }
        }
        self
    }

    /// The repository (common) directory.
    pub fn git_dir(&self) -> &Path {
        &self.git_dir
    }

    /// Whether the store belongs to a linked worktree.
    pub(crate) fn linked(&self) -> bool {
        self.worktree_dir.is_some()
    }

    /// The directory holding the loose file of `name` and the name relative
    /// to it.
    pub(crate) fn locate<'n>(&self, name: &'n str) -> (PathBuf, &'n str) {
        if let Some(rest) = name.strip_prefix("main-worktree/") {
            return (self.git_dir.clone(), rest);
        }
        if let Some(rest) = name.strip_prefix("worktrees/") {
            if let Some((id, r)) = rest.split_once('/') {
                return (
                    rgit_fs::path::join(rgit_fs::path::join(&self.git_dir, "worktrees"), id),
                    r,
                );
            }
        }
        match &self.worktree_dir {
            Some(wt) if crate::name::is_per_worktree(name) => (wt.clone(), name),
            _ => (self.git_dir.clone(), name),
        }
    }

    /// Names whose loose files are in another directory than the common
    /// one, which `packed-refs` does not hold for them.
    fn outside_common(&self, name: &str) -> bool {
        name.starts_with("main-worktree/")
            || name.starts_with("worktrees/")
            || (self.linked() && crate::name::is_per_worktree(name))
    }

    /// Whether the references are kept in a reftable stack.
    pub fn uses_reftable(&self) -> bool {
        self.reftable
    }

    /// The options.
    pub fn options(&self) -> &FilesOptions {
        &self.options
    }

    /// Path of the loose file for `name`.
    pub fn ref_path(&self, name: &str) -> PathBuf {
        let (dir, rel) = self.locate(name);
        rgit_fs::path::join(&dir, rgit_bstr::to_os(rel))
    }

    /// Path of `packed-refs`.
    pub fn packed_refs_path(&self) -> PathBuf {
        rgit_fs::path::join(&self.git_dir, "packed-refs")
    }

    /// Reads and parses `packed-refs`; an absent file is empty.
    pub fn packed_refs(&self) -> Result<PackedRefs, Error> {
        if self.reftable {
            return Ok(PackedRefs::default());
        }
        let path = self.packed_refs_path();
        match std::fs::read(&path) {
            Ok(data) => {
                PackedRefs::parse(&data, self.kind).map_err(|source| Error::Packed { path, source })
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(PackedRefs::default()),
            Err(source) => Err(Error::Io { path, source }),
        }
    }

    /// `packed-refs` for lookups: parsed once and reused while the file
    /// on disk stays the same (a fetch looks up every advertised tag).
    /// The parsed file is also shared with the other stores of the
    /// process ([`SHARED_PACKED`]): a command opens several for the same
    /// repository (`status` reads the replace refs three times).
    /// Transactions read the file themselves under its lock.
    fn packed_snapshot(&self) -> Result<Arc<PackedRefs>, Error> {
        let path = self.packed_refs_path();
        let stamp = match std::fs::metadata(&path) {
            Ok(meta) => PackedStamp::of(&meta),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.forget_packed();
                return Ok(Arc::default());
            }
            Err(source) => return Err(Error::Io { path, source }),
        };
        if let Ok(cache) = self.packed_cache.lock() {
            if let Some((s, refs)) = cache.as_ref() {
                if *s == stamp {
                    return Ok(Arc::clone(refs));
                }
            }
        }
        let shared = SHARED_PACKED.lock().ok().and_then(|list| {
            list.iter()
                .find(|e| e.path == path && e.kind == self.kind && e.stamp == stamp)
                .map(|e| Arc::clone(&e.refs))
        });
        // Read after the stat: a file replaced in between is cached with
        // the older stamp and read again next time.
        let refs = match shared {
            Some(refs) => refs,
            None => {
                let refs = Arc::new(self.packed_refs()?);
                if let Ok(mut list) = SHARED_PACKED.lock() {
                    list.retain(|e| e.path != path);
                    if list.len() >= SHARED_PACKED_MAX {
                        list.remove(0);
                    }
                    list.push(SharedPacked {
                        path,
                        kind: self.kind,
                        stamp,
                        refs: Arc::clone(&refs),
                    });
                }
                refs
            }
        };
        if let Ok(mut cache) = self.packed_cache.lock() {
            *cache = Some((stamp, Arc::clone(&refs)));
        }
        Ok(refs)
    }

    /// [`FilesStore::packed_snapshot`] for listing the references below
    /// `prefix`: when the file is not parsed yet and no entry has the
    /// prefix (no replace refs, mostly), it is not parsed at all.
    fn packed_snapshot_below(&self, prefix: &str) -> Result<Arc<PackedRefs>, Error> {
        if prefix.is_empty() {
            return self.packed_snapshot();
        }
        let path = self.packed_refs_path();
        let stamp = match std::fs::metadata(&path) {
            Ok(meta) => PackedStamp::of(&meta),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.forget_packed();
                return Ok(Arc::default());
            }
            Err(source) => return Err(Error::Io { path, source }),
        };
        let parsed = self
            .packed_cache
            .lock()
            .ok()
            .is_some_and(|c| c.as_ref().is_some_and(|(s, _)| *s == stamp))
            || SHARED_PACKED.lock().ok().is_some_and(|list| {
                list.iter()
                    .any(|e| e.path == path && e.kind == self.kind && e.stamp == stamp)
            });
        if parsed {
            return self.packed_snapshot();
        }
        let cached = self.packed_index.lock().ok().and_then(|cache| {
            cache
                .as_ref()
                .filter(|(s, _)| *s == stamp)
                .map(|(_, index)| index.clone())
        });
        let index = match cached {
            Some(index) => index,
            None => {
                let data = match std::fs::read(&path) {
                    Ok(data) => data,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Arc::default()),
                    Err(source) => return Err(Error::Io { path, source }),
                };
                let index = PackedIndex::new(data, self.kind).map(Arc::new);
                if let Ok(mut cache) = self.packed_index.lock() {
                    *cache = Some((stamp, index.clone()));
                }
                index
            }
        };
        match index {
            Some(index) if !index.has_prefix(prefix) => Ok(Arc::default()),
            _ => self.packed_snapshot(),
        }
    }

    /// The object of the packed reference `name`. A file read only for
    /// such lookups is not parsed as a whole ([`PackedIndex`]); one parsed
    /// already answers.
    fn packed_find(&self, name: &str) -> Result<Option<ObjectId>, Error> {
        let path = self.packed_refs_path();
        let stamp = match std::fs::metadata(&path) {
            Ok(meta) => PackedStamp::of(&meta),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.forget_packed();
                return Ok(None);
            }
            Err(source) => return Err(Error::Io { path, source }),
        };
        let parsed = |store: &Self| -> Result<Option<ObjectId>, Error> {
            Ok(store.packed_snapshot()?.find(name).map(|r| r.oid))
        };
        if let Ok(cache) = self.packed_cache.lock() {
            if let Some((s, refs)) = cache.as_ref() {
                if *s == stamp {
                    return Ok(refs.find(name).map(|r| r.oid));
                }
            }
        }
        let cached = self.packed_index.lock().ok().and_then(|cache| {
            cache
                .as_ref()
                .filter(|(s, _)| *s == stamp)
                .map(|(_, index)| index.clone())
        });
        let index = match cached {
            Some(index) => index,
            None => {
                // Another store of the process may have parsed it.
                let shared = SHARED_PACKED.lock().ok().is_some_and(|list| {
                    list.iter()
                        .any(|e| e.path == path && e.kind == self.kind && e.stamp == stamp)
                });
                if shared {
                    return parsed(self);
                }
                let data = match std::fs::read(&path) {
                    Ok(data) => data,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
                    Err(source) => return Err(Error::Io { path, source }),
                };
                // Read after the stat: a file replaced in between is kept
                // with the older stamp and read again next time.
                let index = PackedIndex::new(data, self.kind).map(Arc::new);
                if let Ok(mut cache) = self.packed_index.lock() {
                    *cache = Some((stamp, index.clone()));
                }
                index
            }
        };
        match index {
            Some(index) => Ok(index.find(name)),
            None => parsed(self),
        }
    }

    /// Drops the cached `packed-refs` (after writing it), also the copy
    /// shared with the other stores of the process.
    pub(crate) fn forget_packed(&self) {
        if let Ok(mut cache) = self.packed_cache.lock() {
            *cache = None;
        }
        if let Ok(mut cache) = self.packed_index.lock() {
            *cache = None;
        }
        let path = self.packed_refs_path();
        if let Ok(mut list) = SHARED_PACKED.lock() {
            list.retain(|e| e.path != path);
        }
    }

    fn read_loose(&self, name: &str) -> Result<LooseRead, Error> {
        // The name becomes a path below the git directory. One that
        // would leave it (`/dev/zero`, `../other.git/refs/heads/main`),
        // or that names a reference's file in a second way
        // (`refs/./heads/main`), is no reference: a server gets such
        // names from its clients.
        if !is_plain_name(name) {
            return Ok(LooseRead::Missing);
        }
        read_loose_path(&self.ref_path(name), self.kind)
    }

    /// Reads only the loose file of `name` (no packed fallback).
    pub fn read_loose_ref(&self, name: &str) -> Result<Option<Target>, Error> {
        if self.reftable && !crate::name::is_pseudo_ref(name) {
            return self.rt_read_raw(name);
        }
        match self.read_loose(name)? {
            LooseRead::Value(t) => Ok(Some(t)),
            LooseRead::Broken => Err(Error::Broken(name.to_owned())),
            LooseRead::Missing | LooseRead::NotAFile => Ok(None),
        }
    }

    fn read_raw_with(&self, name: &str, packed: &PackedRefs) -> Result<Option<Target>, Error> {
        match self.read_loose(name)? {
            LooseRead::Value(t) => Ok(Some(t)),
            LooseRead::Broken => Err(Error::Broken(name.to_owned())),
            LooseRead::Missing | LooseRead::NotAFile if self.outside_common(name) => Ok(None),
            LooseRead::Missing | LooseRead::NotAFile => {
                Ok(packed.find(name).map(|r| Target::Object(r.oid)))
            }
        }
    }

    /// Like [`RefStore::resolve`] but with an already loaded `packed-refs`.
    fn resolve_with(&self, name: &str, packed: &PackedRefs) -> Result<Option<Resolved>, Error> {
        let mut chain = vec![name.to_owned()];
        let mut current = name.to_owned();
        for _ in 0..MAX_SYMREF_DEPTH {
            match self.read_raw_with(&current, packed)? {
                None if chain.len() == 1 => return Ok(None),
                None => return Ok(Some(Resolved { chain, oid: None })),
                Some(Target::Object(oid)) => {
                    return Ok(Some(Resolved {
                        chain,
                        oid: Some(oid),
                    }));
                }
                Some(Target::Symbolic(next)) => {
                    // A target that is no valid name does not resolve: the
                    // symbolic reference dangles.
                    let valid = crate::name::is_valid_refname(
                        &rgit_bstr::to_bytes(&next),
                        crate::name::RefNameFlags::ONELEVEL,
                    );
                    chain.push(next.clone());
                    if !valid {
                        return Ok(Some(Resolved { chain, oid: None }));
                    }
                    current = next;
                }
            }
        }
        Err(Error::TooDeep(name.to_owned()))
    }

    /// Whether `name` exists as a loose file or packed entry (without
    /// resolving it).
    pub fn exists(&self, name: &str) -> Result<bool, Error> {
        Ok(self.read_raw(name)?.is_some())
    }

    fn collect_loose(
        &self,
        base: &Path,
        dir_rel: &str,
        out: &mut BTreeMap<String, LooseRead>,
    ) -> Result<(), Error> {
        let dir = rgit_fs::path::join(base, rgit_bstr::to_os(dir_rel.trim_end_matches('/')));
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e)
                if e.kind() == io::ErrorKind::NotFound
                    || e.kind() == io::ErrorKind::NotADirectory =>
            {
                return Ok(());
            }
            Err(source) => return Err(Error::Io { path: dir, source }),
        };
        for entry in entries {
            let entry = entry.map_err(|source| Error::Io {
                path: dir.clone(),
                source,
            })?;
            let file_name = rgit_bstr::from_os_string(entry.file_name());
            let rel = format!("{}/{}", dir_rel.trim_end_matches('/'), file_name);
            let file_type = entry.file_type().map_err(|source| Error::Io {
                path: entry.path(),
                source,
            })?;
            let is_dir = if file_type.is_symlink() {
                std::fs::metadata(entry.path()).is_ok_and(|m| m.is_dir())
                    && !is_ref_symlink(&entry.path())
            } else {
                file_type.is_dir()
            };
            if is_dir {
                self.collect_loose(base, &rel, out)?;
            } else if !file_name.ends_with(".lock") {
                let value = read_loose_path(&entry.path(), self.kind)?;
                if !matches!(value, LooseRead::Missing | LooseRead::NotAFile) {
                    out.insert(rel, value);
                }
            }
        }
        Ok(())
    }

    fn reference_from(
        &self,
        name: String,
        target: Target,
        source: Source,
        packed: &PackedRefs,
    ) -> IterItem {
        let (oid, peeled) = match &target {
            Target::Object(oid) => {
                let peeled = match source {
                    Source::Packed => packed
                        .find(&name)
                        .map(|e| packed.peeled(e))
                        .unwrap_or_default(),
                    Source::Loose => Peeled::Unknown,
                };
                (Some(*oid), peeled)
            }
            Target::Symbolic(_) => match self.resolve_with(&name, packed) {
                Ok(Some(r)) => (r.oid, Peeled::Unknown),
                Ok(None) | Err(Error::TooDeep(_)) => (None, Peeled::Unknown),
                Err(_) => return IterItem::Broken(name),
            },
        };
        IterItem::Ref(Reference {
            name,
            target,
            oid,
            peeled,
            source,
        })
    }
}

/// A legacy symbolic link whose target starts with `refs/` is a symbolic
/// reference (`git-update-ref`, NOTES).
fn is_ref_symlink(path: &Path) -> bool {
    std::fs::read_link(path).is_ok_and(|t| t.to_str().is_some_and(|s| s.starts_with("refs/")))
}

/// Whether `name` is a relative path of plain components: not empty, no
/// empty, `.` or `..` component, nothing a file system takes for a
/// separator or a drive.
fn is_plain_name(name: &str) -> bool {
    !name.is_empty()
        && !name
            .bytes()
            .any(|b| b == 0 || b == b'\\' || (cfg!(windows) && b == b':'))
        && name.split('/').all(|c| !matches!(c, "" | "." | ".."))
}

/// More than a loose reference file holds (an object id, or `ref: ` and
/// a name). Whatever else the path names is not read past this.
const MAX_LOOSE_SIZE: u64 = 64 * 1024;

/// The first [`MAX_LOOSE_SIZE`] bytes of the file at `path`.
fn read_start(path: &Path) -> io::Result<Vec<u8>> {
    use std::io::Read;
    let file = std::fs::File::open(path)?;
    let mut data = Vec::with_capacity(128);
    file.take(MAX_LOOSE_SIZE).read_to_end(&mut data)?;
    Ok(data)
}

fn read_loose_path(path: &Path, kind: HashKind) -> Result<LooseRead, Error> {
    if let Ok(target) = std::fs::read_link(path) {
        if let Some(s) = target.to_str() {
            if s.starts_with("refs/") {
                return Ok(if is_valid_refname(s.as_bytes(), RefNameFlags::ONELEVEL) {
                    LooseRead::Value(Target::Symbolic(s.to_owned()))
                } else {
                    LooseRead::Broken
                });
            }
        }
    }
    match read_start(path) {
        Ok(data) => Ok(match loose::parse(&data, kind) {
            Some(t) => LooseRead::Value(t),
            None => LooseRead::Broken,
        }),
        Err(e)
            if e.kind() == io::ErrorKind::NotFound || e.kind() == io::ErrorKind::NotADirectory =>
        {
            Ok(LooseRead::Missing)
        }
        Err(e) if e.kind() == io::ErrorKind::IsADirectory => Ok(LooseRead::NotAFile),
        Err(source) => {
            if path.is_dir() {
                Ok(LooseRead::NotAFile)
            } else {
                Err(Error::Io {
                    path: path.to_owned(),
                    source,
                })
            }
        }
    }
}

impl RefStore for FilesStore {
    fn hash_kind(&self) -> HashKind {
        self.kind
    }

    fn read_raw(&self, name: &str) -> Result<Option<Target>, Error> {
        // `FETCH_HEAD` and `MERGE_HEAD` are files in every format.
        if self.reftable && !crate::name::is_pseudo_ref(name) {
            return self.rt_read_raw(name);
        }
        match self.read_loose(name)? {
            LooseRead::Value(t) => Ok(Some(t)),
            LooseRead::Broken => Err(Error::Broken(name.to_owned())),
            LooseRead::Missing | LooseRead::NotAFile => {
                if !name.starts_with("refs/") || self.outside_common(name) {
                    return Ok(None);
                }
                Ok(self.packed_find(name)?.map(Target::Object))
            }
        }
    }

    fn iter_streaming<'a>(
        &'a self,
        options: &IterOptions,
    ) -> Result<Box<dyn Iterator<Item = Result<IterItem, Error>> + 'a>, Error> {
        Ok(Box::new(self.refs(options)?))
    }

    fn iter(&self, options: &IterOptions) -> Result<Vec<IterItem>, Error> {
        if self.reftable {
            return self.rt_iter(options);
        }
        let packed = self.packed_snapshot_below(&options.prefix)?;
        let prefix = options.prefix.as_str();
        let mut loose = BTreeMap::new();
        // Walk only the directory that can contain the prefix.
        let walk_root = if prefix.starts_with("refs/") {
            match prefix.rfind('/') {
                Some(i) => &prefix[..i],
                None => "refs",
            }
        } else {
            "refs"
        };
        self.collect_loose(&self.git_dir, walk_root, &mut loose)?;
        if let Some(wt) = &self.worktree_dir {
            // The common directory's per-worktree references belong to the
            // main worktree; this worktree's own are in its git directory.
            loose.retain(|name, _| !crate::name::is_per_worktree(name));
            for dir in ["refs/bisect", "refs/worktree", "refs/rewritten"] {
                if dir.starts_with(walk_root) || walk_root.starts_with(dir) {
                    let root = if walk_root.len() > dir.len() {
                        walk_root
                    } else {
                        dir
                    };
                    self.collect_loose(wt, root, &mut loose)?;
                }
            }
        }

        let mut items: BTreeMap<Vec<u8>, IterItem> = BTreeMap::new();
        for entry in packed.refs() {
            if !entry.name.starts_with(prefix)
                || !entry.name.starts_with("refs/")
                || self.outside_common(&entry.name)
            {
                continue;
            }
            let item = if is_valid_refname(entry.name.as_bytes(), RefNameFlags::STRICT) {
                self.reference_from(
                    entry.name.clone(),
                    Target::Object(entry.oid),
                    Source::Packed,
                    &packed,
                )
            } else {
                IterItem::BadName(entry.name.clone())
            };
            items.insert(rgit_bstr::to_bytes(&entry.name).into_owned(), item);
        }
        for (name, value) in loose {
            if !name.starts_with(prefix) {
                continue;
            }
            let item = if !is_valid_refname(name.as_bytes(), RefNameFlags::STRICT) {
                IterItem::BadName(name.clone())
            } else {
                match value {
                    LooseRead::Value(t) => {
                        self.reference_from(name.clone(), t, Source::Loose, &packed)
                    }
                    _ => IterItem::Broken(name.clone()),
                }
            };
            items.insert(rgit_bstr::to_bytes(&name).into_owned(), item);
        }
        if options.include_root_refs {
            let root = self.worktree_dir.as_ref().unwrap_or(&self.git_dir);
            let entries = std::fs::read_dir(root).map_err(|source| Error::Io {
                path: root.clone(),
                source,
            })?;
            for entry in entries.flatten() {
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                if !is_root_ref(&name) || !name.starts_with(prefix) {
                    continue;
                }
                match read_loose_path(&entry.path(), self.kind)? {
                    LooseRead::Value(t) => {
                        let item = self.reference_from(name.clone(), t, Source::Loose, &packed);
                        items.insert(name.into_bytes(), item);
                    }
                    LooseRead::Broken => {
                        items.insert(name.clone().into_bytes(), IterItem::Broken(name));
                    }
                    _ => {}
                }
            }
        }
        Ok(items.into_values().collect())
    }

    fn prepare<'s>(
        &'s self,
        updates: Vec<RefUpdate>,
        hooks: &mut dyn RefHooks,
    ) -> Result<Box<dyn PreparedTransaction + 's>, TransactionError> {
        if self.quarantined() {
            return Err(TransactionError::Quarantine);
        }
        if self.reftable {
            let prepared = crate::reftable::backend::prepare(self, updates, hooks)?;
            return Ok(Box::new(prepared));
        }
        let prepared = transaction::prepare(self, updates, hooks)?;
        Ok(Box::new(prepared))
    }
}
