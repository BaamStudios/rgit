// SPDX-License-Identifier: MIT
//! The sparse index (Documentation/technical/sparse-index.adoc,
//! gitformat-index(5) "Sparse Directory Entries", config/index.adoc
//! `index.sparse`, git-sparse-checkout(1) `--sparse-index`).
//!
//! The state and the collapsing live in [`rgit_porcelain::sparse`]
//! ([`SparseIndex`]); this module keeps the command's one instance (for
//! the repository the command opened first) and prints what it reports.
//!
//! On disk, a directory outside a cone-mode sparse checkout is stored as
//! one sparse directory entry. [`Repo::read_index`] expands sparse
//! directory entries from their trees (rgit-index, with the tree reader
//! registered by [`install_reader`]); writing the repository's index
//! collapses directories again (the write transform set up by
//! [`install`]). rgit-index keeps no such state: the command line reads
//! and writes index files through [`read_file`], [`read_file_in`],
//! [`write_file`] and [`write_locked`], which pass these hooks (and the
//! `post-index-change` observer of [`crate::hooks`]) along.
//!
//! The commands git keeps sparse in memory on their hot paths (`status`,
//! `diff`, `add`, `commit`, `reset`, `checkout`/`switch` through
//! rgit-unpack) read with [`Repo::read_index_sparse`] instead: the sparse
//! directory entries stay in the in-memory index (mode `040000`, path
//! with trailing `/`, the tree, skip-worktree), so their work is
//! O(populated). Their comparisons skip a tree's directory where the index
//! has a sparse directory entry holding the same tree ([`expand_unless_same`]
//! checks that first); everything else falls back to [`expand`], which
//! expands the index in memory exactly as `read_index` would have, without
//! changing git's notion below. Writing a physically sparse index needs no
//! expansion: the cache tree is computed with the sparse directory
//! entries as leaves.
//!
//! git distinguishes a "sparse" from an "expanded" in-memory index, and
//! that difference is visible: which directories a written index keeps
//! file by file, `status` saying "You are in a sparse checkout." without a
//! percentage, `ls-files --sparse`, and the trace2 regions
//! `index/ensure_full_index` and `index/convert_to_sparse`. This module
//! keeps that state for the repository's index (independent of the
//! in-memory form above: the regions say where git expands or converts):
//!
//! - An index read from a sparse file stays logically sparse; directories
//!   the file listed file by file stay so when it is written again, new
//!   directories outside the cone are collapsed. The exception is the
//!   result of unpacking trees into the work tree ([`unpacked`]) from a
//!   file without any sparse directory entry: when the result has none
//!   either, it is converted completely.
//! - A full index read while the sparse index is on is converted (region
//!   `convert_to_sparse`) and then treated as above.
//! - [`ensure_full`] marks the index expanded (region `ensure_full_index`),
//!   as git does for the operations that need every file entry (callers:
//!   paths inside sparse directories, see [`expand_for_path`] and
//!   [`expand_for_pathspec`]); an expanded index is converted completely
//!   when written (region `convert_to_sparse`).
//! - A sparse file read with the sparse index off is expanded and written
//!   in full.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rgit_hash::ObjectId;
use rgit_index::Index;
use rgit_object::ObjectKind;
use rgit_odb::ObjectDatabase;
use rgit_porcelain::sparse::{IndexIo, SparseEvent, SparseIndex, SparseSettings};
use rgit_worktree::sparse::Sparse;

pub use rgit_porcelain::sparse::write_cache_tree;

use crate::Die;
use crate::repository::Repo;

/// What the command does with the [`SparseEvent`]s: trace2 regions, and
/// `advice.sparseIndexExpanded` through `advisor`.
fn events(advisor: Option<rgit_messages::Advisor>) -> Box<dyn Fn(SparseEvent)> {
    Box::new(move |e| match e.region() {
        Some(label) => {
            rgit_trace::trace2::region_enter("index", label, None, true);
            rgit_trace::trace2::region_leave();
        }
        None => {
            if let Some(advisor) = &advisor {
                let _ = advisor.advise(
                    rgit_messages::Advice::SparseIndexExpanded,
                    crate::messages::sparse_checkout::SPARSE_INDEX_EXPANDED_HINT,
                );
            }
        }
    })
}

fn unconfigured() -> SparseIndex {
    let mut s = SparseIndex::default();
    s.set_events(events(None));
    s
}

thread_local! {
    /// The sparse-index state of the repository the command opened first
    /// ([`install`]).
    static STATE: RefCell<SparseIndex> = RefCell::new(unconfigured());
}

/// `GIT_TEST_SPARSE_INDEX`, the test suite's switch for the sparse index.
pub fn test_env() -> Option<bool> {
    rgit_porcelain::sparse::test_setting(&rgit_config::SystemEnv::default())
}

/// `index.sparse` (overridden by `GIT_TEST_SPARSE_INDEX`).
pub fn configured(config: &rgit_config::ConfigSet) -> bool {
    rgit_porcelain::sparse::index_configured(config, test_env())
}

thread_local! {
    /// Reads trees to expand sparse indexes ([`install_reader`]).
    static TREE_READER: RefCell<Option<Box<rgit_index::TreeReader>>> = const { RefCell::new(None) };
}

/// Run `f` with what the command line reads and writes index files with:
/// the tree reader of [`install_reader`], the sparse index of
/// [`install`] and the `post-index-change` observer
/// ([`crate::hooks::index_written`]).
fn with_io<T>(f: impl FnOnce(&IndexIo<'_>) -> T) -> T {
    TREE_READER.with(|reader| {
        let reader = reader.borrow();
        STATE.with(|state| {
            let state = state.borrow();
            let mut io = IndexIo::new()
                .sparse(&state)
                .observer(&crate::hooks::index_written);
            if let Some(r) = reader.as_deref() {
                io = io.tree_reader(r);
            }
            f(&io)
        })
    })
}

/// [`Index::read_file`] with the hooks of the command line (a sparse index
/// is expanded unless `opts.keep_sparse`).
pub fn read_file(
    path: impl AsRef<Path>,
    kind: rgit_hash::HashKind,
    opts: &rgit_index::ReadOptions,
) -> Result<Index, rgit_index::Error> {
    read_file_in(path, kind, opts, None)
}

/// [`Index::read_file_in`] with the hooks of the command line.
pub fn read_file_in(
    path: impl AsRef<Path>,
    kind: rgit_hash::HashKind,
    opts: &rgit_index::ReadOptions,
    git_dir: Option<&Path>,
) -> Result<Index, rgit_index::Error> {
    if let Ok(meta) = std::fs::metadata(path.as_ref()) {
        crate::reading_index(meta.len());
    }
    with_io(|io| io.read(path, kind, opts, git_dir))
}

/// Whether `path` lies inside a sparse directory entry of `index` (read
/// with `keep_sparse` and passed through [`before_sparse_read`]); the
/// directory's own name (with its slash) is not a path of the index.
pub fn inside_sparse_dir(index: &Index, path: &[u8]) -> bool {
    index
        .sparse_origin()
        .is_some_and(|o| o.dir_containing(path).is_some())
}

/// Reads the index file for looking `path` up: a sparse index stays sparse
/// unless `path` lies inside a sparse directory (then it is expanded, and
/// the expansion is reported as git's is, see [`note_lookup`]).
pub fn read_file_for(
    file: &Path,
    kind: rgit_hash::HashKind,
    path: &[u8],
) -> Result<Index, rgit_index::Error> {
    let opts = rgit_index::ReadOptions {
        keep_sparse: true,
        ..rgit_index::ReadOptions::default()
    };
    let mut index = read_file(file, kind, &opts)?;
    before_sparse_read(&mut index);
    if inside_sparse_dir(&index, path) {
        index = read_file(file, kind, &rgit_index::ReadOptions::default())?;
    }
    note_lookup(&index, path);
    Ok(index)
}

/// [`Index::write_file`] with the hooks of the command line (collapsing
/// the repository's sparse index, running `post-index-change`).
pub fn write_file(
    index: &Index,
    path: impl AsRef<Path>,
    lock: &rgit_fs::LockOptions,
    opts: &rgit_index::WriteOptions,
) -> Result<(), rgit_index::WriteError> {
    with_io(|io| io.write(index, path, lock, opts))
}

/// [`Index::write_locked`] with the hooks of the command line.
pub fn write_locked(
    index: &Index,
    file: &mut rgit_fs::LockFile,
    opts: &rgit_index::WriteOptions,
) -> std::io::Result<()> {
    with_io(|io| io.write_locked(index, file, opts))
}

/// [`write_locked`] that also returns the index the file holds when it is
/// not `index` itself (the write transform changed it).
pub fn write_locked_transformed(
    index: &Index,
    file: &mut rgit_fs::LockFile,
    opts: &rgit_index::WriteOptions,
) -> std::io::Result<Option<Index>> {
    with_io(|io| io.write_locked_transformed(index, file, opts))
}

/// Tell the `post-index-change` observer that the index file at `path`
/// was written (after committing a lock filled by [`write_locked`]).
pub fn notify_written(path: &Path) {
    with_io(|io| io.notify_written(path));
}

/// Registers the tree reader expanding sparse indexes when they are read,
/// for the first repository the process sets up.
pub fn install_reader(setup: &rgit_repo::Setup) {
    if TREE_READER.with(|r| r.borrow().is_some()) {
        return;
    }
    let objects = crate::odb_env::objects_dir(&setup.cwd.join(&setup.common_dir));
    let hash = setup.format.object_format;
    let odb: std::cell::OnceCell<ObjectDatabase> = std::cell::OnceCell::new();
    // Indexes of other repositories (submodules) next to their objects.
    let others: RefCell<Vec<(PathBuf, ObjectDatabase)>> = RefCell::new(Vec::new());
    let read = |db: &ObjectDatabase, id: &ObjectId| match db.read(id) {
        Ok(Some(raw)) if raw.kind == ObjectKind::Tree => Some(raw.data),
        _ => None,
    };
    let reader: Box<rgit_index::TreeReader> = Box::new(move |index: &Path, id: &ObjectId| {
        let main = odb.get_or_init(|| {
            crate::odb_env::open_with_packs(&objects, hash, rgit_odb::LooseOptions::default())
        });
        if let Some(data) = read(main, id) {
            return Some(data);
        }
        let dir = index.parent()?.join("objects");
        if !dir.is_dir() || dir == objects {
            return None;
        }
        let mut others = others.borrow_mut();
        if !others.iter().any(|(d, _)| *d == dir) {
            let db = crate::odb_env::open_with_packs(&dir, hash, rgit_odb::LooseOptions::default());
            others.push((dir.clone(), db));
        }
        let (_, db) = others.iter().find(|(d, _)| *d == dir)?;
        read(db, id)
    });
    TREE_READER.with(|r| *r.borrow_mut() = Some(reader));
}

/// Registers the write transform (collapsing the repository's index) for
/// `repo` and sets up the sparse-index state.
///
/// Opening the same repository again keeps the state of the first opening
/// (a command may open it several times).
pub fn install(repo: &Repo) {
    let index = absolute(&repo.setup.cwd.join(repo.index_path()));
    let same = STATE.with(|s| s.borrow().settings().is_some_and(|st| st.index == index));
    if same {
        return;
    }
    let hash = repo.hash;
    let objects = crate::odb_env::objects_dir(&repo.setup.cwd.join(&repo.setup.common_dir));
    let odb = Arc::new(crate::odb_env::open_with_packs(
        objects,
        hash,
        rgit_odb::LooseOptions::default(),
    ));
    let advisor = crate::global::advisor(&repo.config).ok();
    let work_tree = repo
        .setup
        .work_tree
        .as_ref()
        .map(|w| repo.setup.cwd.join(w));
    let cone = rgit_porcelain::sparse::cone_patterns(
        &repo.config,
        &repo.setup.cwd.join(&repo.setup.git_dir),
        repo.setup.work_tree.is_some(),
        test_env(),
        crate::index_config::split_setting(&repo.config),
        &mut crate::sparse::warn,
    );
    let settings = SparseSettings {
        cwd: repo.setup.cwd.clone(),
        index,
        work_tree,
        cone,
        expect_files_outside: rgit_porcelain::sparse::expect_files_outside(&repo.config),
    };
    let mut state = SparseIndex::new(settings, odb);
    state.set_events(events(advisor));
    STATE.with(|s| *s.borrow_mut() = state);
}

/// Sets the patterns the index is written for after `git sparse-checkout`
/// changed them or `index.sparse` (`None`: write a full index); the next
/// write converts the whole index.
pub fn set_patterns(repo: &Repo, cone: Option<Sparse>) {
    let cone = cone.filter(|_| crate::index_config::split_setting(&repo.config) != Some(true));
    STATE.with(|s| s.borrow_mut().set_patterns(cone));
}

fn absolute(p: &Path) -> PathBuf {
    std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf())
}

/// Whether the repository's in-memory index is sparse (git's notion; see
/// the module documentation).
pub fn is_sparse() -> bool {
    STATE.with(|s| s.borrow().is_sparse())
}

/// The directories the logically sparse index holds as sparse directory
/// entries (with trailing slash); empty when it is not sparse.
pub fn sparse_dirs() -> Vec<Vec<u8>> {
    STATE.with(|s| s.borrow().sparse_dirs().to_vec())
}

/// Called by [`Repo::read_index`] with the freshly read (and expanded)
/// repository index; see [`SparseIndex::after_read`].
pub fn after_read(index: &mut Index) -> bool {
    STATE.with(|s| s.borrow_mut().after_read(index))
}

/// Called by [`Repo::read_index_sparse`] with the index as the file holds
/// it (sparse directory entries kept); see
/// [`SparseIndex::after_sparse_read`].
pub fn after_sparse_read(repo: &Repo, index: &mut Index) -> Result<(), Die> {
    let mut read = |id: &ObjectId| repo.read_tree_data(id).map(|d| d.to_vec());
    let expanded = STATE
        .with(|s| s.borrow().after_sparse_read(index, &mut read))
        .map_err(|e| repo.index_error(&e))?;
    if expanded {
        // What `read_index` does with the expanded files.
        if let Some(wt) = &repo.setup.work_tree {
            let root = repo.setup.cwd.join(wt);
            crate::sparse::clear_present(&repo.config, &root, index);
        }
    }
    Ok(())
}

/// Called by [`Repo::read_index_sparse`] right after reading: records the
/// layout of a sparse index file as [`after_read`] expects it.
pub fn before_sparse_read(index: &mut Index) {
    SparseIndex::before_sparse_read(index);
}

/// Replaces the sparse directory entries of `index` (read with
/// [`Repo::read_index_sparse`]) by the files of their trees, as
/// [`Repo::read_index`] would have read them (see
/// [`rgit_porcelain::sparse::expand`]).
pub fn expand(repo: &Repo, index: &mut Index) -> Result<(), Die> {
    let mut read = |id: &ObjectId| repo.read_tree_data(id).map(|d| d.to_vec());
    // A missing tree fails as the expanding read does.
    rgit_porcelain::sparse::expand(index, &mut read).map_err(|e| repo.index_error(&e))
}

/// Replaces the sparse directory entries of `index` that `pathspec`
/// matches or may match inside by their files (see
/// [`rgit_porcelain::sparse::expand_matching`]).
pub fn expand_matching(
    repo: &Repo,
    index: &mut Index,
    pathspec: &rgit_pathspec::Pathspec,
) -> Result<(), Die> {
    let mut read = |id: &ObjectId| repo.read_tree_data(id).map(|d| d.to_vec());
    rgit_porcelain::sparse::expand_matching(index, pathspec, &mut read)
        .map_err(|e| repo.index_error(&e))
}

/// Replaces the sparse directory entries of `index` for which `which`
/// (given `dir/`) holds by their files.
pub fn expand_where(
    repo: &Repo,
    index: &mut Index,
    which: &dyn Fn(&[u8]) -> bool,
) -> Result<(), Die> {
    let mut read = |id: &ObjectId| repo.read_tree_data(id).map(|d| d.to_vec());
    index
        .expand_sparse_where(&mut read, which)
        .map_err(|e| repo.index_error(&e))?;
    index.set_sparse_origin(None);
    Ok(())
}

/// [`expand`] unless every sparse directory entry of `index` names the
/// tree `tree` (`None`: the empty tree) has at its path: then comparing
/// `index` with `tree` can skip those directories.
pub fn expand_unless_same(
    repo: &Repo,
    index: &mut Index,
    tree: Option<ObjectId>,
) -> Result<(), Die> {
    if !rgit_porcelain::sparse::same_as_tree(index, tree, |id| repo.read_tree_data(id)) {
        expand(repo, index)?;
    }
    Ok(())
}

/// [`expand_for_pathspec`] for an index read with [`Repo::read_index_sparse`]:
/// the logical state expands as git's does, and the sparse directory
/// entries are replaced by their files when `pathspec` may match inside
/// one (or the logical state is expanded now), as the command then needs
/// them.
pub fn expand_for_pathspec_in(
    repo: &Repo,
    index: &mut Index,
    pathspec: &rgit_pathspec::Pathspec,
) -> Result<(), Die> {
    expand_for_pathspec(pathspec);
    if index.is_sparse() && (!is_sparse() || pathspec_reaches_inside(index, pathspec)) {
        expand(repo, index)?;
    }
    Ok(())
}

/// Expands (see [`SparseIndex::ensure_full`]) when `path` lies inside a sparse
/// directory entry of the logically sparse index.
pub fn expand_for_path(path: &[u8]) {
    STATE.with(|s| s.borrow_mut().expand_for_path(path));
}

/// [`expand_for_path`] for an index read with [`Repo::read_index_sparse`]:
/// the sparse directory entries are replaced by their files when `path`
/// lies inside one.
pub fn expand_for_path_in(repo: &Repo, index: &mut Index, path: &[u8]) -> Result<(), Die> {
    expand_for_path(path);
    if index.is_sparse() && !is_sparse() {
        expand(repo, index)?;
    }
    Ok(())
}

/// See [`SparseIndex::ensure_full`]: the command needs every file entry.
pub fn ensure_full() {
    STATE.with(|s| s.borrow_mut().ensure_full());
}

/// See [`SparseIndex::expand_for_pathspec`].
pub fn expand_for_pathspec(pathspec: &rgit_pathspec::Pathspec) {
    STATE.with(|s| s.borrow_mut().expand_for_pathspec(pathspec));
}

/// Whether `pathspec` may match paths inside a sparse directory entry of
/// `index` without matching the whole directory.
pub fn pathspec_reaches_inside(index: &Index, pathspec: &rgit_pathspec::Pathspec) -> bool {
    rgit_porcelain::sparse::pathspec_reaches_inside(index, pathspec, false)
}

/// [`pathspec_reaches_inside`] without counting a literal path below a
/// sparse directory (git does not look there for `add` and `restore`).
pub fn wildcards_reach_inside(index: &Index, pathspec: &rgit_pathspec::Pathspec) -> bool {
    rgit_porcelain::sparse::wildcards_reach_inside(index, pathspec, false)
}

/// [`pathspec_reaches_inside`] for `core.ignoreCase`: names compare without
/// regard to case.
pub fn pathspec_reaches_inside_folded(index: &Index, pathspec: &rgit_pathspec::Pathspec) -> bool {
    rgit_porcelain::sparse::pathspec_reaches_inside(index, pathspec, true)
}

/// For a lookup of `path` in an index read with [`Index::read_file`]
/// outside [`Repo::read_index`] (`:<path>` revisions): expands when the
/// index file stored `path` inside a sparse directory entry.
pub fn note_lookup(index: &Index, path: &[u8]) {
    STATE.with(|s| s.borrow_mut().note_lookup(index, path));
}

/// Expands when a sparse directory of the logically sparse index differs
/// from the same directory in `tree` (`None`: the empty tree).
pub fn expand_if_differs(repo: &Repo, index: &Index, tree: Option<ObjectId>) {
    STATE.with(|s| {
        s.borrow_mut()
            .expand_if_differs(index, tree, |id| repo.read_tree_data(id));
    });
}

/// [`expand_if_differs`] for the sparse directories `pathspec` (`None`:
/// everything) matches or reaches into.
pub fn expand_if_differs_within(
    repo: &Repo,
    index: &Index,
    tree: Option<ObjectId>,
    pathspec: Option<&rgit_pathspec::Pathspec>,
) {
    STATE.with(|s| {
        s.borrow_mut()
            .expand_if_differs_within(index, tree, pathspec, |id| repo.read_tree_data(id));
    });
}

/// Called by the commands unpacking trees into the work tree; see
/// [`SparseIndex::unpacked`].
pub fn unpacked() {
    STATE.with(|s| s.borrow_mut().unpacked());
}

/// The index as the logically sparse index has it (sparse directory
/// entries where git would have them), for `ls-files --sparse`.
pub fn sparse_view(index: &Index) -> Option<Index> {
    STATE.with(|s| s.borrow().sparse_view(index))
}
