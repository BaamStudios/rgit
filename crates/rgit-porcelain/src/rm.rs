// SPDX-License-Identifier: MIT
//! The core of `git rm` (ADR 0005, step 7, #729): which index entries a
//! pathspec removes ([`select`]), the up-to-date check that protects
//! changes ([`check`]), and the removal from the index and the work tree
//! ([`remove_from_index`], [`remove_files`]).
//!
//! Submodules are the caller's: `git rm` moves their git directories away
//! and edits `.gitmodules`, which needs the submodule configuration; the
//! check asks the caller whether a submodule's work tree changed.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use rgit_hash::ObjectId;
use rgit_index::{Index, Stage};
use rgit_object::Tree;
use rgit_pathspec::{MatchKind, Pathspec};
use rgit_worktree::stat::{Checker, Status};

use crate::error::{Error, Result};
pub use crate::messages::RmProblem as Problem;
use crate::sparse::Outside;

#[cfg(unix)]
fn os_path(root: &Path, rel: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    root.join(std::ffi::OsStr::from_bytes(rel))
}

#[cfg(not(unix))]
fn os_path(root: &Path, rel: &[u8]) -> PathBuf {
    root.join(rgit_fs::path::path_from_bytes(rel))
}

fn lossy(p: &[u8]) -> String {
    String::from_utf8_lossy(p).into_owned()
}

/// `ENOENT` or `ENOTDIR`: the path does not exist in the work tree.
fn is_missing(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    )
}

/// The paths [`select`] picked.
#[derive(Debug, Clone, Default)]
pub struct Selection {
    /// The paths to remove, in index order, each once (a sparse
    /// directory entry ends with `/`).
    pub chosen: Vec<Vec<u8>>,
    /// The pathspec items (as given) that matched only paths outside the
    /// sparse checkout: git lists them with the `updateSparsePath`
    /// advice and exits with 1.
    pub outside_sparse: Vec<Vec<u8>>,
}

/// Why [`select`] refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectError {
    /// A pathspec item (as given) names a directory and `-r` is missing
    /// (`not removing '<item>' recursively without -r`).
    NotRecursive(Vec<u8>),
    /// A pathspec item (as given) matched nothing
    /// (`pathspec '<item>' did not match any files`).
    Unmatched(Vec<u8>),
}

impl SelectError {
    /// git's text (after `fatal: `).
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            SelectError::NotRecursive(item) => crate::messages::rm::not_recursive(&lossy(item)),
            SelectError::Unmatched(item) => rgit_pathspec::messages::did_not_match_any_files(item),
        }
    }
}

/// The entries of `index` that `pathspec` removes, as `git rm` picks
/// them: a gitlink also matches as `<path>/`, entries outside the sparse
/// checkout (`outside`) are left alone, and a pathspec that reaches a
/// file through a leading directory needs `recursive`.
///
/// # Errors
/// [`SelectError`]: a directory without `recursive`, an item that
/// matched nothing (unless `ignore_unmatch`).
///
/// # Example
/// ```
/// use rgit_index::{Entry, Index, Mode, Stage};
/// use rgit_pathspec::{ParseOptions, Pathspec};
/// use rgit_porcelain::rm::select;
/// use rgit_porcelain::sparse::Outside;
///
/// let mut index = Index::new(rgit_hash::HashKind::Sha1);
/// let id = rgit_hash::HashKind::Sha1.empty_blob();
/// index.add(Entry::new(b"a.txt".to_vec(), Stage::MERGED, Mode::FILE, id), Default::default())?;
/// let pathspec = Pathspec::parse(&["*.txt"], &ParseOptions::default())?;
/// let picked = select(&index, &pathspec, &Outside::new(None, false), false, false).unwrap();
/// assert_eq!(picked.chosen, vec![b"a.txt".to_vec()]);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub fn select(
    index: &Index,
    pathspec: &Pathspec,
    outside: &Outside,
    recursive: bool,
    ignore_unmatch: bool,
) -> std::result::Result<Selection, SelectError> {
    select_with(
        index,
        pathspec,
        outside,
        recursive,
        ignore_unmatch,
        &mut |_, _| true,
    )
}

/// [`select`] for pathspecs with `attr:` magic: `attr_check(path, spec)`
/// decides whether a path meets an item's attribute requirements (see
/// [`crate::pathspec_attrs::PathspecAttrs::check`]).
///
/// # Errors
/// As [`select`].
///
/// ```
/// use rgit_index::{Entry, Index, Mode, Stage};
/// use rgit_pathspec::{Magic, ParseOptions, Pathspec};
/// use rgit_porcelain::rm::select_with;
/// use rgit_porcelain::sparse::Outside;
///
/// let mut index = Index::new(rgit_hash::HashKind::Sha1);
/// let id = rgit_hash::HashKind::Sha1.empty_blob();
/// for p in [&b"a.txt"[..], b"b.txt"] {
///     index.add(Entry::new(p.to_vec(), Stage::MERGED, Mode::FILE, id), Default::default())?;
/// }
/// let opts = ParseOptions { allowed_magic: Magic::ALL, ..ParseOptions::default() };
/// let pathspec = Pathspec::parse(&[":(attr:foo)*.txt"], &opts)?;
/// // Only a.txt carries the attribute `foo`.
/// let picked = select_with(&index, &pathspec, &Outside::new(None, false), false, false,
///     &mut |path, _| path == b"a.txt").unwrap();
/// assert_eq!(picked.chosen, vec![b"a.txt".to_vec()]);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub fn select_with(
    index: &Index,
    pathspec: &Pathspec,
    outside: &Outside,
    recursive: bool,
    ignore_unmatch: bool,
    attr_check: &mut dyn FnMut(&[u8], &rgit_pathspec::AttrSpec) -> bool,
) -> std::result::Result<Selection, SelectError> {
    let n = pathspec.items().len();
    let mut seen = vec![false; n];
    let mut sparse_seen = vec![false; n];
    let mut one = vec![false; n];
    let mut chosen: Vec<Vec<u8>> = Vec::new();
    for e in index.entries() {
        one.iter_mut().for_each(|s| *s = false);
        let mut kind = pathspec.match_path_with(e.path(), Some(&mut one), attr_check);
        if kind.is_none() && e.mode.is_gitlink() {
            // `submod/` names the submodule itself.
            let mut dir = e.path().to_vec();
            dir.push(b'/');
            kind = pathspec
                .match_path_with(&dir, Some(&mut one), attr_check)
                .map(|_| MatchKind::Exact);
        }
        let Some(kind) = kind else {
            continue;
        };
        if outside.entry(e) {
            for (s, o) in sparse_seen.iter_mut().zip(&one) {
                *s |= *o;
            }
            continue;
        }
        if kind == MatchKind::Recursive && !recursive {
            let item = one
                .iter()
                .position(|s| *s)
                .map(|i| pathspec.items()[i].original().to_vec())
                .unwrap_or_default();
            return Err(SelectError::NotRecursive(item));
        }
        for (s, o) in seen.iter_mut().zip(&one) {
            *s |= *o;
        }
        if chosen.last().map(Vec::as_slice) != Some(e.path()) {
            chosen.push(e.path().to_vec());
        }
    }
    let outside_sparse: Vec<Vec<u8>> = pathspec
        .items()
        .iter()
        .zip(seen.iter().zip(&sparse_seen))
        .filter(|(_, (dense, sparse))| **sparse && !**dense)
        .map(|(item, _)| item.original().to_vec())
        .collect();
    if !ignore_unmatch {
        let any_seen: Vec<bool> = seen
            .iter()
            .zip(&sparse_seen)
            .map(|(a, b)| *a || *b)
            .collect();
        if let Some(item) = pathspec.unmatched(&any_seen).next() {
            return Err(SelectError::Unmatched(item.original().to_vec()));
        }
    }
    Ok(Selection {
        chosen,
        outside_sparse,
    })
}

/// The blobs (and gitlinks) of `tree` by full path, read with `read`
/// (through replace refs, if the caller uses them). Trees that cannot be
/// read count as empty.
pub fn tree_files(
    read: &mut dyn FnMut(&ObjectId) -> Option<Tree>,
    tree: &ObjectId,
) -> HashMap<Vec<u8>, ObjectId> {
    fn walk(
        read: &mut dyn FnMut(&ObjectId) -> Option<Tree>,
        tree: &ObjectId,
        base: &mut Vec<u8>,
        out: &mut HashMap<Vec<u8>, ObjectId>,
    ) {
        let Some(t) = read(tree) else {
            return;
        };
        for e in t.entries {
            let len = base.len();
            base.extend_from_slice(&e.name);
            if e.mode.canonical().is_tree() {
                base.push(b'/');
                walk(read, &e.oid, base, out);
            } else {
                out.insert(base.clone(), e.oid);
            }
            base.truncate(len);
        }
    }
    let mut out = HashMap::new();
    walk(read, tree, &mut Vec::new(), &mut out);
    out
}

/// The blob (or gitlink) of `tree` at `path`, looked up with `read` (a
/// path ending in a directory or not found: `None`). Reads only the trees
/// along the path.
pub fn tree_lookup(
    read: &mut dyn FnMut(&ObjectId) -> Option<Tree>,
    tree: &ObjectId,
    path: &[u8],
) -> Option<ObjectId> {
    let mut cur = *tree;
    let mut parts = path.split(|&b| b == b'/').peekable();
    while let Some(name) = parts.next() {
        let t = read(&cur)?;
        let e = t.entries.into_iter().find(|e| e.name.as_slice() == name)?;
        if parts.peek().is_none() {
            return (!e.mode.canonical().is_tree()).then_some(e.oid);
        }
        if !e.mode.canonical().is_tree() {
            return None;
        }
        cur = e.oid;
    }
    None
}

/// Looks a path up in `HEAD`'s tree.
pub type HeadLookup<'a> = dyn FnMut(&[u8]) -> Option<ObjectId> + 'a;

/// What the up-to-date check compares with.
pub struct CheckContext<'a> {
    /// The top of the work tree.
    pub root: &'a Path,
    /// The blob (or commit of a submodule) `HEAD` has at a path
    /// ([`tree_lookup`] or [`tree_files`]); `None` on an unborn branch.
    pub head: Option<&'a mut HeadLookup<'a>>,
    /// Compares index entries with their files.
    pub checker: &'a Checker,
    /// `--cached`.
    pub cached: bool,
    /// Whether the submodule at `path` (recorded at the commit) has new
    /// commits, modified or untracked content.
    pub submodule_changed: &'a mut dyn FnMut(&[u8], &ObjectId) -> bool,
}

/// The up-to-date check of `git rm` for the `chosen` paths of `index`:
/// for each kind of problem the paths that have it (in git's order,
/// kinds without paths left out). Unmerged paths are not checked, except
/// that a populated submodule must match our side; files already gone
/// from the work tree are not checked.
///
/// # Errors
/// A file that cannot be read (`<path>: <reason>`).
pub fn check(
    cx: &mut CheckContext<'_>,
    index: &Index,
    chosen: &[Vec<u8>],
) -> Result<Vec<(Problem, Vec<String>)>> {
    let mut problems: [(Problem, Vec<String>); 3] = [
        (Problem::Both, Vec::new()),
        (Problem::Staged, Vec::new()),
        (Problem::Local, Vec::new()),
    ];
    for path in chosen {
        let entries = index.entries_for_path(path);
        let Some(e) = entries.iter().find(|e| e.stage() == Stage::MERGED) else {
            let ours = entries
                .iter()
                .find(|e| e.stage() == Stage::OURS)
                .or_else(|| entries.first());
            if let Some(e) = ours.filter(|e| e.mode.is_gitlink()) {
                if !cx.cached && (cx.submodule_changed)(path, &e.id) {
                    problems[2].1.push(lossy(path));
                }
            }
            continue;
        };
        // Nothing is staged for an intent-to-add entry.
        if cx.cached && e.flags.intent_to_add {
            continue;
        }
        // A file or submodule already gone from the work tree (also when
        // a leading directory became a file or a dangling symlink) is
        // removed without checks.
        if let Err(err) = std::fs::symlink_metadata(os_path(cx.root, path)) {
            if is_missing(&err) {
                continue;
            }
        }
        let staged = cx
            .head
            .as_mut()
            .is_some_and(|head| head(path.as_slice()) != Some(e.id));
        let local = if e.mode.is_gitlink() {
            (cx.submodule_changed)(path, &e.id)
        } else {
            match cx
                .checker
                .check(e)
                .map_err(|err| Error::fatal(format!("{}: {err}", lossy(path))))?
            {
                Status::Unchanged | Status::StatOnly | Status::Deleted => false,
                Status::Modified | Status::TypeChanged => true,
            }
        };
        let slot = if staged && local {
            Some(0)
        } else if cx.cached {
            None
        } else if staged {
            Some(1)
        } else if local {
            Some(2)
        } else {
            None
        };
        if let Some(k) = slot {
            problems[k].1.push(lossy(path));
        }
    }
    Ok(problems
        .into_iter()
        .filter(|(_, p)| !p.is_empty())
        .collect())
}

/// Removes the `chosen` paths from `index`: a sparse directory entry
/// with everything below it, a conflict with all its stages (the index
/// records them in its resolve-undo extension for `restore --merge`).
pub fn remove_from_index(index: &mut Index, chosen: &[Vec<u8>]) {
    for p in chosen {
        if p.ends_with(b"/") {
            let range = index.dir_range(p);
            for pos in range.rev() {
                index.remove_at(pos);
            }
            continue;
        }
        index.remove_path(p);
    }
}

/// Removes the files of the `chosen` paths below `root`, and the leading
/// directories that become empty (up to `root`, and not `keep`, the
/// directory the command runs in). Missing files are fine; directories
/// (submodules) are the caller's.
///
/// # Errors
/// The first file that cannot be removed, with the error (git stops
/// there: `git rm: '<path>': <reason>`).
pub fn remove_files(
    root: &Path,
    chosen: &[Vec<u8>],
    keep: Option<&Path>,
) -> std::result::Result<(), (Vec<u8>, std::io::Error)> {
    for p in chosen {
        let full = os_path(root, p);
        let removed = match rgit_fs::remove_file_asking(&full, || p.clone()) {
            Ok(()) => true,
            Err(err) if is_missing(&err) => false,
            Err(_) if std::fs::symlink_metadata(&full).is_ok_and(|m| m.is_dir()) => false,
            Err(err) => return Err((p.clone(), err)),
        };
        if removed {
            let mut dir = full.parent().map(Path::to_path_buf);
            while let Some(d) = dir {
                if d == root
                    || keep
                        .is_some_and(|k| rgit_fs::path::canonicalize(&d).ok().as_deref() == Some(k))
                    || rgit_fs::remove_dir_asking(&d, || shown_dir(root, &d)).is_err()
                {
                    break;
                }
                dir = d.parent().map(Path::to_path_buf);
            }
        }
    }
    Ok(())
}

/// `dir` below `root` as git names it in a question about it.
fn shown_dir(root: &Path, dir: &Path) -> Vec<u8> {
    let rel = dir.strip_prefix(root).unwrap_or(dir);
    rel.to_string_lossy().replace('\\', "/").into_bytes()
}

/// Removes everything inside `dir`, keeping `dir` (a submodule that is
/// the directory the command runs in).
pub fn empty_dir(dir: &Path) {
    let Ok(read) = std::fs::read_dir(dir) else {
        return;
    };
    for e in read.flatten() {
        let path = e.path();
        if e.file_type().is_ok_and(|t| t.is_dir()) {
            let _ = std::fs::remove_dir_all(&path);
        } else {
            let _ = std::fs::remove_file(&path);
        }
    }
}
