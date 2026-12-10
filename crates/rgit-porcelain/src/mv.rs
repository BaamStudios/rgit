// SPDX-License-Identifier: MIT
//! The core of `git mv` (ADR 0005, step 7, #729): checking every move
//! before anything changes ([`plan`]), then renaming in the work tree and
//! the index ([`execute`]), and writing the files that enter the sparse
//! checkout ([`write_entries`]).
//!
//! Behaviour (determined against the reference git, issue #41):
//!
//! - All sources are checked before anything moves. A failed check is
//!   [`MoveError::Bad`] (`<reason>, source=<src>, destination=<dst>`), or
//!   with `keep_going` the source is skipped silently.
//! - A tracked directory moves as a whole (untracked files included); its
//!   index entries are appended to the list of moves and checked after the
//!   given sources. Empty leading directories of a source stay.
//! - With `keep_going`, a failing `rename()` is ignored and the index is
//!   updated as if it had worked.
//! - Index entries keep their object, mode and flags; the cached stat data
//!   is refreshed when the moved file still matches the entry.
//! - Sparse checkouts: without `sparse`, a source outside the sparse
//!   checkout and a destination outside the patterns are refused
//!   ([`Plan::outside_sparse`]). With `sparse`, a skip-worktree source
//!   moving into the checkout gets its file written, and a clean file
//!   moving out of it (cone mode) is removed and marked skip-worktree; a
//!   modified one stays and is reported ([`Done::dirty`]).
//!
//! Submodules are the caller's: a moved gitlink is listed in
//! [`Done::moved_links`] for its `.git` file and `.gitmodules`.

use std::path::{Path, PathBuf};

use rgit_index::{AddOptions, Entry, Index, PathOptions, Stage};
use rgit_odb::ObjectDatabase;
use rgit_progress::callback::Sink;
use rgit_worktree::sparse::Sparse;
use rgit_worktree::stat::{Checker, Status};

use crate::messages::mv as msg;

fn lossy(p: &[u8]) -> String {
    String::from_utf8_lossy(p).into_owned()
}

#[cfg(unix)]
fn os_path(root: &Path, rel: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    root.join(std::ffi::OsStr::from_bytes(rel))
}

#[cfg(not(unix))]
fn os_path(root: &Path, rel: &[u8]) -> PathBuf {
    root.join(rgit_fs::path::path_from_bytes(rel))
}

fn lstat(root: &Path, rel: &[u8]) -> Option<std::fs::Metadata> {
    std::fs::symlink_metadata(os_path(root, rel)).ok()
}

/// `p` without trailing slashes.
#[must_use]
pub fn trim_slashes(p: &[u8]) -> &[u8] {
    let mut p = p;
    while let Some(rest) = p.strip_suffix(b"/") {
        p = rest;
    }
    p
}

fn join(dir: &[u8], name: &[u8]) -> Vec<u8> {
    let dir = trim_slashes(dir);
    let mut out = dir.to_vec();
    if !out.is_empty() {
        out.push(b'/');
    }
    out.extend_from_slice(name);
    out
}

fn basename(p: &[u8]) -> &[u8] {
    p.iter()
        .rposition(|&b| b == b'/')
        .map_or(p, |i| &p[i + 1..])
}

/// `path` lies below directory `dir` (or is `dir` itself).
fn is_within(path: &[u8], dir: &[u8]) -> bool {
    path == dir || (path.len() > dir.len() && path.starts_with(dir) && path[dir.len()] == b'/')
}

/// The options of `git mv`.
#[derive(Debug, Clone, Copy, Default)]
pub struct MoveOptions {
    /// `-f`: overwrite an existing destination file.
    pub force: bool,
    /// `-k`: skip moves that fail their check.
    pub keep_going: bool,
    /// `-n`: check, change nothing.
    pub dry_run: bool,
    /// `-v`: report overwritten destinations.
    pub verbose: bool,
    /// `--sparse`: allow paths outside the sparse checkout.
    pub sparse: bool,
}

/// What a move is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A file or symbolic link given as a source.
    File,
    /// A directory given as a source.
    Dir,
    /// A tracked file below a moved directory.
    Inside,
}

/// One move.
#[derive(Debug, Clone)]
pub struct Move {
    /// The source, relative to the top of the work tree.
    pub src: Vec<u8>,
    /// The destination.
    pub dst: Vec<u8>,
    /// What moves.
    pub kind: Kind,
}

/// What [`plan`] and [`execute`] tell on the way (git prints them).
#[derive(Debug, Clone, Copy)]
pub enum Report<'a> {
    /// A move is checked (`-n`: `Checking rename of '<src>' to '<dst>'`
    /// on standard output).
    Checking(&'a Move),
    /// An existing destination is overwritten (`-v` with `-f`:
    /// `warning: overwriting '<dst>'`).
    Overwriting(&'a [u8]),
    /// A move is made (`-n` or `-v`: `Renaming <src> to <dst>` on
    /// standard output).
    Renaming(&'a Move),
}

/// Why `git mv` stopped.
#[derive(Debug)]
pub enum MoveError {
    /// Several sources and the destination is not a directory.
    NotADirectory(Vec<u8>),
    /// A move failed its check (one of the reasons in
    /// [`crate::messages::mv`]).
    Bad {
        /// The reason.
        what: &'static str,
        /// The source.
        src: Vec<u8>,
        /// The destination.
        dst: Vec<u8>,
    },
    /// A path and one of its leading directories both move.
    BothAndParent {
        /// The path.
        path: Vec<u8>,
        /// Its moving directory.
        parent: Vec<u8>,
    },
    /// The rename in the work tree failed (without `keep_going`).
    Rename {
        /// The source.
        src: Vec<u8>,
        /// The destination.
        dst: Vec<u8>,
        /// Why.
        error: std::io::Error,
    },
    /// The index refused an entry.
    Index(rgit_index::AddError),
}

impl MoveError {
    /// git's text (after `fatal: `).
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            MoveError::NotADirectory(d) => msg::not_a_directory(&lossy(d)),
            MoveError::Bad { what, src, dst } => msg::bad_move(what, &lossy(src), &lossy(dst)),
            MoveError::BothAndParent { path, parent } => {
                msg::both_and_parent(&lossy(path), &lossy(parent))
            }
            MoveError::Rename { src, dst, error } => {
                msg::rename_failed(&lossy(src), &lossy(dst), &rgit_messages::strerror(error))
            }
            MoveError::Index(e) => e.to_string(),
        }
    }
}

impl std::fmt::Display for MoveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for MoveError {}

/// Where `git mv` works.
pub struct Context<'a> {
    /// The top of the work tree.
    pub root: &'a Path,
    /// The sparse checkout patterns, if there is a sparse checkout.
    pub patterns: Option<&'a Sparse>,
    /// `core.ignoreCase`.
    pub ignore_case: bool,
    /// The options.
    pub options: MoveOptions,
    /// The sparse directory entries the index had when it was read
    /// (`dir/`): git looks sources up there, and finds nothing in them.
    pub sparse_dirs: &'a [Vec<u8>],
}

impl Context<'_> {
    fn out_of_patterns(&self, p: &[u8]) -> bool {
        self.patterns.is_some_and(|s| !s.includes(p))
    }

    /// Moving clean files out of the checkout makes them sparse (cone
    /// mode).
    fn cone(&self) -> bool {
        self.patterns.is_some_and(Sparse::is_cone)
    }
}

/// The moves [`plan`] checked.
#[derive(Debug, Clone, Default)]
pub struct Plan {
    /// The moves, given sources first, then the files below moved
    /// directories.
    pub moves: Vec<Move>,
    /// Sources and destinations outside the sparse checkout that were
    /// refused (git lists them with the `updateSparsePath` advice and
    /// exits with 1, or with `keep_going` skips them:
    /// [`Plan::drop_refused`]).
    pub outside_sparse: Vec<Vec<u8>>,
    refused: Vec<usize>,
}

impl Plan {
    /// Leaves out the refused moves (`keep_going`); a directory with a
    /// refused file inside stays as a whole.
    pub fn drop_refused(&mut self) {
        let moves = &self.moves;
        let mut drop: Vec<bool> = vec![false; moves.len()];
        for &r in &self.refused {
            drop[r] = true;
            if moves[r].kind == Kind::Inside {
                for (j, m) in moves.iter().enumerate() {
                    if m.kind == Kind::Dir && is_within(&moves[r].src, &m.src) {
                        drop[j] = true;
                        for (k, n) in moves.iter().enumerate() {
                            if n.kind == Kind::Inside && is_within(&n.src, &m.src) {
                                drop[k] = true;
                            }
                        }
                    }
                }
            }
        }
        let mut k = drop.into_iter();
        self.moves.retain(|_| !k.next().unwrap_or(false));
        self.refused.clear();
    }

    /// A file and one of its leading directories cannot both move.
    ///
    /// # Errors
    /// [`MoveError::BothAndParent`].
    pub fn check_parents(&self) -> Result<(), MoveError> {
        for m in self.moves.iter().filter(|m| m.kind != Kind::Inside) {
            if let Some(parent) = self
                .moves
                .iter()
                .find(|p| p.kind == Kind::Dir && p.src != m.src && is_within(&m.src, &p.src))
            {
                return Err(MoveError::BothAndParent {
                    path: m.src.clone(),
                    parent: parent.src.clone(),
                });
            }
        }
        Ok(())
    }

    /// Whether a submodule moves (then `.gitmodules` changes).
    #[must_use]
    pub fn moves_gitlink(&self, index: &Index) -> bool {
        self.moves.iter().any(|m| {
            index
                .get(&m.src, Stage::MERGED)
                .is_some_and(|e| e.mode.is_gitlink())
        })
    }
}

/// Whether `src` is a directory: in the work tree, or (gone in a sparse
/// checkout) as the leading directory of index entries.
fn source_is_dir(root: &Path, index: &Index, src: &[u8]) -> bool {
    match lstat(root, src) {
        Some(m) => m.is_dir(),
        None => {
            !src.is_empty()
                && index.get(src, Stage::MERGED).is_none()
                && !index.dir_range(src).is_empty()
        }
    }
}

/// Why the leading directories of `dst` cannot take a new file.
fn check_leading(root: &Path, dst: &[u8]) -> Option<&'static str> {
    if dst.ends_with(b"/") {
        return Some(msg::DEST_DIR_MISSING);
    }
    for (i, _) in dst.iter().enumerate().filter(|(_, b)| **b == b'/') {
        match lstat(root, &dst[..i]) {
            None => return Some(msg::DEST_DIR_MISSING),
            Some(m) if m.file_type().is_symlink() => return Some(msg::DEST_BEYOND_SYMLINK),
            Some(m) if !m.is_dir() => return Some(msg::DEST_NOT_DIR),
            Some(_) => {}
        }
    }
    None
}

fn skip_worktree(index: &Index, path: &[u8]) -> bool {
    index
        .get(path, Stage::MERGED)
        .is_some_and(|e| e.flags.skip_worktree)
}

/// Checks the moves of `sources` to `dest` (paths relative to the top of
/// the work tree, sources without trailing slashes; `dest` names a
/// directory when it is one, or is empty, or with several sources).
///
/// # Errors
/// [`MoveError::NotADirectory`], [`MoveError::Bad`] (without
/// `keep_going`).
pub fn plan(
    cx: &Context<'_>,
    index: &Index,
    sources: Vec<Vec<u8>>,
    dest: &[u8],
    report: &mut dyn FnMut(Report<'_>),
) -> Result<Plan, MoveError> {
    let root = cx.root;
    let opts = cx.options;
    let dest_is_dir = dest.is_empty()
        || lstat(root, trim_slashes(dest)).is_some_and(|m| m.is_dir())
        || (lstat(root, trim_slashes(dest)).is_none()
            && !index.dir_range(trim_slashes(dest)).is_empty());
    let many = sources.len() > 1;
    let mut moves: Vec<Move> = Vec::with_capacity(sources.len());
    for src in sources {
        let dst = if dest_is_dir {
            join(dest, basename(&src))
        } else if !many {
            dest.to_vec()
        } else {
            return Err(MoveError::NotADirectory(dest.to_vec()));
        };
        moves.push(Move {
            src,
            dst,
            kind: Kind::File,
        });
    }

    // Check every move; directories add their tracked files at the end.
    // Without `sparse`, paths outside the sparse checkout are refused.
    let mut outside_sparse: Vec<Vec<u8>> = Vec::new();
    let mut refused: Vec<usize> = Vec::new();
    let cone = cx.cone();
    let mut i = 0;
    while i < moves.len() {
        if opts.dry_run {
            report(Report::Checking(&moves[i]));
        }
        let src_out = skip_worktree(index, &moves[i].src) || cx.out_of_patterns(&moves[i].src);
        let dst_out = cx.out_of_patterns(&moves[i].dst);
        if !opts.sparse && !source_is_dir(root, index, &moves[i].src) {
            if src_out {
                outside_sparse.push(moves[i].src.clone());
            }
            if dst_out {
                outside_sparse.push(moves[i].dst.clone());
            }
            if src_out || dst_out {
                refused.push(i);
                i += 1;
                continue;
            }
        }
        let leaving = cone && dst_out && !src_out;
        match check_one(cx, index, &mut moves, i, dst_out, leaving, report) {
            None => i += 1,
            Some(_) if opts.keep_going => {
                moves.remove(i);
            }
            Some(what) => {
                return Err(MoveError::Bad {
                    what,
                    src: moves[i].src.clone(),
                    dst: moves[i].dst.clone(),
                });
            }
        }
    }
    Ok(Plan {
        moves,
        outside_sparse,
        refused,
    })
}

/// Checks `moves[i]`; a directory appends its tracked files to `moves`.
fn check_one(
    cx: &Context<'_>,
    index: &Index,
    moves: &mut Vec<Move>,
    i: usize,
    dst_out: bool,
    leaving: bool,
    report: &mut dyn FnMut(Report<'_>),
) -> Option<&'static str> {
    let root = cx.root;
    let (src, dst, kind) = (moves[i].src.clone(), moves[i].dst.clone(), moves[i].kind);
    if kind != Kind::Inside
        && !cx.options.sparse
        && cx.sparse_dirs.iter().any(|d| {
            let name = d.strip_suffix(b"/").unwrap_or(d);
            src == name || (src.starts_with(d) && src.len() > d.len())
        })
    {
        return Some(msg::NOT_TRACKED);
    }
    let meta = if src.is_empty() {
        None
    } else {
        lstat(root, &src)
    };
    // A skip-worktree file or a sparse directory has no file to look at.
    let is_dir = match &meta {
        Some(m) => m.is_dir(),
        None if src.is_empty() => return Some(msg::BAD_SOURCE),
        None if skip_worktree(index, &src) => false,
        None if source_is_dir(root, index, &src) => true,
        None => return Some(msg::BAD_SOURCE),
    };
    if is_within(&dst, &src) {
        return Some(msg::INTO_ITSELF);
    }
    let gitlink = index
        .get(&src, Stage::MERGED)
        .is_some_and(|e| e.mode.is_gitlink());
    if is_dir && kind == Kind::File && !gitlink {
        let range = index.dir_range(&src);
        if range.is_empty() {
            return Some(msg::DIR_EMPTY);
        }
        let dst = trim_slashes(&dst).to_vec();
        if lstat(root, &dst).is_some() {
            return Some(msg::DIR_DEST_EXISTS);
        }
        let mut inside: Vec<Move> = Vec::new();
        for e in &index.entries()[range] {
            if inside.last().is_some_and(|m| m.src.as_slice() == e.path()) {
                continue;
            }
            inside.push(Move {
                src: e.path().to_vec(),
                dst: [dst.as_slice(), &e.path()[src.len()..]].concat(),
                kind: Kind::Inside,
            });
        }
        moves[i].dst = dst;
        moves[i].kind = Kind::Dir;
        moves.extend(inside);
        return None;
    }
    let entries = index.entries_for_path(&src);
    if entries.is_empty() {
        return Some(msg::NOT_TRACKED);
    }
    if !entries.iter().any(|e| e.stage() == Stage::MERGED) {
        return Some(msg::CONFLICTED);
    }
    let force = cx.options.force;
    match lstat(root, &dst) {
        // With core.ignoreCase a destination that differs from the source
        // only in case is the source itself: the rename changes the case.
        Some(_) if cx.ignore_case && src.eq_ignore_ascii_case(&dst) => {}
        Some(d) => {
            if !force {
                return Some(msg::DEST_EXISTS);
            }
            if d.is_dir() {
                return Some(msg::CANNOT_OVERWRITE);
            }
            if cx.options.verbose {
                report(Report::Overwriting(&dst));
            }
        }
        None if leaving && index.get(&dst, Stage::MERGED).is_some() && !force => {
            return Some(msg::DEST_IN_INDEX);
        }
        None if kind == Kind::File && !dst_out => {
            if let Some(what) = check_leading(root, &dst) {
                return Some(what);
            }
        }
        None => {}
    }
    if moves[..i].iter().any(|m| m.dst == dst) {
        return Some(msg::MULTIPLE_SOURCES);
    }
    None
}

/// What [`execute`] leaves to the caller.
#[derive(Debug, Clone, Default)]
pub struct Done {
    /// Submodules moved (`(src, dst)`): their `.git` file and their path
    /// in `.gitmodules` change.
    pub moved_links: Vec<(Vec<u8>, Vec<u8>)>,
    /// Entries that entered the sparse checkout: their files are written
    /// ([`write_entries`]).
    pub to_write: Vec<Vec<u8>>,
    /// Files moved out of the sparse checkout that stay because they
    /// have local changes (git lists them with the `updateSparsePath`
    /// advice).
    pub dirty: Vec<Vec<u8>>,
}

/// Removes `dir` and the directories below it when they hold no files.
fn remove_empty_dirs(dir: &Path) -> bool {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return false;
    };
    let mut empty = true;
    for e in rd.flatten() {
        if e.file_type().is_ok_and(|t| t.is_dir()) {
            empty &= remove_empty_dirs(&e.path());
        } else {
            empty = false;
        }
    }
    empty && std::fs::remove_dir(dir).is_ok()
}

/// Makes the moves of `plan` in the work tree and in `index` (with
/// `dry_run` only reports them). Invalid destination paths are reported
/// to `sink` (`error: invalid path '<path>'`) and left out.
///
/// # Errors
/// [`MoveError::Rename`] (without `keep_going`; moves before it are
/// made), [`MoveError::Index`].
#[allow(clippy::too_many_lines)]
pub fn execute(
    cx: &Context<'_>,
    plan: &Plan,
    index: &mut Index,
    checker: &Checker,
    paths: PathOptions,
    sink: &Sink,
    report: &mut dyn FnMut(Report<'_>),
) -> Result<Done, MoveError> {
    let root = cx.root;
    let opts = cx.options;
    let cone = cx.cone();
    let mut done = Done::default();
    // Directories moved file by file (out of the sparse checkout, or from
    // a sparse directory without files); their sources are pruned after.
    let mut per_file_dirs: Vec<Vec<u8>> = Vec::new();
    for m in &plan.moves {
        if opts.verbose || opts.dry_run {
            report(Report::Renaming(m));
        }
        if opts.dry_run {
            continue;
        }
        let in_per_file =
            m.kind == Kind::Inside && per_file_dirs.iter().any(|d| is_within(&m.src, d));
        let old_entry = index.get(&m.src, Stage::MERGED).cloned();
        let src_skip = old_entry.as_ref().is_some_and(|e| e.flags.skip_worktree);
        let dst_out = cx.out_of_patterns(&m.dst);
        let src_out = src_skip || cx.out_of_patterns(&m.src);
        // A clean file leaving the sparse checkout is removed instead.
        let leaving = cone && dst_out && !src_out;
        if m.kind == Kind::Dir && (lstat(root, &m.src).is_none() || cone && dst_out) {
            per_file_dirs.push(m.src.clone());
            continue;
        }
        let mut was_dirty = false;
        if m.kind != Kind::Inside || in_per_file {
            let mut skip_rename = m.kind == Kind::File && src_skip || in_per_file && src_skip;
            if leaving && m.kind != Kind::Dir {
                let clean = old_entry.as_ref().is_some_and(|e| {
                    matches!(checker.check(e), Ok(Status::Unchanged | Status::StatOnly))
                });
                if clean {
                    let _ = std::fs::remove_file(os_path(root, &m.src));
                    skip_rename = true;
                } else {
                    was_dirty = true;
                    done.dirty.push(m.dst.clone());
                    let _ = rgit_unpack::create_leading_dirs(root, &m.dst, true);
                }
            }
            if !skip_rename {
                if in_per_file {
                    let _ = rgit_unpack::create_leading_dirs(root, &m.dst, true);
                }
                // With keep_going a failed rename is ignored; the index
                // is updated anyway.
                let renamed = std::fs::rename(os_path(root, &m.src), os_path(root, &m.dst));
                if let (Err(error), false) = (renamed, opts.keep_going) {
                    return Err(MoveError::Rename {
                        src: m.src.clone(),
                        dst: m.dst.clone(),
                        error,
                    });
                }
            }
        }
        if m.kind == Kind::Dir {
            continue;
        }
        let Some(old) = index.remove(&m.src, Stage::MERGED) else {
            continue;
        };
        let new_skip = if src_skip && !dst_out {
            // Entering the sparse checkout: the file is written.
            done.to_write.push(m.dst.clone());
            false
        } else if leaving && (m.kind == Kind::File || in_per_file) {
            !was_dirty
        } else {
            old.flags.skip_worktree
        };
        if old.mode.is_gitlink() {
            done.moved_links.push((m.src.clone(), m.dst.clone()));
        }
        index.remove_path(&m.dst);
        let mut entry = Entry::new(m.dst.clone(), Stage::MERGED, old.mode, old.id);
        entry.flags = old.flags;
        entry.flags.skip_worktree = new_skip;
        entry.stat = old.stat;
        if let Ok(Some(meta)) = checker.lstat(&m.dst) {
            if matches!(
                checker.check_with(&entry, &meta),
                Ok(Status::Unchanged | Status::StatOnly)
            ) {
                checker.refresh(&mut entry, &meta);
            }
        }
        match index.add(
            entry,
            AddOptions {
                paths,
                ok_to_replace: true,
                ..Default::default()
            },
        ) {
            Ok(()) => {}
            Err(rgit_index::AddError::InvalidPath(p)) => {
                sink.error(&msg::invalid_path(&lossy(&p)));
            }
            Err(e) => return Err(MoveError::Index(e)),
        }
    }
    if !opts.dry_run {
        for d in &per_file_dirs {
            remove_empty_dirs(&os_path(root, d));
        }
    }
    Ok(done)
}

/// Writes the files of the index entries at `paths` (stage 0) below
/// `root`, converted by `filter`, and records their stat data in
/// `index`. Failures are reported to `sink`.
pub fn write_entries<F: rgit_unpack::Filter>(
    root: &Path,
    index: &mut Index,
    odb: &ObjectDatabase,
    paths: &[Vec<u8>],
    filter: &F,
    symlinks: bool,
    sink: &Sink,
) {
    for path in paths {
        let Ok(pos) = index.position(path, Stage::MERGED) else {
            continue;
        };
        let entry = index.entries()[pos].clone();
        let Ok(data) = rgit_unpack::read_blob(odb, &entry.id) else {
            continue;
        };
        let data = if entry.mode.is_file() {
            filter.to_worktree(path, &entry.id, data)
        } else {
            data
        };
        match rgit_unpack::write_entry(root, path, &entry, &data, symlinks) {
            Ok(Some(meta)) => {
                if let Some(e) = index.entry_mut(pos) {
                    e.stat = rgit_worktree::stat::stat_at(root, path, &meta);
                }
            }
            Ok(None) => {}
            Err(e) => sink.error(&e.to_string()),
        }
    }
}
