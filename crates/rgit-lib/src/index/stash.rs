// SPDX-License-Identifier: MIT
//! `git stash` ([`Repository::stash_push`], [`Repository::stashes`],
//! [`Repository::stash_apply`], [`Repository::stash_pop`],
//! [`Repository::stash_drop`]), built from the stash layout of
//! [`rgit_porcelain::stash`], the merge of the facade and
//! [`Repository::restore`].

mod steps;

use std::sync::{Arc, Mutex};

use bstr::{BStr, BString};
use rgit_hash::ObjectId;
use rgit_merge::MergeResult;
use rgit_object::ObjectKind;
use rgit_porcelain::messages::stash as msg;
use rgit_porcelain::stash as ps;
use rgit_refs::reflog::FilesReflog;

use crate::diff::{Diff, DiffOptions};
use crate::merge::MergeConflict;
use crate::{Error, Repository, Result, SwitchOptions};

// The code of the guides is compiled with the doc tests.
#[cfg(doctest)]
#[doc = include_str!("../../../../docs/library/stash.md")]
struct StashGuide;

#[cfg(doctest)]
#[doc = include_str!("../../../../docs/library/index-and-commit.md")]
struct IndexAndCommitGuide;

/// The options of [`Repository::stash_push`].
///
/// ```
/// // `git stash push --keep-index -m "wip" -- src`
/// let options = rgit::StashOptions::new()
///     .message("wip")
///     .keep_index(true)
///     .paths(["src"]);
/// ```
#[derive(Debug, Clone, Default)]
pub struct StashOptions {
    message: Option<String>,
    keep_index: Option<bool>,
    include_untracked: bool,
    include_ignored: bool,
    staged: bool,
    paths: Vec<BString>,
    run_hooks: bool,
    cancel: Option<crate::Cancel>,
    patch: Option<HunkSelector>,
}

/// One hunk [`StashOptions::patch`] offers: a change of a tracked file
/// between `HEAD` and the work tree, as `git stash -p` shows it.
#[derive(Debug, Clone, Copy)]
pub struct StashHunk<'a> {
    path: &'a BStr,
    text: &'a BStr,
}

impl<'a> StashHunk<'a> {
    /// The file, from the top of the work tree.
    #[must_use]
    pub fn path(&self) -> &'a BStr {
        self.path
    }

    /// The hunk as `git diff` prints it, from the `@@ -a,b +c,d @@` line
    /// on (three lines of context); empty for the deletion of the file.
    #[must_use]
    pub fn text(&self) -> &'a BStr {
        self.text
    }

    /// Whether the hunk is the deletion of the whole file.
    #[must_use]
    pub fn is_deletion(&self) -> bool {
        self.text.is_empty()
    }
}

/// The hunk selection of [`StashOptions::patch`], shared by the clones of
/// the options.
#[derive(Clone)]
pub(crate) struct HunkSelector(pub(crate) Arc<Mutex<SelectHunk>>);

/// The callback of [`StashOptions::patch`].
type SelectHunk = dyn FnMut(&StashHunk<'_>) -> bool + Send;

impl std::fmt::Debug for HunkSelector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HunkSelector")
    }
}

impl HunkSelector {
    pub(crate) fn select(&self, path: &[u8], text: &[u8]) -> bool {
        let hunk = StashHunk {
            path: BStr::new(path),
            text: BStr::new(text),
        };
        let mut f = self.0.lock().unwrap_or_else(|e| e.into_inner());
        f(&hunk)
    }
}

impl StashOptions {
    /// Stash the changes of the index and of the tracked files, as
    /// `git stash` does.
    #[must_use]
    pub fn new() -> StashOptions {
        StashOptions::default()
    }

    /// The message of the entry (`-m`): `On <branch>: <message>`
    /// instead of `WIP on <branch>: <commit> <subject>`.
    #[must_use]
    pub fn message(mut self, message: impl Into<String>) -> StashOptions {
        self.message = Some(message.into());
        self
    }

    /// Leave the staged changes in the index and the work tree
    /// (`--keep-index`).
    #[must_use]
    pub fn keep_index(mut self, yes: bool) -> StashOptions {
        self.keep_index = Some(yes);
        self
    }

    /// Stash only the hunks `select` picks (`git stash -p`): it is called
    /// for every hunk of the changes between `HEAD` and the work tree of
    /// the tracked files (below [`StashOptions::paths`]), in path order,
    /// and returns whether to stash it. The entry's work tree state is
    /// `HEAD` with the picked hunks; they leave the work tree, the rest
    /// stays. The index stays too unless [`StashOptions::keep_index`] is
    /// set to false (as `--patch` implies `--keep-index`). Binary files
    /// and mode changes are not offered.
    ///
    /// ```
    /// // Stash the changes to `src/` that touch `TODO` lines.
    /// let options = rgit::StashOptions::new().patch(|hunk| {
    ///     hunk.path().starts_with(b"src/") && hunk.text().windows(4).any(|w| w == b"TODO")
    /// });
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn patch(
        mut self,
        select: impl FnMut(&StashHunk<'_>) -> bool + Send + 'static,
    ) -> StashOptions {
        self.patch = Some(HunkSelector(Arc::new(Mutex::new(select))));
        self
    }

    /// Stash the untracked (not ignored) files too and remove them
    /// (`--include-untracked`).
    #[must_use]
    pub fn include_untracked(mut self, yes: bool) -> StashOptions {
        self.include_untracked = yes;
        self
    }

    /// Stash the untracked files including the ignored ones and remove
    /// them (`--all`).
    #[must_use]
    pub fn include_ignored(mut self, yes: bool) -> StashOptions {
        self.include_ignored = yes;
        self
    }

    /// Run the `reference-transaction` hook for the update of
    /// `refs/stash`, as `git stash` does (default: no hooks). What it
    /// writes goes to [`Repository::take_diagnostics`].
    #[must_use]
    pub fn run_hooks(mut self, yes: bool) -> StashOptions {
        self.run_hooks = yes;
        self
    }

    /// Stop with [`Error::Cancelled`](crate::Error::Cancelled) once
    /// `cancel` is cancelled. The token is checked before the operation
    /// starts, so a cancelled operation leaves the repository as it was.
    ///
    /// ```
    /// let cancel = rgit::Cancel::new();
    /// let options = rgit::StashOptions::new().cancel(cancel.clone());
    /// // Any thread can stop the operation with `cancel.cancel()`.
    /// cancel.cancel();
    /// # let _ = options;
    /// ```
    pub fn cancel(mut self, cancel: crate::Cancel) -> StashOptions {
        self.cancel = Some(cancel);
        self
    }

    /// Stash only the staged changes (`--staged`). They are taken out of
    /// the work tree by applying them in reverse, so later changes to
    /// the same files stay.
    #[must_use]
    pub fn staged(mut self, yes: bool) -> StashOptions {
        self.staged = yes;
        self
    }

    /// Stash only the changes below these pathspecs (from the top of the
    /// work tree).
    #[must_use]
    pub fn paths<I, S>(mut self, pathspecs: I) -> StashOptions
    where
        I: IntoIterator<Item = S>,
        S: AsRef<[u8]>,
    {
        self.paths = pathspecs
            .into_iter()
            .map(|s| BString::from(s.as_ref()))
            .collect();
        self
    }
}

/// The options of [`Repository::stash_apply`] and
/// [`Repository::stash_pop`].
#[derive(Debug, Clone, Default)]
pub struct StashApplyOptions {
    index: bool,
    run_hooks: bool,
    cancel: Option<crate::Cancel>,
}

impl StashApplyOptions {
    /// Apply the stashed changes to the work tree; files the stash added
    /// are staged, other staged changes are not restored.
    #[must_use]
    pub fn new() -> StashApplyOptions {
        StashApplyOptions::default()
    }

    /// Restore the stashed index too (`--index`).
    #[must_use]
    pub fn index(mut self, yes: bool) -> StashApplyOptions {
        self.index = yes;
        self
    }

    /// Run the `reference-transaction` hook when a pop drops the entry
    /// (default: no hooks).
    #[must_use]
    pub fn run_hooks(mut self, yes: bool) -> StashApplyOptions {
        self.run_hooks = yes;
        self
    }

    /// Stop with [`Error::Cancelled`](crate::Error::Cancelled) once
    /// `cancel` is cancelled. The token is checked before the operation
    /// starts, so a cancelled operation leaves the repository as it was.
    ///
    /// ```
    /// let cancel = rgit::Cancel::new();
    /// let options = rgit::StashApplyOptions::new().cancel(cancel.clone());
    /// // Any thread can stop the operation with `cancel.cancel()`.
    /// cancel.cancel();
    /// # let _ = options;
    /// ```
    pub fn cancel(mut self, cancel: crate::Cancel) -> StashApplyOptions {
        self.cancel = Some(cancel);
        self
    }
}

/// Which files [`Repository::stash_show`] compares.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum StashShow {
    /// The tracked files (`git stash show`).
    #[default]
    Tracked,
    /// The tracked and the untracked files (`--include-untracked`).
    IncludeUntracked,
    /// Only the untracked files (`--only-untracked`).
    OnlyUntracked,
}

/// What `git stash show` shows without options, from the configuration
/// ([`Repository::stash_show_settings`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct StashShowSettings {
    /// The files: `stash.showIncludeUntracked` (default: the tracked
    /// files only).
    pub show: StashShow,
    /// `stash.showStat` (default true): the `--stat` summary.
    pub stat: bool,
    /// `stash.showPatch` (default false): the patch.
    pub patch: bool,
}

/// One entry of the stash ([`Repository::stashes`]).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Stash {
    /// Its stash commit (`stash@{n}`); its first parent is the commit
    /// `HEAD` was at, its tree the stashed work tree.
    pub id: ObjectId,
    /// The message (`WIP on main: 1234567 subject`, `On main: <message>`).
    pub message: BString,
}

/// How [`Repository::stash_apply`] ended.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum StashOutcome {
    /// The changes are applied.
    Applied,
    /// The changes are applied with conflicts, recorded in the index and
    /// marked in the files; a pop keeps the entry.
    Conflicts {
        /// The conflicted paths.
        conflicts: Vec<MergeConflict>,
    },
}

fn refused(message: impl Into<String>) -> Error {
    Error::Refused {
        message: message.into(),
        diagnostics: Vec::new(),
    }
}

fn conflict(message: impl Into<String>, paths: Vec<BString>) -> Error {
    Error::Conflict {
        message: message.into(),
        paths,
        diagnostics: Vec::new(),
    }
}

/// `path` as a pathspec that matches only itself.
fn literal(path: &[u8]) -> BString {
    let mut s = BString::from(":(literal)");
    s.extend_from_slice(path);
    s
}

impl Repository {
    /// The stash reflog of the repository.
    fn stash_reflog(&self) -> FilesReflog {
        FilesReflog::new(self.git_dir(), self.common_dir(), self.object_format())
            .with_shared(self.shared())
    }

    /// Save the local changes as a new stash entry (`stash@{0}`) and
    /// remove them from the index and the work tree, as `git stash push`
    /// does. Returns the stash commit, `None` when there is nothing to
    /// save ("No local changes to save").
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open("/path/to/checkout")?;
    /// if let Some(id) = repo.stash_push(rgit::StashOptions::new().message("wip"))? {
    ///     println!("stashed as {id}");
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::BareRepository`]; [`Error::Refused`] before the first
    /// commit ("You do not have the initial commit yet") and for
    /// [`StashOptions::staged`] without staged changes;
    /// [`Error::InvalidArgument`] for `staged` with `include_untracked`
    /// or a bad pathspec; [`Error::Conflict`] with unmerged paths, and
    /// for `staged` when a path with staged changes has unstaged ones
    /// too (they would be lost); [`Error::Locked`] when another writer
    /// holds the index.
    pub fn stash_push(&self, options: StashOptions) -> Result<Option<ObjectId>> {
        Ok(self.stash_new(&options, true)?.map(|c| c.w))
    }

    /// Records the commits of a new entry like [`Repository::stash_push`]
    /// and returns the stash commit, but neither stores it in the stash
    /// nor removes the changes (`git stash create`); store it with
    /// [`Repository::stash_store`]. `None` when there is nothing to save.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open("/path/to/checkout")?;
    /// if let Some(id) = repo.stash_create(rgit::StashOptions::new())? {
    ///     repo.stash_store(id, Some("snapshot"))?;
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// As [`Repository::stash_push`].
    pub fn stash_create(&self, options: StashOptions) -> Result<Option<ObjectId>> {
        Ok(self.stash_new(&options, false)?.map(|c| c.w))
    }

    /// `push` (with `store`) or `create`.
    fn stash_new(&self, options: &StashOptions, push: bool) -> Result<Option<ps::Created>> {
        crate::cancel::check(options.cancel.as_ref())?;
        self.require_work_dir()?;
        if options.staged && (options.include_untracked || options.include_ignored) {
            return Err(Error::InvalidArgument {
                argument: "staged".into(),
                message: msg::STAGED_WITH_UNTRACKED.into(),
            });
        }
        let opts = ps::PushOptions {
            message: options.message.as_deref(),
            untracked: if options.include_ignored {
                ps::Untracked::All
            } else if options.include_untracked {
                ps::Untracked::Normal
            } else {
                ps::Untracked::None
            },
            keep_index: options.keep_index.unwrap_or(options.patch.is_some()),
            staged: options.staged,
            patch: options.patch.is_some(),
            pathspec: !options.paths.is_empty(),
            quiet: true,
        };
        let mut steps = steps::Push::new(self, &options.paths, options.run_hooks)?;
        steps.patch = options.patch.clone();
        if push {
            return ps::push(&mut steps, &opts);
        }
        use ps::PushSteps;
        if !steps.refresh()? {
            return Err(steps.fail(ps::Failure::CannotSaveIndex));
        }
        let Some(head) = steps.head()? else {
            return Err(steps.fail(ps::Failure::NoInitialCommit));
        };
        ps::create(&mut steps, &head, &opts)
    }

    /// Stores the stash commit `id` (from [`Repository::stash_create`]) as
    /// `stash@{0}` with `message` (default `Created via "git stash
    /// store".`), as `git stash store` does.
    ///
    /// # Errors
    /// [`Error::InvalidArgument`] when `id` is not a stash commit (a
    /// commit with at least two parents); [`Error::Refused`] when the
    /// reference cannot be updated.
    pub fn stash_store(&self, id: ObjectId, message: Option<&str>) -> Result<()> {
        self.stash_store_cancellable(id, message, None)
    }

    /// [`Repository::stash_store`] that stops with
    /// [`Error::Cancelled`] before it writes when `cancel` is cancelled.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let cancel = rgit::Cancel::new();
    /// if let Some(id) = repo.stash_create(rgit::StashOptions::new())? {
    ///     repo.stash_store_with(id, Some("saved"), &cancel)?;
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// As [`Repository::stash_store`], and [`Error::Cancelled`].
    pub fn stash_store_with(
        &self,
        id: ObjectId,
        message: Option<&str>,
        cancel: &crate::Cancel,
    ) -> Result<()> {
        self.stash_store_cancellable(id, message, Some(cancel))
    }

    fn stash_store_cancellable(
        &self,
        id: ObjectId,
        message: Option<&str>,
        cancel: Option<&crate::Cancel>,
    ) -> Result<()> {
        crate::cancel::check(cancel)?;
        let stash_like = self
            .read_kind(&id, ObjectKind::Commit)
            .ok()
            .and_then(|data| rgit_object::Commit::parse(self.object_format(), &data).ok())
            .is_some_and(|c| c.parents().is_ok_and(|p| p.len() >= 2));
        if !stash_like {
            return Err(Error::InvalidArgument {
                argument: id.to_hex(),
                message: msg::not_stash_like(&id.to_hex()),
            });
        }
        steps::store(self, id, message.unwrap_or(msg::STORE_DEFAULT_MSG), false)
    }

    /// Removes all stash entries (`git stash clear`).
    ///
    /// # Errors
    /// [`Error::Refused`] when `refs/stash` cannot be deleted;
    /// [`Error::Locked`] when another writer holds it.
    pub fn stash_clear(&self) -> Result<()> {
        self.stash_clear_cancellable(None)
    }

    /// [`Repository::stash_clear`] that stops with [`Error::Cancelled`]
    /// before it writes when `cancel` is cancelled.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// repo.stash_clear_with(&rgit::Cancel::new())?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// As [`Repository::stash_clear`], and [`Error::Cancelled`].
    pub fn stash_clear_with(&self, cancel: &crate::Cancel) -> Result<()> {
        self.stash_clear_cancellable(Some(cancel))
    }

    fn stash_clear_cancellable(&self, cancel: Option<&crate::Cancel>) -> Result<()> {
        crate::cancel::check(cancel)?;
        let store = self.ref_store()?;
        if rgit_refs::RefStore::resolve_oid(&store, ps::STASH_REF)
            .ok()
            .flatten()
            .is_some()
        {
            let kinds = crate::branch::Kinds(&self.odb);
            let mut hooks = self.update_hooks(&kinds, None)?.without_reflogs();
            let mut tx = rgit_refs::Transaction::new(&store);
            tx.push(rgit_refs::RefUpdate::delete(
                ps::STASH_REF,
                self.object_format(),
                None,
            ))
            .and_then(|()| tx.commit(&mut hooks))
            .map_err(|e| refused(e.to_string()))?;
        }
        let _ = self.stash_reflog().delete(ps::STASH_REF);
        Ok(())
    }

    /// The changes `stash@{n}` saved, as `git stash show` compares them:
    /// the commit `HEAD` was at against the stashed work tree, with
    /// [`StashShow`] the untracked files too or only them. Show it with
    /// [`Diff::write_stat`] (the default of `git stash show`) or
    /// [`Diff::write_patch`] (`-p`).
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open("/path/to/checkout")?;
    /// let diff = repo.stash_show(0, rgit::StashShow::Tracked)?;
    /// diff.write_stat(&mut std::io::stdout(), &Default::default())?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// With [`StashShow::IncludeUntracked`] the combined tree of the
    /// tracked and untracked files is written to the object database
    /// (git keeps it in a temporary index).
    ///
    /// # Errors
    /// [`Error::Refused`] without stash entries;
    /// [`Error::RevisionNotFound`] for a missing `n`; as
    /// [`Repository::diff`].
    pub fn stash_show(&self, n: usize, show: StashShow) -> Result<Diff<'_>> {
        let p = self.stash_parts(n)?;
        let options = match (show, p.u_tree) {
            (StashShow::Tracked, _) | (StashShow::IncludeUntracked, None) => {
                DiffOptions::tree_to_tree(Some(p.b_tree), Some(p.w_tree))
            }
            (StashShow::OnlyUntracked, None) => DiffOptions::tree_to_tree(None, None),
            (StashShow::OnlyUntracked, Some(u)) => DiffOptions::tree_to_tree(None, Some(u)),
            (StashShow::IncludeUntracked, Some(u)) => {
                let odb = &*self.odb;
                let corrupt = |e: rgit_unpack::Error| Error::corrupt_message(e.to_string());
                let mut index = rgit_index::Index::new(self.object_format());
                let add = rgit_index::AddOptions {
                    ok_to_replace: true,
                    ..Default::default()
                };
                for e in rgit_unpack::tree_entries(odb, &p.w_tree).map_err(corrupt)? {
                    index.add(e, add).map_err(Error::corrupt)?;
                }
                for e in rgit_unpack::tree_entries(odb, &u).map_err(corrupt)? {
                    index.add(e, add).map_err(Error::corrupt)?;
                }
                let tree = rgit_commit::write_tree(&self.odb, &index, &Default::default())
                    .map_err(|e| Error::corrupt_message(e.to_string()))?;
                DiffOptions::tree_to_tree(Some(p.b_tree), Some(tree))
            }
        };
        self.diff(options)
    }

    /// What `git stash show` shows without options:
    /// `stash.showIncludeUntracked`, `stash.showStat` and
    /// `stash.showPatch` of the configuration.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open("/path/to/checkout")?;
    /// let settings = repo.stash_show_settings();
    /// let diff = repo.stash_show(0, settings.show)?;
    /// if settings.patch {
    ///     diff.write_patch(&mut std::io::stdout())?;
    /// }
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn stash_show_settings(&self) -> StashShowSettings {
        let flag =
            |key: &str, default: bool| self.config.bool(key).ok().flatten().unwrap_or(default);
        StashShowSettings {
            show: if flag("stash.showincludeuntracked", false) {
                StashShow::IncludeUntracked
            } else {
                StashShow::Tracked
            },
            stat: flag("stash.showstat", true),
            patch: flag("stash.showpatch", false),
        }
    }

    /// Writes `stash@{n}` to `out` as `git stash show` does without
    /// options: the files and formats of
    /// [`Repository::stash_show_settings`] (the summary of `--stat`,
    /// then, after an empty line, the patch), with the `diff.*` settings
    /// of the repository. Nothing when both formats are off.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open("/path/to/checkout")?;
    /// repo.write_stash_show(0, &mut std::io::stdout())?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// As [`Repository::stash_show`]; [`Error::Io`] when `out` fails.
    pub fn write_stash_show(&self, n: usize, out: &mut impl std::io::Write) -> Result<()> {
        let settings = self.stash_show_settings();
        if !settings.stat && !settings.patch {
            return Ok(());
        }
        let diff = self.stash_show(n, settings.show)?;
        if settings.stat {
            diff.write_stat(out, &Default::default())?;
        }
        if settings.patch {
            if settings.stat && !diff.is_empty() {
                out.write_all(b"\n").map_err(|e| Error::io("<output>", e))?;
            }
            diff.write_patch(out)?;
        }
        Ok(())
    }

    /// Creates the branch `name` at the commit `stash@{n}` was made on,
    /// switches to it, applies the entry with its index and drops it when
    /// it applied cleanly (`git stash branch`).
    ///
    /// # Errors
    /// As [`Repository::switch`] (an existing branch, local changes in
    /// the way) and [`Repository::stash_pop`].
    pub fn stash_branch(&self, name: impl AsRef<[u8]>, n: usize) -> Result<StashOutcome> {
        self.stash_branch_with(name, n, StashApplyOptions::new())
    }

    /// [`Repository::stash_branch`] with `options` (hooks, a
    /// [`Cancel`](crate::Cancel) token checked before the switch and
    /// before the application); the index is always restored.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let cancel = rgit::Cancel::new();
    /// repo.stash_branch_with("rescued", 0, rgit::StashApplyOptions::new().cancel(cancel))?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// As [`Repository::stash_branch`], and [`Error::Cancelled`].
    pub fn stash_branch_with(
        &self,
        name: impl AsRef<[u8]>,
        n: usize,
        options: StashApplyOptions,
    ) -> Result<StashOutcome> {
        crate::cancel::check(options.cancel.as_ref())?;
        let p = self.stash_parts(n)?;
        let start = p.b_commit.to_hex();
        let mut switch = SwitchOptions::create(name, Some(start.as_bytes()));
        if let Some(c) = &options.cancel {
            switch = switch.cancel(c.clone());
        }
        self.switch(switch)?;
        self.stash_pop(n, options.index(true))
    }

    /// The stash entries, newest (`stash@{0}`) first, as `git stash list`
    /// shows them.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// for (n, stash) in repo.stashes()?.iter().enumerate() {
    ///     println!("stash@{{{n}}}: {}", stash.message);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// None so far: an unreadable stash reflog counts as empty.
    pub fn stashes(&self) -> Result<Vec<Stash>> {
        Ok(ps::entries(&self.stash_reflog())
            .into_iter()
            .map(|e| Stash {
                id: e.new,
                message: e.message.into(),
            })
            .collect())
    }

    /// The parts of `stash@{n}`.
    fn stash_parts(&self, n: usize) -> Result<ps::Parts> {
        let name = format!("{}@{{{n}}}", ps::STASH_REF);
        let entries = ps::entries(&self.stash_reflog());
        let Some(entry) = entries.get(n) else {
            return Err(if entries.is_empty() {
                refused(msg::NO_ENTRIES)
            } else {
                Error::RevisionNotFound { spec: name.into() }
            });
        };
        let hash = self.object_format();
        let read_commit = |id: &ObjectId| {
            let data = self.read_kind(id, ObjectKind::Commit).ok()?;
            rgit_object::Commit::parse(hash, &data).ok()
        };
        ps::parts(&read_commit, entry.new)
            .ok_or_else(|| Error::corrupt_message(msg::not_stash_like(&name)))
    }

    /// The merge of the stash: `theirs` onto `ours` from `base`, with
    /// git's labels.
    fn stash_merge(&self, base: ObjectId, ours: ObjectId, theirs: ObjectId) -> Result<MergeResult> {
        let opts = self.engine_options(
            &[],
            [
                msg::LABEL_BASE.as_bytes(),
                msg::LABEL_OURS.as_bytes(),
                msg::LABEL_THEIRS.as_bytes(),
            ],
            true,
        )?;
        rgit_merge::merge_trees(&*self.odb, &base, &ours, &theirs, &opts)
            .map_err(crate::merge::merge_error)
    }

    /// Apply `stash@{n}` to the index and the work tree, as
    /// `git stash apply` does: the stashed changes are merged into the
    /// current ones (with "Updated upstream" and "Stashed changes" as the
    /// labels of conflicts), the stashed untracked files are written
    /// back, and the entry stays.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open("/path/to/checkout")?;
    /// match repo.stash_apply(0, rgit::StashApplyOptions::new().index(true))? {
    ///     rgit::StashOutcome::Applied => {}
    ///     rgit::StashOutcome::Conflicts { conflicts } => {
    ///         for c in conflicts {
    ///             println!("CONFLICT in {}", c.path);
    ///         }
    ///     }
    ///     _ => {}
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::BareRepository`]; [`Error::Refused`] without stash
    /// entries; [`Error::RevisionNotFound`] for a missing `n`;
    /// [`Error::Conflict`] with unmerged paths ("Cannot apply a stash in
    /// the middle of a merge"), for local changes the application would
    /// overwrite, a stashed untracked file that exists, and with
    /// [`StashApplyOptions::index`] when the index does not merge
    /// cleanly ("Conflicts in index. Try without --index."); nothing is
    /// changed then. [`Error::Locked`] when another writer holds the
    /// index.
    pub fn stash_apply(&self, n: usize, options: StashApplyOptions) -> Result<StashOutcome> {
        crate::cancel::check(options.cancel.as_ref())?;
        let p = self.stash_parts(n)?;
        self.stash_apply_parts(&p, options)
    }

    /// Applies the stash commit `w` that is not in the stash list (the
    /// autostash of a merge).
    pub(crate) fn stash_apply_commit(&self, w: ObjectId) -> Result<StashOutcome> {
        let hash = self.object_format();
        let read_commit = |id: &ObjectId| {
            let data = self.read_kind(id, ObjectKind::Commit).ok()?;
            rgit_object::Commit::parse(hash, &data).ok()
        };
        let p = ps::parts(&read_commit, w)
            .ok_or_else(|| Error::corrupt_message(msg::not_stash_like(&w.to_hex())))?;
        self.stash_apply_parts(&p, StashApplyOptions::new())
    }

    fn stash_apply_parts(&self, p: &ps::Parts, options: StashApplyOptions) -> Result<StashOutcome> {
        let mut steps = steps::Apply::new(self)?;
        let applied = ps::apply(
            &mut steps,
            p,
            ps::ApplyOptions {
                index: options.index,
                quiet: true,
            },
        )?;
        match applied {
            ps::Applied::Clean => Ok(StashOutcome::Applied),
            ps::Applied::Conflicts => Ok(StashOutcome::Conflicts {
                conflicts: steps.conflicts,
            }),
            // `--index` that does not merge exits with 1 before anything
            // is changed; a refused merge says why itself.
            ps::Applied::Failed(code) => Err(steps.failure(code == 1)),
        }
    }

    /// [`Repository::stash_apply`], then drop the entry unless the
    /// application stopped at conflicts (`git stash pop`).
    ///
    /// # Errors
    /// As [`Repository::stash_apply`] and [`Repository::stash_drop`].
    pub fn stash_pop(&self, n: usize, options: StashApplyOptions) -> Result<StashOutcome> {
        let run_hooks = options.run_hooks;
        let outcome = self.stash_apply(n, options)?;
        if outcome == StashOutcome::Applied {
            self.stash_drop_inner(n, run_hooks)?;
        }
        Ok(outcome)
    }

    /// Remove `stash@{n}` from the stash (`git stash drop`); returns its
    /// stash commit. The entries after it move up by one.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let dropped = repo.stash_drop(0)?;
    /// println!("Dropped stash@{{0}} ({dropped})");
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::Refused`] without stash entries or when the reference
    /// cannot be updated; [`Error::RevisionNotFound`] for a missing `n`;
    /// [`Error::Locked`] when another writer holds `refs/stash`.
    pub fn stash_drop(&self, n: usize) -> Result<ObjectId> {
        self.stash_drop_inner(n, false)
    }

    /// [`Repository::stash_drop`] that stops with [`Error::Cancelled`]
    /// before it writes when `cancel` is cancelled.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// repo.stash_drop_with(0, &rgit::Cancel::new())?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// As [`Repository::stash_drop`], and [`Error::Cancelled`].
    pub fn stash_drop_with(&self, n: usize, cancel: &crate::Cancel) -> Result<ObjectId> {
        cancel.check()?;
        self.stash_drop_inner(n, false)
    }

    fn stash_drop_inner(&self, n: usize, run_hooks: bool) -> Result<ObjectId> {
        let logs = self.stash_reflog();
        let entries = ps::entries(&logs);
        let Some(id) = entries.get(n).map(|e| e.new) else {
            return Err(if entries.is_empty() {
                refused(msg::NO_ENTRIES)
            } else {
                Error::RevisionNotFound {
                    spec: format!("{}@{{{n}}}", ps::STASH_REF).into(),
                }
            });
        };
        let ref_hooks = self.ref_hooks(run_hooks)?;
        let kinds = crate::branch::Kinds(&self.odb);
        let mut hooks = self
            .update_hooks(&kinds, ref_hooks.as_ref())?
            .without_reflogs();
        ps::drop_entry(
            &self.ref_store()?,
            &mut hooks,
            &logs,
            self.object_format(),
            entries,
            n,
        )
        .map_err(refused)?;
        Ok(id)
    }
}
