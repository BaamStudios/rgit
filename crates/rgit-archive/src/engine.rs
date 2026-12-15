// SPDX-License-Identifier: MIT
//! Walking the archived tree and writing the entries (`git archive`).
//!
//! Behaviour determined with the reference `git`:
//!
//! - entries come in tree order; a directory entry is written just before
//!   the first file (or submodule) below it that the pathspec selects,
//!   whether or not that file is then dropped by `export-ignore`, so empty
//!   trees and trees with only ignored subdirectories leave no trace while
//!   directories whose files are all ignored do;
//! - the `--prefix` directory itself is written first when the prefix
//!   ends with `/`;
//! - submodules become empty directories;
//! - `--add-file` and `--add-virtual-file` entries follow the tree, in
//!   command line order;
//! - run in a subdirectory, only that subdirectory is archived, with paths
//!   relative to it.

use std::collections::HashMap;
use std::fmt;
use std::io::{self, Read, Write};

use rgit_attr::{AttrId, Attributes, State};
use rgit_hash::{HashKind, ObjectId};
use rgit_index::PathOptions;
use rgit_object::{EntryMode, ObjectKind, TreeIter};
use rgit_odb::ObjectDatabase;
use rgit_pathspec::{DirInterest, Pathspec};
use rgit_progress::callback::{Cancel, Cancelled, is_cancelled};

use crate::messages as msg;
use crate::tar::{self, TarWriter};
use crate::zip::{self, ZipWriter};

/// The internal gzip's command name (`tar.<format>.command`).
pub const INTERNAL_GZIP: &str = "git archive gzip";

/// Why an archive could not be made.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The [`Cancel`] token of the job was cancelled.
    Cancelled,
    /// Writing the archive failed.
    Write(io::Error),
    /// An object of the tree cannot be read (its hex id).
    CannotRead(String),
    /// A pathspec matched nothing (the pathspec as given).
    PathspecNoMatch(String),
    /// A tree nested deeper than `core.maxTreeDepth` (the tree the walk
    /// started from).
    TreeTooDeep(String),
    /// The tree has a path no checkout would take (`..`, `.git/x`, ...).
    InvalidPath {
        /// The first such path.
        path: Vec<u8>,
        /// The tree that is archived.
        tree: String,
    },
    /// An added file does not exist (the path as given).
    FileNotFound(String),
    /// An added file is not a regular file (the path as given).
    NotARegularFile(String),
    /// A [`Host`] callback failed; the host holds the details.
    Host,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Cancelled => f.write_str("operation cancelled"),
            Error::Write(e) => e.fmt(f),
            Error::CannotRead(id) => f.write_str(&msg::could_not_read(id)),
            Error::PathspecNoMatch(spec) => f.write_str(&msg::pathspec_did_not_match(spec)),
            Error::TreeTooDeep(root) => f.write_str(&msg::failed_to_unpack_tree(root)),
            Error::InvalidPath { tree, .. } => f.write_str(&msg::failed_to_unpack_tree(tree)),
            Error::FileNotFound(p) => f.write_str(&msg::file_not_found(p)),
            Error::NotARegularFile(p) => f.write_str(&msg::not_a_regular_file(p)),
            Error::Host => f.write_str("archive callback failed"),
        }
    }
}

impl std::error::Error for Error {}

impl From<Cancelled> for Error {
    fn from(_: Cancelled) -> Error {
        Error::Cancelled
    }
}

fn write_error(e: io::Error) -> Error {
    if is_cancelled(&e) {
        Error::Cancelled
    } else {
        Error::Write(e)
    }
}

/// What the archive code needs of its caller: content conversion,
/// `export-subst` formats, configuration and a place for messages. A
/// callback that fails returns [`Error::Host`] and keeps the details.
pub trait Host {
    /// Whether `path` is converted on checkout (filters, line endings).
    fn converts(&self, path: &[u8]) -> bool;
    /// The work tree form of blob `id` with content `data` at `path`.
    ///
    /// # Errors
    /// [`Error::Host`] when a required filter fails.
    fn to_worktree(&mut self, path: &[u8], id: &ObjectId, data: Vec<u8>) -> Result<Vec<u8>, Error>;
    /// The user format `format` (`%H`, `%(describe)`, ...) expanded for
    /// `commit`, as `git log -1 --format=<format>` prints it.
    ///
    /// # Errors
    /// [`Error::Host`] when it cannot be expanded.
    fn expand(&mut self, commit: &ObjectId, format: &[u8]) -> Result<Vec<u8>, Error>;
    /// `diff.<driver>.binary`.
    fn diff_binary(&self, driver: &str) -> Option<bool>;
    /// A message (a full line with its prefix, without the newline).
    fn diagnostic(&mut self, line: &str);
    /// `--verbose`: an entry about to be written.
    fn verbose(&mut self, path: &[u8]);
}

/// How the archive is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Tar,
    /// A zip with this deflate level (0 to 9).
    Zip {
        level: u32,
    },
}

/// A file added besides the tree.
#[derive(Debug, Clone)]
pub enum Extra {
    /// `--add-file`: the path as given, where it is and the prefix in
    /// effect.
    File {
        prefix: Vec<u8>,
        path: String,
        on_disk: String,
    },
    /// `--add-virtual-file`.
    Virtual { path: Vec<u8>, content: Vec<u8> },
}

/// What one entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EntryKind {
    Dir,
    File { executable: bool },
    Symlink,
}

/// The format writer behind the walk.
enum Writer<W: Write> {
    Tar(TarWriter<W>),
    Zip(ZipWriter<W>),
}

enum Body<'a> {
    Mem(&'a [u8]),
    Stream(&'a mut dyn Read, u64),
}

/// A reader that stops with [`Cancelled`] once the token is cancelled.
struct CancelRead<'a, R> {
    inner: R,
    cancel: Option<&'a Cancel>,
}

impl<R: Read> Read for CancelRead<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Some(c) = self.cancel {
            c.check()?;
        }
        self.inner.read(buf)
    }
}

impl<W: Write> Writer<W> {
    fn wants_text(&self) -> bool {
        matches!(self, Writer::Zip(_))
    }

    fn write(
        &mut self,
        host: &mut dyn Host,
        path: &[u8],
        kind: EntryKind,
        oid: &str,
        body: Body<'_>,
        text: bool,
    ) -> io::Result<()> {
        match self {
            Writer::Tar(t) => {
                let k = match kind {
                    EntryKind::Dir => tar::Kind::Directory,
                    EntryKind::File { executable } => tar::Kind::File { executable },
                    EntryKind::Symlink => tar::Kind::Symlink,
                };
                match body {
                    Body::Mem(data) => t.add(path, k, oid, data),
                    Body::Stream(r, size) => {
                        t.entry(path, k, oid, size, &[])?;
                        t.copy(r, size)?;
                        t.end_entry()
                    }
                }
            }
            Writer::Zip(z) => {
                let k = match kind {
                    EntryKind::Dir => zip::Kind::Directory,
                    EntryKind::File { executable } => zip::Kind::File { executable },
                    EntryKind::Symlink => zip::Kind::Symlink,
                };
                let utf8 = match zip::needs_utf8_flag(path) {
                    Some(u) => u,
                    None => {
                        host.diagnostic(&format!(
                            "warning: {}",
                            msg::not_valid_utf8(&String::from_utf8_lossy(path))
                        ));
                        false
                    }
                };
                match body {
                    Body::Mem(data) => z.add(path, k, data, utf8, text),
                    Body::Stream(r, size) => z.add_stream(path, k, size, r, utf8, text),
                }
            }
        }
    }

    fn finish(self, commit: Option<&str>) -> io::Result<W> {
        match self {
            Writer::Tar(t) => t.finish(),
            Writer::Zip(z) => z.finish(commit.unwrap_or("").as_bytes()),
        }
    }
}

/// Everything that decides the archive.
pub struct Job<'a> {
    pub odb: &'a ObjectDatabase,
    pub hash: HashKind,
    /// The tree archived and the commit it came from.
    pub tree: ObjectId,
    pub commit: Option<ObjectId>,
    pub mtime: u64,
    /// `mtime` as local time (seconds), for the DOS time of a zip.
    pub local_mtime: i64,
    /// The archived directory relative to the top (`""` or ending in `/`).
    pub base: Vec<u8>,
    pub prefix: Vec<u8>,
    pub pathspec: Pathspec,
    pub format: Format,
    pub verbose: bool,
    pub extras: Vec<Extra>,
    pub umask: u32,
    pub big_file_threshold: u64,
    /// `core.maxTreeDepth`.
    pub max_tree_depth: i64,
    /// The path checks of the index (`core.protectNTFS`, ...).
    pub path_options: PathOptions,
    /// Checked between entries and while a large blob is copied.
    pub cancel: Option<Cancel>,
}

fn read_tree(odb: &ObjectDatabase, id: &ObjectId) -> Option<Vec<u8>> {
    match odb.read(id) {
        Ok(Some(raw)) if raw.kind == ObjectKind::Tree => Some(raw.data),
        _ => None,
    }
}

/// The tree below `base` in `tree`, if it exists.
fn subtree(job: &Job<'_>, tree: &ObjectId, base: &[u8]) -> Option<ObjectId> {
    let mut cur = *tree;
    for comp in base.split(|&b| b == b'/').filter(|c| !c.is_empty()) {
        let data = read_tree(job.odb, &cur)?;
        let mut next = None;
        for e in TreeIter::new(job.hash, &data) {
            let e = e.ok()?;
            if e.name == comp && e.is_tree() {
                next = Some(e.oid);
                break;
            }
        }
        cur = next?;
    }
    Some(cur)
}

/// `.gitattributes` blobs of `tree` by path, for the converter.
pub fn attribute_files(
    odb: &ObjectDatabase,
    hash: HashKind,
    tree: &ObjectId,
) -> HashMap<Vec<u8>, Vec<u8>> {
    let mut out = HashMap::new();
    collect_attribute_files(odb, hash, tree, b"", &mut out);
    out
}

fn collect_attribute_files(
    odb: &ObjectDatabase,
    hash: HashKind,
    tree: &ObjectId,
    dir: &[u8],
    out: &mut HashMap<Vec<u8>, Vec<u8>>,
) {
    let Some(data) = read_tree(odb, tree) else {
        return;
    };
    for e in TreeIter::new(hash, &data) {
        let Ok(e) = e else { return };
        let mut path = dir.to_vec();
        path.extend_from_slice(e.name);
        if e.is_tree() {
            path.push(b'/');
            collect_attribute_files(odb, hash, &e.oid, &path, out);
        } else if e.name == b".gitattributes" && e.mode_bits & 0o170000 == 0o100000 {
            if let Ok(Some(raw)) = odb.read(&e.oid) {
                out.insert(path, raw.data);
            }
        }
    }
}

/// Whether `data` looks like text (no NUL in the first 8000 bytes).
fn looks_text(data: &[u8]) -> bool {
    !data[..data.len().min(8000)].contains(&0)
}

struct Walk<'a, 'r, W: Write> {
    job: &'a Job<'r>,
    host: &'a mut dyn Host,
    attrs: Attributes<'r>,
    ignore: AttrId,
    subst: AttrId,
    diff: AttrId,
    writer: Writer<W>,
    /// Directories entered: archive path, tree id and whether written.
    pending: Vec<(Vec<u8>, String, bool)>,
    describe_used: bool,
    root_hex: String,
}

impl<W: Write> Walk<'_, '_, W> {
    fn emit(
        &mut self,
        path: &[u8],
        kind: EntryKind,
        oid: &str,
        body: Body<'_>,
        text: bool,
    ) -> Result<(), Error> {
        if let Some(c) = &self.job.cancel {
            c.check()?;
        }
        if self.job.verbose {
            self.host.verbose(path);
        }
        self.writer
            .write(&mut *self.host, path, kind, oid, body, text)
            .map_err(write_error)
    }

    fn flush_pending(&mut self) -> Result<(), Error> {
        for i in 0..self.pending.len() {
            if !self.pending[i].2 {
                self.pending[i].2 = true;
                let (path, oid) = (self.pending[i].0.clone(), self.pending[i].1.clone());
                self.emit(&path, EntryKind::Dir, &oid, Body::Mem(&[]), false)?;
            }
        }
        Ok(())
    }

    fn is_text(&mut self, repo_path: &[u8], data: &[u8]) -> bool {
        let out = self.attrs.lookup(repo_path, false);
        match out.get(self.diff) {
            State::Unset => false,
            State::Set => true,
            State::Value(driver) => {
                let key = String::from_utf8_lossy(driver).into_owned();
                match self.host.diff_binary(&key) {
                    Some(true) => false,
                    _ => looks_text(data),
                }
            }
            _ => looks_text(data),
        }
    }

    /// Writes `tree`, `depth` levels below the tree archived.
    fn walk(
        &mut self,
        tree: &ObjectId,
        repo_dir: &[u8],
        archive_dir: &[u8],
        depth: i64,
    ) -> Result<(), Error> {
        if depth > self.job.max_tree_depth {
            self.host
                .diagnostic(&format!("error: {}", msg::TREE_DEPTH_EXCEEDED));
            return Err(Error::TreeTooDeep(self.root_hex.clone()));
        }
        let job = self.job;
        let data = read_tree(job.odb, tree).ok_or_else(|| Error::CannotRead(tree.to_hex()))?;
        for e in TreeIter::new(job.hash, &data) {
            let e = e.map_err(|_| Error::CannotRead(tree.to_hex()))?;
            let mut full = repo_dir.to_vec();
            full.extend_from_slice(e.name);
            let mut apath = archive_dir.to_vec();
            apath.extend_from_slice(e.name);
            let is_tree = e.is_tree();
            let selected = {
                let attrs = &mut self.attrs;
                job.pathspec
                    .match_path_with(&full, None, &mut |p, spec| attrs.satisfies(p, false, spec))
                    .is_some()
            };
            if is_tree {
                // Directories are written lazily, before the first file
                // below them; an ignored one is skipped with everything
                // in it.
                if !selected && job.pathspec.dir_interest(&full) == DirInterest::None {
                    continue;
                }
                if self.attrs.lookup(&full, true).get(self.ignore).is_set() {
                    continue;
                }
                apath.push(b'/');
                full.push(b'/');
                self.pending.push((apath.clone(), e.oid.to_hex(), false));
                self.walk(&e.oid, &full, &apath, depth + 1)?;
                self.pending.pop();
                continue;
            }
            if !selected {
                continue;
            }
            self.flush_pending()?;
            let out = self.attrs.lookup(&full, false);
            if out.get(self.ignore).is_set() {
                continue;
            }
            let subst = out.get(self.subst).is_set();
            let mode = EntryMode::from_bits(e.mode_bits).canonical();
            if mode == EntryMode::COMMIT {
                apath.push(b'/');
                self.emit(
                    &apath,
                    EntryKind::Dir,
                    &e.oid.to_hex(),
                    Body::Mem(&[]),
                    false,
                )?;
                continue;
            }
            let kind = if mode == EntryMode::LINK {
                EntryKind::Symlink
            } else {
                EntryKind::File {
                    executable: mode == EntryMode::BLOB_EXECUTABLE,
                }
            };
            self.blob(&full, &apath, kind, &e.oid, subst)?;
        }
        Ok(())
    }

    fn blob(
        &mut self,
        full: &[u8],
        apath: &[u8],
        kind: EntryKind,
        oid: &ObjectId,
        subst: bool,
    ) -> Result<(), Error> {
        let job = self.job;
        let hex = oid.to_hex();
        let bad = || Error::CannotRead(hex.clone());
        let commit = job.commit;
        let converts =
            kind != EntryKind::Symlink && (self.host.converts(full) || (subst && commit.is_some()));
        if !converts && kind != EntryKind::Symlink {
            let size = job
                .odb
                .header(oid)
                .ok()
                .flatten()
                .map(|h| h.size)
                .ok_or_else(bad)?;
            if size > job.big_file_threshold {
                // Loose objects and whole pack entries are inflated while
                // being written (deltas are resolved in memory).
                let mut reader = job.odb.stream(oid).ok().flatten().ok_or_else(bad)?;
                if reader.kind() != ObjectKind::Blob {
                    return Err(bad());
                }
                let mut head = vec![0u8; size.min(8000) as usize];
                reader.read_exact(&mut head).map_err(|_| bad())?;
                let text = self.writer.wants_text() && self.is_text(full, &head);
                let mut chained = CancelRead {
                    inner: (&head[..]).chain(reader),
                    cancel: job.cancel.as_ref(),
                };
                return self.emit(apath, kind, &hex, Body::Stream(&mut chained, size), text);
            }
        }
        let raw = job.odb.read(oid).ok().flatten().ok_or_else(bad)?;
        if raw.kind != ObjectKind::Blob {
            return Err(bad());
        }
        let mut data = raw.data;
        if kind != EntryKind::Symlink {
            if subst {
                if let Some(c) = commit {
                    data = self.substitute(&c, data)?;
                }
            }
            data = self.host.to_worktree(full, oid, data)?;
        }
        let text = self.writer.wants_text() && self.is_text(full, &data);
        self.emit(apath, kind, &hex, Body::Mem(&data), text)
    }

    /// Expand `$Format:...$` (export-subst); only the first `%(describe)`
    /// of the archive is expanded.
    fn substitute(&mut self, commit: &ObjectId, data: Vec<u8>) -> Result<Vec<u8>, Error> {
        const START: &[u8] = b"$Format:";
        let mut out = Vec::with_capacity(data.len());
        let mut rest = &data[..];
        loop {
            let Some(i) = rest.windows(START.len()).position(|w| w == START) else {
                out.extend_from_slice(rest);
                break;
            };
            let after = &rest[i + START.len()..];
            let Some(end) = after.iter().position(|&b| b == b'$') else {
                out.extend_from_slice(rest);
                break;
            };
            out.extend_from_slice(&rest[..i]);
            let fmt = &after[..end];
            out.extend_from_slice(&self.expand(commit, fmt)?);
            rest = &after[end + 1..];
        }
        Ok(out)
    }

    fn expand(&mut self, commit: &ObjectId, fmt: &[u8]) -> Result<Vec<u8>, Error> {
        const DESCRIBE: &[u8] = b"%(describe";
        let mut f = Vec::with_capacity(fmt.len());
        let mut i = 0;
        while i < fmt.len() {
            if fmt[i..].starts_with(b"%%") {
                f.extend_from_slice(b"%%");
                i += 2;
                continue;
            }
            if fmt[i..].starts_with(DESCRIBE) {
                if self.describe_used {
                    f.push(b'%');
                } else {
                    self.describe_used = true;
                }
            }
            f.push(fmt[i]);
            i += 1;
        }
        self.host.expand(commit, &f)
    }
}

/// The id git shows for files that are not in the object database.
fn extra_oid(hex_len: usize) -> String {
    let mut s = "0".repeat(15);
    s.push('1');
    s.push_str(&"0".repeat(hex_len.saturating_sub(16)));
    s
}

/// Check that every pathspec item matches something below `base`.
fn check_pathspec(
    job: &Job<'_>,
    attrs: &mut Attributes<'_>,
    root: Option<&ObjectId>,
) -> Result<(), Error> {
    if job.pathspec.is_empty() {
        return Ok(());
    }
    let mut seen = vec![false; job.pathspec.len()];
    fn walk(
        job: &Job<'_>,
        attrs: &mut Attributes<'_>,
        seen: &mut [bool],
        tree: &ObjectId,
        dir: &[u8],
    ) {
        let ps = &job.pathspec;
        let Some(data) = read_tree(job.odb, tree) else {
            return;
        };
        for e in TreeIter::new(job.hash, &data) {
            let Ok(e) = e else { return };
            let mut full = dir.to_vec();
            full.extend_from_slice(e.name);
            let _ = ps.match_path_with(&full, Some(seen), &mut |p, spec| {
                attrs.satisfies(p, false, spec)
            });
            if e.is_tree() && ps.dir_interest(&full) != DirInterest::None {
                full.push(b'/');
                walk(job, attrs, seen, &e.oid, &full);
            }
        }
    }
    if let Some(root) = root {
        walk(job, attrs, &mut seen, root, &job.base);
    }
    if let Some(item) = job.pathspec.unmatched(&seen).next() {
        return Err(Error::PathspecNoMatch(
            String::from_utf8_lossy(item.original()).into_owned(),
        ));
    }
    Ok(())
}

/// The first path of `tree` (in tree order) that the index refuses: an
/// empty, `.`, `..` or `.git` component, what NTFS or HFS+ take for
/// `.git` (`core.protectNTFS`, `core.protectHFS`), a symbolic link named
/// `.gitmodules`. Trees that cannot be read, or lie deeper than
/// `max_depth`, are left to the walk that writes the archive.
fn invalid_path(job: &Job<'_>, tree: &ObjectId, dir: &[u8], depth: i64) -> Option<Vec<u8>> {
    if depth > job.max_tree_depth {
        return None;
    }
    let opts = &job.path_options;
    let data = read_tree(job.odb, tree)?;
    for e in TreeIter::new(job.hash, &data) {
        let e = e.ok()?;
        let mut full = dir.to_vec();
        full.extend_from_slice(e.name);
        if e.is_tree() {
            // git names the first file below a directory it refuses; an
            // empty one has none, and is refused by its own name.
            let valid = rgit_index::verify_path(&full, opts);
            let mut below = full.clone();
            below.push(b'/');
            if let Some(bad) = invalid_path(job, &e.oid, &below, depth + 1) {
                return Some(bad);
            }
            if !valid {
                return Some(full);
            }
            continue;
        }
        let mode = if EntryMode::from_bits(e.mode_bits).canonical() == EntryMode::LINK {
            rgit_index::Mode::SYMLINK
        } else {
            rgit_index::Mode::FILE
        };
        if !rgit_index::verify_path_mode(&full, mode, opts) {
            return Some(full);
        }
    }
    None
}

/// Write the archive of `job` to the writer `open` returns, which is
/// called once everything that can fail before the first byte has been
/// checked (the tree's paths, the pathspecs, the added files). `attrs`
/// are the attributes to apply (`export-ignore`, `export-subst`, `diff`).
///
/// The writer is returned after the archive's end (for a tar, with its
/// padding); finishing it (gzip trailer, flush) is up to the caller.
///
/// # Errors
/// See [`Error`].
pub fn run<W: Write>(
    job: &Job<'_>,
    host: &mut dyn Host,
    mut attrs: Attributes<'_>,
    open: impl FnOnce() -> Result<W, Error>,
) -> Result<W, Error> {
    // No archive of a tree with a path that no checkout would take: its
    // members would be `../x` or `.git/hooks/x` for whoever unpacks it.
    // git refuses such a tree when it reads it into an index for the
    // attributes (not with --worktree-attributes; rgit refuses it there
    // too), whatever the pathspec selects.
    if let Some(bad) = invalid_path(job, &job.tree, b"", 0) {
        host.diagnostic(&format!(
            "error: {}",
            msg::invalid_path(&String::from_utf8_lossy(&bad))
        ));
        return Err(Error::InvalidPath {
            path: bad,
            tree: job.tree.to_hex(),
        });
    }
    let root = subtree(job, &job.tree, &job.base);
    check_pathspec(job, &mut attrs, root.as_ref())?;
    for w in attrs.take_warnings() {
        host.diagnostic(&w);
    }

    // Untracked files must exist before anything is written.
    for extra in &job.extras {
        if let Extra::File { path, on_disk, .. } = extra {
            let meta = std::fs::metadata(on_disk).map_err(|_| Error::FileNotFound(path.clone()))?;
            if !meta.is_file() {
                return Err(Error::NotARegularFile(path.clone()));
            }
        }
    }
    let out = open()?;
    let commit_hex = job.commit.map(|c| c.to_hex());
    let writer = match job.format {
        Format::Zip { level } => {
            Writer::Zip(ZipWriter::new(out, level, job.mtime, job.local_mtime))
        }
        Format::Tar => {
            let mut t = TarWriter::new(out, job.umask, job.mtime);
            t.begin(commit_hex.as_deref()).map_err(write_error)?;
            Writer::Tar(t)
        }
    };
    let ignore = attrs.id(b"export-ignore");
    let subst = attrs.id(b"export-subst");
    let diff = attrs.id(b"diff");
    let mut walk = Walk {
        job,
        host,
        attrs,
        ignore,
        subst,
        diff,
        writer,
        pending: Vec::new(),
        describe_used: false,
        root_hex: root.map(|r| r.to_hex()).unwrap_or_default(),
    };
    if job.prefix.ends_with(b"/") {
        let p = job.prefix.clone();
        walk.emit(&p, EntryKind::Dir, "", Body::Mem(&[]), false)?;
    }
    if let Some(root) = root {
        let base = job.base.clone();
        let prefix = job.prefix.clone();
        walk.walk(&root, &base, &prefix, 0)?;
    }
    let fake = extra_oid(job.hash.hex_len());
    for extra in &job.extras {
        match extra {
            Extra::File {
                prefix,
                path,
                on_disk,
            } => {
                let meta =
                    std::fs::metadata(on_disk).map_err(|_| Error::FileNotFound(path.clone()))?;
                if !meta.is_file() {
                    return Err(Error::NotARegularFile(path.clone()));
                }
                let data = std::fs::read(on_disk).map_err(|_| Error::FileNotFound(path.clone()))?;
                let base = std::path::Path::new(path)
                    .file_name()
                    .map(|n| n.as_encoded_bytes().to_vec())
                    .unwrap_or_default();
                let mut apath = prefix.clone();
                apath.extend_from_slice(&base);
                #[cfg(unix)]
                let executable = {
                    use std::os::unix::fs::PermissionsExt;
                    meta.permissions().mode() & 0o100 != 0
                };
                #[cfg(not(unix))]
                let executable = false;
                let text = looks_text(&data);
                walk.emit(
                    &apath,
                    EntryKind::File { executable },
                    &fake,
                    Body::Mem(&data),
                    text,
                )?;
            }
            Extra::Virtual { path, content } => {
                let text = looks_text(content);
                walk.emit(
                    path,
                    EntryKind::File { executable: false },
                    &fake,
                    Body::Mem(content),
                    text,
                )?;
            }
        }
    }
    walk.writer
        .finish(commit_hex.as_deref())
        .map_err(write_error)
}
