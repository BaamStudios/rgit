// SPDX-License-Identifier: MIT
//! [`Repository::status`]: what `git status` shows, as data.
//!
//! Three comparisons: the tree of `HEAD` with the index (what the next
//! commit changes), the index with the work tree (what is not staged),
//! and the work tree with the index and the ignore rules (what is not
//! tracked); plus the upstream of the branch and the operation in
//! progress. Written from `Documentation/git-status.adoc` and checked
//! against `git status --porcelain` in the differential tests.
//!
//! The comparison of `HEAD` with the index, the assembly of the changed
//! paths, rename detection, the upstream and the operation in progress
//! are the code of `rgit status` (`rgit_porcelain::status`); this module
//! reads the objects and the work tree for it and turns its result into
//! the types of the API.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use bstr::BString;
use rgit_config::Environment;
use rgit_hash::ObjectId;
use rgit_index::{Entry, Index};
use rgit_object::ObjectKind;
use rgit_porcelain::status as core;
use rgit_worktree::ignore::{Excludes, default_excludes_file};
use rgit_worktree::stat::{CheckStat, Checker, ContentFilter, StatOptions, index_mtime};

use crate::convert::Filter;
use crate::error::Diagnostic;
use crate::refs::{api_name_owned, backend_name};
use crate::{Cancel, Error, Head, OpenOptions, Repository, Result, messages};

/// How one side of a path differs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Change {
    /// No difference.
    Unmodified,
    /// The path is new.
    Added,
    /// Content or executable bit differ.
    Modified,
    /// The path is gone.
    Deleted,
    /// A file became a symbolic link or a submodule, or the reverse.
    TypeChanged,
    /// The path is the new name of another one (with
    /// [`StatusOptions::renames`]); [`StatusEntry::source`] or
    /// [`StatusEntry::worktree_source`] names the old one.
    Renamed,
    /// The path is a copy of another one (`status.renames=copies`);
    /// [`StatusEntry::source`] names the original.
    Copied,
}

impl Change {
    fn letter(self) -> u8 {
        match self {
            Change::Unmodified => b' ',
            Change::Added => b'A',
            Change::Modified => b'M',
            Change::Deleted => b'D',
            Change::TypeChanged => b'T',
            Change::Renamed => b'R',
            Change::Copied => b'C',
        }
    }

    fn from_letter(letter: u8) -> Change {
        match letter {
            b'A' => Change::Added,
            b'M' => Change::Modified,
            b'D' => Change::Deleted,
            b'T' => Change::TypeChanged,
            b'R' => Change::Renamed,
            b'C' => Change::Copied,
            _ => Change::Unmodified,
        }
    }
}

/// How the two sides of an unfinished merge left a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Conflict {
    /// Both sides deleted it (`DD`).
    BothDeleted,
    /// We added it (`AU`).
    AddedByUs,
    /// They deleted it, we changed it (`UD`).
    DeletedByThem,
    /// They added it (`UA`).
    AddedByThem,
    /// We deleted it, they changed it (`DU`).
    DeletedByUs,
    /// Both sides added it (`AA`).
    BothAdded,
    /// Both sides changed it (`UU`).
    BothModified,
}

impl Conflict {
    /// From the stages present in the index (bit 0: base, bit 1: ours,
    /// bit 2: theirs).
    fn from_stages(mask: u8) -> Conflict {
        match mask {
            0b001 => Conflict::BothDeleted,
            0b010 => Conflict::AddedByUs,
            0b011 => Conflict::DeletedByThem,
            0b100 => Conflict::AddedByThem,
            0b101 => Conflict::DeletedByUs,
            0b110 => Conflict::BothAdded,
            _ => Conflict::BothModified,
        }
    }

    fn code(self) -> [u8; 2] {
        *match self {
            Conflict::BothDeleted => b"DD",
            Conflict::AddedByUs => b"AU",
            Conflict::DeletedByThem => b"UD",
            Conflict::AddedByThem => b"UA",
            Conflict::DeletedByUs => b"DU",
            Conflict::BothAdded => b"AA",
            Conflict::BothModified => b"UU",
        }
    }
}

/// The state of one path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum State {
    /// A tracked path that differs on at least one side.
    Tracked {
        /// `HEAD` compared with the index: what a commit would record.
        index: Change,
        /// The index compared with the work tree: what is not staged. A
        /// path added with `git add --intent-to-add` is [`Change::Added`]
        /// here.
        worktree: Change,
    },
    /// A path with an unresolved merge conflict.
    Conflicted(Conflict),
    /// A file (or, collapsed, a directory: the path then ends in `/`)
    /// that is neither tracked nor ignored.
    Untracked,
}

/// Where a renamed or copied path came from.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RenameSource {
    /// The old path, relative to the top of the work tree.
    pub path: BString,
    /// How similar the contents are, in percent (100: identical).
    pub similarity: u8,
}

/// What changed inside a submodule (a path whose index entry is a
/// gitlink), as `git status --porcelain=v2` reports it (`S<c><m><u>`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct SubmoduleStatus {
    /// The commit checked out in the submodule is not the one the index
    /// records.
    pub new_commits: bool,
    /// Tracked files in the submodule are modified or staged (or a nested
    /// submodule is).
    pub modified: bool,
    /// The submodule has untracked files.
    pub untracked: bool,
}

/// One line of a status.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct StatusEntry {
    /// The path relative to the top of the work tree, with `/` between
    /// components. A byte string: file names need not be UTF-8.
    pub path: BString,
    /// What is the matter with it.
    pub state: State,
    /// For a staged rename or copy ([`Change::Renamed`] or
    /// [`Change::Copied`] on the index side): the old path.
    pub source: Option<RenameSource>,
    /// For a rename in the work tree ([`Change::Renamed`] on the work tree
    /// side: a deleted file whose content reappears at a path added with
    /// `git add --intent-to-add`): the old path.
    pub worktree_source: Option<RenameSource>,
    /// For a submodule: what changed inside it, if the work tree was
    /// looked at.
    pub submodule: Option<SubmoduleStatus>,
}

impl StatusEntry {
    /// The two status letters of `git status --short` (`XY`): `M `, ` M`,
    /// `A `, `R `, `??`, `UU`, ...
    #[must_use]
    pub fn code(&self) -> [u8; 2] {
        match self.state {
            State::Tracked { index, worktree } => [index.letter(), worktree.letter()],
            State::Conflicted(conflict) => conflict.code(),
            State::Untracked => *b"??",
        }
    }
}

/// Which untracked files a status lists (`--untracked-files=<mode>`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum UntrackedFiles {
    /// None; the work tree is not searched for them.
    No,
    /// Untracked files, and a directory without tracked files as one
    /// entry.
    #[default]
    Normal,
    /// Every untracked file, also inside untracked directories.
    All,
}

/// Whether a status looks for renames ([`StatusOptions::renames`]).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Renames {
    /// A rename is a deletion and an addition (`git status
    /// --no-renames`).
    #[default]
    Off,
    /// As `git status` without options: `status.renames` (else
    /// `diff.renames`, default on; `copies` also finds copies),
    /// `status.renameLimit` (else `diff.renameLimit`).
    FromConfig,
    /// Always look for renames (`git status -M`); copies too when
    /// `status.renames` is `copies`.
    On,
}

/// How much of a submodule's work tree a status looks at
/// (`--ignore-submodules=<when>`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum IgnoreSubmodules {
    /// `diff.ignoreSubmodules` from the configuration, else
    /// [`IgnoreSubmodules::None`] ([`IgnoreSubmodules::Untracked`] with
    /// [`UntrackedFiles::No`]).
    #[default]
    FromConfig,
    /// New commits, modified and untracked content.
    None,
    /// New commits and modified content, not untracked files.
    Untracked,
    /// Only new commits: the submodule's files are not looked at.
    Dirty,
    /// Nothing: submodules never show up, not even staged changes.
    All,
}

/// Which [`IgnoreSubmodules`] setting applies to each submodule
/// ([`Repository::submodule_rules`]).
pub(crate) struct SubmoduleRules {
    fixed: IgnoreSubmodules,
    fallback: IgnoreSubmodules,
    rules: Option<rgit_porcelain::submodule::IgnoreRules>,
}

impl SubmoduleRules {
    /// Whether the per-submodule settings were read.
    pub(crate) fn is_loaded(&self) -> bool {
        self.rules.is_some()
    }

    /// The setting for the submodule at `path`.
    pub(crate) fn for_path(&self, path: &[u8]) -> IgnoreSubmodules {
        let Some(rules) = &self.rules else {
            return match self.fixed {
                IgnoreSubmodules::FromConfig => self.fallback,
                w => w,
            };
        };
        match rules.for_path(path) {
            rgit_submodule::Ignore::None => IgnoreSubmodules::None,
            rgit_submodule::Ignore::Untracked => IgnoreSubmodules::Untracked,
            rgit_submodule::Ignore::Dirty => IgnoreSubmodules::Dirty,
            rgit_submodule::Ignore::All => IgnoreSubmodules::All,
        }
    }
}

/// A diagnostic of the `.gitmodules` parser.
fn submodule_diagnostic(d: rgit_submodule::Diagnostic) -> Diagnostic {
    match d {
        rgit_submodule::Diagnostic::Warning(m) => Diagnostic::warning(m),
        rgit_submodule::Diagnostic::Error(m) => Diagnostic {
            level: crate::error::Level::Error,
            text: m,
        },
    }
}

/// What [`Repository::status`] computes.
#[derive(Debug, Clone)]
pub struct StatusOptions {
    untracked: UntrackedFiles,
    renames: Renames,
    ahead_behind: bool,
    submodules: IgnoreSubmodules,
    refresh: bool,
    cancel: Option<Cancel>,
}

impl Default for StatusOptions {
    fn default() -> StatusOptions {
        StatusOptions {
            untracked: UntrackedFiles::default(),
            renames: Renames::default(),
            ahead_behind: true,
            submodules: IgnoreSubmodules::default(),
            refresh: false,
            cancel: None,
        }
    }
}

impl StatusOptions {
    /// The defaults of `git status`, except that renames are off (see
    /// [`StatusOptions::renames`]).
    #[must_use]
    pub fn new() -> StatusOptions {
        StatusOptions::default()
    }

    /// Which untracked files to list.
    #[must_use]
    pub fn untracked_files(mut self, mode: UntrackedFiles) -> StatusOptions {
        self.untracked = mode;
        self
    }

    /// Whether to look for renames and copies. Off by default, so that a
    /// status costs no content comparison unless asked for;
    /// [`Renames::FromConfig`] is what `git status` does.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// use rgit::{Change, Renames, State, StatusOptions};
    /// let repo = rgit::Repository::open(".")?;
    /// let status = repo.status(StatusOptions::new().renames(Renames::FromConfig))?;
    /// for entry in &status.entries {
    ///     if let (State::Tracked { index: Change::Renamed, .. }, Some(from)) =
    ///         (entry.state, &entry.source)
    ///     {
    ///         println!("{} -> {} ({}%)", from.path, entry.path, from.similarity);
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn renames(mut self, renames: Renames) -> StatusOptions {
        self.renames = renames;
        self
    }

    /// Whether to count the commits ahead of and behind the upstream
    /// (default: yes; `--no-ahead-behind` only tells whether they
    /// differ, which costs no walk of the history).
    #[must_use]
    pub fn ahead_behind(mut self, count: bool) -> StatusOptions {
        self.ahead_behind = count;
        self
    }

    /// How much of the submodules' work trees to look at.
    #[must_use]
    pub fn ignore_submodules(mut self, when: IgnoreSubmodules) -> StatusOptions {
        self.submodules = when;
        self
    }

    /// Refresh the index file first, as `git status` does: record new
    /// file times for files that were only touched, so that the next
    /// status need not read them again. Off by default (the status then
    /// only reads). The refresh is skipped when another process holds
    /// `index.lock`; see [`Repository::refresh_index`].
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let status = repo.status(rgit::StatusOptions::new().refresh_index(true))?;
    /// # let _ = status;
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn refresh_index(mut self, refresh: bool) -> StatusOptions {
        self.refresh = refresh;
        self
    }

    /// Stop with [`Error::Cancelled`] once `cancel` is cancelled.
    #[must_use]
    pub fn cancel(mut self, cancel: Cancel) -> StatusOptions {
        self.cancel = Some(cancel);
        self
    }
}

/// How the current branch relates to its upstream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum AheadBehind {
    /// The upstream branch does not exist (or the branch has no commit
    /// yet).
    Gone,
    /// Commits on the branch that the upstream does not have, and the
    /// reverse.
    Counts {
        /// Commits only on the branch.
        ahead: usize,
        /// Commits only on the upstream.
        behind: usize,
    },
    /// Different commits, not counted
    /// ([`StatusOptions::ahead_behind`] off).
    Different,
}

/// The upstream of the current branch.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct UpstreamStatus {
    /// Its full name (`refs/remotes/origin/main`). A byte string:
    /// reference names need not be UTF-8.
    pub name: BString,
    /// Its short name as git shows it (`origin/main`).
    pub shorthand: BString,
    /// How the branch relates to it.
    pub ahead_behind: AheadBehind,
}

/// The branch part of a status (`git status --branch`).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct BranchStatus {
    /// Where `HEAD` points (the same as [`Status::head`]).
    pub head: Head,
    /// The upstream of the branch (`branch.<name>.remote` and
    /// `branch.<name>.merge`); `None` when detached or not configured.
    pub upstream: Option<UpstreamStatus>,
}

/// A rebase in progress.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RebaseInProgress {
    /// `git rebase --apply` (no todo list).
    pub apply: bool,
    /// The new base.
    pub onto: Option<ObjectId>,
    /// The branch being rebased (short name, a byte string); `None` for
    /// a detached `HEAD`.
    pub branch: Option<BString>,
    /// The commands done so far (`pick <id> <subject>`, ...).
    pub done: Vec<String>,
    /// The commands still to do.
    pub todo: Vec<String>,
    /// Stopped for the user to edit a commit (`edit`, `break`, a failed
    /// `exec`), not at a conflict.
    pub editing: bool,
}

/// An operation that was started and has not finished: what the banners of
/// the long `git status` tell.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum InProgress {
    /// A merge waits to be concluded (`MERGE_HEAD`).
    Merge,
    /// `git am` stopped; `empty_patch`: the current patch is empty.
    ApplyMailbox {
        /// The current patch is empty.
        empty_patch: bool,
    },
    /// A cherry-pick: the commit being picked, `None` when only the rest
    /// of a sequence is left.
    CherryPick {
        /// The commit being picked.
        commit: Option<ObjectId>,
    },
    /// A revert: the commit being reverted, `None` when only the rest of a
    /// sequence is left.
    Revert {
        /// The commit being reverted.
        commit: Option<ObjectId>,
    },
    /// A rebase.
    Rebase(RebaseInProgress),
    /// A bisection; `start`: the branch (or commit) it started from, if
    /// known.
    Bisect {
        /// The branch or the full commit id it started from (a byte
        /// string: branch names need not be UTF-8).
        start: Option<BString>,
    },
}

/// The result of [`Repository::status`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Status {
    /// Where `HEAD` points.
    pub head: Head,
    /// The paths that are not clean, in the order of `git status
    /// --short`: tracked and conflicted paths sorted by name, then the
    /// untracked ones sorted by name.
    pub entries: Vec<StatusEntry>,
    upstream: Option<UpstreamStatus>,
    operations: Vec<InProgress>,
}

impl Status {
    /// Nothing to commit and nothing untracked.
    #[must_use]
    pub fn is_clean(&self) -> bool {
        self.entries.is_empty()
    }

    /// The branch, its upstream and how far ahead and behind it is.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let status = repo.status(rgit::StatusOptions::new())?;
    /// if let Some(up) = &status.branch().upstream {
    ///     if let rgit::AheadBehind::Counts { ahead, behind } = up.ahead_behind {
    ///         println!("{}: ahead {ahead}, behind {behind}", up.shorthand);
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn branch(&self) -> BranchStatus {
        BranchStatus {
            head: self.head.clone(),
            upstream: self.upstream.clone(),
        }
    }

    /// The upstream of the current branch (see [`Status::branch`]).
    #[must_use]
    pub fn upstream(&self) -> Option<&UpstreamStatus> {
        self.upstream.as_ref()
    }

    /// The operation in progress that `git status` names first, if any
    /// (a merge, `am`, cherry-pick or revert, rebase, then bisection).
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// match repo.status(rgit::StatusOptions::new())?.operation() {
    ///     Some(rgit::InProgress::Merge) => println!("You have unmerged paths."),
    ///     Some(rgit::InProgress::Rebase(r)) => println!("rebasing, {} to do", r.todo.len()),
    ///     Some(other) => println!("{other:?}"),
    ///     None => {}
    /// }
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn operation(&self) -> Option<&InProgress> {
        self.operations.first()
    }

    /// Every operation in progress, in the order of the banners of `git
    /// status` (a bisection can run alongside a merge or a rebase).
    #[must_use]
    pub fn operations(&self) -> &[InProgress] {
        &self.operations
    }
}

#[cfg(unix)]
fn os_path(top: &Path, rel: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    top.join(std::ffi::OsStr::from_bytes(rel))
}

#[cfg(not(unix))]
fn os_path(top: &Path, rel: &[u8]) -> PathBuf {
    top.join(rgit_fs::path::path_from_bytes(rel))
}

pub(crate) fn stat_options(repo: &Repository) -> StatOptions {
    let flag = |key: &str| repo.config.bool(key).ok().flatten().unwrap_or(true);
    StatOptions {
        trust_ctime: flag("core.trustctime"),
        check_stat: match repo.config.string("core.checkstat") {
            Ok(Some(v)) => CheckStat::from_config(v.as_ref()).unwrap_or_default(),
            _ => CheckStat::default(),
        },
        file_mode: flag("core.filemode"),
        symlinks: flag("core.symlinks"),
        ..StatOptions::default()
    }
}

/// Searches the work tree for files that are neither in the index nor
/// ignored.
struct UntrackedWalk<'a> {
    top: &'a Path,
    index: &'a Index,
    excludes: Excludes,
    all: bool,
    /// `core.precomposeUnicode`: names read from directories.
    precompose: rgit_worktree::precompose::Precompose,
    cancel: Option<&'a Cancel>,
    out: Vec<BString>,
    warnings: Vec<Diagnostic>,
}

impl UntrackedWalk<'_> {
    /// Visit the directory `rel` (empty or ending in `/`). With `emit`
    /// the untracked paths are collected; without, the search stops at the
    /// first one. Returns whether there is any.
    fn walk(&mut self, rel: &mut Vec<u8>, emit: bool) -> Result<bool> {
        let dir = os_path(self.top, rel);
        let mut names: Vec<(Vec<u8>, bool)> = Vec::new();
        let listing = match std::fs::read_dir(&dir) {
            Ok(listing) => listing,
            Err(e) => {
                self.warnings
                    .push(Diagnostic::warning(Error::io(dir, e).to_string()));
                return Ok(false);
            }
        };
        for entry in listing {
            let entry = entry.map_err(|e| Error::io(&dir, e))?;
            // The type of the entry itself: a symbolic link to a directory
            // is a file here.
            let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
            names.push((self.precompose.file_name(&entry.file_name()), is_dir));
        }
        names.sort();
        let mut found = false;
        for (name, is_dir) in names {
            if let Some(cancel) = self.cancel {
                cancel.check()?;
            }
            if name == b".git" {
                continue;
            }
            let len = rel.len();
            rel.extend_from_slice(&name);
            if is_dir {
                found |= self.directory(rel, emit)?;
            } else if self.index.entries_for_path(rel).is_empty()
                && !self.excludes.is_excluded(rel, false)
            {
                if emit {
                    self.out.push(rel.as_slice().into());
                }
                found = true;
            }
            rel.truncate(len);
            if found && !emit {
                break;
            }
        }
        Ok(found)
    }

    /// The directory `rel` (no trailing `/`): a submodule, an ignored
    /// directory, one with tracked files (searched), another repository
    /// (one entry) or an untracked directory (one entry, or its files).
    fn directory(&mut self, rel: &mut Vec<u8>, emit: bool) -> Result<bool> {
        if !self.index.entries_for_path(rel).is_empty() || self.excludes.is_excluded(rel, true) {
            return Ok(false);
        }
        let has_tracked = !self.index.dir_range(rel).is_empty();
        let nested_repository = !has_tracked && os_path(self.top, rel).join(".git").exists();
        rel.push(b'/');
        if has_tracked || (self.all && !nested_repository) {
            return self.walk(rel, emit);
        }
        let found = nested_repository || self.walk(rel, false)?;
        if found && emit {
            self.out.push(rel.as_slice().into());
        }
        Ok(found)
    }
}

impl Repository {
    /// Refresh the cached file data of the index (`git update-index -q
    /// --refresh` without its reports): files that were only touched get
    /// their new times and sizes recorded, racily clean entries are
    /// settled, so later comparisons need not read those files. Returns
    /// whether the index file was written (only when something changed).
    ///
    /// Files that changed are left for [`Repository::status`] and
    /// [`Repository::diff`] to report; conflicts, skip-worktree,
    /// assume-unchanged and intent-to-add entries and submodules are left
    /// alone.
    ///
    /// ```
    /// # let dir = tempfile::tempdir().unwrap();
    /// # let run = |args: &[&str]| assert!(std::process::Command::new("git")
    /// #     .args(args).current_dir(dir.path()).env("GIT_CONFIG_NOSYSTEM", "1")
    /// #     .env("HOME", dir.path()).status().unwrap().success());
    /// # run(&["init", "-q"]);
    /// std::fs::write(dir.path().join("a.txt"), "one\n")?;
    /// # run(&["add", "a.txt"]);
    /// let repo = rgit::OpenOptions::isolated().open(dir.path())?;
    /// // Touch the file: same content, another time.
    /// let file = std::fs::File::options().write(true).open(dir.path().join("a.txt"))?;
    /// file.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(60))?;
    /// assert!(repo.refresh_index()?);
    /// assert!(!repo.refresh_index()?);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    ///
    /// # Errors
    /// [`Error::BareRepository`] without a work tree; [`Error::Locked`]
    /// when another process holds `index.lock`; [`Error::Corrupt`] for a
    /// damaged index; [`Error::Conversion`] when a `required` filter
    /// driver fails; [`Error::Io`] when the index cannot be written.
    pub fn refresh_index(&self) -> Result<bool> {
        self.require_work_dir()?;
        let (index, lock, mtime) = self.read_index_locked()?;
        let index = Rc::new(index);
        let found = {
            let work = self.work(Rc::clone(&index), mtime)?;
            let found = rgit_porcelain::index::refresh(&index, &work.checker);
            work.filter.finish(self)?;
            found
        };
        if !found.changed() {
            return Ok(false);
        }
        let mut index = Rc::try_unwrap(index).unwrap_or_else(|rc| (*rc).clone());
        let top = self.require_work_dir()?;
        let checker = Checker::new(top, self.object_format(), stat_options(self), mtime);
        found.apply(&mut index, &checker);
        self.write_locked_index(&mut index, mtime, lock)?;
        Ok(true)
    }

    /// [`Repository::refresh_index`] as the commands do it on the side:
    /// nothing happens when the index is locked or the repository is bare.
    pub(crate) fn refresh_index_gently(&self) -> Result<bool> {
        match self.refresh_index() {
            Err(Error::Locked { .. } | Error::BareRepository) => Ok(false),
            r => r,
        }
    }

    /// The status of the work tree: staged changes, unstaged changes,
    /// untracked files, the upstream of the branch and the operation in
    /// progress.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let status = repo.status(rgit::StatusOptions::new())?;
    /// if status.is_clean() {
    ///     println!("nothing to commit, working tree clean");
    /// }
    /// for entry in &status.entries {
    ///     let code = entry.code();
    ///     println!("{}{} {}", code[0] as char, code[1] as char, entry.path);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// The index file is not rewritten unless asked for with
    /// [`StatusOptions::refresh_index`] (the `git` command refreshes the
    /// cached file times as a side effect).
    ///
    /// The work is that of `git status`: a directory whose tree the cache
    /// tree of the index records as `HEAD` has it is not read, and only
    /// the paths that are not clean are collected. A submodule is looked
    /// into by opening it with the same environment
    /// ([`StatusOptions::ignore_submodules`]); `submodule.<name>.ignore`
    /// is not read yet.
    ///
    /// # Errors
    /// [`Error::BareRepository`] without a work tree;
    /// [`Error::Conversion`] if a `required` filter driver fails on a
    /// file that has to be read to be compared;
    /// [`Error::Config`] for a rename setting that does not parse;
    /// [`Error::Corrupt`] for a damaged index, tree or commit;
    /// [`Error::Io`] if a tracked file cannot be examined;
    /// [`Error::Cancelled`].
    pub fn status(&self, options: StatusOptions) -> Result<Status> {
        let top = self.require_work_dir()?.to_path_buf();
        let cancel = options.cancel.as_ref();
        if options.refresh {
            self.refresh_index_gently()?;
        }
        let hash = self.object_format();
        let head = self.head()?;
        let index = Rc::new(self.read_index()?);

        // HEAD against the index: only the paths that differ.
        let heads = match head.id() {
            Some(id) => {
                let tree = self.parse_commit(&id)?.tree;
                self.head_changes(&tree, &index, cancel)?
            }
            None => Vec::new(),
        };

        // The index against the work tree.
        let filter = Rc::new(Filter::new(self, Rc::clone(&index))?);
        let index_file = self.repo.index_path();
        let checker = Checker::new(
            &top,
            hash,
            stat_options(self),
            index_mtime(&index_file).map_err(|e| Error::io(&index_file, e))?,
        )
        .with_filter(Rc::clone(&filter) as Rc<dyn rgit_worktree::stat::ContentFilter>);
        let fallback = if options.untracked == UntrackedFiles::No {
            IgnoreSubmodules::Untracked
        } else {
            IgnoreSubmodules::None
        };
        let has_gitlink = index.entries().iter().any(|e| e.mode.is_gitlink());
        let submodules =
            self.submodule_rules(options.submodules, Some(&index), has_gitlink, fallback)?;
        let mut changes = core::assemble(
            &index,
            &heads,
            head.id().is_none(),
            |_, _| None,
            |_, entry, change| {
                if let Some(cancel) = cancel {
                    cancel.check()?;
                }
                self.worktree_change(&top, &checker, entry, change, &submodules)
            },
        )?;

        // Staged submodule changes are hidden too with `all`.
        if options.submodules == IgnoreSubmodules::All {
            for c in changes.values_mut() {
                if let (Some((0o160_000, _)), Some((0o160_000, id, _))) = (c.head, c.index) {
                    c.head = Some((0o160_000, id));
                }
            }
        }
        self.renames(&top, &filter, &options, &mut changes)?;
        filter.finish(self)?;

        let mut entries: Vec<StatusEntry> = changes
            .into_iter()
            .filter_map(|(path, c)| entry(path, &c))
            .collect();
        if options.untracked != UntrackedFiles::No {
            let mut untracked = self.untracked(&top, &index, options.untracked, cancel)?;
            untracked.sort();
            entries.extend(untracked.into_iter().map(|path| StatusEntry {
                path,
                state: State::Untracked,
                source: None,
                worktree_source: None,
                submodule: None,
            }));
        }
        let upstream = self.upstream(&head, options.ahead_behind)?;
        let operations = self.operations();
        Ok(Status {
            head,
            entries,
            upstream,
            operations,
        })
    }

    /// The paths whose `HEAD` entry (in `tree`) and index entry differ.
    fn head_changes(
        &self,
        tree: &ObjectId,
        index: &Index,
        cancel: Option<&Cancel>,
    ) -> Result<Vec<(Vec<u8>, core::HeadEntry)>> {
        let hash = self.object_format();
        let cancelled = Cell::new(false);
        let failed = Cell::new(None);
        let mut read = |id: &ObjectId| {
            if cancel.is_some_and(|c| c.check().is_err()) {
                cancelled.set(true);
                return None;
            }
            match self.read_kind(id, ObjectKind::Tree) {
                Ok(data) => Some(data),
                // The empty tree exists without being stored.
                Err(Error::ObjectNotFound { .. }) if *id == hash.empty_tree() => Some(Vec::new()),
                Err(e) => {
                    failed.set(Some(e));
                    None
                }
            }
        };
        let result = match core::head_changes(hash, &mut read, tree, index) {
            Ok(Some(out)) => Ok(out),
            Ok(None) => core::head_changes_flat(hash, &mut read, tree, index),
            Err(e) => Err(e),
        };
        result.map_err(|core::UnreadableTree(id)| {
            if cancelled.get() {
                Error::Cancelled
            } else {
                failed
                    .take()
                    .unwrap_or_else(|| Error::corrupt_message(messages::bad_tree(&id)))
            }
        })
    }

    /// The work tree side of the stage-0 entry `entry`.
    fn worktree_change(
        &self,
        top: &Path,
        checker: &Checker,
        entry: &Entry,
        change: &mut core::Change,
        submodules: &SubmoduleRules,
    ) -> Result<()> {
        use rgit_worktree::stat::Status as Checked;
        // Outside a sparse checkout the file is missing on purpose.
        if entry.flags.skip_worktree {
            change.wt_mode = Some(entry.mode.0);
            return Ok(());
        }
        let path = os_path(top, entry.path());
        if entry.flags.intent_to_add || entry.mode.is_gitlink() {
            let Some(meta) = checker
                .lstat(entry.path())
                .map_err(|e| Error::io(&path, e))?
            else {
                change.wt = b'D';
                return Ok(());
            };
            change.wt_mode = Some(worktree_mode(self, &meta, entry.mode.0));
            if entry.flags.intent_to_add {
                change.wt = b'A';
            } else {
                let rule = submodules.for_path(entry.path());
                let state = self.submodule_state(&path, &entry.id, rule);
                if state.changed() {
                    change.wt = b'M';
                }
                change.sub = Some(state);
            }
            return Ok(());
        }
        change.wt_mode = Some(entry.mode.0);
        change.wt = match checker.check(entry).map_err(|e| Error::io(&path, e))? {
            Checked::Unchanged | Checked::StatOnly => b' ',
            Checked::TypeChanged => b'T',
            Checked::Deleted => {
                change.wt_mode = None;
                b'D'
            }
            Checked::Modified => b'M',
        };
        Ok(())
    }

    /// The settings for the submodules of `index`: `when` (the option)
    /// wins, then `submodule.<name>.ignore` from the configuration and
    /// `.gitmodules`, then `diff.ignoreSubmodules`, then `fallback`.
    /// Read only when the index has a submodule.
    ///
    /// # Errors
    /// [`Error::Config`] for an `ignore` value git does not know or a
    /// `.gitmodules` that does not parse.
    pub(crate) fn submodule_rules(
        &self,
        when: IgnoreSubmodules,
        index: Option<&Index>,
        has_gitlink: bool,
        fallback: IgnoreSubmodules,
    ) -> Result<SubmoduleRules> {
        if when != IgnoreSubmodules::FromConfig || !has_gitlink {
            return Ok(SubmoduleRules {
                fixed: when,
                fallback,
                rules: None,
            });
        }
        let to_ignore = |w: IgnoreSubmodules| match w {
            IgnoreSubmodules::Untracked => rgit_submodule::Ignore::Untracked,
            IgnoreSubmodules::Dirty => rgit_submodule::Ignore::Dirty,
            IgnoreSubmodules::All => rgit_submodule::Ignore::All,
            _ => rgit_submodule::Ignore::None,
        };
        let (gitmodules, notes) = rgit_porcelain::submodule::read_gitmodules(&self.repo, index)
            .map_err(|e| Error::Config { message: e.message })?;
        self.push_diagnostics(notes.into_iter().map(submodule_diagnostic));
        let rules = rgit_porcelain::submodule::IgnoreRules::new(
            &self.config,
            &gitmodules,
            None,
            true,
            to_ignore(fallback),
        )
        .map_err(|message| Error::Config { message })?;
        Ok(SubmoduleRules {
            fixed: when,
            fallback,
            rules: Some(rules),
        })
    }

    /// The state of the submodule checked out at `dir` whose recorded
    /// commit is `recorded`. Its files are compared by a status of the
    /// submodule, opened with the environment of this handle; a submodule
    /// that cannot be opened counts as clean.
    pub(crate) fn submodule_state(
        &self,
        dir: &Path,
        recorded: &ObjectId,
        rule: IgnoreSubmodules,
    ) -> rgit_porcelain::submodule::WtState {
        let mut st = rgit_porcelain::submodule::WtState::default();
        if rule == IgnoreSubmodules::All {
            return st;
        }
        let Some(head) =
            rgit_porcelain::submodule::submodule_head_or_other(dir, self.object_format())
        else {
            return st;
        };
        st.head = Some(head);
        st.new_commits = head != *recorded;
        if rule == IgnoreSubmodules::Dirty {
            return st;
        }
        let untracked = rule != IgnoreSubmodules::Untracked;
        let mut options = OpenOptions::new();
        options.env = std::sync::Arc::clone(&self.env);
        let Ok(sub) = options.open(dir) else {
            return st;
        };
        let sub_options = StatusOptions::new().untracked_files(if untracked {
            UntrackedFiles::Normal
        } else {
            UntrackedFiles::No
        });
        let Ok(status) = sub.status(sub_options) else {
            return st;
        };
        for e in &status.entries {
            match (e.state, e.submodule) {
                (State::Untracked, _) => st.untracked = true,
                // A nested submodule with only untracked content counts as
                // untracked content here.
                (
                    State::Tracked {
                        index: Change::Unmodified,
                        ..
                    },
                    Some(SubmoduleStatus {
                        new_commits: false,
                        modified: false,
                        untracked: true,
                    }),
                ) => st.untracked = true,
                _ => st.modified = true,
            }
        }
        st.untracked &= untracked;
        st
    }

    /// Staged renames and work tree renames, as asked for.
    fn renames(
        &self,
        top: &Path,
        filter: &Filter,
        options: &StatusOptions,
        changes: &mut core::Changes,
    ) -> Result<()> {
        let find = match options.renames {
            Renames::Off => return Ok(()),
            Renames::FromConfig => None,
            Renames::On => Some(None),
        };
        let config = |e: rgit_porcelain::Error| Error::Config {
            message: e.to_string(),
        };
        let core_options = core::renames::options(&self.config, None, find).map_err(config)?;
        let blob = |id: &ObjectId| self.read_kind(id, ObjectKind::Blob).unwrap_or_default();
        core::renames::staged(changes, &core_options, blob);
        let hash = self.object_format();
        let worktree = |path: &[u8], mode: u32| -> Result<Option<(ObjectId, Vec<u8>)>> {
            let file = os_path(top, path);
            let data = if core::type_bits(mode) == 0o120_000 {
                match rgit_fs::read_link_bytes(&file) {
                    Ok(t) => t,
                    Err(_) => return Ok(None),
                }
            } else {
                match std::fs::read(&file) {
                    Ok(d) => filter.to_git(path, d),
                    Err(_) => return Ok(None),
                }
            };
            let id = rgit_hash::hash_object(hash, "blob", &data).map_err(Error::corrupt)?;
            Ok(Some((id, data)))
        };
        core::renames::worktree(changes, &core_options, blob, worktree)
    }

    /// The upstream of the branch `HEAD` is on.
    fn upstream(&self, head: &Head, count: bool) -> Result<Option<UpstreamStatus>> {
        let Some(branch) = head.branch() else {
            return Ok(None);
        };
        let Some(branch) = branch.strip_prefix(b"refs/heads/") else {
            return Ok(None);
        };
        let branch = &*backend_name(branch);
        let resolve = |name: &str| self.refs_resolve(name);
        let found = self
            .with_resolver(|r| core::upstream::upstream(r, resolve, branch, head.id(), count))
            .map_err(|e| Error::corrupt_message(e.to_string()))?;
        Ok(found.map(|up| UpstreamStatus {
            name: api_name_owned(up.full),
            shorthand: api_name_owned(up.short),
            ahead_behind: match up.tracking {
                core::upstream::Tracking::Gone => AheadBehind::Gone,
                core::upstream::Tracking::Counts(ahead, behind) => {
                    AheadBehind::Counts { ahead, behind }
                }
                core::upstream::Tracking::Different => AheadBehind::Different,
            },
        }))
    }

    /// The object a full reference name leads to.
    fn refs_resolve(&self, name: &str) -> Option<ObjectId> {
        use rgit_refs::RefStore;
        self.refs.resolve_oid(name).ok().flatten()
    }

    /// The operations in progress, in the order of git's banners.
    fn operations(&self) -> Vec<InProgress> {
        use core::operation as op;
        let dir = self.git_dir();
        let hash = self.object_format();
        let full = |id: ObjectId| id.to_hex();
        let parse = |hex: String| ObjectId::from_hex(hash, hex.as_bytes()).ok();
        let mut out = Vec::new();
        if op::merging(dir) {
            out.push(InProgress::Merge);
        }
        if let Some(empty_patch) = op::am_session(dir) {
            out.push(InProgress::ApplyMailbox { empty_patch });
        }
        if let Some(s) = op::sequencing(dir, hash, full) {
            let commit = s.commit.and_then(parse);
            out.push(if s.revert {
                InProgress::Revert { commit }
            } else {
                InProgress::CherryPick { commit }
            });
        }
        if let Some(r) = op::rebasing(dir, hash, full) {
            out.push(InProgress::Rebase(RebaseInProgress {
                apply: r.apply,
                onto: r.onto,
                branch: r.branch.map(api_name_owned),
                done: r.done,
                todo: r.todo,
                editing: r.editing,
            }));
        }
        if let Some(start) = op::bisecting(dir, hash, full) {
            out.push(InProgress::Bisect {
                start: start.map(api_name_owned),
            });
        }
        out
    }

    /// The ignore rules of the work tree `top`: `.gitignore` files,
    /// `info/exclude` and `core.excludesFile` (or its default).
    pub(crate) fn excludes(&self, top: &Path) -> Excludes {
        let env: &dyn Environment = &*self.env;
        let mut excludes = Excludes::new(top);
        excludes.set_ignore_case(
            self.config
                .bool("core.ignorecase")
                .ok()
                .flatten()
                .unwrap_or(false),
        );
        let excludes_file = match self.config.path("core.excludesfile", env) {
            Ok(Some(path)) => Some(path),
            _ => default_excludes_file(|name| env.var(name)),
        };
        let info_exclude = self.common_dir().join("info").join("exclude");
        excludes.add_standard(
            excludes_file
                .as_deref()
                .map(|p| (p, p.display().to_string().into_bytes())),
            (&info_exclude, b".git/info/exclude".to_vec()),
        );
        excludes
    }

    fn untracked(
        &self,
        top: &Path,
        index: &Index,
        mode: UntrackedFiles,
        cancel: Option<&Cancel>,
    ) -> Result<Vec<BString>> {
        let excludes = self.excludes(top);
        let mut walk = UntrackedWalk {
            top,
            index,
            excludes,
            all: mode == UntrackedFiles::All,
            precompose: rgit_worktree::precompose::Precompose::new(
                rgit_worktree::precompose::supported()
                    && self
                        .config
                        .bool("core.precomposeunicode")
                        .ok()
                        .flatten()
                        .unwrap_or(false),
            ),
            cancel,
            out: Vec::new(),
            warnings: Vec::new(),
        };
        walk.walk(&mut Vec::new(), true)?;
        let ignore_warnings = walk.excludes.take_warnings();
        self.push_diagnostics(
            walk.warnings
                .into_iter()
                .chain(ignore_warnings.into_iter().map(Diagnostic::warning)),
        );
        Ok(walk.out)
    }
}

/// The mode of a work tree file as git records it (`ce_mode_from_stat`).
fn worktree_mode(repo: &Repository, meta: &std::fs::Metadata, index_mode: u32) -> u32 {
    let kind = meta.file_type();
    if kind.is_file()
        && core::type_bits(index_mode) == 0o100_000
        && !repo
            .config
            .bool("core.filemode")
            .ok()
            .flatten()
            .unwrap_or(true)
    {
        return index_mode;
    }
    if kind.is_symlink() {
        0o120_000
    } else if kind.is_dir() {
        if core::type_bits(index_mode) == 0o160_000 {
            0o160_000
        } else {
            0o040_000
        }
    } else if is_executable(meta) {
        0o100_755
    } else {
        0o100_644
    }
}

#[cfg(unix)]
fn is_executable(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o100 != 0
}

#[cfg(not(unix))]
fn is_executable(_: &std::fs::Metadata) -> bool {
    false
}

fn source(path: &[u8], score: u32) -> RenameSource {
    RenameSource {
        path: path.into(),
        similarity: u8::try_from(score.min(100)).unwrap_or(100),
    }
}

/// The entry of the status for one assembled path; `None` when it shows
/// nothing (the source of a rename, an unchanged submodule, ...).
fn entry(path: Vec<u8>, c: &core::Change) -> Option<StatusEntry> {
    let submodule = c.sub.map(|s| SubmoduleStatus {
        new_commits: s.new_commits,
        modified: s.modified,
        untracked: s.untracked,
    });
    if c.conflict_code().is_some() {
        let mask = c
            .stages
            .iter()
            .enumerate()
            .filter(|(_, s)| s.is_some())
            .fold(0, |m, (i, _)| m | 1 << i);
        let conflict = Conflict::from_stages(mask);
        return Some(StatusEntry {
            path: path.into(),
            state: State::Conflicted(conflict),
            source: None,
            worktree_source: None,
            submodule: None,
        });
    }
    let index = Change::from_letter(c.index_letter());
    let worktree = Change::from_letter(c.wt);
    if index == Change::Unmodified && worktree == Change::Unmodified {
        return None;
    }
    Some(StatusEntry {
        path: path.into(),
        state: State::Tracked { index, worktree },
        source: c.rename.as_ref().map(|r| source(&r.0, r.2)),
        worktree_source: c.wt_rename.as_ref().map(|r| source(&r.from, r.score)),
        submodule,
    })
}
