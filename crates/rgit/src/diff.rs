// SPDX-License-Identifier: MIT
//! [`Repository::diff`]: what `git diff` compares, as data and as a
//! patch.
//!
//! Four comparisons: the index with the work tree (`git diff`), a tree
//! with the index (`git diff --cached <tree>`), a tree with the work tree
//! (`git diff <tree>`) and two trees (`git diff <a> <b>`). The changed
//! paths come back as [`DiffEntry`]s after rename detection; the hunks of
//! an entry are computed when [`Diff::patch`] asks for them, and
//! [`Diff::write_patch`] writes what `git diff` prints.
//!
//! The machinery is the command line's (`rgit_porcelain::diff`, over
//! `rgit_diff`): the patch is byte for byte what `rgit diff` and `git
//! diff` write for the same options, without colours.

use std::cell::OnceCell;
use std::io::Write;
use std::rc::Rc;

use bstr::{BStr, BString, ByteSlice};
use rgit_diff::diffcore::{self, Detect};
use rgit_diff::{PatchOptions, Whitespace};
use rgit_hash::ObjectId;
use rgit_index::Index;
use rgit_object::ObjectKind;
use rgit_pathspec::{ImplicitBase, ParseOptions, Pathspec};
use rgit_porcelain::diff::collect::{self, Pair, TreeDiff, WorkTree};
use rgit_porcelain::diff::patch::{self, BlobSource, Contents, PairOptions};
use rgit_porcelain::diff::{DiffError, HeadOnly, TreeSource};
use rgit_worktree::stat::{Checker, ContentFilter, index_mtime};

use crate::convert::Filter;
use crate::{Cancel, EntryMode, Error, Repository, Result};

/// The line-diff algorithm (`--diff-algorithm`, `diff.algorithm`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum DiffAlgorithm {
    /// Myers' algorithm, git's default.
    Myers,
    /// Myers' algorithm, spending extra time for the smallest diff
    /// (`--minimal`).
    Minimal,
    /// Patience diff: lines that occur once on both sides first.
    Patience,
    /// Histogram diff: rare lines first.
    Histogram,
}

/// What [`Repository::diff`] compares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sides {
    IndexToWorkTree,
    TreeToIndex(ObjectId),
    TreeToWorkTree(ObjectId),
    TreeToTree(Option<ObjectId>, Option<ObjectId>),
}

/// What [`Repository::diff`] compares and how.
///
/// The defaults are those of `git diff`: the settings `diff.renames`,
/// `diff.renameLimit`, `diff.algorithm`, `diff.context`,
/// `diff.interHunkContext`, `diff.indentHeuristic`, `diff.noprefix`,
/// `diff.srcPrefix`, `diff.dstPrefix`, `diff.mnemonicPrefix`, `core.quotePath` and `core.abbrev`
/// of the repository apply; the setters override them.
///
/// ```
/// use rgit::{DiffAlgorithm, DiffOptions};
///
/// let options = DiffOptions::index_to_work_tree()
///     .pathspec(["src/", ":(exclude)src/generated"])
///     .context_lines(5)
///     .algorithm(DiffAlgorithm::Histogram)
///     .ignore_whitespace_change(true);
/// # let _ = options;
/// ```
#[derive(Debug, Clone)]
pub struct DiffOptions {
    sides: Sides,
    pathspec: Vec<BString>,
    renames: Option<bool>,
    copies: bool,
    rename_threshold: Option<u32>,
    rename_limit: Option<usize>,
    context: Option<usize>,
    interhunk: Option<usize>,
    algorithm: Option<DiffAlgorithm>,
    indent_heuristic: Option<bool>,
    whitespace: Whitespace,
    ignore_blank_lines: bool,
    text: bool,
    binary: bool,
    full_index: bool,
    prefixes: Option<(BString, BString)>,
    cancel: Option<Cancel>,
}

impl DiffOptions {
    fn with(sides: Sides) -> DiffOptions {
        DiffOptions {
            sides,
            pathspec: Vec::new(),
            renames: None,
            copies: false,
            rename_threshold: None,
            rename_limit: None,
            context: None,
            interhunk: None,
            algorithm: None,
            indent_heuristic: None,
            whitespace: Whitespace::default(),
            ignore_blank_lines: false,
            text: false,
            binary: false,
            full_index: false,
            prefixes: None,
            cancel: None,
        }
    }

    /// The index against the work tree: what is not staged (`git diff`).
    #[must_use]
    pub fn index_to_work_tree() -> DiffOptions {
        DiffOptions::with(Sides::IndexToWorkTree)
    }

    /// A tree against the index: what is staged (`git diff --cached
    /// <tree>`). `tree` may name a tree, a commit or a tag of either.
    #[must_use]
    pub fn tree_to_index(tree: ObjectId) -> DiffOptions {
        DiffOptions::with(Sides::TreeToIndex(tree))
    }

    /// A tree against the work tree (`git diff <tree>`). `tree` may name a
    /// tree, a commit or a tag of either.
    #[must_use]
    pub fn tree_to_work_tree(tree: ObjectId) -> DiffOptions {
        DiffOptions::with(Sides::TreeToWorkTree(tree))
    }

    /// Two trees (`git diff <old> <new>`); `None` stands for the empty
    /// tree (everything added or deleted). Each may name a tree, a commit
    /// or a tag of either.
    #[must_use]
    pub fn tree_to_tree(old: Option<ObjectId>, new: Option<ObjectId>) -> DiffOptions {
        DiffOptions::with(Sides::TreeToTree(old, new))
    }

    /// Only paths that match one of these pathspecs (relative to the top
    /// of the work tree, with git's magic such as `:(exclude)` and
    /// `:(glob)`; `attr:` is not supported).
    #[must_use]
    pub fn pathspec<I, S>(mut self, specs: I) -> DiffOptions
    where
        I: IntoIterator<Item = S>,
        S: AsRef<[u8]>,
    {
        self.pathspec = specs
            .into_iter()
            .map(|s| BString::from(s.as_ref()))
            .collect();
        self
    }

    /// Detect renames (`-M`, `--no-renames`); default `diff.renames`,
    /// which is on unless configured off.
    #[must_use]
    pub fn renames(mut self, on: bool) -> DiffOptions {
        self.renames = Some(on);
        self
    }

    /// Detect copies from modified files too (`-C`); implies renames.
    #[must_use]
    pub fn copies(mut self, on: bool) -> DiffOptions {
        self.copies = on;
        self
    }

    /// How similar two files must be to count as a rename or copy, in
    /// percent (`-M<n>%`; default 50).
    #[must_use]
    pub fn rename_threshold(mut self, percent: u32) -> DiffOptions {
        self.rename_threshold = Some(percent.min(100));
        self
    }

    /// At most this many files on each side are compared for inexact
    /// renames (`-l<n>`, `diff.renameLimit`; default 1000).
    #[must_use]
    pub fn rename_limit(mut self, files: usize) -> DiffOptions {
        self.rename_limit = Some(files);
        self
    }

    /// Lines of context around each change (`-U<n>`; default 3).
    #[must_use]
    pub fn context_lines(mut self, lines: usize) -> DiffOptions {
        self.context = Some(lines);
        self
    }

    /// Unchanged lines between two hunks that still join them
    /// (`--inter-hunk-context`; default 0).
    #[must_use]
    pub fn interhunk_context(mut self, lines: usize) -> DiffOptions {
        self.interhunk = Some(lines);
        self
    }

    /// The line-diff algorithm (`--diff-algorithm`).
    #[must_use]
    pub fn algorithm(mut self, algorithm: DiffAlgorithm) -> DiffOptions {
        self.algorithm = Some(algorithm);
        self
    }

    /// Shift hunks to where they read best (`--indent-heuristic`; on by
    /// default).
    #[must_use]
    pub fn indent_heuristic(mut self, on: bool) -> DiffOptions {
        self.indent_heuristic = Some(on);
        self
    }

    /// Ignore whitespace when comparing lines (`-w`).
    #[must_use]
    pub fn ignore_all_space(mut self, on: bool) -> DiffOptions {
        self.whitespace.all = on;
        self
    }

    /// Ignore changes in the amount of whitespace (`-b`).
    #[must_use]
    pub fn ignore_whitespace_change(mut self, on: bool) -> DiffOptions {
        self.whitespace.change = on;
        self
    }

    /// Ignore whitespace at the end of lines (`--ignore-space-at-eol`).
    #[must_use]
    pub fn ignore_space_at_eol(mut self, on: bool) -> DiffOptions {
        self.whitespace.at_eol = on;
        self
    }

    /// Ignore a carriage return at the end of lines
    /// (`--ignore-cr-at-eol`).
    #[must_use]
    pub fn ignore_cr_at_eol(mut self, on: bool) -> DiffOptions {
        self.whitespace.cr_at_eol = on;
        self
    }

    /// Ignore changes whose lines are all blank (`--ignore-blank-lines`).
    #[must_use]
    pub fn ignore_blank_lines(mut self, on: bool) -> DiffOptions {
        self.ignore_blank_lines = on;
        self
    }

    /// Treat every file as text (`-a`, `--text`): binary files get line
    /// hunks too.
    #[must_use]
    pub fn text(mut self, on: bool) -> DiffOptions {
        self.text = on;
        self
    }

    /// Write binary changes as `GIT binary patch` data that `git apply`
    /// can apply (`--binary`), instead of a `Binary files ... differ`
    /// line.
    #[must_use]
    pub fn binary_patch(mut self, on: bool) -> DiffOptions {
        self.binary = on;
        self
    }

    /// Full object names on the `index` lines (`--full-index`).
    #[must_use]
    pub fn full_index(mut self, on: bool) -> DiffOptions {
        self.full_index = on;
        self
    }

    /// The prefixes of the old and new names (`--src-prefix`,
    /// `--dst-prefix`; default `a/` and `b/`). Empty strings give
    /// `--no-prefix`.
    #[must_use]
    pub fn prefixes(mut self, old: impl AsRef<[u8]>, new: impl AsRef<[u8]>) -> DiffOptions {
        self.prefixes = Some((old.as_ref().into(), new.as_ref().into()));
        self
    }

    /// Stop with [`Error::Cancelled`] once `cancel` is cancelled (checked
    /// between files).
    #[must_use]
    pub fn cancel(mut self, cancel: Cancel) -> DiffOptions {
        self.cancel = Some(cancel);
        self
    }

    fn check_cancel(&self) -> Result<()> {
        match &self.cancel {
            Some(c) => c.check(),
            None => Ok(()),
        }
    }
}

/// How a path changed ([`DiffEntry::status`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum DiffStatus {
    /// `A`: the path is new.
    Added,
    /// `D`: the path is gone.
    Deleted,
    /// `M`: content or mode changed.
    Modified,
    /// `T`: a file became a symbolic link or a submodule, or the reverse.
    TypeChanged,
    /// `R`: the file was moved (and maybe changed).
    Renamed,
    /// `C`: the file was copied (and maybe changed).
    Copied,
    /// `U`: the path has conflicts in the index.
    Unmerged,
}

impl DiffStatus {
    /// The letter of `git diff --name-status`.
    #[must_use]
    pub fn letter(self) -> u8 {
        match self {
            DiffStatus::Added => b'A',
            DiffStatus::Deleted => b'D',
            DiffStatus::Modified => b'M',
            DiffStatus::TypeChanged => b'T',
            DiffStatus::Renamed => b'R',
            DiffStatus::Copied => b'C',
            DiffStatus::Unmerged => b'U',
        }
    }
}

/// One changed path of a [`Diff`].
#[derive(Debug, Clone)]
pub struct DiffEntry {
    pair: Pair,
    /// The contents read while building the diff (pairs with a work tree
    /// side, or all with whitespace options), else read on demand.
    loaded: Option<(Option<Contents>, Option<Contents>)>,
}

impl DiffEntry {
    /// How the path changed.
    #[must_use]
    pub fn status(&self) -> DiffStatus {
        match self.pair.status() {
            b'A' => DiffStatus::Added,
            b'D' => DiffStatus::Deleted,
            b'T' => DiffStatus::TypeChanged,
            b'R' => DiffStatus::Renamed,
            b'C' => DiffStatus::Copied,
            b'U' => DiffStatus::Unmerged,
            _ => DiffStatus::Modified,
        }
    }

    /// The path on the old side (the source of a rename or copy).
    #[must_use]
    pub fn old_path(&self) -> &BStr {
        self.pair.old_path.as_bstr()
    }

    /// The path on the new side; the same as [`DiffEntry::old_path`]
    /// unless the file was renamed or copied.
    #[must_use]
    pub fn new_path(&self) -> &BStr {
        self.pair.path.as_bstr()
    }

    /// The mode of the old side; `None` for an added path.
    #[must_use]
    pub fn old_mode(&self) -> Option<EntryMode> {
        self.pair.old.as_ref().map(|s| EntryMode::from_bits(s.mode))
    }

    /// The mode of the new side; `None` for a deleted path.
    #[must_use]
    pub fn new_mode(&self) -> Option<EntryMode> {
        self.pair.new.as_ref().map(|s| EntryMode::from_bits(s.mode))
    }

    /// The object of the old side; `None` for an added path.
    #[must_use]
    pub fn old_id(&self) -> Option<ObjectId> {
        self.side_id(true)
    }

    /// The object of the new side; `None` for a deleted path. For a work
    /// tree file the id of its contents in blob form, when it was read
    /// while building the diff, else `None` (as git's raw format shows
    /// zeros for it).
    #[must_use]
    pub fn new_id(&self) -> Option<ObjectId> {
        self.side_id(false)
    }

    fn side_id(&self, old: bool) -> Option<ObjectId> {
        let side = if old { &self.pair.old } else { &self.pair.new }.as_ref()?;
        if side.file.is_none() && !side.oid.is_null() {
            return Some(side.oid);
        }
        let loaded = self.loaded.as_ref()?;
        let c = if old { &loaded.0 } else { &loaded.1 }.as_ref()?;
        (!c.oid.is_null()).then_some(c.oid)
    }

    /// The similarity of a rename or copy in percent; `None` for other
    /// entries.
    #[must_use]
    pub fn similarity(&self) -> Option<u32> {
        self.pair.is_rename().then(|| self.pair.percent())
    }
}

/// The objects and the work tree content of one diff.
struct Source<'r> {
    repo: &'r Repository,
    filter: Option<Rc<Filter>>,
}

impl TreeSource for Source<'_> {
    fn tree_data(&self, id: &ObjectId) -> Option<Rc<[u8]>> {
        match self.repo.odb.read(id) {
            Ok(Some(raw)) if raw.kind == ObjectKind::Tree => Some(raw.data.into()),
            _ => None,
        }
    }

    fn max_tree_depth(&self) -> std::result::Result<i64, DiffError> {
        rgit_porcelain::diff::max_tree_depth(&self.repo.config)
    }
}

impl BlobSource for Source<'_> {
    fn hash(&self) -> rgit_hash::HashKind {
        self.repo.object_format()
    }

    fn blob(&self, id: &ObjectId) -> std::result::Result<Option<Vec<u8>>, DiffError> {
        match self.repo.odb.read(id) {
            Ok(Some(raw)) if raw.kind == ObjectKind::Blob => Ok(Some(raw.data)),
            Ok(_) => Ok(None),
            Err(e) => Err(DiffError::Fatal(e.to_string())),
        }
    }

    fn to_git(&self, path: &[u8], data: Vec<u8>) -> std::result::Result<Vec<u8>, DiffError> {
        Ok(match &self.filter {
            Some(f) => f.to_git(path, data),
            None => data,
        })
    }
}

fn diff_error(e: DiffError) -> Error {
    match e {
        DiffError::Fatal(m) | DiffError::Error(m, _) => Error::corrupt_message(m),
    }
}

/// The changes [`Repository::diff`] found.
///
/// Entries are in path order, as `git diff` shows them. The contents of
/// an entry are read when its patch or its statistics are asked for (work
/// tree files are read while the diff is built, to leave out files whose
/// stat data changed but whose contents did not). A `Diff` borrows the
/// repository and is used on the thread that made it.
pub struct Diff<'r> {
    source: Source<'r>,
    entries: Vec<DiffEntry>,
    pair_options: PairOptions,
    abbrev: Option<usize>,
    abbrev_len: OnceCell<usize>,
    rename_limit_needed: Option<usize>,
    cancel: Option<Cancel>,
}

impl std::fmt::Debug for Diff<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Diff")
            .field("entries", &self.entries)
            .finish_non_exhaustive()
    }
}

/// The line counts of one entry ([`Diff::stats`]), as `git diff
/// --numstat` shows them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct FileStats {
    /// Lines added.
    pub insertions: usize,
    /// Lines removed.
    pub deletions: usize,
    /// The file is binary: no line counts (`-` in `--numstat`).
    pub binary: bool,
}

/// The totals of a diff ([`Diff::stats`]), as `git diff --shortstat`
/// shows them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct DiffStats {
    /// Files with a change shown.
    pub files_changed: usize,
    /// Lines added in all files.
    pub insertions: usize,
    /// Lines removed in all files.
    pub deletions: usize,
}

impl std::fmt::Display for DiffStats {
    /// The line of `git diff --shortstat`, without the line feed:
    /// ` 2 files changed, 3 insertions(+), 1 deletion(-)`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&rgit_porcelain::diff::messages::stat_summary(
            self.files_changed,
            self.insertions,
            self.deletions,
        ))
    }
}

impl<'r> Diff<'r> {
    /// The changed paths, in path order.
    pub fn entries(&self) -> std::slice::Iter<'_, DiffEntry> {
        self.entries.iter()
    }

    /// The number of changed paths.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether nothing changed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// When inexact rename detection was skipped because there were too
    /// many files: the rename limit that would have been needed (git
    /// warns and suggests `diff.renameLimit`).
    #[must_use]
    pub fn rename_limit_needed(&self) -> Option<usize> {
        self.rename_limit_needed
    }

    fn abbrev(&self, id: &ObjectId) -> String {
        let len = match self.abbrev {
            Some(n) => n,
            None => *self.abbrev_len.get_or_init(|| {
                let repo = self.source.repo;
                rgit_porcelain::default_abbrev(&repo.config, repo.object_format(), || {
                    let mut n = 0usize;
                    for store in repo.odb.stores() {
                        let _ = store.for_each_object(&mut |_| n += 1);
                    }
                    n
                })
            }),
        };
        if len == 0 {
            return id.to_hex();
        }
        if id.is_null() {
            return "0".repeat(len.min(id.to_hex().len()));
        }
        rgit_porcelain::unique_abbrev(&self.source.repo.odb, id, len)
    }

    fn write_entry(&self, out: &mut Vec<u8>, entry: &DiffEntry) -> Result<()> {
        let abbrev = |id: &ObjectId| self.abbrev(id);
        if entry.pair.unmerged {
            patch::write_pair(out, &entry.pair, None, None, &self.pair_options, &abbrev);
            return Ok(());
        }
        let fresh;
        let (o, n) = match &entry.loaded {
            Some(loaded) => loaded,
            None => {
                fresh = load_pair(&self.source, &entry.pair)?;
                &fresh
            }
        };
        patch::write_pair(
            out,
            &entry.pair,
            o.as_ref(),
            n.as_ref(),
            &self.pair_options,
            &abbrev,
        );
        Ok(())
    }

    /// The patch of one entry: its header lines and hunks as `git diff`
    /// writes them. Reads the contents and runs the line diff now.
    ///
    /// # Errors
    /// An object that cannot be read, a work tree file that cannot be
    /// read.
    pub fn patch(&self, entry: &DiffEntry) -> Result<Patch> {
        let mut text = Vec::new();
        self.write_entry(&mut text, entry)?;
        Ok(Patch { text })
    }

    /// The line counts of one entry; `None` for an unmerged path and for
    /// an entry whose differences are all ignored (whitespace options).
    ///
    /// # Errors
    /// As for [`Diff::patch`].
    pub fn file_stats(&self, entry: &DiffEntry) -> Result<Option<FileStats>> {
        let p = &entry.pair;
        if p.unmerged {
            return Ok(None);
        }
        let fresh;
        let (o, n) = match &entry.loaded {
            Some(loaded) => loaded,
            None => {
                fresh = load_pair(&self.source, &entry.pair)?;
                &fresh
            }
        };
        let (o, n) = (o.as_ref(), n.as_ref());
        if !patch::differs(p, o, n) {
            return Ok(None);
        }
        let s = patch::pair_stats(p, o, n, &self.pair_options.patch);
        let same_mode = matches!((&p.old, &p.new), (Some(a), Some(b)) if a.mode == b.mode);
        if !s.binary
            && s.insertions == 0
            && s.deletions == 0
            && same_mode
            && !p.is_rename()
            && self.pair_options.patch.diff.ignores_changes()
        {
            return Ok(None);
        }
        Ok(Some(FileStats {
            insertions: s.insertions,
            deletions: s.deletions,
            binary: s.binary,
        }))
    }

    /// The totals over all entries (`git diff --shortstat`).
    ///
    /// # Errors
    /// As for [`Diff::patch`]; [`Error::Cancelled`].
    pub fn stats(&self) -> Result<DiffStats> {
        let mut total = DiffStats::default();
        for entry in &self.entries {
            if let Some(c) = &self.cancel {
                c.check()?;
            }
            if let Some(s) = self.file_stats(entry)? {
                total.files_changed += 1;
                total.insertions += s.insertions;
                total.deletions += s.deletions;
            }
        }
        Ok(total)
    }

    /// Writes the patch of every entry, as `git diff` (without colours)
    /// prints it. One file at a time: the contents of one pair are in
    /// memory at once.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let diff = repo.diff(rgit::DiffOptions::index_to_work_tree())?;
    /// diff.write_patch(&mut std::io::stdout().lock())?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// As for [`Diff::patch`]; an error of `out` as [`Error::Io`];
    /// [`Error::Cancelled`].
    pub fn write_patch(&self, out: &mut impl Write) -> Result<()> {
        let mut buf = Vec::new();
        for entry in &self.entries {
            if let Some(c) = &self.cancel {
                c.check()?;
            }
            buf.clear();
            self.write_entry(&mut buf, entry)?;
            out.write_all(&buf).map_err(|e| Error::io("<output>", e))?;
        }
        Ok(())
    }
}

/// The contents of both sides of `pair`.
fn load_pair(source: &Source<'_>, pair: &Pair) -> Result<(Option<Contents>, Option<Contents>)> {
    let one = |side: &Option<collect::Side>, path: &[u8]| {
        side.as_ref()
            .map(|s| patch::load(source, s, path))
            .transpose()
            .map_err(diff_error)
    };
    Ok((one(&pair.old, &pair.old_path)?, one(&pair.new, &pair.path)?))
}

/// The patch of one entry ([`Diff::patch`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Patch {
    text: Vec<u8>,
}

impl Patch {
    /// The patch text: `diff --git` header, extended headers, `---`/`+++`
    /// lines and hunks (empty when the entry shows nothing, such as an
    /// entry whose differences are all ignored).
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.text
    }

    /// Whether the patch is a `Binary files ... differ` line or a
    /// `GIT binary patch`.
    #[must_use]
    pub fn is_binary(&self) -> bool {
        self.text
            .lines_with_terminator()
            .any(|l| l.starts_with(b"Binary files ") || l == b"GIT binary patch\n")
    }

    /// The hunks, in order.
    pub fn hunks(&self) -> Hunks<'_> {
        Hunks { rest: &self.text }
    }
}

/// The hunks of a [`Patch`].
#[derive(Debug, Clone)]
pub struct Hunks<'p> {
    rest: &'p [u8],
}

fn split_line(data: &[u8]) -> (&[u8], &[u8]) {
    match data.iter().position(|&c| c == b'\n') {
        Some(i) => data.split_at(i + 1),
        None => (data, &[]),
    }
}

/// `<start>[,<count>]`.
fn range(text: &[u8]) -> Option<(u32, u32)> {
    let text = std::str::from_utf8(text).ok()?;
    match text.split_once(',') {
        Some((s, n)) => Some((s.parse().ok()?, n.parse().ok()?)),
        None => Some((text.parse().ok()?, 1)),
    }
}

impl<'p> Iterator for Hunks<'p> {
    type Item = Hunk<'p>;

    fn next(&mut self) -> Option<Hunk<'p>> {
        loop {
            if self.rest.is_empty() {
                return None;
            }
            let (line, rest) = split_line(self.rest);
            self.rest = rest;
            let Some(spec) = line.strip_prefix(b"@@ -") else {
                continue;
            };
            let end = spec.find(b" @@")?;
            let (old, new) = spec[..end].split_once_str(b" +")?;
            let (old_start, old_lines) = range(old)?;
            let (new_start, new_lines) = range(new)?;
            let heading = spec[end + 3..].trim_end_with(|c| c == '\n');
            let heading = heading.strip_prefix(b" ").unwrap_or(heading);
            let mut len = 0;
            let mut scan = self.rest;
            while !scan.is_empty() && matches!(scan[0], b' ' | b'+' | b'-' | b'\\') {
                let (l, r) = split_line(scan);
                len += l.len();
                scan = r;
            }
            let body = &self.rest[..len];
            self.rest = scan;
            return Some(Hunk {
                old_start,
                old_lines,
                new_start,
                new_lines,
                heading: heading.as_bstr(),
                body,
            });
        }
    }
}

/// One hunk of a [`Patch`]: a run of changed lines with their context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hunk<'p> {
    old_start: u32,
    old_lines: u32,
    new_start: u32,
    new_lines: u32,
    heading: &'p BStr,
    body: &'p [u8],
}

impl<'p> Hunk<'p> {
    /// The first line of the old side (1-based; 0 for an empty side).
    #[must_use]
    pub fn old_start(&self) -> u32 {
        self.old_start
    }

    /// The number of lines of the old side.
    #[must_use]
    pub fn old_lines(&self) -> u32 {
        self.old_lines
    }

    /// The first line of the new side (1-based; 0 for an empty side).
    #[must_use]
    pub fn new_start(&self) -> u32 {
        self.new_start
    }

    /// The number of lines of the new side.
    #[must_use]
    pub fn new_lines(&self) -> u32 {
        self.new_lines
    }

    /// The function name after the `@@` line (git's hunk header), empty
    /// when there is none.
    #[must_use]
    pub fn heading(&self) -> &'p BStr {
        self.heading
    }

    /// The lines of the hunk.
    pub fn lines(&self) -> HunkLines<'p> {
        HunkLines { rest: self.body }
    }
}

/// What a line of a hunk is ([`DiffLine::origin`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum LineOrigin {
    /// ` `: on both sides.
    Context,
    /// `+`: only on the new side.
    Addition,
    /// `-`: only on the old side.
    Deletion,
    /// `\ No newline at end of file` after the line before.
    NoNewlineAtEnd,
}

/// One line of a [`Hunk`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiffLine<'p> {
    /// What the line is.
    pub origin: LineOrigin,
    /// The text without the sign and without the line feed.
    pub content: &'p BStr,
}

/// The lines of a [`Hunk`].
#[derive(Debug, Clone)]
pub struct HunkLines<'p> {
    rest: &'p [u8],
}

impl<'p> Iterator for HunkLines<'p> {
    type Item = DiffLine<'p>;

    fn next(&mut self) -> Option<DiffLine<'p>> {
        if self.rest.is_empty() {
            return None;
        }
        let (line, rest) = split_line(self.rest);
        self.rest = rest;
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        let (origin, content) = match line[0] {
            b'+' => (LineOrigin::Addition, &line[1..]),
            b'-' => (LineOrigin::Deletion, &line[1..]),
            b'\\' => (LineOrigin::NoNewlineAtEnd, &line[1..]),
            _ => (LineOrigin::Context, &line[1..]),
        };
        let content = if origin == LineOrigin::NoNewlineAtEnd {
            content.strip_prefix(b" ").unwrap_or(content)
        } else {
            content
        };
        Some(DiffLine {
            origin,
            content: content.as_bstr(),
        })
    }
}

/// The settings of the patch and of rename detection: the repository's
/// configuration, then `options`.
fn settings(repo: &Repository, options: &DiffOptions) -> Result<(PairOptions, diffcore::Options)> {
    let config = &repo.config;
    let int = |key: &str| -> Result<Option<usize>> {
        match config.int(key).map_err(Error::config)? {
            Some(n) => usize::try_from(n).map(Some).map_err(|_| Error::Config {
                message: format!("bad config variable '{key}'"),
            }),
            None => Ok(None),
        }
    };
    let bool_ = |key: &str| config.bool(key).ok().flatten();
    let mut diff = rgit_diff::DiffOptions::default();
    if let Some(c) = int("diff.context")? {
        diff.context = c;
    }
    if let Some(c) = int("diff.interhunkcontext")? {
        diff.interhunk_context = c;
    }
    if let Some(h) = bool_("diff.indentheuristic") {
        diff.indent_heuristic = h;
    }
    if let Some(v) = config.string("diff.algorithm").map_err(Error::config)? {
        let v = v.to_string();
        let Some((algorithm, minimal)) = rgit_diff::Algorithm::parse(&v) else {
            return Err(Error::Config {
                message: format!("unknown value for config 'diff.algorithm': {v}"),
            });
        };
        diff.algorithm = algorithm;
        diff.minimal = minimal;
    }
    if let Some(c) = options.context {
        diff.context = c;
    }
    if let Some(c) = options.interhunk {
        diff.interhunk_context = c;
    }
    if let Some(h) = options.indent_heuristic {
        diff.indent_heuristic = h;
    }
    if let Some(a) = options.algorithm {
        (diff.algorithm, diff.minimal) = match a {
            DiffAlgorithm::Myers => (rgit_diff::Algorithm::Myers, false),
            DiffAlgorithm::Minimal => (rgit_diff::Algorithm::Myers, true),
            DiffAlgorithm::Patience => (rgit_diff::Algorithm::Patience, false),
            DiffAlgorithm::Histogram => (rgit_diff::Algorithm::Histogram, false),
        };
    }
    diff.whitespace = options.whitespace;
    diff.ignore_blank_lines = options.ignore_blank_lines;

    let (mut src, mut dst) = (b"a/".to_vec(), b"b/".to_vec());
    if bool_("diff.noprefix") == Some(true) {
        src.clear();
        dst.clear();
    } else {
        if let Ok(Some(p)) = config.string("diff.srcprefix") {
            src = p.to_vec();
        }
        if let Ok(Some(p)) = config.string("diff.dstprefix") {
            dst = p.to_vec();
        }
    }
    // diff.mnemonicPrefix: the sides' letters (not for two trees).
    let mnemonic = match options.sides {
        Sides::IndexToWorkTree => Some((b"i/", b"w/")),
        Sides::TreeToIndex(_) => Some((b"c/", b"i/")),
        Sides::TreeToWorkTree(_) => Some((b"c/", b"w/")),
        Sides::TreeToTree(..) => None,
    };
    if let (Some((s, d)), Some(true), false) =
        (mnemonic, bool_("diff.mnemonicprefix"), src.is_empty())
    {
        src = s.to_vec();
        dst = d.to_vec();
    }
    if let Some((s, d)) = &options.prefixes {
        src = s.to_vec();
        dst = d.to_vec();
    }
    let quote_path = bool_("core.quotepath").unwrap_or(true);
    let pair_options = PairOptions {
        patch: PatchOptions {
            diff,
            abbrev: 7,
            quote_path,
            src_prefix: src,
            dst_prefix: dst,
            text: options.text,
            binary: options.binary,
        },
        irreversible_delete: false,
    };

    let mut core = diffcore::Options {
        detect: Detect::Renames,
        ..diffcore::Options::default()
    };
    if let Some(e) = config.get("diff.renames") {
        let v = e.value.as_ref().map(|v| v.to_string()).unwrap_or_default();
        core.detect = match v.to_ascii_lowercase().as_str() {
            "copies" | "copy" => Detect::Copies,
            _ if e.bool().map_err(Error::config)? => Detect::Renames,
            _ => Detect::Off,
        };
    }
    if let Some(n) = int("diff.renamelimit")? {
        core.rename_limit = n;
    }
    match options.renames {
        Some(false) => core.detect = Detect::Off,
        Some(true) if core.detect == Detect::Off => core.detect = Detect::Renames,
        _ => {}
    }
    if options.copies {
        core.detect = Detect::Copies;
    }
    if let Some(p) = options.rename_threshold {
        core.rename_score = p * diffcore::MAX_SCORE / 100;
    }
    if let Some(l) = options.rename_limit {
        core.rename_limit = l;
    }
    Ok((pair_options, core))
}

impl Repository {
    /// The tree, commit or tag `id` peeled to its tree.
    fn tree_of(&self, id: &ObjectId) -> Result<ObjectId> {
        let mut id = *id;
        loop {
            let raw = match self.odb.read(&id) {
                Ok(Some(raw)) => raw,
                Ok(None) => return Err(Error::ObjectNotFound { id }),
                Err(e) => return Err(Error::corrupt(e)),
            };
            let hash = self.object_format();
            let bad = || Error::corrupt_message(crate::messages::not_a(&id, "tree"));
            id = match raw.kind {
                ObjectKind::Tree => return Ok(id),
                ObjectKind::Commit => rgit_object::Commit::parse(hash, &raw.data)
                    .and_then(|c| c.tree())
                    .map_err(|_| bad())?,
                ObjectKind::Tag => rgit_object::Tag::parse(hash, &raw.data)
                    .and_then(|t| t.object())
                    .map_err(|_| bad())?,
                ObjectKind::Blob => return Err(bad()),
            };
        }
    }

    /// Compare two sides of the repository as `git diff` does: the
    /// changed paths after rename detection, their patches and
    /// statistics.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// use rgit::{DiffOptions, DiffStatus};
    ///
    /// let repo = rgit::Repository::open(".")?;
    /// let head = repo.rev_parse("HEAD")?;
    /// let diff = repo.diff(DiffOptions::tree_to_index(head))?;
    /// for entry in diff.entries() {
    ///     match entry.status() {
    ///         DiffStatus::Renamed => println!("{} -> {}", entry.old_path(), entry.new_path()),
    ///         status => println!("{} {}", status.letter() as char, entry.new_path()),
    ///     }
    ///     for hunk in diff.patch(entry)?.hunks() {
    ///         println!("  -{},{} +{},{}", hunk.old_start(), hunk.old_lines(),
    ///             hunk.new_start(), hunk.new_lines());
    ///     }
    /// }
    /// println!("{}", diff.stats()?);
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// Differences to `git diff`: unmerged paths are an
    /// [`DiffStatus::Unmerged`] entry followed by "ours" against the work
    /// tree (as `git diff-files -p` shows them), not a combined diff;
    /// gitattributes `diff` drivers (textconv, `binary`, hunk-header
    /// patterns), `diff.ignoreSubmodules` and modified content inside
    /// submodules are not taken into account; the index is not refreshed.
    ///
    /// # Errors
    /// [`Error::BareRepository`] for a comparison with the work tree of a
    /// bare repository; [`Error::ObjectNotFound`] or [`Error::Corrupt`]
    /// for objects that are missing or damaged, an index that cannot be
    /// read, an invalid pathspec; [`Error::Config`] for a diff setting
    /// that is not valid; [`Error::Unsupported`] when a work tree file
    /// needs a `filter.<name>.clean` driver; [`Error::Cancelled`].
    pub fn diff(&self, options: DiffOptions) -> Result<Diff<'_>> {
        let (pair_options, core) = settings(self, &options)?;
        let work_tree = matches!(
            options.sides,
            Sides::IndexToWorkTree | Sides::TreeToWorkTree(_)
        );
        let top = if work_tree {
            Some(self.require_work_dir()?.to_path_buf())
        } else {
            None
        };
        let parse = ParseOptions {
            root: self
                .work_dir()
                .map(|w| w.as_os_str().as_encoded_bytes().to_vec()),
            implicit_base: ImplicitBase::Top,
            ..ParseOptions::default()
        };
        let pathspec = Pathspec::parse(&options.pathspec, &parse)
            .map_err(|e| Error::corrupt_message(e.to_string()))?;

        let index = match options.sides {
            Sides::TreeToTree(..) => None,
            _ => Some(Rc::new(self.read_index()?)),
        };
        let filter = match (&index, work_tree) {
            (Some(index), true) => Some(Rc::new(Filter::new(self, Rc::clone(index))?)),
            _ => None,
        };
        let source = Source { repo: self, filter };
        options.check_cancel()?;

        let hash = self.object_format();
        let checker = match (&top, &index, &source.filter) {
            (Some(top), Some(_), Some(filter)) => {
                let index_file = self.git_dir().join("index");
                Some(
                    Checker::new(
                        top,
                        hash,
                        crate::status::stat_options(self),
                        index_mtime(&index_file).map_err(|e| Error::io(&index_file, e))?,
                    )
                    .with_filter(Rc::clone(filter) as Rc<dyn ContentFilter>),
                )
            }
            _ => None,
        };
        let submodules = HeadOnly(hash);
        let wt = match (&top, &checker) {
            (Some(root), Some(checker)) => Some(WorkTree {
                root,
                checker,
                hash,
                submodules: &submodules,
                dirty: Default::default(),
            }),
            _ => None,
        };
        let pairs = match options.sides {
            Sides::IndexToWorkTree => {
                let index: &Index = index.as_deref().expect("read above");
                collect::files(index, &pathspec, wt.as_ref().expect("work tree"), false)
            }
            Sides::TreeToIndex(tree) => {
                let tree = self.tree_of(&tree)?;
                let index: &Index = index.as_deref().expect("read above");
                collect::index(&source, &tree, index, &pathspec, None, true)
            }
            Sides::TreeToWorkTree(tree) => {
                let tree = self.tree_of(&tree)?;
                let index: &Index = index.as_deref().expect("read above");
                collect::index(&source, &tree, index, &pathspec, wt.as_ref(), true)
            }
            Sides::TreeToTree(old, new) => {
                let old = old.map(|t| self.tree_of(&t)).transpose()?;
                let new = new.map(|t| self.tree_of(&t)).transpose()?;
                let mut w = TreeDiff {
                    repo: &source,
                    pathspec: &pathspec,
                    recursive: true,
                    show_trees: false,
                    max_depth: None,
                    pairs: Vec::new(),
                };
                w.walk(old.as_ref(), new.as_ref(), b"").map(|()| w.pairs)
            }
        }
        .map_err(diff_error)?;
        drop(wt);
        options.check_cancel()?;

        // Rename and copy detection.
        let (pairs, rename_limit_needed) = if core.active() {
            let (input, restore) =
                rgit_porcelain::diff::core::split(pairs, core.detect == Detect::Copies, hash);
            let contents = |s: &rgit_porcelain::diff::core::CoreSide| {
                patch::load(&source, &rgit_porcelain::diff::core::side_of(s), &s.path)
                    .map(|c| c.data)
                    .unwrap_or_default()
            };
            let (result, report) = diffcore::run(input, &core, &contents);
            (restore.restore(result, true), report.rename_limit_needed)
        } else {
            (pairs, None)
        };

        // Work tree files are read now: a file whose stat data changed
        // but whose contents did not is left out, as are pairs whose
        // differences are all ignored.
        let diff_opts = &pair_options.patch.diff;
        let check = diff_opts.whitespace.any() || !diff_opts.ignore_regex.0.is_empty();
        let mut entries = Vec::with_capacity(pairs.len());
        for pair in pairs {
            let has_file = pair
                .old
                .iter()
                .chain(pair.new.iter())
                .any(|s| s.file.is_some());
            if pair.unmerged || !(has_file || check) {
                entries.push(DiffEntry { pair, loaded: None });
                continue;
            }
            options.check_cancel()?;
            let (o, n) = load_pair(&source, &pair)?;
            if patch::dropped(&pair, o.as_ref(), n.as_ref(), diff_opts, check) {
                continue;
            }
            entries.push(DiffEntry {
                pair,
                loaded: Some((o, n)),
            });
        }
        if let Some(path) = source.filter.as_ref().and_then(|f| f.unsupported()) {
            return Err(Error::Unsupported {
                feature: "filter drivers (filter.<name>.clean, filter.<name>.process)",
                detail: path.to_string(),
            });
        }
        let abbrev = options.full_index.then_some(0);
        Ok(Diff {
            source,
            entries,
            pair_options,
            abbrev,
            abbrev_len: OnceCell::new(),
            rename_limit_needed,
            cancel: options.cancel,
        })
    }
}
