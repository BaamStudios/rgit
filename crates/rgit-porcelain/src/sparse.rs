// SPDX-License-Identifier: MIT
//! Sparse checkout and the sparse index (git-sparse-checkout(1),
//! Documentation/technical/sparse-index.adoc, gitformat-index(5) "Sparse
//! Directory Entries", config/index.adoc `index.sparse`,
//! config/sparse.adoc), as values of one operation instead of state of
//! the process.
//!
//! - Sparse checkout: [`enabled`], [`load`] (the patterns of
//!   `$GIT_DIR/info/sparse-checkout`, cone or not), [`clear_present`]
//!   (skip-worktree entries whose file is there after all lose the bit)
//!   and [`Outside`] (what `add`, `rm` and `mv` leave alone).
//! - The sparse index: a [`SparseIndex`] is made once per repository and
//!   operation ([`SparseIndex::new`] from [`SparseSettings`]); it is told
//!   what happens to the repository's index ([`SparseIndex::after_read`],
//!   [`SparseIndex::ensure_full`], [`SparseIndex::unpacked`], ...) and
//!   collapses the index again when it is written
//!   ([`SparseIndex::transform`], passed to rgit-index through
//!   [`IndexIo`]).
//! - [`IndexIo`] bundles what reading and writing an index file needs
//!   beyond the file: the tree reader expanding sparse directory entries,
//!   the [`SparseIndex`] and an observer told about every index written
//!   (the `post-index-change` hook of a command, see [`IndexWatch`]).
//!
//! git distinguishes a "sparse" from an "expanded" in-memory index, and
//! that difference is visible: which directories a written index keeps
//! file by file, `status` saying "You are in a sparse checkout." without a
//! percentage, `ls-files --sparse`, and the trace2 regions
//! `index/ensure_full_index` and `index/convert_to_sparse` (reported as
//! [`SparseEvent`]s). A [`SparseIndex`] keeps that state for the
//! repository's index:
//!
//! - An index read from a sparse file stays logically sparse; directories
//!   the file listed file by file stay so when it is written again, new
//!   directories outside the cone are collapsed. The exception is the
//!   result of unpacking trees into the work tree
//!   ([`SparseIndex::unpacked`]) from a file without any sparse directory
//!   entry: when the result has none either, it is converted completely.
//! - A full index read while the sparse index is on is converted (event
//!   [`SparseEvent::ConvertToSparse`]) and then treated as above.
//! - [`SparseIndex::ensure_full`] marks the index expanded, as git does
//!   for the operations that need every file entry; an expanded index is
//!   converted completely when written.
//! - A sparse file read with the sparse index off is expanded and written
//!   in full.
//!
//! Nothing here prints, reads the environment or keeps process-wide
//! state.
//!
//! ```no_run
//! # fn demo(repo: &rgit_porcelain::Repo) -> Result<(), rgit_index::Error> {
//! use rgit_porcelain::sparse::{IndexIo, SparseIndex, SparseSettings};
//! let settings = SparseSettings::of(repo, &rgit_config::SystemEnv::default());
//! let mut sparse = SparseIndex::new(settings, std::sync::Arc::clone(&repo.odb));
//! let path = repo.setup.cwd.join(repo.index_path());
//! let reader = rgit_porcelain::sparse::tree_reader(&repo.odb);
//! let mut index = IndexIo::new()
//!     .tree_reader(&reader)
//!     .read(&path, repo.hash, &rgit_index::ReadOptions::default(), None)?;
//! sparse.after_read(&mut index);
//! // ... change the index ...
//! # let _ = index;
//! # Ok(())
//! # }
//! ```

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rgit_config::{ConfigSet, Environment};
use rgit_hash::{HashKind, ObjectId};
use rgit_index::{CacheTree, CollapseRules, Index, SparseOrigin, TreeNode};
use rgit_object::{EntryMode, ObjectKind, Tree, TreeEntry};
use rgit_odb::ObjectDatabase;
use rgit_worktree::sparse::{DirMatch, Sparse};

use crate::Repo;

/// `core.sparseCheckout`.
pub fn enabled(config: &ConfigSet) -> bool {
    config
        .bool("core.sparsecheckout")
        .ok()
        .flatten()
        .unwrap_or(false)
}

/// `core.sparseCheckoutCone` as the patterns are read (off unless set).
pub fn cone_config(config: &ConfigSet) -> Option<bool> {
    config.bool("core.sparsecheckoutcone").ok().flatten()
}

/// `sparse.expectFilesOutsideOfPatterns`.
pub fn expect_files_outside(config: &ConfigSet) -> bool {
    config
        .bool("sparse.expectfilesoutsideofpatterns")
        .ok()
        .flatten()
        .unwrap_or(false)
}

/// `$GIT_DIR/info/sparse-checkout` of the worktree whose git directory
/// is `git_dir`.
pub fn file_path(git_dir: &Path) -> PathBuf {
    git_dir.join("info").join("sparse-checkout")
}

/// `GIT_TEST_SPARSE_INDEX` of `env`, the test suite's switch for the
/// sparse index (`None` when unset or empty).
pub fn test_setting(env: &dyn Environment) -> Option<bool> {
    let v = env.var("GIT_TEST_SPARSE_INDEX")?;
    if v.is_empty() {
        return None;
    }
    rgit_config::value::parse_bool(Some(v.as_encoded_bytes()))
}

/// `index.sparse`, overridden by `test` (the test suite's
/// `GIT_TEST_SPARSE_INDEX`, read by the caller).
pub fn index_configured(config: &ConfigSet, test: Option<bool>) -> bool {
    test.unwrap_or_else(|| config.bool("index.sparse").ok().flatten().unwrap_or(false))
}

/// The sparse checkout patterns of the worktree whose git directory is
/// `git_dir`, when `core.sparseCheckout` is on, the worktree has a work
/// tree (`has_work_tree`) and the file exists. The warnings about the
/// cone form are passed to `warn` (git prints them as `warning: `).
pub fn load(
    config: &ConfigSet,
    git_dir: &Path,
    has_work_tree: bool,
    warn: &mut dyn FnMut(String),
) -> Option<Sparse> {
    if !enabled(config) || !has_work_tree {
        return None;
    }
    let data = std::fs::read(file_path(git_dir)).ok()?;
    let icase = config
        .bool("core.ignorecase")
        .ok()
        .flatten()
        .unwrap_or(false);
    let (sparse, warnings) = Sparse::parse(&data, cone_config(config).unwrap_or(false), icase);
    for w in warnings {
        warn(w);
    }
    Some(sparse)
}

/// Clears the skip-worktree bit of entries whose file is present in the
/// work tree (`root`), when `core.sparseCheckout` is on and
/// `sparse.expectFilesOutsideOfPatterns` is off, as git does whenever it
/// reads the index. Returns whether an entry changed.
pub fn clear_present(config: &ConfigSet, root: &Path, index: &mut Index) -> bool {
    if !enabled(config) || expect_files_outside(config) {
        return false;
    }
    clear_present_files(root, index)
}

/// Clears the skip-worktree bit of every entry whose file is present in
/// the work tree `root`. Returns whether an entry changed.
pub fn clear_present_files(root: &Path, index: &mut Index) -> bool {
    let mut changed = false;
    let mut missing_dir: Option<Vec<u8>> = None;
    for pos in 0..index.len() {
        let e = &index.entries()[pos];
        if !e.flags.skip_worktree || e.mode.is_dir() {
            continue;
        }
        let path = e.path();
        let dir = path
            .iter()
            .rposition(|&b| b == b'/')
            .map_or(&path[..0], |i| &path[..i]);
        // Skipped files usually sit in directories that are gone.
        if !dir.is_empty() && missing_dir.as_deref() == Some(dir) {
            continue;
        }
        if !dir.is_empty() && std::fs::symlink_metadata(os_path(root, dir)).is_err() {
            missing_dir = Some(dir.to_vec());
            continue;
        }
        if std::fs::symlink_metadata(os_path(root, path)).is_ok() {
            if let Some(e) = index.entry_mut(pos) {
                e.flags.skip_worktree = false;
                changed = true;
            }
        }
    }
    changed
}

/// Which paths `add`, `rm` and `mv` leave alone without `--sparse`:
/// skip-worktree entries, and with `core.sparseCheckout` every path
/// outside the patterns.
#[derive(Debug, Clone)]
pub struct Outside {
    patterns: Option<Sparse>,
    allowed: bool,
}

impl Outside {
    /// `patterns` are the sparse checkout patterns ([`load`]); `allowed`
    /// is `--sparse` (nothing is outside then).
    pub fn new(patterns: Option<Sparse>, allowed: bool) -> Outside {
        Outside {
            patterns: if allowed { None } else { patterns },
            allowed,
        }
    }

    /// Whether the index entry `e` is outside the sparse checkout.
    pub fn entry(&self, e: &rgit_index::Entry) -> bool {
        !self.allowed
            && ((e.flags.skip_worktree && e.stage() == rgit_index::Stage::MERGED)
                || self.path(e.path()))
    }

    /// Whether `path` lies outside the sparse patterns.
    pub fn path(&self, path: &[u8]) -> bool {
        !self.allowed && self.patterns.as_ref().is_some_and(|s| !s.includes(path))
    }
}

/// What a [`SparseIndex`] reports while it works: where git expands or
/// converts the index (the trace2 regions `index/ensure_full_index` and
/// `index/convert_to_sparse`) and when git shows the advice
/// `sparseIndexExpanded`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SparseEvent {
    /// The sparse index is expanded to a full one (`ensure_full_index`).
    EnsureFull,
    /// The index is converted to a sparse one (`convert_to_sparse`).
    ConvertToSparse,
    /// Show `advice.sparseIndexExpanded` (once per [`SparseIndex`]).
    AdviseExpanded,
}

impl SparseEvent {
    /// The label of the trace2 region in category `index`, `None` for
    /// the advice.
    pub fn region(self) -> Option<&'static str> {
        match self {
            SparseEvent::EnsureFull => Some("ensure_full_index"),
            SparseEvent::ConvertToSparse => Some("convert_to_sparse"),
            SparseEvent::AdviseExpanded => None,
        }
    }
}

/// The sparse-index settings of a repository (see [`SparseSettings::of`]).
#[derive(Debug, Clone)]
pub struct SparseSettings {
    /// The directory relative paths of index files written are relative
    /// to (absolute).
    pub cwd: PathBuf,
    /// The absolute path of the repository's index file (other index
    /// files are written expanded).
    pub index: PathBuf,
    /// The work tree, for directories present despite the patterns.
    pub work_tree: Option<PathBuf>,
    /// The cone patterns when the index is to be sparse: `index.sparse`
    /// with a cone-mode sparse checkout and no split index. `None`: the
    /// index is written in full.
    pub cone: Option<Sparse>,
    /// `sparse.expectFilesOutsideOfPatterns`.
    pub expect_files_outside: bool,
}

impl SparseSettings {
    /// The settings of `repo`; `env` gives the test suite's switches
    /// `GIT_TEST_SPARSE_INDEX` (see [`test_setting`]) and
    /// `GIT_TEST_SPLIT_INDEX`. Warnings about the patterns are dropped
    /// (see [`load`]).
    pub fn of(repo: &Repo, env: &dyn Environment) -> SparseSettings {
        let cwd = &repo.setup.cwd;
        let git_dir = cwd.join(&repo.setup.git_dir);
        let work_tree = repo.setup.work_tree.as_ref().map(|w| cwd.join(w));
        let split = crate::index::split_setting(&repo.config, env);
        let test = test_setting(env);
        let cone = cone_patterns(
            &repo.config,
            &git_dir,
            work_tree.is_some(),
            test,
            split,
            &mut |_| {},
        );
        SparseSettings {
            cwd: cwd.clone(),
            index: cwd.join(repo.index_path()),
            work_tree,
            cone,
            expect_files_outside: expect_files_outside(&repo.config),
        }
    }
}

/// The cone patterns when the index is to be sparse: `index.sparse` (or
/// `test`), cone mode, no split index (`split`, see
/// [`crate::index::split_setting`]).
pub fn cone_patterns(
    config: &ConfigSet,
    git_dir: &Path,
    has_work_tree: bool,
    test: Option<bool>,
    split: Option<bool>,
    warn: &mut dyn FnMut(String),
) -> Option<Sparse> {
    if !index_configured(config, test)
        || split == Some(true)
        || !cone_config(config).unwrap_or(false)
    {
        return None;
    }
    load(config, git_dir, has_work_tree, warn).filter(Sparse::is_cone)
}

/// The sparse-index state of a repository's in-memory index during one
/// operation (see the module documentation). [`SparseIndex::default`]
/// stands for a repository without settings: nothing is collapsed.
#[derive(Default)]
pub struct SparseIndex {
    settings: Option<(SparseSettings, Arc<ObjectDatabase>)>,
    /// The in-memory index is sparse in git's sense.
    sparse: bool,
    /// The layout of the sparse index (as read, or as converted on read).
    origin: Option<SparseOrigin>,
    /// [`SparseIndex::note_lookup`] reported the expansion.
    noted: bool,
    /// `advice.sparseIndexExpanded` was reported.
    advised: bool,
    /// The index is the result of unpacking trees into the work tree.
    unpacked: bool,
    /// Told about [`SparseEvent`]s.
    events: Option<Box<dyn Fn(SparseEvent)>>,
}

impl std::fmt::Debug for SparseIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SparseIndex")
            .field("settings", &self.settings.as_ref().map(|s| &s.0))
            .field("sparse", &self.sparse)
            .field("unpacked", &self.unpacked)
            .finish_non_exhaustive()
    }
}

impl SparseIndex {
    /// The state for a repository with `settings`, whose trees are in
    /// `odb` (collapsing writes the trees of new sparse directory entries
    /// there).
    pub fn new(settings: SparseSettings, odb: Arc<ObjectDatabase>) -> SparseIndex {
        SparseIndex {
            settings: Some((settings, odb)),
            ..SparseIndex::default()
        }
    }

    /// Have `f` told about [`SparseEvent`]s (once per repository, not
    /// per path).
    pub fn set_events(&mut self, f: Box<dyn Fn(SparseEvent)>) {
        self.events = Some(f);
    }

    /// The settings (`None` for [`SparseIndex::default`]).
    pub fn settings(&self) -> Option<&SparseSettings> {
        self.settings.as_ref().map(|s| &s.0)
    }

    fn event(&self, e: SparseEvent) {
        if let Some(f) = &self.events {
            f(e);
        }
    }

    /// git shows `advice.sparseIndexExpanded` whenever it expands a
    /// sparse index to a full one (once).
    fn advise_expanded(&mut self) {
        if self.advised {
            return;
        }
        self.advised = true;
        if self.settings.is_some() {
            self.event(SparseEvent::AdviseExpanded);
        }
    }

    /// Sets the patterns the index is written for after the sparse
    /// checkout or `index.sparse` changed (`None`: write a full index);
    /// the next write converts the whole index.
    pub fn set_patterns(&mut self, cone: Option<Sparse>) {
        if let Some((settings, _)) = &mut self.settings {
            settings.cone = cone;
        }
        self.sparse = false;
        self.origin = None;
    }

    /// Whether the in-memory index is sparse in git's sense.
    pub fn is_sparse(&self) -> bool {
        self.sparse
    }

    /// The directories the logically sparse index holds as sparse
    /// directory entries (with trailing slash); empty when it is not
    /// sparse.
    pub fn sparse_dirs(&self) -> &[Vec<u8>] {
        match (&self.origin, self.sparse) {
            (Some(o), true) => &o.dirs,
            _ => &[],
        }
    }

    /// Takes the freshly read (and expanded) repository index. Returns
    /// whether the layout the index is written in changed: a full index
    /// converted to a sparse one, or a sparse index expanded because the
    /// sparse index is off. git writes the index back after such a
    /// conversion even when no entry changed (`status` does).
    pub fn after_read(&mut self, index: &mut Index) -> bool {
        let origin = index.sparse_origin().cloned();
        index.set_sparse_origin(None);
        let Some((settings, odb)) = &self.settings else {
            return false;
        };
        let Some(cone) = &settings.cone else {
            let expanded = origin.is_some();
            if expanded {
                self.event(SparseEvent::EnsureFull);
            }
            self.sparse = false;
            self.origin = None;
            return expanded;
        };
        let converted = origin.is_none();
        let origin = match origin {
            Some(o) => o,
            None => {
                // A full index converted to a sparse one on reading.
                self.event(SparseEvent::ConvertToSparse);
                match collapse(odb, cone, index, None) {
                    Some(c) => SparseOrigin::of(&c),
                    None => SparseOrigin::of(index),
                }
            }
        };
        // Sparse directories present in the work tree: git expands the
        // index to look at their files.
        let present = !settings.expect_files_outside
            && settings.work_tree.as_ref().is_some_and(|wt| {
                origin.dirs.iter().any(|d| {
                    let d = d.strip_suffix(b"/").unwrap_or(d);
                    std::fs::symlink_metadata(os_path(wt, d)).is_ok_and(|m| m.is_dir())
                })
            });
        if present {
            self.advise_expanded();
            self.event(SparseEvent::EnsureFull);
            self.sparse = false;
            self.origin = None;
        } else {
            self.sparse = true;
            self.origin = Some(origin);
        }
        converted
    }

    /// Records the layout of an index file read with
    /// [`rgit_index::ReadOptions::keep_sparse`], as [`SparseIndex::after_read`]
    /// expects it; call right after reading.
    pub fn before_sparse_read(index: &mut Index) {
        if index.is_sparse_index() {
            index.set_sparse_origin(Some(SparseOrigin::of(index)));
        }
    }

    /// After [`SparseIndex::after_read`] for an index read with
    /// [`rgit_index::ReadOptions::keep_sparse`]: the sparse directory
    /// entries stay in memory only while the index is sparse in git's
    /// sense and none of their directories is present in the work tree;
    /// otherwise the index is expanded with `read` (see [`expand`]) and
    /// `Ok(true)` is returned: the caller then clears the skip-worktree
    /// bit of files present ([`clear_present`]) as for an expanded read.
    ///
    /// # Errors
    /// A tree `read` does not find.
    pub fn after_sparse_read(
        &self,
        index: &mut Index,
        read: &mut dyn FnMut(&ObjectId) -> Option<Vec<u8>>,
    ) -> Result<bool, rgit_index::Error> {
        if !index.is_sparse_index() {
            return Ok(false);
        }
        let present = || {
            let Some(wt) = self.settings().and_then(|st| st.work_tree.as_ref()) else {
                return false;
            };
            index.entries().iter().filter(|e| e.mode.is_dir()).any(|e| {
                let d = e.path().strip_suffix(b"/").unwrap_or(e.path());
                std::fs::symlink_metadata(os_path(wt, d)).is_ok()
            })
        };
        if !index.is_sparse() || !self.sparse || present() {
            expand(index, read)?;
            return Ok(true);
        }
        Ok(false)
    }

    /// git's `ensure_full_index()`: the in-memory index stops being
    /// sparse; it is converted completely when written.
    pub fn ensure_full(&mut self) {
        if self.sparse {
            self.advise_expanded();
            self.event(SparseEvent::EnsureFull);
            self.sparse = false;
            self.origin = None;
        }
    }

    /// Expands (see [`SparseIndex::ensure_full`]) when `path` lies inside
    /// a sparse directory entry of the logically sparse index.
    pub fn expand_for_path(&mut self, path: &[u8]) {
        let inside = self.sparse
            && self
                .origin
                .as_ref()
                .is_some_and(|o| o.dir_containing(path).is_some_and(|d| d.len() < path.len()));
        if inside {
            self.ensure_full();
        }
    }

    /// Expands when a pathspec item may match paths inside a sparse
    /// directory without matching the whole directory: a literal path
    /// below one, or a wildcard pattern whose fixed leading part reaches
    /// into one or that could match below one. An empty pathspec matches
    /// everything and expands.
    pub fn expand_for_pathspec(&mut self, pathspec: &rgit_pathspec::Pathspec) {
        let dirs = self.sparse_dirs();
        if dirs.is_empty() {
            return;
        }
        if !pathspec.items().iter().any(|i| !i.is_exclude())
            || reaches_inside(dirs, pathspec, false)
        {
            self.ensure_full();
        }
    }

    /// For a lookup of `path` in an index read outside the repository's
    /// own read (`:<path>` revisions): reports the expansion when the
    /// index file stored `path` inside a sparse directory entry.
    pub fn note_lookup(&mut self, index: &Index, path: &[u8]) {
        let inside = index
            .sparse_origin()
            .is_some_and(|o| o.dir_containing(path).is_some_and(|d| d.len() < path.len()));
        if !inside || self.noted {
            return;
        }
        self.noted = true;
        self.advise_expanded();
        self.event(SparseEvent::EnsureFull);
    }

    /// Expands when a sparse directory of the logically sparse index
    /// differs from the same directory in `tree` (`None`: the empty tree),
    /// as the patch modes comparing the index with a tree need its files.
    /// `read` reads trees.
    pub fn expand_if_differs<D: AsRef<[u8]>>(
        &mut self,
        index: &Index,
        tree: Option<ObjectId>,
        read: impl FnMut(&ObjectId) -> Option<D>,
    ) {
        self.expand_if_differs_within(index, tree, None, read);
    }

    /// [`SparseIndex::expand_if_differs`] for the sparse directories
    /// `pathspec` (`None`: everything) matches or reaches into, as `reset
    /// <tree> [<pathspec>]` does before replacing those entries.
    pub fn expand_if_differs_within<D: AsRef<[u8]>>(
        &mut self,
        index: &Index,
        tree: Option<ObjectId>,
        pathspec: Option<&rgit_pathspec::Pathspec>,
        mut read: impl FnMut(&ObjectId) -> Option<D>,
    ) {
        let Some(view) = self.sparse_view(index) else {
            return;
        };
        let hash = index.hash_kind();
        let differs = view.entries().iter().filter(|e| e.mode.is_dir()).any(|e| {
            let dir = e.path().strip_suffix(b"/").unwrap_or(e.path());
            let wanted = pathspec.is_none_or(|ps| {
                ps.match_path(dir).is_some()
                    || ps.match_path(e.path()).is_some()
                    || reaches_inside(&[e.path().to_vec()], ps, false)
            });
            wanted && tree.and_then(|t| tree_entry(hash, &mut read, t, dir)) != Some(e.id)
        });
        if differs {
            self.ensure_full();
        }
    }

    /// The index is the result of unpacking trees into the work tree
    /// (`reset --hard`/`--keep`/`--merge`, `checkout`, `read-tree -u`,
    /// `merge`, ...). git's result of unpacking holds sparse directory
    /// entries where the index read had them or where a directory outside
    /// the cone appears. When neither the index read (a sparse index file
    /// listing every directory file by file) nor the result has any, the
    /// result is converted completely when written.
    pub fn unpacked(&mut self) {
        self.unpacked = true;
    }

    /// The index as the logically sparse index has it (sparse directory
    /// entries where git would have them), for `ls-files --sparse`.
    pub fn sparse_view(&self, index: &Index) -> Option<Index> {
        if !self.sparse {
            return None;
        }
        let (settings, odb) = self.settings.as_ref()?;
        let cone = settings.cone.as_ref()?;
        collapse(odb, cone, index, self.origin.as_ref())
    }

    /// The write transform: `index`, about to be written to `path`,
    /// collapsed as described in the module documentation (`None`: write
    /// it as it is). Index files other than the repository's are written
    /// expanded.
    pub fn transform(&self, path: &Path, index: &Index) -> Option<Index> {
        let (settings, odb) = self.settings.as_ref()?;
        // Sparse directory entries kept in memory are expanded where an
        // expanded index would be written as it is.
        let expanded = || index.is_sparse().then(|| expanded_copy(odb, index))?;
        if settings.cwd.join(path) != settings.index {
            return expanded();
        }
        let Some(cone) = settings.cone.as_ref() else {
            return expanded();
        };
        if !self.sparse {
            self.event(SparseEvent::ConvertToSparse);
            return collapse(odb, cone, index, None).or_else(expanded);
        }
        // An index read sparse and kept so in memory is written as it is:
        // nothing is converted, and the cache tree stays as the command
        // left it (invalidated by `add`, for one).
        if index.is_sparse_index() && !self.unpacked {
            return None;
        }
        let origin = self.origin.as_ref();
        if self.unpacked
            && origin.is_none_or(|o| o.dirs.is_empty())
            && layout(odb, cone, index, origin).is_some_and(|kept| !kept.is_sparse())
        {
            self.event(SparseEvent::ConvertToSparse);
            return collapse(odb, cone, index, None).or_else(expanded);
        }
        collapse(odb, cone, index, origin).or_else(expanded)
    }
}

/// Replaces the sparse directory entries of `index` (read with
/// [`rgit_index::ReadOptions::keep_sparse`]) by the files of their trees,
/// read with `read`, as an expanding read would have. Unlike
/// [`SparseIndex::ensure_full`] this is invisible: whether the index is
/// sparse in git's sense does not change.
///
/// # Errors
/// A tree `read` does not find.
pub fn expand(
    index: &mut Index,
    read: &mut dyn FnMut(&ObjectId) -> Option<Vec<u8>>,
) -> Result<(), rgit_index::Error> {
    if !index.is_sparse_index() {
        return Ok(());
    }
    index.expand_sparse(read)?;
    index.set_sparse_origin(None);
    Ok(())
}

/// Replaces the sparse directory entries of `index` that `pathspec` matches
/// or may match inside by the files of their trees (see [`expand`]); the
/// others stay. A pathspec without positive items, with exclusions or
/// case-insensitive items expands all of them.
///
/// # Errors
/// A tree `read` does not find.
pub fn expand_matching(
    index: &mut Index,
    pathspec: &rgit_pathspec::Pathspec,
    read: &mut dyn FnMut(&ObjectId) -> Option<Vec<u8>>,
) -> Result<(), rgit_index::Error> {
    if !index.is_sparse_index() {
        return Ok(());
    }
    let everything = !pathspec.items().iter().any(|i| !i.is_exclude())
        || pathspec
            .items()
            .iter()
            .any(|i| i.is_exclude() || i.magic().contains(rgit_pathspec::Magic::ICASE));
    if everything {
        return expand(index, read);
    }
    let which = |dir: &[u8]| {
        let bare = dir.strip_suffix(b"/").unwrap_or(dir);
        pathspec.match_path(bare).is_some()
            || pathspec.match_path(dir).is_some()
            || reaches_inside(&[dir.to_vec()], pathspec, false)
    };
    index.expand_sparse_where(read, &which)?;
    index.set_sparse_origin(None);
    Ok(())
}

/// Whether every sparse directory entry of `index` names the tree `tree`
/// (`None`: the empty tree) has at its path: comparing `index` with
/// `tree` can then skip those directories; otherwise expand first.
pub fn same_as_tree<D: AsRef<[u8]>>(
    index: &Index,
    tree: Option<ObjectId>,
    mut read: impl FnMut(&ObjectId) -> Option<D>,
) -> bool {
    if !index.is_sparse() {
        return true;
    }
    let hash = index.hash_kind();
    !index.entries().iter().filter(|e| e.mode.is_dir()).any(|e| {
        let dir = e.path().strip_suffix(b"/").unwrap_or(e.path());
        tree.and_then(|t| tree_entry(hash, &mut read, t, dir)) != Some(e.id)
    })
}

/// Whether `pathspec` may match paths inside a sparse directory entry of
/// `index` without matching the whole directory (see
/// [`SparseIndex::expand_for_pathspec`]; an empty pathspec matches whole
/// directories). With `fold` (`core.ignoreCase`) names compare without
/// regard to case.
pub fn pathspec_reaches_inside(
    index: &Index,
    pathspec: &rgit_pathspec::Pathspec,
    fold: bool,
) -> bool {
    if !index.is_sparse() {
        return false;
    }
    // Excluded paths and case-folded literals: decided file by file.
    if pathspec
        .items()
        .iter()
        .any(|i| i.is_exclude() || (!fold && i.magic().contains(rgit_pathspec::Magic::ICASE)))
    {
        return true;
    }
    let dirs: Vec<Vec<u8>> = index
        .entries()
        .iter()
        .filter(|e| e.mode.is_dir())
        .map(|e| e.path().to_vec())
        .collect();
    reaches_inside(&dirs, pathspec, fold)
}

/// [`pathspec_reaches_inside`] where a literal path below a sparse
/// directory does not count (git finds nothing known to it there, as
/// `add` and `restore` report).
pub fn wildcards_reach_inside(
    index: &Index,
    pathspec: &rgit_pathspec::Pathspec,
    fold: bool,
) -> bool {
    if !index.is_sparse() {
        return false;
    }
    if pathspec
        .items()
        .iter()
        .any(|i| i.is_exclude() || (!fold && i.magic().contains(rgit_pathspec::Magic::ICASE)))
    {
        return true;
    }
    let dirs: Vec<Vec<u8>> = index
        .entries()
        .iter()
        .filter(|e| e.mode.is_dir())
        .map(|e| e.path().to_vec())
        .collect();
    reaches_inside_with(&dirs, pathspec, fold, false)
}

/// The object at `path` below `tree`.
fn tree_entry<D: AsRef<[u8]>>(
    hash: HashKind,
    read: &mut impl FnMut(&ObjectId) -> Option<D>,
    tree: ObjectId,
    path: &[u8],
) -> Option<ObjectId> {
    let mut cur = tree;
    for comp in path.split(|&b| b == b'/') {
        let data = read(&cur)?;
        let entry = rgit_object::TreeIter::new(hash, data.as_ref())
            .filter_map(Result::ok)
            .find(|e| e.name == comp)?;
        cur = entry.oid;
    }
    Some(cur)
}

/// A tree reader for [`IndexIo::tree_reader`] reading from `odb`.
pub fn tree_reader(odb: &ObjectDatabase) -> impl Fn(&Path, &ObjectId) -> Option<Vec<u8>> + '_ {
    move |_, id| match odb.read(id) {
        Ok(Some(raw)) if raw.kind == ObjectKind::Tree => Some(raw.data),
        _ => None,
    }
}

/// What reading and writing an index file needs beyond the file: the
/// tree reader expanding sparse directory entries, the [`SparseIndex`]
/// collapsing the repository's index when written, and an observer told
/// the path of every index file written. All borrowed for one operation.
#[derive(Default, Clone, Copy)]
pub struct IndexIo<'a> {
    tree_reader: Option<&'a rgit_index::ScopedTreeReader<'a>>,
    sparse: Option<&'a SparseIndex>,
    observer: Option<&'a dyn Fn(&Path)>,
}

impl std::fmt::Debug for IndexIo<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IndexIo")
            .field("tree_reader", &self.tree_reader.is_some())
            .field("sparse", &self.sparse)
            .field("observer", &self.observer.is_some())
            .finish()
    }
}

impl<'a> IndexIo<'a> {
    /// Plain reads and writes.
    pub fn new() -> IndexIo<'a> {
        IndexIo::default()
    }

    /// Expand sparse directory entries with `read` when reading (unless
    /// [`rgit_index::ReadOptions::keep_sparse`]).
    #[must_use]
    pub fn tree_reader(mut self, read: &'a rgit_index::ScopedTreeReader<'a>) -> IndexIo<'a> {
        self.tree_reader = Some(read);
        self
    }

    /// Collapse with [`SparseIndex::transform`] when writing.
    #[must_use]
    pub fn sparse(mut self, sparse: &'a SparseIndex) -> IndexIo<'a> {
        self.sparse = Some(sparse);
        self
    }

    /// Tell `f` the path of every index file written (see also
    /// [`IndexIo::notify_written`]).
    #[must_use]
    pub fn observer(mut self, f: &'a dyn Fn(&Path)) -> IndexIo<'a> {
        self.observer = Some(f);
        self
    }

    fn with_hooks<T>(&self, f: impl FnOnce(&rgit_index::IndexHooks<'_>) -> T) -> T {
        let sparse = self.sparse;
        let transform = move |path: &Path, index: &Index| sparse?.transform(path, index);
        let hooks = rgit_index::IndexHooks {
            tree_reader: self.tree_reader,
            write_transform: sparse.map(|_| &transform as &rgit_index::ScopedWriteTransform<'_>),
            write_observer: self.observer,
        };
        f(&hooks)
    }

    /// [`Index::read_file_with`] with these hooks.
    ///
    /// # Errors
    /// See [`Index::read_file_with`].
    pub fn read(
        &self,
        path: impl AsRef<Path>,
        kind: HashKind,
        opts: &rgit_index::ReadOptions,
        git_dir: Option<&Path>,
    ) -> Result<Index, rgit_index::Error> {
        self.with_hooks(|hooks| Index::read_file_with(path, kind, opts, git_dir, hooks))
    }

    /// [`Index::write_file_with`] with these hooks.
    ///
    /// # Errors
    /// See [`Index::write_file_with`].
    pub fn write(
        &self,
        index: &Index,
        path: impl AsRef<Path>,
        lock: &rgit_fs::LockOptions,
        opts: &rgit_index::WriteOptions,
    ) -> Result<(), rgit_index::WriteError> {
        self.with_hooks(|hooks| index.write_file_with(path, lock, opts, hooks))
    }

    /// [`Index::write_locked_with`] with these hooks; after committing
    /// the lock, call [`IndexIo::notify_written`].
    ///
    /// # Errors
    /// See [`Index::write_locked_with`].
    pub fn write_locked(
        &self,
        index: &Index,
        file: &mut rgit_fs::LockFile,
        opts: &rgit_index::WriteOptions,
    ) -> std::io::Result<()> {
        self.with_hooks(|hooks| index.write_locked_with(file, opts, hooks))
    }

    /// Tell the observer that the index file at `path` was written.
    pub fn notify_written(&self, path: &Path) {
        if let Some(f) = self.observer {
            f(path);
        }
    }
}

/// Watches the index file of a repository for the `post-index-change`
/// hook (githooks(5)): what changed besides the entries is recorded
/// ([`IndexWatch::changes`]), and [`IndexWatch::written`] says, for an
/// index file just written, whether it is the watched one and with which
/// arguments the hook runs.
#[derive(Debug, Clone)]
pub struct IndexWatch {
    index: PathBuf,
    cwd: PathBuf,
    workdir: std::cell::Cell<bool>,
    skip_worktree: std::cell::Cell<bool>,
}

/// What a write of the index changed besides its entries
/// ([`IndexWatch::changes`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexChange {
    /// Files in the work tree were updated.
    Workdir,
    /// Skip-worktree bits changed.
    SkipWorktree,
}

impl IndexWatch {
    /// Watch the index file `index`; relative paths (also those given to
    /// [`IndexWatch::written`]) are relative to `cwd` (absolute).
    pub fn new(cwd: &Path, index: &Path) -> IndexWatch {
        IndexWatch {
            index: rgit_repo::path::normalize(&cwd.join(index)),
            cwd: cwd.to_path_buf(),
            workdir: std::cell::Cell::new(false),
            skip_worktree: std::cell::Cell::new(false),
        }
    }

    /// The next write of the watched index also changed `what`.
    pub fn changes(&self, what: IndexChange) {
        match what {
            IndexChange::Workdir => self.workdir.set(true),
            IndexChange::SkipWorktree => self.skip_worktree.set(true),
        }
    }

    /// The index file at `path` was written: when it is the watched one,
    /// the arguments of `post-index-change` (`<updated-workdir>
    /// <updated-skipworktree>`, `"1"`/`"0"`), and the recorded changes
    /// start over.
    pub fn written(&self, path: &Path) -> Option<[&'static str; 2]> {
        if rgit_repo::path::normalize(&self.cwd.join(path)) != self.index {
            return None;
        }
        let flag = |b: bool| if b { "1" } else { "0" };
        Some([flag(self.workdir.take()), flag(self.skip_worktree.take())])
    }
}

fn reaches_inside(dirs: &[Vec<u8>], pathspec: &rgit_pathspec::Pathspec, fold: bool) -> bool {
    reaches_inside_with(dirs, pathspec, fold, true)
}

fn reaches_inside_with(
    dirs: &[Vec<u8>],
    pathspec: &rgit_pathspec::Pathspec,
    fold: bool,
    literals: bool,
) -> bool {
    let items: Vec<_> = pathspec
        .items()
        .iter()
        .filter(|i| !i.is_exclude())
        .collect();
    items.iter().any(|item| {
        let pat = item.pattern();
        let fixed = &pat[..item.nowildcard_len().min(pat.len())];
        let wild = fixed.len() < pat.len();
        let flags = if fold || item.magic().contains(rgit_pathspec::Magic::ICASE) {
            rgit_pathspec::wildmatch::WildmatchFlags::CASEFOLD
        } else {
            rgit_pathspec::wildmatch::WildmatchFlags::NONE
        };
        dirs.iter().any(|d| {
            let starts = |a: &[u8], b: &[u8]| {
                if fold {
                    a.len() >= b.len() && a[..b.len()].eq_ignore_ascii_case(b)
                } else {
                    a.starts_with(b)
                }
            };
            if !wild {
                // A literal path below the directory.
                return literals && starts(fixed, d) && fixed.len() > d.len();
            }
            if !starts(fixed, d) && !starts(d, fixed) {
                return false;
            }
            // The pattern may reach into the directory: fine when it
            // matches the directory itself as a whole.
            let dir = d.strip_suffix(b"/").unwrap_or(d);
            !(rgit_pathspec::wildmatch::wildmatch(pat, d, flags)
                || rgit_pathspec::wildmatch::wildmatch(pat, dir, flags))
        })
    })
}

/// `index` with its sparse directory entries expanded (`None` when a tree
/// is missing).
fn expanded_copy(odb: &ObjectDatabase, index: &Index) -> Option<Index> {
    let mut copy = index.clone();
    let mut read = |id: &ObjectId| match odb.read(id) {
        Ok(Some(raw)) if raw.kind == ObjectKind::Tree => Some(raw.data),
        _ => None,
    };
    copy.expand_sparse(&mut read).ok()?;
    copy.set_sparse_origin(None);
    Some(copy)
}

/// `index` with the cache tree brought up to date and directories outside
/// the cone collapsed, keeping those `origin` lists file by file. `None`
/// when no cache tree can be computed (conflicts).
fn collapse(
    odb: &ObjectDatabase,
    cone: &Sparse,
    index: &Index,
    origin: Option<&SparseOrigin>,
) -> Option<Index> {
    let collapsed = layout(odb, cone, index, origin)?;
    // The trees of sparse directory entries are written (git leaves the
    // other trees of the cache tree unwritten).
    for e in collapsed.entries().iter().filter(|e| e.mode.is_dir()) {
        // A sparse directory entry the index already had names a tree
        // that is there (and need not be looked up in the pack indexes).
        if index
            .get(e.path(), rgit_index::Stage::MERGED)
            .is_some_and(|k| k.mode.is_dir() && k.id == e.id)
        {
            continue;
        }
        if matches!(odb.header(&e.id), Ok(Some(_))) {
            continue;
        }
        let dir = e.path().strip_suffix(b"/").unwrap_or(e.path());
        let below: Vec<&rgit_index::Entry> = index.entries()[index.dir_range(dir)].iter().collect();
        if matches!(below.as_slice(), [d] if d.mode.is_dir()) {
            // Kept from the index as read: its tree is not ours to write.
            continue;
        }
        let name = dir.rsplit(|&b| b == b'/').next().unwrap_or(dir);
        build(odb, &below, e.path().len(), name, true, None)?;
    }
    Some(collapsed)
}

/// `index` with the cache tree brought up to date and directories outside
/// the cone collapsed, keeping those `origin` lists file by file; no trees
/// are written. `None` with conflicts.
fn layout(
    odb: &ObjectDatabase,
    cone: &Sparse,
    index: &Index,
    origin: Option<&SparseOrigin>,
) -> Option<Index> {
    let tree = build_cache_tree(odb, index)?;
    let outside = |d: &[u8]| cone.dir_match(d) == Some(DirMatch::Excluded);
    let keep = |d: &[u8]| origin.is_some_and(|o| o.has_file_below(d));
    Some(index.collapse_sparse_with(
        &tree,
        &CollapseRules {
            outside: &outside,
            keep: &keep,
        },
    ))
}

/// The cache tree for `index` with its trees written, as git's expansion
/// of a sparse index (`ensure_full_index`) leaves the object database: an
/// index whose cache tree names trees not written yet (`add` leaves it so)
/// has them afterwards. `None` with unmerged entries or when a tree cannot
/// be written.
pub fn write_cache_tree(odb: &ObjectDatabase, index: &Index) -> Option<CacheTree> {
    if index.has_conflicts() {
        return None;
    }
    let entries: Vec<&rgit_index::Entry> = index.entries().iter().collect();
    let (_, root) = build(odb, &entries, 0, b"", true, None)?;
    Some(CacheTree { root })
}

/// The cache tree for `index`, with the ids of the trees it would write
/// (none are written; objects the index names need not exist). A directory holding intent-to-add
/// entries gets an invalid node. `None` with unmerged entries.
fn build_cache_tree(odb: &ObjectDatabase, index: &Index) -> Option<CacheTree> {
    if index.has_conflicts() {
        return None;
    }
    let entries: Vec<&rgit_index::Entry> = index.entries().iter().collect();
    let (_, root) = build(
        odb,
        &entries,
        0,
        b"",
        false,
        index.cache_tree().map(|t| &t.root),
    )?;
    Some(CacheTree { root })
}

/// Whether `node` and everything below it is valid.
fn all_valid(node: &TreeNode) -> bool {
    node.is_valid() && node.children.iter().all(all_valid)
}

/// The tree (and cache tree node) of `entries`, whose paths share the
/// first `strip` bytes; with `write` the trees are written to `odb`.
/// Without `write`, a valid node of `cached` (the cache tree node of the
/// same directory) that covers exactly these entries is taken as it is.
fn build(
    odb: &ObjectDatabase,
    entries: &[&rgit_index::Entry],
    strip: usize,
    name: &[u8],
    write: bool,
    cached: Option<&TreeNode>,
) -> Option<(ObjectId, TreeNode)> {
    if let Some(n) = cached.filter(|n| {
        !write
            && n.entry_count() == u32::try_from(entries.len()).ok()
            && all_valid(n)
            && entries
                .iter()
                .all(|e| !e.mode.is_dir() && !e.flags.intent_to_add)
    }) {
        return Some((*n.id()?, n.clone()));
    }
    let mut tree = Tree::new();
    let mut children = Vec::new();
    let mut ita = false;
    let mut i = 0;
    while i < entries.len() {
        let rest = &entries[i].path()[strip..];
        match rest.iter().position(|&c| c == b'/') {
            Some(slash) if slash + 1 < rest.len() => {
                let dir = &rest[..=slash];
                let mut j = i + 1;
                while j < entries.len() && entries[j].path()[strip..].starts_with(dir) {
                    j += 1;
                }
                let (id, node) = build(
                    odb,
                    &entries[i..j],
                    strip + slash + 1,
                    &rest[..slash],
                    write,
                    cached.and_then(|n| n.child(&rest[..slash])),
                )?;
                children.push(node);
                tree.entries.push(TreeEntry::new(
                    EntryMode::from_octal(b"40000")?,
                    &rest[..slash],
                    id,
                ));
                i = j;
            }
            _ => {
                let e = entries[i];
                if e.flags.intent_to_add {
                    ita = true;
                } else {
                    let (name, mode) = if e.mode.is_dir() {
                        // A sparse directory entry: a cache tree leaf
                        // covering this one entry.
                        let dir = rest.strip_suffix(b"/").unwrap_or(rest);
                        children.push(TreeNode::new_valid(dir.to_vec(), 1, e.id));
                        (dir, b"40000".to_vec())
                    } else {
                        (rest, format!("{:o}", e.mode.0).into_bytes())
                    };
                    tree.entries
                        .push(TreeEntry::new(EntryMode::from_octal(&mode)?, name, e.id));
                }
                i += 1;
            }
        }
    }
    tree.entries.sort_by(TreeEntry::cmp_tree_order);
    let data = tree.serialize();
    let id = if write {
        odb.write(ObjectKind::Tree, &data).ok()?
    } else {
        rgit_hash::hash_object(odb.hash_kind(), "tree", &data).ok()?
    };
    children.sort_by(|a, b| a.name.len().cmp(&b.name.len()).then(a.name.cmp(&b.name)));
    let count = u32::try_from(entries.len()).unwrap_or(u32::MAX);
    let mut node = if ita {
        TreeNode::new_invalid(name.to_vec())
    } else {
        TreeNode::new_valid(name.to_vec(), count, id)
    };
    node.children = children;
    Some((id, node))
}

fn os_path(root: &Path, rel: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        root.join(std::ffi::OsStr::from_bytes(rel))
    }
    #[cfg(not(unix))]
    {
        root.join(rgit_fs::path::path_from_bytes(rel))
    }
}
