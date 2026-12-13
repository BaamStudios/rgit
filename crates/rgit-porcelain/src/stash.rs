// SPDX-License-Identifier: MIT
//! The stash as git stores it (ADR 0005, step 7, #729): a stash entry is
//! a commit `W` (the work tree state) with the parents `B` (`HEAD` when it
//! was made), `I` (the index) and, with untracked files, `U`; the entries
//! are the reflog of `refs/stash`, newest first.
//!
//! This module reads entries ([`entries`], [`parts`], [`reflog_position`]),
//! writes them ([`push`], [`create`], [`store`]) and removes them
//! ([`drop_entry`]); [`keep_new`] is the index after an application
//! without `--index`. The command line and the library build `push`,
//! `apply`, `pop` and `branch` from these.

use rgit_hash::{HashKind, ObjectId};
use rgit_ident::ident::{Resolver, Role, Strictness};
use rgit_index::{AddOptions, Entry, Index, Mode, PathOptions, Stage};
use rgit_object::{Commit, Signature, SignatureRef};
use rgit_odb::ObjectDatabase;
use rgit_refs::reflog::{Entry as ReflogEntry, FilesReflog};
use rgit_refs::{RefHooks, RefStore, RefUpdate, Transaction};

use crate::error::{Error, Result};
use crate::messages::stash as msg;

/// The reference whose reflog holds the stash entries.
pub const STASH_REF: &str = "refs/stash";

/// The parts of a stash entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Parts {
    /// The stash commit `W`.
    pub w: ObjectId,
    /// Its tree: the work tree state.
    pub w_tree: ObjectId,
    /// `B`: the commit `HEAD` was at.
    pub b_commit: ObjectId,
    /// The tree of `B`.
    pub b_tree: ObjectId,
    /// The tree of `I`: the index.
    pub i_tree: ObjectId,
    /// The tree of `U`, the untracked files, if they were stashed.
    pub u_tree: Option<ObjectId>,
}

/// The parts of the stash-like commit `w`, reading commits with
/// `read_commit`; `None` when `w` is not stash-like (`'<rev>' is not a
/// stash-like commit`).
pub fn parts(read_commit: &dyn Fn(&ObjectId) -> Option<Commit>, w: ObjectId) -> Option<Parts> {
    let tree_and_parents = |id: &ObjectId| -> Option<(ObjectId, Vec<ObjectId>)> {
        let c = read_commit(id)?;
        Some((c.tree().ok()?, c.parents().ok()?))
    };
    let (w_tree, parents) = tree_and_parents(&w)?;
    if parents.len() < 2 {
        return None;
    }
    let (b_tree, _) = tree_and_parents(&parents[0])?;
    let (i_tree, _) = tree_and_parents(&parents[1])?;
    let u_tree = match parents.get(2) {
        Some(u) => Some(tree_and_parents(u)?.0),
        None => None,
    };
    Some(Parts {
        w,
        w_tree,
        b_commit: parents[0],
        b_tree,
        i_tree,
        u_tree,
    })
}

/// The entries of the stash reflog in `logs`, newest first
/// (`stash@{0}` first).
#[must_use]
pub fn entries(logs: &FilesReflog) -> Vec<ReflogEntry> {
    let mut v = logs.read(STASH_REF).ok().flatten().unwrap_or_default();
    v.reverse();
    v
}

/// The position (newest first) in `entries` of the entry `rev`
/// (`<ref>@{<n>}` or `<ref>@{<date>}`) names.
#[must_use]
pub fn reflog_position(
    rev: &str,
    entries: &[ReflogEntry],
    date: &rgit_date::DateContext,
) -> Option<usize> {
    let start = rev.find("@{")?;
    let spec = rev[start + 2..].strip_suffix('}')?;
    match rgit_refs::reflog::Selector::parse(spec, date)? {
        rgit_refs::reflog::Selector::Nth(n) => (n < entries.len()).then_some(n),
        sel => {
            let mut oldest_first: Vec<ReflogEntry> = entries.to_vec();
            oldest_first.reverse();
            let target = rgit_refs::reflog::lookup::Target {
                refname: STASH_REF,
                display: STASH_REF,
                current: None,
            };
            let r = rgit_refs::reflog::resolve(&oldest_first, sel, target).ok()?;
            r.index.map(|i| entries.len() - 1 - i)
        }
    }
}

/// Removes the entry at `pos` of `entries` (newest first) from the stash
/// reflog: `refs/stash` moves to the newest remaining entry (or is
/// deleted with its reflog after the last one) and the old values of the
/// remaining entries are rewritten so the chain stays continuous.
/// `hooks` must not write reflog entries of their own.
///
/// # Errors
/// git's text of the failed reference or reflog update.
pub fn drop_entry(
    store: &dyn RefStore,
    hooks: &mut dyn RefHooks,
    logs: &FilesReflog,
    hash: HashKind,
    mut entries: Vec<ReflogEntry>,
    pos: usize,
) -> std::result::Result<(), String> {
    entries.remove(pos);
    entries.reverse();
    let mut prev = hash.null();
    for e in &mut entries {
        e.old = prev;
        prev = e.new;
    }
    let mut tx = Transaction::new(store);
    match entries.last() {
        None => {
            tx.push(RefUpdate::delete(STASH_REF, hash, None))
                .and_then(|()| tx.commit(hooks))
                .map_err(|e| e.to_string())?;
            let _ = logs.delete(STASH_REF);
        }
        Some(newest) => {
            tx.push(RefUpdate::update(STASH_REF, newest.new, None))
                .and_then(|()| tx.commit(hooks))
                .map_err(|e| e.to_string())?;
            logs.write_entries(STASH_REF, &entries)
                .map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

/// Points `refs/stash` at the stash commit `w` with the reflog entry
/// `message` (`git stash store`).
///
/// # Errors
/// git's text of the failed update.
pub fn store(
    store: &dyn RefStore,
    hooks: &mut dyn RefHooks,
    w: ObjectId,
    message: &str,
) -> std::result::Result<(), String> {
    let update = RefUpdate::update(STASH_REF, w, None)
        .message(message)
        .create_reflog(true);
    let mut tx = Transaction::new(store);
    tx.push(update)
        .and_then(|()| tx.commit(hooks))
        .map_err(|e| e.to_string())
}

/// Why [`signature`] failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignatureError {
    /// The date of the environment cannot be parsed: what git prints
    /// (with its `fatal: ` and line feed).
    Date(String),
    /// The identity does not parse as a signature (its text).
    Invalid(String),
}

/// The identity for `role` of a stash commit; without a configured one,
/// git's fallback identity (`git stash <git@stash>`) instead of failing.
///
/// # Errors
/// [`SignatureError`].
pub fn signature(
    resolver: &Resolver<'_>,
    role: Role,
) -> std::result::Result<Signature, SignatureError> {
    let raw = match resolver.ident(role, Strictness::Strict) {
        Ok(ident) => ident.to_bstring().to_vec(),
        Err(_) => {
            let (time, tz) = resolver
                .date(role)
                .map_err(|e| SignatureError::Date(e.stderr_text()))?;
            let sign = if tz < 0 { '-' } else { '+' };
            format!(
                "{} <{}> {time} {sign}{:04}",
                msg::FALLBACK_NAME,
                msg::FALLBACK_EMAIL,
                tz.abs()
            )
            .into_bytes()
        }
    };
    SignatureRef::parse(&raw)
        .and_then(|s| s.to_owned())
        .ok_or_else(|| SignatureError::Invalid(String::from_utf8_lossy(&raw).into_owned()))
}

/// `<branch>: <abbrev> <subject>`, what the messages of a stash entry
/// start with (`branch` is [`crate::messages::stash::NO_BRANCH`] on a
/// detached `HEAD`).
#[must_use]
pub fn base_message(branch: &str, abbrev: &str, subject: &str) -> String {
    format!("{branch}: {abbrev} {subject}")
}

/// Where a line of a stash operation goes, as git prints it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Out {
    /// Standard output.
    Stdout,
    /// Standard error, as it is.
    Stderr,
    /// Standard error with `error: ` in front.
    Error,
}

/// Why a stash operation stopped after saying so.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    /// The index could not be refreshed (unmerged paths).
    CouldNotWriteIndex,
    /// `HEAD` has no commit.
    NoInitialCommit,
    /// The index has no tree (unmerged paths).
    CannotSaveIndex,
    /// The untracked files could not be recorded.
    CannotSaveUntracked,
    /// `--staged` without staged changes.
    NoStagedChanges,
    /// The entry could not be stored.
    CannotSaveStatus,
    /// The index could not be refreshed before an application.
    ApplyRefresh,
    /// An application in the middle of a merge.
    InMiddleOfMerge,
    /// `--index` and the index does not merge cleanly.
    ConflictsInIndex,
}

impl Failure {
    /// The line git prints for it (without `error: `).
    #[must_use]
    pub fn text(self) -> &'static str {
        match self {
            Failure::CouldNotWriteIndex | Failure::ApplyRefresh => msg::COULD_NOT_WRITE_INDEX,
            Failure::NoInitialCommit => msg::NO_INITIAL_COMMIT,
            Failure::CannotSaveIndex => msg::CANNOT_SAVE_INDEX,
            Failure::CannotSaveUntracked => msg::CANNOT_SAVE_UNTRACKED,
            Failure::NoStagedChanges => msg::NO_STAGED_CHANGES,
            Failure::CannotSaveStatus => msg::CANNOT_SAVE_STATUS,
            Failure::InMiddleOfMerge => msg::IN_MIDDLE_OF_MERGE,
            Failure::ConflictsInIndex => msg::CONFLICTS_IN_INDEX,
        }
    }
}

/// Which untracked files a new entry records (`-u`, `-a`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Untracked {
    /// None (the default).
    #[default]
    None,
    /// The untracked files that are not ignored (`--include-untracked`).
    Normal,
    /// The ignored files too (`--all`).
    All,
}

/// The commit `HEAD` is at, for a new entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Head {
    /// The commit.
    pub commit: ObjectId,
    /// Its tree.
    pub tree: ObjectId,
    /// The short branch name, [`msg::NO_BRANCH`] when detached.
    pub branch: String,
}

/// What a new entry would save ([`PushSteps::changes`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Changes {
    /// The index differs from `HEAD` (below the pathspecs).
    pub staged: bool,
    /// The work tree differs from the index (below the pathspecs).
    pub unstaged: bool,
    /// The untracked files to record (`-u`, `-a`), top-relative; an
    /// embedded repository ends in `/` and is not recorded.
    pub untracked: Vec<Vec<u8>>,
}

/// The options of [`push`] and [`create`].
#[derive(Debug, Clone, Copy, Default)]
pub struct PushOptions<'a> {
    /// `-m`: the message of the entry.
    pub message: Option<&'a str>,
    /// `-u` / `-a`.
    pub untracked: Untracked,
    /// `-k`: the index stays.
    pub keep_index: bool,
    /// `-S`: only the staged changes.
    pub staged: bool,
    /// `-p`: the work tree state comes from selected hunks.
    pub patch: bool,
    /// Pathspecs were given.
    pub pathspec: bool,
    /// `-q`.
    pub quiet: bool,
}

/// The commits of a new stash entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Created {
    /// The stash commit.
    pub w: ObjectId,
    /// The index commit.
    pub i: ObjectId,
    /// The untracked commit.
    pub u: Option<ObjectId>,
    /// The commit `HEAD` was at.
    pub head: ObjectId,
    /// The message of `W` (also the reflog message of `refs/stash`).
    pub message: String,
    /// The untracked files recorded in `U`.
    pub untracked: Vec<Vec<u8>>,
}

/// The steps of `git stash push` and `git stash create` that depend on
/// the caller (the command line runs them on its in-process commands,
/// the library on its own), for [`push`] and [`create`]. Each step says
/// its own failures through [`PushSteps::say`] before it returns the
/// error.
pub trait PushSteps {
    /// How a step fails.
    type Error;

    /// One line for the user.
    fn say(&mut self, to: Out, text: &str);

    /// The error for a failure [`push`] has said already.
    fn fail(&mut self, failure: Failure) -> Self::Error;

    /// Refreshes the stat data of the index; `false` when it has
    /// unmerged paths (after saying `<path>: needs merge`).
    ///
    /// # Errors
    /// The index cannot be read or written.
    fn refresh(&mut self) -> Result<bool, Self::Error>;

    /// The commit `HEAD` is at; `None` before the first commit.
    ///
    /// # Errors
    /// `HEAD` cannot be read.
    fn head(&mut self) -> Result<Option<Head>, Self::Error>;

    /// Without `-u`/`-a`: every pathspec must match a tracked file.
    ///
    /// # Errors
    /// A pathspec matched nothing (said).
    fn check_pathspec(&mut self) -> Result<(), Self::Error>;

    /// What there is to save.
    ///
    /// # Errors
    /// The comparison failed.
    fn changes(&mut self, untracked: Untracked) -> Result<Changes, Self::Error>;

    /// `<branch>: <abbrev> <subject>` for `head`
    /// ([`base_message`]).
    fn base(&mut self, head: &Head) -> String;

    /// The tree of the index; `None` when it cannot be written.
    fn index_tree(&mut self) -> Option<ObjectId>;

    /// The tree of the untracked files `files`; `None` when it cannot be
    /// written. Embedded repositories (ending in `/`) are left out with
    /// [`msg::ignoring_path`].
    fn untracked_tree(&mut self, files: &[Vec<u8>]) -> Option<ObjectId>;

    /// The tree of the work tree state: the index with the work tree
    /// versions of the changed tracked files below the pathspecs.
    ///
    /// # Errors
    /// A file cannot be read or recorded (said).
    fn worktree_tree(&mut self) -> Result<ObjectId, Self::Error>;

    /// `-p`: the tree of `HEAD` with the hunks the user selects.
    ///
    /// # Errors
    /// Nothing selected or the selection failed (said).
    fn patch_tree(&mut self, head: &Head) -> Result<ObjectId, Self::Error>;

    /// Writes a commit.
    ///
    /// # Errors
    /// No identity or the object cannot be written (said).
    fn write_commit(
        &mut self,
        tree: ObjectId,
        parents: &[ObjectId],
        message: &[u8],
    ) -> Result<ObjectId, Self::Error>;

    /// Points `refs/stash` at `w` with the reflog message `message`.
    ///
    /// # Errors
    /// The update failed (said).
    fn store(&mut self, w: ObjectId, message: &str) -> Result<(), Self::Error>;

    /// Resets the index and the work tree to `HEAD` (`reset --hard`).
    ///
    /// # Errors
    /// The reset failed.
    fn reset_hard(&mut self) -> Result<(), Self::Error>;

    /// Removes the untracked files and directories (`clean -d`, with
    /// `-x` for [`Untracked::All`]); `files` are the ones recorded.
    ///
    /// # Errors
    /// The removal failed.
    fn clean(&mut self, untracked: Untracked, files: &[Vec<u8>]) -> Result<(), Self::Error>;

    /// Sets the index and the work tree to the tree of the commit `i`
    /// (`read-tree --reset -u`).
    ///
    /// # Errors
    /// The checkout failed.
    fn reset_to_index(&mut self, i: ObjectId) -> Result<(), Self::Error>;

    /// With pathspecs: restores the tracked files below them (in the
    /// index or in `head`) from `source` in the index and the work tree.
    ///
    /// # Errors
    /// The restore failed.
    fn restore(&mut self, source: ObjectId, head: ObjectId) -> Result<(), Self::Error>;

    /// Removes the recorded untracked files `files` that are still there
    /// (and the directories that became empty).
    ///
    /// # Errors
    /// The work tree cannot be found.
    fn remove_untracked(&mut self, files: &[Vec<u8>]) -> Result<(), Self::Error>;

    /// `--staged`: removes the staged changes of `created` from the index
    /// and the work tree, keeping later work tree changes.
    ///
    /// # Errors
    /// The changes cannot be removed (said).
    fn revert_staged(&mut self, created: &Created) -> Result<(), Self::Error>;

    /// `-p`: removes the stashed hunks from the work tree (and resets the
    /// index unless `keep_index`).
    ///
    /// # Errors
    /// The hunks cannot be removed (said).
    fn revert_patch(&mut self, created: &Created, keep_index: bool) -> Result<(), Self::Error>;

    /// Refreshes the index after the work tree changed (unmerged paths
    /// are left alone).
    fn refresh_after(&mut self);
}

/// `git stash push` (and bare `git stash`, `git stash save`): records
/// the entry ([`create`]), stores it and removes the stashed changes.
/// `None` when there was nothing to save.
///
/// # Errors
/// The first failing step; what failed is said first.
pub fn push<S: PushSteps>(
    steps: &mut S,
    options: &PushOptions<'_>,
) -> Result<Option<Created>, S::Error> {
    if !steps.refresh()? {
        steps.say(Out::Error, msg::COULD_NOT_WRITE_INDEX);
        return Err(steps.fail(Failure::CouldNotWriteIndex));
    }
    let Some(head) = steps.head()? else {
        if !options.quiet {
            steps.say(Out::Stderr, msg::NO_INITIAL_COMMIT);
        }
        return Err(steps.fail(Failure::NoInitialCommit));
    };
    // With -u/-a a pathspec that matches nothing is not an error.
    if options.pathspec && options.untracked == Untracked::None {
        steps.check_pathspec()?;
    }
    let Some(created) = create(steps, &head, options)? else {
        if !options.quiet {
            steps.say(Out::Stdout, msg::NO_LOCAL_CHANGES);
        }
        return Ok(None);
    };
    if let Err(e) = steps.store(created.w, &created.message) {
        steps.say(Out::Stderr, msg::CANNOT_SAVE_STATUS);
        return Err(e);
    }
    if !options.quiet {
        steps.say(Out::Stdout, &msg::saved(&created.message));
    }
    revert(steps, options, &created)?;
    Ok(Some(created))
}

/// Records the commits of a new entry on top of `head` (`git stash
/// create`): `I` (`index on <base>`), with `-u`/`-a` `U` (`untracked
/// files on <base>`, no parents, written even when nothing is untracked)
/// and `W` (`WIP on <base>`, or `On <branch>: <message>`). `None` when
/// there is nothing to save. The trees are computed as git does, between
/// the commits, so the messages come in git's order.
///
/// # Errors
/// The first failing step.
pub fn create<S: PushSteps>(
    steps: &mut S,
    head: &Head,
    options: &PushOptions<'_>,
) -> Result<Option<Created>, S::Error> {
    let changes = steps.changes(options.untracked)?;
    if !changes.staged && !changes.unstaged && changes.untracked.is_empty() {
        return Ok(None);
    }
    let base = steps.base(head);
    let Some(i_tree) = steps.index_tree() else {
        steps.say(Out::Stderr, msg::CANNOT_SAVE_INDEX);
        return Err(steps.fail(Failure::CannotSaveIndex));
    };
    let i = steps.write_commit(
        i_tree,
        &[head.commit],
        &rgit_bstr::to_bytes(&msg::index_on(&base)),
    )?;
    let u = if options.untracked == Untracked::None {
        None
    } else {
        let Some(tree) = steps.untracked_tree(&changes.untracked) else {
            steps.say(Out::Stderr, msg::CANNOT_SAVE_UNTRACKED);
            return Err(steps.fail(Failure::CannotSaveUntracked));
        };
        Some(steps.write_commit(tree, &[], &rgit_bstr::to_bytes(&msg::untracked_on(&base)))?)
    };
    let w_tree = if options.staged {
        if head.tree == i_tree {
            steps.say(Out::Stderr, msg::NO_STAGED_CHANGES);
            return Err(steps.fail(Failure::NoStagedChanges));
        }
        i_tree
    } else if options.patch {
        steps.patch_tree(head)?
    } else {
        steps.worktree_tree()?
    };
    let message = match options.message {
        Some(m) => msg::on_branch(&head.branch, m),
        None => msg::wip_on(&base),
    };
    let mut parents = vec![head.commit, i];
    parents.extend(u);
    let w = steps.write_commit(w_tree, &parents, &rgit_bstr::to_bytes(&message))?;
    Ok(Some(Created {
        w,
        i,
        u,
        head: head.commit,
        message,
        untracked: changes.untracked,
    }))
}

/// Removes what `created` stashed from the index and the work tree.
fn revert<S: PushSteps>(
    steps: &mut S,
    options: &PushOptions<'_>,
    created: &Created,
) -> Result<(), S::Error> {
    if options.patch {
        return steps.revert_patch(created, options.keep_index);
    }
    if options.staged {
        let r = steps.revert_staged(created);
        steps.refresh_after();
        return r;
    }
    let untracked = options.untracked != Untracked::None;
    if !options.pathspec {
        steps.reset_hard()?;
        if untracked {
            steps.clean(options.untracked, &created.untracked)?;
        }
        if options.keep_index {
            steps.reset_to_index(created.i)?;
        }
        return Ok(());
    }
    let source = if options.keep_index {
        created.i
    } else {
        created.head
    };
    steps.restore(source, created.head)?;
    if untracked {
        steps.remove_untracked(&created.untracked)?;
    }
    Ok(())
}

/// The options of [`apply`].
#[derive(Debug, Clone, Copy, Default)]
pub struct ApplyOptions {
    /// `--index`: restore the stashed index too.
    pub index: bool,
    /// `-q`.
    pub quiet: bool,
}

/// How [`apply`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Applied {
    /// The changes are applied.
    Clean,
    /// Applied with conflicts.
    Conflicts,
    /// Nothing or not everything was applied (said); git exits with
    /// this code.
    Failed(i32),
}

/// The steps of `git stash apply` that depend on the caller, for
/// [`apply`].
pub trait ApplySteps {
    /// How a step fails.
    type Error;

    /// One line for the user (merge messages may have several lines).
    fn say(&mut self, to: Out, text: &[u8]);

    /// Refreshes the stat data of the index; `false` when it has
    /// unmerged paths (after saying `<path>: needs merge`).
    ///
    /// # Errors
    /// The index cannot be read or written.
    fn refresh(&mut self) -> Result<bool, Self::Error>;

    /// The tree of the index, `None` when it cannot be written.
    ///
    /// # Errors
    /// The index cannot be read.
    fn index_tree(&mut self) -> Result<Option<ObjectId>, Self::Error>;

    /// Merges `theirs` into `ours` from `base` with the labels of the
    /// application.
    ///
    /// # Errors
    /// The merge failed.
    fn merge(
        &mut self,
        base: &ObjectId,
        ours: &ObjectId,
        theirs: &ObjectId,
    ) -> Result<rgit_merge::MergeResult, Self::Error>;

    /// git records `reset: moving to HEAD` in the reflog of `HEAD` after
    /// the index merge of `--index`.
    fn log_head_reset(&mut self);

    /// Moves the index and the work tree from `c_tree` to the result
    /// (conflicts at stages 1 to 3); `Some(code)` when local changes are
    /// in the way (said).
    ///
    /// # Errors
    /// The checkout failed.
    fn checkout(
        &mut self,
        c_tree: &ObjectId,
        result: &rgit_merge::MergeResult,
    ) -> Result<Option<i32>, Self::Error>;

    /// Writes `AUTO_MERGE` (the tree of the merge).
    fn auto_merge(&mut self, tree: &ObjectId);

    /// Records or replays the resolutions of the conflicts (`rerere`).
    ///
    /// # Errors
    /// `rerere` failed.
    fn rerere(&mut self) -> Result<(), Self::Error>;

    /// Writes the untracked files of the tree `u`; `false` when one is in
    /// the way (said: `<path> already exists, no checkout`).
    ///
    /// # Errors
    /// The tree cannot be read.
    fn restore_untracked(&mut self, u: &ObjectId) -> Result<bool, Self::Error>;

    /// `--index`: the index becomes `tree` (the work tree stays).
    ///
    /// # Errors
    /// The index cannot be written.
    fn set_index(&mut self, tree: &ObjectId) -> Result<(), Self::Error>;

    /// Without `--index`: the index goes back to `c_tree`, except that
    /// files the stash added stay added ([`keep_new`]).
    ///
    /// # Errors
    /// The index cannot be written.
    fn reset_index_keep_new(&mut self, c_tree: &ObjectId) -> Result<(), Self::Error>;

    /// Refreshes the index after the application.
    fn refresh_after(&mut self);

    /// Shows the status (unless `-q`).
    ///
    /// # Errors
    /// The status failed.
    fn status(&mut self) -> Result<(), Self::Error>;
}

/// `git stash apply` of the entry `parts`: the stashed index (with
/// `--index`), the merge of the stashed work tree, the untracked files,
/// then the index; the order of git, including its messages.
///
/// # Errors
/// The first failing step.
pub fn apply<S: ApplySteps>(
    steps: &mut S,
    parts: &Parts,
    options: ApplyOptions,
) -> Result<Applied, S::Error> {
    if !steps.refresh()? {
        steps.say(Out::Error, msg::COULD_NOT_WRITE_INDEX.as_bytes());
        return Ok(Applied::Failed(128));
    }
    let Some(c_tree) = steps.index_tree()? else {
        steps.say(Out::Error, msg::IN_MIDDLE_OF_MERGE.as_bytes());
        return Ok(Applied::Failed(128));
    };
    let mut index_target = None;
    if options.index {
        if parts.b_tree == parts.i_tree || c_tree == parts.i_tree {
            index_target = Some(c_tree);
        } else {
            let r = steps.merge(&parts.b_tree, &c_tree, &parts.i_tree)?;
            if !r.clean {
                steps.say(Out::Stderr, msg::CONFLICTS_IN_INDEX.as_bytes());
                return Ok(Applied::Failed(1));
            }
            index_target = Some(r.tree);
            steps.log_head_reset();
        }
    }
    let mut outcome = Applied::Clean;
    let mut failed = None;
    if parts.w_tree == parts.b_tree {
        // Said even with --quiet.
        steps.say(Out::Stdout, msg::ALREADY_UP_TO_DATE.as_bytes());
    } else {
        let result = steps.merge(&parts.b_tree, &c_tree, &parts.w_tree)?;
        match steps.checkout(&c_tree, &result)? {
            None => {
                steps.auto_merge(&result.tree);
                if !options.quiet {
                    for m in &result.messages {
                        steps.say(Out::Stdout, &m.text);
                    }
                }
                if !result.clean {
                    outcome = Applied::Conflicts;
                    steps.rerere()?;
                }
            }
            Some(code) => failed = Some(code),
        }
    }
    // The untracked files come back after the merge, even when it was
    // refused; when one is in the way the index is still set.
    let refused = failed.is_some();
    if let Some(u) = &parts.u_tree {
        if !steps.restore_untracked(u)? {
            steps.say(Out::Error, msg::COULD_NOT_RESTORE_UNTRACKED.as_bytes());
            failed = failed.or(Some(128));
        }
    }
    if !refused && outcome == Applied::Clean {
        match &index_target {
            Some(t) => steps.set_index(t)?,
            None => steps.reset_index_keep_new(&c_tree)?,
        }
    }
    steps.refresh_after();
    if !options.quiet {
        steps.status()?;
    }
    Ok(match failed {
        Some(code) => Applied::Failed(code),
        None => outcome,
    })
}

/// The files to restore from the untracked tree of an entry: each is
/// written unless something is at its path (`exists`), which is said
/// as git does and makes the result `false`. `write` writes the files
/// that are free.
///
/// # Errors
/// The first failure of `write`.
pub fn restore_untracked<E>(
    entries: Vec<Entry>,
    exists: &dyn Fn(&[u8]) -> bool,
    say: &mut dyn FnMut(&str),
    write: &mut dyn FnMut(Vec<Entry>) -> std::result::Result<(), E>,
) -> std::result::Result<bool, E> {
    let mut ok = true;
    let mut free = Vec::with_capacity(entries.len());
    for e in entries {
        if exists(e.path()) {
            say(&msg::already_exists(&String::from_utf8_lossy(e.path())));
            ok = false;
        } else {
            free.push(e);
        }
    }
    if !free.is_empty() {
        write(free)?;
    }
    Ok(ok)
}

/// Removes the untracked files `files` below `root` that are still there
/// (not directories) and the directories that became empty.
pub fn remove_untracked(root: &std::path::Path, files: &[Vec<u8>]) {
    for p in files {
        if p.ends_with(b"/") {
            continue;
        }
        let full = crate::diff::collect::os_path(root, p);
        if std::fs::symlink_metadata(&full).is_ok_and(|m| !m.is_dir()) {
            let _ = std::fs::remove_file(&full);
            rgit_unpack::remove_empty_parents(root, p);
        }
    }
}

/// Removes the empty directories below `root` that hold no tracked
/// path of `index` (what `clean -d` leaves after the untracked files
/// are gone): bottom-up, never `.git`, an embedded repository or the
/// directory the process started in.
pub fn remove_empty_dirs(root: &std::path::Path, index: &Index) {
    fn walk(root: &std::path::Path, rel: &mut Vec<u8>, index: &Index) -> bool {
        let dir = crate::diff::collect::os_path(root, rel);
        let Ok(read) = std::fs::read_dir(&dir) else {
            return false;
        };
        let mut empty = true;
        for e in read.flatten() {
            let name = e.file_name();
            let name = name.as_encoded_bytes();
            if rel.is_empty() && name == b".git" {
                empty = false;
                continue;
            }
            let is_dir = e.file_type().is_ok_and(|t| t.is_dir());
            if !is_dir {
                empty = false;
                continue;
            }
            let len = rel.len();
            if !rel.is_empty() {
                rel.push(b'/');
            }
            rel.extend_from_slice(name);
            let sub_empty = if dir.join(e.file_name()).join(".git").exists() {
                false
            } else {
                walk(root, rel, index)
            };
            let tracked = !index.dir_range(rel).is_empty();
            let path = crate::diff::collect::os_path(root, rel);
            if sub_empty && !tracked && !rgit_fs::cwd::is_startup_dir(&path) {
                let _ = std::fs::remove_dir(path);
            } else {
                empty = false;
            }
            rel.truncate(len);
        }
        empty
    }
    walk(root, &mut Vec::new(), index);
}

/// The index after a stash was applied without `--index`: the entries
/// of `old` (the files of the tree the index had before, with stat data
/// from `merged` where the entry did not change), plus the files the
/// stash added (in `merged` but not in `old`) staged. `merged` is the
/// index after the merge; its version and extensions are kept.
///
/// # Errors
/// An entry the index refuses.
pub fn keep_new(
    merged: &Index,
    mut old: Vec<(Vec<u8>, u32, ObjectId)>,
    paths: PathOptions,
) -> Result<Index> {
    old.sort_by(|a, b| a.0.cmp(&b.0));
    let in_old = |p: &[u8]| old.binary_search_by(|o| o.0.as_slice().cmp(p)).is_ok();
    let added: Vec<Entry> = merged
        .entries()
        .iter()
        .filter(|e| !in_old(e.path()))
        .cloned()
        .collect();
    let opts = AddOptions {
        paths,
        ok_to_replace: true,
        // Sparse directory entries end in a slash.
        skip_path_check: merged.is_sparse_index(),
        ..Default::default()
    };
    let mut index: Index = merged.clone();
    index.clear_entries();
    for (path, mode, id) in old {
        let keep = merged
            .get(&path, Stage::MERGED)
            .filter(|e| e.mode.0 == mode && e.id == id)
            .cloned();
        let entry = keep.unwrap_or_else(|| Entry::new(path, Stage::MERGED, Mode(mode), id));
        index
            .add(entry, opts)
            .map_err(|e| Error::fatal(e.to_string()))?;
    }
    for e in added {
        index
            .add(e, opts)
            .map_err(|e| Error::fatal(e.to_string()))?;
    }
    index.set_cache_tree(None);
    Ok(index)
}

/// The paths whose entries differ between the trees `a` and `b`, sorted.
///
/// # Errors
/// A tree that cannot be read.
pub fn changed_paths(
    odb: &ObjectDatabase,
    a: &ObjectId,
    b: &ObjectId,
) -> std::result::Result<Vec<Vec<u8>>, rgit_unpack::Error> {
    // Subtrees both have the same are not looked into.
    let same = rgit_unpack::equal_subtrees(odb, a, b);
    let skip = |dir: &[u8]| {
        same.binary_search_by(|(d, _)| d.as_slice().cmp(dir))
            .is_ok()
    };
    let a = rgit_unpack::tree_entries_skipping(odb, a, &skip)?;
    let b = rgit_unpack::tree_entries_skipping(odb, b, &skip)?;
    let key = |e: &Entry| (e.path().to_vec(), e.mode, e.id);
    let a: std::collections::HashSet<_> = a.iter().map(key).collect();
    let b: std::collections::HashSet<_> = b.iter().map(key).collect();
    let mut out: Vec<Vec<u8>> = a.symmetric_difference(&b).map(|k| k.0.clone()).collect();
    out.sort();
    out.dedup();
    Ok(out)
}

/// Why [`unapply`] could not remove a staged change from a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnapplyError {
    /// What `git apply -R` says, each line without `error: `.
    pub lines: Vec<String>,
}

/// `--staged` with later work tree changes to the same file: the staged
/// change (`head` to `index`, both `(mode, contents)`) applied in reverse
/// to the work tree file `current`, as `git apply -R` does with a patch
/// of three lines of context. Returns the new contents and mode.
///
/// ```
/// let head = (0o100644, &b"1\n2\n3\n"[..]);
/// let index = (0o100644, &b"1\ntwo\n3\n"[..]);
/// let (data, _) = rgit_porcelain::stash::unapply(b"a", head, index, b"1\ntwo\n3\nlater\n").unwrap();
/// assert_eq!(data, b"1\n2\n3\nlater\n");
/// ```
///
/// # Errors
/// The change does not apply in reverse (or is binary and the file is
/// no longer as staged, or creates or deletes the file): git's messages.
pub fn unapply(
    path: &[u8],
    head: (u32, &[u8]),
    index: (u32, &[u8]),
    current: &[u8],
) -> std::result::Result<(Vec<u8>, u32), UnapplyError> {
    let shown = String::from_utf8_lossy(path).into_owned();
    let fail = |line: Option<usize>| UnapplyError {
        lines: match line {
            Some(l) => vec![
                format!("patch failed: {shown}:{l}"),
                format!("{shown}: patch does not apply"),
            ],
            None => vec![format!("{shown}: patch does not apply")],
        },
    };
    if head.1 == index.1 {
        return Ok((current.to_vec(), head.0));
    }
    // A file still as staged goes back whole; a binary change applies
    // in reverse only then (by its full object names).
    if current == index.1 {
        return Ok((head.1.to_vec(), head.0));
    }
    if rgit_diff::is_binary(head.1) || rgit_diff::is_binary(index.1) {
        return Err(fail(None));
    }
    let hash = HashKind::Sha1;
    let old = rgit_diff::PatchFile {
        path,
        mode: head.0,
        oid: hash.null(),
        data: head.1,
    };
    let new = rgit_diff::PatchFile {
        path,
        mode: index.0,
        oid: hash.null(),
        data: index.1,
    };
    let mut text = Vec::new();
    let opts = rgit_diff::PatchOptions {
        text: true,
        ..Default::default()
    };
    rgit_diff::write_file_patch(&mut text, Some(&old), Some(&new), &opts);
    let mut parse = rgit_apply::ParseOptions::default();
    let parsed = rgit_apply::parse(&text, "<stdin>", &mut parse);
    let Ok(Some(mut patch)) = parsed.patches.map(|mut p| p.pop()) else {
        return Err(fail(None));
    };
    patch.reverse();
    let applied =
        rgit_apply::apply_hunks(current, &patch.hunks, &rgit_apply::ApplyOptions::default());
    if let Some(i) = applied
        .hunks
        .iter()
        .position(|h| matches!(h, rgit_apply::HunkResult::Failed { .. }))
    {
        return Err(fail(Some(patch.hunks[i].old_start)));
    }
    Ok((applied.content, head.0))
}

/// One work tree change of [`unapply_staged`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeChange {
    /// Write `data` to `path` with `mode` (`0o100644` or `0o100755`).
    Write {
        /// The path, top-relative.
        path: Vec<u8>,
        /// The new contents.
        data: Vec<u8>,
        /// The file mode.
        mode: u32,
    },
    /// Remove the file `path`.
    Remove(Vec<u8>),
}

/// `--staged`: the work tree changes that take the staged changes (the
/// difference of the trees `head` and `index`) out of the work tree, as
/// `git diff-tree -p HEAD <index> | git apply -R` does: every change is
/// applied in reverse to the file as it is ([`unapply`]), so later
/// changes stay. `read` gives the raw contents of a work tree file
/// (`None` when there is none). Nothing is written; the first change
/// that does not apply is the error.
///
/// # Errors
/// git's messages for a change that does not apply; a tree that cannot
/// be read.
pub fn unapply_staged(
    odb: &ObjectDatabase,
    head: &ObjectId,
    index: &ObjectId,
    read: &mut dyn FnMut(&[u8]) -> Option<Vec<u8>>,
) -> std::result::Result<Vec<WorktreeChange>, UnapplyError> {
    let unreadable = |id: &ObjectId| UnapplyError {
        lines: vec![format!("unable to read {}", id.to_hex())],
    };
    let a = rgit_unpack::tree_entries(odb, head).map_err(|_| unreadable(head))?;
    let b = rgit_unpack::tree_entries(odb, index).map_err(|_| unreadable(index))?;
    let blob = |id: &ObjectId| rgit_unpack::read_blob(odb, id).map_err(|_| unreadable(id));
    let not_applying = |p: &[u8]| UnapplyError {
        lines: vec![format!(
            "{}: patch does not apply",
            String::from_utf8_lossy(p)
        )],
    };
    let regular = |m: u32| m & 0o170000 == 0o100000;
    let mut out = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < a.len() || j < b.len() {
        let ord = match (a.get(i), b.get(j)) {
            (Some(x), Some(y)) => x.path().cmp(y.path()),
            (Some(_), None) => std::cmp::Ordering::Less,
            _ => std::cmp::Ordering::Greater,
        };
        let (h, x) = match ord {
            std::cmp::Ordering::Less => {
                i += 1;
                (Some(&a[i - 1]), None)
            }
            std::cmp::Ordering::Greater => {
                j += 1;
                (None, Some(&b[j - 1]))
            }
            std::cmp::Ordering::Equal => {
                i += 1;
                j += 1;
                (Some(&a[i - 1]), Some(&b[j - 1]))
            }
        };
        if let (Some(h), Some(x)) = (h, x) {
            if h.mode == x.mode && h.id == x.id {
                continue;
            }
        }
        let path = h.or(x).map(|e| e.path().to_vec()).unwrap_or_default();
        if h.is_some_and(|e| !regular(e.mode.0)) || x.is_some_and(|e| !regular(e.mode.0)) {
            return Err(not_applying(&path));
        }
        let current = read(&path);
        match (h, x, current) {
            // A staged creation: the file goes when it is the staged one.
            (None, Some(x), Some(cur)) if cur == blob(&x.id)? => {
                out.push(WorktreeChange::Remove(path));
            }
            // A staged deletion: the file comes back when it is gone.
            (Some(h), None, None) => out.push(WorktreeChange::Write {
                data: blob(&h.id)?,
                mode: h.mode.0,
                path,
            }),
            (Some(h), Some(x), Some(cur)) => {
                let (data, mode) = unapply(
                    &path,
                    (h.mode.0, &blob(&h.id)?),
                    (x.mode.0, &blob(&x.id)?),
                    &cur,
                )?;
                out.push(WorktreeChange::Write { path, data, mode });
            }
            _ => return Err(not_applying(&path)),
        }
    }
    Ok(out)
}

/// The hunks of the change of `path` from `old` to `new` (both text), as
/// `git stash -p` offers them: a patch with three lines of context.
/// Each hunk's `raw` is its text from the `@@` line on. Empty for equal
/// contents.
///
/// ```
/// let hunks = rgit_porcelain::stash::file_hunks(b"f", b"1\n2\n3\n", b"1\ntwo\n3\n");
/// assert_eq!(hunks.len(), 1);
/// assert!(hunks[0].raw.starts_with(b"@@ -1,3 +1,3 @@"));
/// ```
#[must_use]
pub fn file_hunks(path: &[u8], old: &[u8], new: &[u8]) -> Vec<rgit_apply::Hunk> {
    if old == new {
        return Vec::new();
    }
    let hash = HashKind::Sha1;
    let side = |data| rgit_diff::PatchFile {
        path,
        mode: 0o100644,
        oid: hash.null(),
        data,
    };
    let mut text = Vec::new();
    let opts = rgit_diff::PatchOptions {
        text: true,
        ..Default::default()
    };
    rgit_diff::write_file_patch(&mut text, Some(&side(old)), Some(&side(new)), &opts);
    let mut parse = rgit_apply::ParseOptions::default();
    let parsed = rgit_apply::parse(&text, "<stdin>", &mut parse);
    match parsed.patches.map(|mut p| p.pop()) {
        Ok(Some(patch)) => patch.hunks,
        _ => Vec::new(),
    }
}

/// `git stash -p`: `base` with the hunks of `hunks` whose `selected` flag
/// is set applied (`reverse`: taken out again, for the work tree file
/// after the entry is stored). `None` when a hunk does not apply.
///
/// ```
/// use rgit_porcelain::stash::{apply_selected, file_hunks};
/// let old = b"1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n";
/// let new = b"one\n2\n3\n4\n5\n6\n7\n8\n9\nten\n";
/// let hunks = file_hunks(b"f", old, new);
/// assert_eq!(hunks.len(), 2);
/// let stashed = apply_selected(old, &hunks, &[true, false], false).unwrap();
/// assert_eq!(stashed, b"one\n2\n3\n4\n5\n6\n7\n8\n9\n10\n");
/// let left = apply_selected(new, &hunks, &[true, false], true).unwrap();
/// assert_eq!(left, b"1\n2\n3\n4\n5\n6\n7\n8\n9\nten\n");
/// ```
#[must_use]
pub fn apply_selected(
    base: &[u8],
    hunks: &[rgit_apply::Hunk],
    selected: &[bool],
    reverse: bool,
) -> Option<Vec<u8>> {
    let chosen: Vec<rgit_apply::Hunk> = hunks
        .iter()
        .zip(selected)
        .filter(|(_, s)| **s)
        .map(|(h, _)| {
            let mut h = h.clone();
            if reverse {
                h.reverse();
            }
            h
        })
        .collect();
    let applied = rgit_apply::apply_hunks(base, &chosen, &rgit_apply::ApplyOptions::default());
    applied.is_clean().then_some(applied.content)
}
