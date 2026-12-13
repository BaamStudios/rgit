// SPDX-License-Identifier: MIT
//! Cherry-pick, revert and rebase, and going on with, skipping or
//! aborting an operation that stopped. The operation loops are the ones
//! the `rgit` command runs ([`rgit_porcelain::sequencer::engine`]), with
//! the library's steps (no editor, hooks or messages); the state files
//! are the ones `git` and the `rgit` command write, so either can take
//! over.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use bstr::BString;
use rgit_hash::ObjectId;
use rgit_ident::ident::Role;
use rgit_porcelain::sequencer::engine::{self, Action, Pick};
use rgit_porcelain::sequencer::pick;
use rgit_porcelain::sequencer::steps::{self, EditCommit, StepHost as _};
use rgit_porcelain::sequencer::todo::{Cmd, Item, Todo};
use rgit_porcelain::sequencer::update_refs;
use rgit_porcelain::sequencer::{self as state, subject_line};
use rgit_refs::RefStore;

use super::rebase_steps::{RebaseCallbacks, RebaseRun};
use super::work::{Move, conflict};
use super::{MergeConflict, conflicts_of, merge_error};
use crate::{Error, LogOptions, Order, Repository, Result};

/// An operation in progress ([`Repository::operation`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Operation {
    /// A merge stopped before its commit (`MERGE_HEAD`).
    Merge,
    /// A cherry-pick stopped (`CHERRY_PICK_HEAD` or `.git/sequencer`).
    CherryPick,
    /// A revert stopped (`REVERT_HEAD` or `.git/sequencer`).
    Revert,
    /// A rebase stopped (`.git/rebase-merge` or `.git/rebase-apply`).
    Rebase,
    /// An `am` session stopped (`.git/rebase-apply`;
    /// [`Repository::am`](crate::Repository::am)).
    Am,
}

/// How to cherry-pick or revert ([`Repository::cherry_pick`],
/// [`Repository::revert`]).
///
/// ```
/// let options = rgit::PickOptions::new().record_origin(true).mainline(1);
/// # let _ = options;
/// ```
#[derive(Debug, Clone, Default)]
pub struct PickOptions {
    mainline: usize,
    no_commit: bool,
    record_origin: bool,
    allow_empty: bool,
    empty: PickEmpty,
    fast_forward: bool,
    signoff: bool,
    reference: Option<bool>,
    strategy_options: Vec<String>,
    cancel: Option<crate::Cancel>,
    edit: Option<RebaseCallbacks>,
    cleanup: Option<crate::MessageCleanup>,
    allow_empty_message: bool,
    signer: Option<super::pick_commit::Signer>,
    strategy: Option<super::MergeStrategy>,
    /// The `opts` file of a stopped sequence says `edit`.
    edit_recorded: bool,
}

/// What a cherry-pick or revert does with a commit whose change is
/// already there, so that applying it changes nothing (`--empty`,
/// [`PickOptions::empty`]). A commit that was empty to begin with is
/// [`PickOptions::allow_empty`]'s.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum PickEmpty {
    /// Stop with [`SequenceOutcome::Empty`] (`--empty=stop`, git's
    /// default).
    #[default]
    Stop,
    /// Leave the commit out (`--empty=drop`).
    Drop,
    /// Commit it anyway (`--empty=keep`, `--keep-redundant-commits`).
    Keep,
}

impl PickOptions {
    /// Stop with [`Error::Cancelled`](crate::Error::Cancelled) once
    /// `cancel` is cancelled. The token is checked before the operation
    /// starts and before it writes, so a cancelled operation leaves the
    /// repository as it was.
    ///
    /// A sequence also checks it before each commit and, when
    /// cancelled, stops there and stays in progress
    /// ([`Repository::continue_operation`](crate::Repository::continue_operation),
    /// [`Repository::abort_operation`](crate::Repository::abort_operation)).
    ///
    /// ```
    /// let cancel = rgit::Cancel::new();
    /// let options = rgit::PickOptions::new().cancel(cancel.clone());
    /// // Any thread can stop the operation with `cancel.cancel()`.
    /// cancel.cancel();
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn cancel(mut self, cancel: crate::Cancel) -> PickOptions {
        self.cancel = Some(cancel);
        self
    }

    /// git's defaults: commit each change with its message.
    #[must_use]
    pub fn new() -> PickOptions {
        PickOptions::default()
    }

    /// `-m <parent>`: for a merge commit, the parent (counting from 1)
    /// whose changes it is compared against.
    #[must_use]
    pub fn mainline(mut self, parent: usize) -> PickOptions {
        self.mainline = parent;
        self
    }

    /// `false`: apply the changes to the index and the work tree without
    /// committing (`--no-commit`). Default `true`.
    #[must_use]
    pub fn commit(mut self, commit: bool) -> PickOptions {
        self.no_commit = !commit;
        self
    }

    /// `-x`: append `(cherry picked from commit <id>)` to the message.
    #[must_use]
    pub fn record_origin(mut self, record: bool) -> PickOptions {
        self.record_origin = record;
        self
    }

    /// `--allow-empty`: commit a commit that is empty itself (its tree is
    /// its parent's). Without it such a pick stops with
    /// [`SequenceOutcome::Empty`]. A commit whose change is already there
    /// is [`PickOptions::empty`]'s.
    #[must_use]
    pub fn allow_empty(mut self, allow: bool) -> PickOptions {
        self.allow_empty = allow;
        self
    }

    /// `--empty=<mode>`: what to do with a commit whose change is already
    /// there. Default [`PickEmpty::Stop`].
    ///
    /// ```
    /// let options = rgit::PickOptions::new().empty(rgit::PickEmpty::Drop);
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn empty(mut self, empty: PickEmpty) -> PickOptions {
        self.empty = empty;
        self
    }

    /// `--ff`: when `HEAD` is the parent of the commit to cherry-pick,
    /// move `HEAD` to the commit instead of creating a new one (not for
    /// [`Repository::revert`] or with [`PickOptions::commit`]`(false)`).
    #[must_use]
    pub fn fast_forward(mut self, ff: bool) -> PickOptions {
        self.fast_forward = ff;
        self
    }

    /// `-s`: append the committer's `Signed-off-by` trailer to the
    /// message.
    #[must_use]
    pub fn signoff(mut self, signoff: bool) -> PickOptions {
        self.signoff = signoff;
        self
    }

    /// `revert --reference`: name the reverted commit as `<abbrev>
    /// (<subject>, <date>)` and leave a title line to fill in. By default
    /// `revert.reference` decides.
    #[must_use]
    pub fn reference(mut self, reference: bool) -> PickOptions {
        self.reference = Some(reference);
        self
    }

    /// A strategy option of the `ort` strategy (`-X<option>`, see
    /// [`MergeOptions::strategy_option`](crate::MergeOptions::strategy_option)).
    #[must_use]
    pub fn strategy_option(mut self, option: impl Into<String>) -> PickOptions {
        self.strategy_options.push(option.into());
        self
    }

    /// `-e`/`--edit`: let `edit` change the message before the commit,
    /// as git opens the editor. It gets the message git would put in the
    /// editor ([`MessageKind::Pick`](crate::MessageKind::Pick), the
    /// picked commit) and returns the new text (`None` keeps it); the
    /// result is cleaned up as an edited message (comment lines removed,
    /// unless [`PickOptions::cleanup`] says otherwise). An empty result
    /// fails with [`Error::Refused`] and leaves the pick in progress
    /// (`CHERRY_PICK_HEAD`, `MERGE_MSG`), as git aborts the commit.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let topic = repo.rev_parse("topic")?;
    /// let options = rgit::PickOptions::new().edit(|request| {
    ///     let mut message = b"backport: ".to_vec();
    ///     message.extend_from_slice(request.message);
    ///     Some(message)
    /// });
    /// repo.cherry_pick(&[topic], &options)?;
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn edit(
        mut self,
        edit: impl Fn(&super::MessageRequest<'_>) -> Option<Vec<u8>> + Send + Sync + 'static,
    ) -> PickOptions {
        self.edit = Some(RebaseCallbacks::new().message(edit));
        self
    }

    /// `--cleanup=<mode>`: how the message is cleaned up before the
    /// commit; by default `commit.cleanup`, else whitespace only (comment
    /// lines are removed only from an edited message). The mode is also
    /// recorded for a sequence, as git does.
    ///
    /// ```
    /// let options = rgit::PickOptions::new().cleanup(rgit::MessageCleanup::Verbatim);
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn cleanup(mut self, cleanup: crate::MessageCleanup) -> PickOptions {
        self.cleanup = Some(cleanup);
        self
    }

    /// `--allow-empty-message`: commit a pick whose message is empty after
    /// the cleanup instead of failing with [`Error::Refused`]. A message
    /// emptied by [`PickOptions::edit`] is refused all the same, as git
    /// aborts such a commit.
    ///
    /// ```
    /// let options = rgit::PickOptions::new().allow_empty_message(true);
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn allow_empty_message(mut self, allow: bool) -> PickOptions {
        self.allow_empty_message = allow;
        self
    }

    /// `-S`: sign each new commit with `signer`. It gets the bytes of the
    /// commit object and returns the signature (what `gpg -bsa` prints),
    /// which goes into the `gpgsig` header; an error text fails the pick
    /// with [`Error::Refused`]. The library runs no `gpg` itself
    /// (`commit.gpgSign` is not read). A sequence that stopped is not
    /// signed after [`Repository::continue_operation`] (a callback cannot
    /// be recorded in `.git/sequencer`).
    ///
    /// ```
    /// let options = rgit::PickOptions::new().sign(|payload: &[u8]| {
    ///     // Hand `payload` to a signing program or library here.
    ///     Ok(format!("-----BEGIN PGP SIGNATURE-----\n{} bytes\n-----END PGP SIGNATURE-----\n", payload.len()).into_bytes())
    /// });
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn sign(
        mut self,
        signer: impl Fn(&[u8]) -> std::result::Result<Vec<u8>, String> + Send + Sync + 'static,
    ) -> PickOptions {
        self.signer = Some(super::pick_commit::Signer(std::sync::Arc::new(signer)));
        self
    }

    /// `-s <strategy>`: [`MergeStrategy::Resolve`](crate::MergeStrategy::Resolve)
    /// (a revert still merges with `ort`, as git does),
    /// [`MergeStrategy::Subtree`](crate::MergeStrategy::Subtree),
    /// [`MergeStrategy::Recursive`](crate::MergeStrategy::Recursive) or
    /// the default [`MergeStrategy::Ort`](crate::MergeStrategy::Ort).
    /// `Ours` and `Octopus` fail with [`Error::Unsupported`], as git
    /// refuses them for a pick.
    ///
    /// ```
    /// let options = rgit::PickOptions::new().strategy(rgit::MergeStrategy::Resolve);
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn strategy(mut self, strategy: super::MergeStrategy) -> PickOptions {
        self.strategy = Some(strategy);
        self
    }
}

/// How a cherry-pick, a revert or the continuation of an operation ended.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SequenceOutcome {
    /// Every step is done (and committed, unless
    /// [`PickOptions::commit`]`(false)`). `head` is the commit `HEAD` is at
    /// now.
    Completed {
        /// The commit `HEAD` points to.
        head: Option<ObjectId>,
    },
    /// Applying `commit` stopped with conflicts. Resolve them, add the
    /// results to the index and call
    /// [`Repository::continue_operation`], or call
    /// [`Repository::skip_operation`] or [`Repository::abort_operation`].
    Conflicts {
        /// The commit being applied.
        commit: ObjectId,
        /// The conflicted paths.
        conflicts: Vec<MergeConflict>,
    },
    /// Applying `commit` changes nothing (it was empty or its change is
    /// already there) and empty commits were not allowed: the operation
    /// stopped, as in git. Skip it with [`Repository::skip_operation`].
    Empty {
        /// The commit that turned out empty.
        commit: ObjectId,
    },
    /// A rebase stopped as its todo list asked: after applying `commit`
    /// for [`RebaseCommand::Edit`] (amend it, or commit more, then call
    /// [`Repository::continue_operation`]), or at a
    /// [`RebaseCommand::Break`] (`commit` is `None`).
    Stopped {
        /// The commit of an `edit`.
        commit: Option<ObjectId>,
        /// The commit `HEAD` points to.
        head: ObjectId,
    },
    /// The command of an `exec` line failed or left changes in the index
    /// or work tree (run through [`RebaseCallbacks::exec`]). Fix things,
    /// then call [`Repository::continue_operation`].
    ExecFailed {
        /// The command.
        command: String,
        /// The commit `HEAD` points to.
        head: ObjectId,
    },
    /// [`Repository::continue_operation`] or [`Repository::skip_operation`]
    /// went on with an `am` session ([`Operation::Am`]), which stopped
    /// again: what [`Repository::am_continue`] or [`Repository::am_skip`]
    /// would have returned. A session that applied every mail is
    /// [`SequenceOutcome::Completed`].
    Am {
        /// Where and why the session stopped.
        outcome: super::AmOutcome,
    },
}

impl SequenceOutcome {
    /// An outcome of `am` as one of an operation.
    pub(super) fn from_am(outcome: super::AmOutcome) -> SequenceOutcome {
        match outcome {
            super::AmOutcome::Applied { head } => SequenceOutcome::Completed { head },
            outcome => SequenceOutcome::Am { outcome },
        }
    }
}

/// The callbacks of a cherry-pick or revert sequence for
/// [`Repository::continue_operation_with`] and
/// [`Repository::skip_operation_with`]: the callbacks of
/// [`PickOptions::edit`] and [`PickOptions::sign`], which cannot be
/// recorded in `.git/sequencer` with the other options. The signer signs
/// the commit of the stopped pick and the picks after it. The editor is
/// used only for a sequence started with [`PickOptions::edit`] (its
/// `opts` record it), as `git cherry-pick --continue` opens one only
/// then: for the commit of the stopped pick and the picks after it.
///
/// ```no_run
/// # fn main() -> rgit::Result<()> {
/// let repo = rgit::Repository::open(".")?;
/// let callbacks = rgit::PickCallbacks::new().edit(|request| {
///     let mut message = request.message.to_vec();
///     message.extend_from_slice(b"\nReviewed-by: Me <me@example.com>\n");
///     Some(message)
/// });
/// repo.continue_operation_with(&callbacks)?;
/// # Ok(())
/// # }
/// ```
#[derive(Clone, Default)]
pub struct PickCallbacks {
    edit: Option<RebaseCallbacks>,
    signer: Option<super::pick_commit::Signer>,
}

impl std::fmt::Debug for PickCallbacks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PickCallbacks")
            .field("edit", &self.edit.is_some())
            .field("sign", &self.signer.is_some())
            .finish()
    }
}

impl PickCallbacks {
    /// No callbacks: the messages are committed as they are, unsigned.
    #[must_use]
    pub fn new() -> PickCallbacks {
        PickCallbacks::default()
    }

    /// The editor of the messages, as [`PickOptions::edit`], for a
    /// sequence started with an editor: for the stopped pick it gets
    /// `MERGE_MSG` (with the conflict comments git puts in the editor).
    ///
    /// ```
    /// let callbacks = rgit::PickCallbacks::new().edit(|_| None);
    /// # let _ = callbacks;
    /// ```
    #[must_use]
    pub fn edit(
        mut self,
        edit: impl Fn(&super::MessageRequest<'_>) -> Option<Vec<u8>> + Send + Sync + 'static,
    ) -> PickCallbacks {
        self.edit = Some(RebaseCallbacks::new().message(edit));
        self
    }

    /// Sign each new commit with `signer`, as [`PickOptions::sign`].
    ///
    /// ```
    /// let callbacks = rgit::PickCallbacks::new()
    ///     .sign(|payload: &[u8]| Ok(format!("{} bytes", payload.len()).into_bytes()));
    /// # let _ = callbacks;
    /// ```
    #[must_use]
    pub fn sign(
        mut self,
        signer: impl Fn(&[u8]) -> std::result::Result<Vec<u8>, String> + Send + Sync + 'static,
    ) -> PickCallbacks {
        self.signer = Some(super::pick_commit::Signer(std::sync::Arc::new(signer)));
        self
    }
}

/// The callbacks of the operation in progress for
/// [`Repository::continue_operation_with`] and
/// [`Repository::skip_operation_with`], made from a
/// `&`[`RebaseCallbacks`], `&`[`PickCallbacks`] or
/// `&`[`AmOptions`](crate::AmOptions). Callbacks for another kind of
/// operation than the one in progress are not used.
///
/// ```no_run
/// # fn main() -> rgit::Result<()> {
/// let repo = rgit::Repository::open(".")?;
/// match repo.operation() {
///     Some(rgit::Operation::Rebase) => {
///         repo.continue_operation_with(&rgit::RebaseCallbacks::new().run_hooks(true))?;
///     }
///     Some(rgit::Operation::Am) => {
///         repo.continue_operation_with(&rgit::AmOptions::new().signoff(true))?;
///     }
///     _ => {
///         repo.continue_operation()?;
///     }
/// }
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub enum OperationCallbacks<'c> {
    /// For a rebase.
    Rebase(&'c RebaseCallbacks),
    /// For a cherry-pick or revert.
    Pick(&'c PickCallbacks),
    /// For an `am` session: the options of the current mail.
    Am(&'c super::AmOptions),
}

impl<'c> From<&'c RebaseCallbacks> for OperationCallbacks<'c> {
    fn from(c: &'c RebaseCallbacks) -> Self {
        OperationCallbacks::Rebase(c)
    }
}

impl<'c> From<&'c PickCallbacks> for OperationCallbacks<'c> {
    fn from(c: &'c PickCallbacks) -> Self {
        OperationCallbacks::Pick(c)
    }
}

impl<'c> From<&'c super::AmOptions> for OperationCallbacks<'c> {
    fn from(c: &'c super::AmOptions) -> Self {
        OperationCallbacks::Am(c)
    }
}

impl<'c> OperationCallbacks<'c> {
    fn rebase(self) -> Option<&'c RebaseCallbacks> {
        match self {
            OperationCallbacks::Rebase(c) => Some(c),
            _ => None,
        }
    }

    fn am(self) -> Option<&'c super::AmOptions> {
        match self {
            OperationCallbacks::Am(c) => Some(c),
            _ => None,
        }
    }

    /// The options of a stopped sequence with the pick callbacks: the
    /// editor only when the sequence was started with it (`edit` in its
    /// `opts`), as `git cherry-pick --continue` opens one only then.
    fn pick_options(self, mut options: PickOptions) -> PickOptions {
        let OperationCallbacks::Pick(c) = self else {
            return options;
        };
        if options.edit_recorded {
            options.edit.clone_from(&c.edit);
        }
        options.signer.clone_from(&c.signer);
        options
    }
}

/// What to rebase onto what ([`Repository::rebase`]).
///
/// ```
/// let options = rgit::RebaseOptions::new("origin/main").onto("release");
/// # let _ = options;
/// ```
#[derive(Debug, Clone, Default)]
pub struct RebaseOptions {
    upstream: Option<BString>,
    onto: Option<BString>,
    strategy_options: Vec<String>,
    reapply_cherry_picks: Option<bool>,
    todo: Option<RebaseTodo>,
    rebase_merges: Option<bool>,
    autosquash: bool,
    callbacks: RebaseCallbacks,
    cancel: Option<crate::Cancel>,
    root: bool,
    fork_point: Option<bool>,
    update_refs: Option<bool>,
    apply_backend: bool,
    signoff: bool,
    committer_date_is_author_date: bool,
    ignore_date: bool,
    empty: Option<RebaseEmpty>,
    drop_empty: bool,
    no_verify: bool,
    sign_key: Option<Option<String>>,
    config_signing: bool,
    force: bool,
    trailers: Vec<String>,
    rerere_autoupdate: Option<bool>,
    reschedule_failed_exec: Option<bool>,
    keep_base: bool,
    autostash: Option<bool>,
    /// The `apply` options of the `apply` back end.
    am: super::AmOptions,
    ignore_whitespace: bool,
}

/// What a rebase does with a commit that becomes empty because its
/// change is in the new base already (`git rebase --empty`,
/// [`RebaseOptions::empty`]). As with git, the default is
/// [`RebaseEmpty::Drop`], and [`RebaseEmpty::Stop`] for a rebase with a
/// [`RebaseOptions::todo`] (git's interactive rebase).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum RebaseEmpty {
    /// Leave it out (`--empty=drop`).
    #[default]
    Drop,
    /// Commit it empty (`--empty=keep`).
    Keep,
    /// Stop with [`RebaseOutcome::Stopped`] so that it can be committed
    /// or skipped (`--empty=stop`).
    Stop,
}

impl RebaseOptions {
    /// Stop with [`Error::Cancelled`](crate::Error::Cancelled) once
    /// `cancel` is cancelled. The token is checked before the operation
    /// starts and before it writes, so a cancelled operation leaves the
    /// repository as it was.
    ///
    /// A sequence also checks it before each commit and, when
    /// cancelled, stops there and stays in progress
    /// ([`Repository::continue_operation`](crate::Repository::continue_operation),
    /// [`Repository::abort_operation`](crate::Repository::abort_operation)).
    ///
    /// ```
    /// let cancel = rgit::Cancel::new();
    /// let options = rgit::RebaseOptions::new("main").cancel(cancel.clone());
    /// // Any thread can stop the operation with `cancel.cancel()`.
    /// cancel.cancel();
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn cancel(mut self, cancel: crate::Cancel) -> RebaseOptions {
        self.cancel = Some(cancel);
        self
    }

    /// Rebase the commits of the current branch that are not in
    /// `upstream` onto `upstream` (`git rebase <upstream>`).
    #[must_use]
    pub fn new(upstream: impl Into<BString>) -> RebaseOptions {
        RebaseOptions {
            upstream: Some(upstream.into()),
            ..RebaseOptions::default()
        }
    }

    /// Rebase onto the upstream branch of the current branch
    /// (`@{upstream}`).
    #[must_use]
    pub fn upstream_branch() -> RebaseOptions {
        RebaseOptions::default()
    }

    /// `--onto <newbase>`: replay the commits onto `onto` instead of the
    /// upstream.
    #[must_use]
    pub fn onto(mut self, onto: impl Into<BString>) -> RebaseOptions {
        self.onto = Some(onto.into());
        self
    }

    /// A strategy option of the `ort` strategy (`-X<option>`).
    #[must_use]
    pub fn strategy_option(mut self, option: impl Into<String>) -> RebaseOptions {
        self.strategy_options.push(option.into());
        self
    }

    /// `--reapply-cherry-picks`: replay commits whose change is already
    /// upstream too. By default they are left out (and listed in
    /// [`RebaseTodo::skipped`]), as git does.
    #[must_use]
    pub fn reapply_cherry_picks(mut self, reapply: bool) -> RebaseOptions {
        self.reapply_cherry_picks = Some(reapply);
        self
    }

    /// `--interactive` without an editor: work through `todo` (usually
    /// from [`Repository::rebase_todo`], reordered or changed) instead of
    /// picking every commit. The rebase then runs even when the branch is
    /// up to date.
    #[must_use]
    pub fn todo(mut self, todo: RebaseTodo) -> RebaseOptions {
        self.todo = Some(todo);
        self
    }

    /// `--rebase-merges`: keep the shape of the branch, merges included.
    /// The todo list ([`Repository::rebase_todo`]) then has `label`,
    /// `reset` and `merge -C` commands; with `rebase_cousins` commits
    /// whose base lies outside the rebased range are moved onto the new
    /// base too (`--rebase-merges=rebase-cousins`).
    #[must_use]
    pub fn rebase_merges(mut self, rebase_cousins: bool) -> RebaseOptions {
        self.rebase_merges = Some(rebase_cousins);
        self
    }

    /// `--autosquash`: commits whose subject starts with `fixup! `,
    /// `amend! ` or `squash! ` move behind the commit they name, as
    /// `fixup`, `fixup -C` or `squash`. The rebase then runs even when the
    /// branch is up to date.
    #[must_use]
    pub fn autosquash(mut self, autosquash: bool) -> RebaseOptions {
        self.autosquash = autosquash;
        self
    }

    /// The message editor and the runner of `exec` commands.
    #[must_use]
    pub fn callbacks(mut self, callbacks: RebaseCallbacks) -> RebaseOptions {
        self.callbacks = callbacks;
        self
    }

    /// `--root`: rebase every commit of the branch, down to its root
    /// commit. With [`RebaseOptions::onto`] the commits go onto that base
    /// (those already in it are left out); without it they are replayed
    /// from scratch, the first one becoming a new root commit (git's
    /// `squash-onto` commit). The upstream given to
    /// [`RebaseOptions::new`] is not used.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// // Reword every commit, the first one included.
    /// let options = rgit::RebaseOptions::upstream_branch().root(true);
    /// let mut todo = repo.rebase_todo(&options)?;
    /// for command in todo.commands_mut() {
    ///     if let rgit::RebaseCommand::Pick(id) = *command {
    ///         *command = rgit::RebaseCommand::Reword(id);
    ///     }
    /// }
    /// repo.rebase(&options.todo(todo))?;
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn root(mut self, root: bool) -> RebaseOptions {
        self.root = root;
        self
    }

    /// `--fork-point` (`true`) or `--no-fork-point` (`false`): find where
    /// the branch forked from the upstream with the upstream's reflog (as
    /// `git merge-base --fork-point`), so that commits the upstream has
    /// since dropped (rewritten upstream history) are not replayed. By
    /// default on for [`RebaseOptions::upstream_branch`] (unless
    /// `rebase.forkPoint` is false), off when an upstream is given.
    ///
    /// ```
    /// let options = rgit::RebaseOptions::new("origin/main").fork_point(true);
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn fork_point(mut self, fork_point: bool) -> RebaseOptions {
        self.fork_point = Some(fork_point);
        self
    }

    /// `--update-refs` (`true`) or `--no-update-refs` (`false`; default
    /// `rebase.updateRefs`): other local branches that point at commits
    /// of the rebased range get an [`RebaseCommand::UpdateRef`] after
    /// their commit, so they are moved to the rewritten commits when the
    /// rebase finishes. Branches checked out in another worktree are
    /// left alone.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// // A stack of branches: part-1 and part-2 below the current one.
    /// repo.rebase(&rgit::RebaseOptions::new("main").update_refs(true))?;
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn update_refs(mut self, update_refs: bool) -> RebaseOptions {
        self.update_refs = Some(update_refs);
        self
    }

    /// `--apply`: replay the commits with the `apply` back end, as `git
    /// rebase --apply` does: each commit becomes a patch (`format-patch
    /// --full-index --no-renames`) that an `am` session in
    /// `.git/rebase-apply` applies, with a three-way merge from the
    /// blobs of the patch when it does not apply cleanly. The commits
    /// keep their messages and authors. A stop is
    /// [`RebaseOutcome::Conflicts`]; [`Repository::continue_operation`],
    /// [`Repository::skip_operation`] and [`Repository::abort_operation`]
    /// go on with it, and so does `git rebase --continue`.
    ///
    /// The apply back end has no todo list: it does not go with
    /// [`RebaseOptions::todo`], [`RebaseOptions::rebase_merges`],
    /// [`RebaseOptions::autosquash`], [`RebaseOptions::update_refs`],
    /// [`RebaseOptions::strategy_option`] or [`RebaseOptions::root`]
    /// without [`RebaseOptions::onto`].
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let outcome = repo.rebase(&rgit::RebaseOptions::new("main").apply_backend(true))?;
    /// println!("{outcome:?}");
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn apply_backend(mut self, apply: bool) -> RebaseOptions {
        self.apply_backend = apply;
        self
    }

    /// `--signoff`: add the committer's `Signed-off-by` trailer to each
    /// replayed commit. Like the date options it replays commits that
    /// would fit as they are (no fast-forward, no
    /// [`RebaseOutcome::UpToDate`]), as git's "rebase forced".
    ///
    /// ```
    /// let options = rgit::RebaseOptions::new("main").signoff(true);
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn signoff(mut self, yes: bool) -> RebaseOptions {
        self.signoff = yes;
        self
    }

    /// `--committer-date-is-author-date`: each new commit gets its
    /// author date as committer date.
    ///
    /// ```
    /// let options = rgit::RebaseOptions::new("main").committer_date_is_author_date(true);
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn committer_date_is_author_date(mut self, yes: bool) -> RebaseOptions {
        self.committer_date_is_author_date = yes;
        self
    }

    /// `--reset-author-date` (`--ignore-date`): each new commit gets the
    /// current time as author date (that of `GIT_COMMITTER_DATE` when
    /// set), not the original one.
    ///
    /// ```
    /// let options = rgit::RebaseOptions::new("main").ignore_date(true);
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn ignore_date(mut self, yes: bool) -> RebaseOptions {
        self.ignore_date = yes;
        self
    }

    /// `--empty=<mode>`: what happens to a commit that becomes empty
    /// (its change is upstream already). Not with the `apply` back end
    /// ([`Error::InvalidArgument`](crate::Error::InvalidArgument), as
    /// git's "--empty requires the merge backend").
    ///
    /// ```
    /// let options = rgit::RebaseOptions::new("main").empty(rgit::RebaseEmpty::Keep);
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn empty(mut self, empty: RebaseEmpty) -> RebaseOptions {
        self.empty = Some(empty);
        self
    }

    /// `--[no-]keep-empty`: commits that are empty to begin with (made
    /// with `git commit --allow-empty`) are replayed, as git does by
    /// default; `false` leaves them out. `false` is not for the `apply`
    /// back end ([`Error::InvalidArgument`](crate::Error::InvalidArgument)).
    ///
    /// ```
    /// let options = rgit::RebaseOptions::new("main").keep_empty(false);
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn keep_empty(mut self, keep: bool) -> RebaseOptions {
        self.drop_empty = !keep;
        self
    }

    /// `--no-verify`: with [`RebaseCallbacks::run_hooks`] the `pre-rebase`
    /// hook runs before anything changes (with the upstream as given, or
    /// `--root`, and refuses the rebase with
    /// [`Error::HookFailed`](crate::Error::HookFailed) when it fails);
    /// `no_verify` skips it. The other hooks are not affected, as with
    /// git.
    ///
    /// ```
    /// let options = rgit::RebaseOptions::new("main")
    ///     .callbacks(rgit::RebaseCallbacks::new().run_hooks(true))
    ///     .no_verify(true);
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn no_verify(mut self, yes: bool) -> RebaseOptions {
        self.no_verify = yes;
        self
    }

    /// `-S[<key>]`: sign each new commit with the configured program
    /// (`gpg.format`, `gpg.program`; `key` the key, `None`:
    /// `user.signingKey`, else the committer identity), as
    /// [`CommitOptions::sign_with_key`](crate::CommitOptions::sign_with_key).
    /// The choice is recorded in the rebase state (`gpg_sign_opt`), so
    /// [`Repository::continue_operation`] signs as well, and so does `git
    /// rebase --continue`. A [`RebaseCallbacks::sign`] callback takes
    /// precedence.
    ///
    /// ```
    /// let options = rgit::RebaseOptions::new("main").sign_with_key(Some("ABCD1234"));
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn sign_with_key(mut self, key: Option<&str>) -> RebaseOptions {
        self.sign_key = Some(key.map(str::to_owned));
        self
    }

    /// Read `commit.gpgSign` (opt-in): when it is true and
    /// [`RebaseOptions::sign_with_key`] is not given, the new commits are
    /// signed with the configured program and key, as `git rebase` does.
    /// Off by default: a library call runs no programs unless asked to.
    ///
    /// ```
    /// let options = rgit::RebaseOptions::new("main").config_signing(true);
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn config_signing(mut self, yes: bool) -> RebaseOptions {
        self.config_signing = yes;
        self
    }

    /// `--force-rebase` (`--no-ff`): replay every commit, even one that
    /// would fit as it is, and do not stop at
    /// [`RebaseOutcome::UpToDate`].
    ///
    /// ```
    /// let options = rgit::RebaseOptions::new("main").force_rebase(true);
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn force_rebase(mut self, yes: bool) -> RebaseOptions {
        self.force = yes;
        self
    }

    /// `--trailer <trailer>`: add `trailer` (`Key: value`, or a key or
    /// alias of `trailer.<key>.*`) to each replayed commit as `git
    /// interpret-trailers --trailer` does, following `trailer.*`. May be
    /// given more than once; it replays commits that would fit as they
    /// are, as [`RebaseOptions::signoff`] does. Not with the `apply` back
    /// end ([`Error::InvalidArgument`](crate::Error::InvalidArgument), as
    /// git's "--trailer requires the merge backend").
    ///
    /// ```
    /// let options = rgit::RebaseOptions::new("main").trailer("Reviewed-by: Me <me@example.com>");
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn trailer(mut self, trailer: impl Into<String>) -> RebaseOptions {
        self.trailers.push(trailer.into());
        self
    }

    /// `--[no-]rerere-autoupdate`: whether a resolution rerere replays is
    /// staged (by default `rerere.autoUpdate` decides).
    ///
    /// ```
    /// let options = rgit::RebaseOptions::new("main").rerere_autoupdate(true);
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn rerere_autoupdate(mut self, yes: bool) -> RebaseOptions {
        self.rerere_autoupdate = Some(yes);
        self
    }

    /// `--[no-]reschedule-failed-exec`: an `exec` command that fails goes
    /// back on the todo list, to run again after
    /// [`Repository::continue_operation`] (by default
    /// `rebase.rescheduleFailedExec` decides). `true` is not for the
    /// `apply` back end, which has no `exec`
    /// ([`Error::InvalidArgument`](crate::Error::InvalidArgument)).
    ///
    /// ```
    /// let options = rgit::RebaseOptions::new("main").reschedule_failed_exec(true);
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn reschedule_failed_exec(mut self, yes: bool) -> RebaseOptions {
        self.reschedule_failed_exec = Some(yes);
        self
    }

    /// `--keep-base`: rebase onto the merge base of the upstream and the
    /// branch, so that the branch keeps its base (to reorder or reword
    /// with [`RebaseOptions::todo`], or to drop what went upstream). The
    /// commits whose change is upstream are kept unless
    /// [`RebaseOptions::reapply_cherry_picks`] says otherwise. Not with
    /// [`RebaseOptions::onto`] or [`RebaseOptions::root`]
    /// ([`Error::InvalidArgument`](crate::Error::InvalidArgument)).
    ///
    /// ```
    /// let options = rgit::RebaseOptions::new("main").keep_base(true);
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn keep_base(mut self, yes: bool) -> RebaseOptions {
        self.keep_base = yes;
        self
    }

    /// `--[no-]autostash`: local changes are stashed (a stash commit
    /// "autostash") before the rebase and applied again when it finishes
    /// or is aborted; by default `rebase.autoStash` decides. Without it,
    /// local changes refuse the rebase. If applying the stash conflicts,
    /// it is kept in the stash list and a warning is left in
    /// [`Repository::take_diagnostics`].
    ///
    /// ```
    /// let options = rgit::RebaseOptions::new("main").autostash(true);
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn autostash(mut self, yes: bool) -> RebaseOptions {
        self.autostash = Some(yes);
        self
    }

    /// `--whitespace=<action>` of the `apply` back end (it implies
    /// [`RebaseOptions::apply_backend`], as with git): what applying the
    /// patches does about whitespace errors
    /// ([`AmOptions::whitespace`](crate::AmOptions::whitespace)).
    ///
    /// ```
    /// let options = rgit::RebaseOptions::new("main").whitespace(rgit::WhitespaceAction::Fix);
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn whitespace(mut self, action: crate::WhitespaceAction) -> RebaseOptions {
        self.am = std::mem::take(&mut self.am).whitespace(action);
        self.apply_backend = true;
        self
    }

    /// `-C<n>` of the `apply` back end (it implies
    /// [`RebaseOptions::apply_backend`], as with git): the lines of
    /// context that must match
    /// ([`AmOptions::context`](crate::AmOptions::context)).
    ///
    /// ```
    /// let options = rgit::RebaseOptions::new("main").context(1);
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn context(mut self, lines: usize) -> RebaseOptions {
        self.am = std::mem::take(&mut self.am).context(lines);
        self.apply_backend = true;
        self
    }

    /// `--ignore-whitespace`: changes in whitespace do not count when the
    /// commits are replayed (the strategy option `ignore-space-change`
    /// of the merge back end, `--ignore-whitespace` of `am` for the
    /// `apply` back end).
    ///
    /// ```
    /// let options = rgit::RebaseOptions::new("main").ignore_whitespace(true);
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn ignore_whitespace(mut self, yes: bool) -> RebaseOptions {
        self.ignore_whitespace = yes;
        self
    }

    /// The options that change the commits, as the rebase state records
    /// them.
    fn commit_options(&self, repo: &Repository) -> steps::Settings {
        let gpg_sign = match &self.sign_key {
            Some(key) => Some(format!("-S{}", key.as_deref().unwrap_or(""))),
            None => (self.config_signing
                && repo.config.bool("commit.gpgsign").ok().flatten() == Some(true))
            .then(|| "-S".to_owned()),
        };
        steps::Settings {
            signoff: self.signoff,
            cdate_is_adate: self.committer_date_is_author_date,
            ignore_date: self.ignore_date,
            // git's default: `drop`, `stop` for an interactive rebase.
            empty: match self.empty.unwrap_or(if self.todo.is_some() {
                RebaseEmpty::Stop
            } else {
                RebaseEmpty::Drop
            }) {
                RebaseEmpty::Drop => steps::Empty::Drop,
                RebaseEmpty::Keep => steps::Empty::Keep,
                RebaseEmpty::Stop => steps::Empty::Stop,
            },
            gpg_sign,
            trailers: self.trailers.clone(),
            rerere: self.rerere_autoupdate,
            reschedule_failed_exec: self.reschedule_failed_exec.unwrap_or_else(|| {
                repo.config
                    .bool("rebase.reschedulefailedexec")
                    .ok()
                    .flatten()
                    .unwrap_or(false)
            }),
        }
    }
}

/// A command of a [`RebaseTodo`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum RebaseCommand {
    /// `pick`: replay the commit.
    Pick(ObjectId),
    /// `reword`: replay the commit and edit its message
    /// ([`RebaseCallbacks::message`]).
    Reword(ObjectId),
    /// `edit`: replay the commit, then stop with
    /// [`RebaseOutcome::Stopped`] so that it can be amended.
    Edit(ObjectId),
    /// `squash`: meld the commit into the one before; at the end of the
    /// chain the messages are combined (and edited).
    Squash(ObjectId),
    /// `fixup [-C | -c]`: meld the commit into the one before.
    Fixup {
        /// The commit.
        commit: ObjectId,
        /// Which message the result keeps.
        message: FixupMessage,
    },
    /// `drop`: leave the commit out.
    Drop(ObjectId),
    /// `exec <command>`: run a command ([`RebaseCallbacks::exec`]); the
    /// rebase stops when it fails.
    Exec(String),
    /// `break`: stop here with [`RebaseOutcome::Stopped`].
    Break,
    /// `label <name>`: name `HEAD` (`refs/rewritten/<name>`) for a later
    /// `reset` or `merge`.
    Label(String),
    /// `reset <label>`: go to a label (or a revision, or `[new root]`);
    /// text after the name is a comment.
    Reset(String),
    /// `merge [-C <commit> | -c <commit>] <label>... [# <message>]`.
    Merge {
        /// `-C`/`-c`: the merge being replayed (reused as it is when its
        /// parents fit, its message and author otherwise). `None` makes a
        /// new merge.
        commit: Option<ObjectId>,
        /// `-c`: edit the message ([`RebaseCallbacks::message`]). A new
        /// merge is always edited.
        edit: bool,
        /// The labels (or revisions) to merge; one, the library does not
        /// make octopus merges in a todo list.
        heads: Vec<String>,
        /// The message of a new merge (the default is `Merge branch
        /// '<label>'`), else a comment.
        message: Option<String>,
    },
    /// `update-ref <ref>`: point the reference at `HEAD` when the rebase
    /// ends.
    UpdateRef(String),
}

/// Which message a [`RebaseCommand::Fixup`] keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum FixupMessage {
    /// `fixup`: the message of the commit melded into.
    #[default]
    Discard,
    /// `fixup -C`: this commit's message.
    Use,
    /// `fixup -c`: this commit's message, edited.
    Edit,
}

/// The todo list of a rebase ([`Repository::rebase_todo`],
/// [`RebaseOptions::todo`]): the commands, in order, as the user edits
/// them in `git rebase -i`.
///
/// ```no_run
/// # fn main() -> rgit::Result<()> {
/// use rgit::{RebaseCommand, RebaseOptions};
/// let repo = rgit::Repository::open(".")?;
/// let options = RebaseOptions::new("main");
/// let mut todo = repo.rebase_todo(&options)?;
/// // Stop after the first commit to amend it.
/// if let Some(RebaseCommand::Pick(first)) = todo.commands().first().cloned() {
///     todo.commands_mut()[0] = RebaseCommand::Edit(first);
/// }
/// repo.rebase(&options.todo(todo))?;
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RebaseTodo {
    commands: Vec<RebaseCommand>,
    skipped: Vec<ObjectId>,
}

impl RebaseTodo {
    /// An empty list.
    #[must_use]
    pub fn new() -> RebaseTodo {
        RebaseTodo::default()
    }

    /// Appends `command`.
    #[must_use]
    pub fn push(mut self, command: RebaseCommand) -> RebaseTodo {
        self.commands.push(command);
        self
    }

    /// The commands, in order.
    #[must_use]
    pub fn commands(&self) -> &[RebaseCommand] {
        &self.commands
    }

    /// The commands, to reorder or change.
    pub fn commands_mut(&mut self) -> &mut Vec<RebaseCommand> {
        &mut self.commands
    }

    /// The commits of the branch left out because their change is
    /// already upstream (same patch id), oldest first.
    #[must_use]
    pub fn skipped(&self) -> &[ObjectId] {
        &self.skipped
    }
}

/// What [`Repository::rebase`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum RebaseOutcome {
    /// The branch already sits on the new base ("Current branch is up to
    /// date."). Nothing changed.
    UpToDate,
    /// There was nothing to replay: the branch moved forward to the new
    /// base.
    FastForwarded {
        /// The commit `HEAD` points to now.
        head: ObjectId,
    },
    /// Every commit was replayed; the branch points to the last one.
    Rebased {
        /// The commit `HEAD` points to now.
        head: ObjectId,
    },
    /// Replaying `commit` stopped with conflicts (see
    /// [`SequenceOutcome::Conflicts`]).
    Conflicts {
        /// The commit being replayed.
        commit: ObjectId,
        /// The conflicted paths.
        conflicts: Vec<MergeConflict>,
    },
    /// The todo list asked to stop (see [`SequenceOutcome::Stopped`]).
    Stopped {
        /// The commit of an `edit`, `None` at a `break`.
        commit: Option<ObjectId>,
        /// The commit `HEAD` points to.
        head: ObjectId,
    },
    /// An `exec` command failed (see [`SequenceOutcome::ExecFailed`]).
    ExecFailed {
        /// The command.
        command: String,
        /// The commit `HEAD` points to.
        head: ObjectId,
    },
}

/// How one step ended.
enum Step {
    Done,
    Stopped(SequenceOutcome),
}

pub(super) const REBASE_DIR: &str = "rebase-merge";

impl Repository {
    /// The operation in progress, if any: a merge, cherry-pick, revert or
    /// rebase that stopped (for conflicts, or before its commit).
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// if let Some(op) = repo.operation() {
    ///     println!("{op:?} in progress");
    /// }
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn operation(&self) -> Option<Operation> {
        let dir = |name: &str| self.state_path(name).is_dir();
        let exists = |name: &str| rgit_refs::root_ref_exists(self.git_dir(), name);
        if dir("rebase-apply") && self.state_path("rebase-apply/applying").exists() {
            Some(Operation::Am)
        } else if dir(REBASE_DIR) || dir("rebase-apply") {
            Some(Operation::Rebase)
        } else if exists("CHERRY_PICK_HEAD") {
            Some(Operation::CherryPick)
        } else if exists("REVERT_HEAD") {
            Some(Operation::Revert)
        } else if dir("sequencer") {
            let todo = std::fs::read(self.state_path("sequencer/todo")).unwrap_or_default();
            if todo.starts_with(b"revert") {
                Some(Operation::Revert)
            } else {
                Some(Operation::CherryPick)
            }
        } else if exists("MERGE_HEAD") {
            Some(Operation::Merge)
        } else {
            None
        }
    }

    /// Refuses to start an operation while another one is in progress.
    pub(super) fn refuse_in_progress(&self) -> Result<()> {
        let message = match self.operation() {
            None => return Ok(()),
            Some(Operation::Merge) => crate::messages::MERGE_IN_PROGRESS,
            Some(Operation::CherryPick) => crate::messages::CHERRY_PICK_IN_PROGRESS,
            Some(Operation::Revert) => "a revert is already in progress",
            Some(Operation::Rebase) => "a rebase is already in progress",
            Some(Operation::Am) => "an am session is already in progress",
        };
        Err(conflict(message))
    }

    /// Applies the changes of `commits` (in this order) to `HEAD`, each as
    /// a new commit with the original author and message, as `git
    /// cherry-pick` does without an editor and hooks.
    ///
    /// Several commits are a sequence: its state is kept in
    /// `.git/sequencer`, so that it can go on after a stop. A stop on
    /// conflicts or an empty change is an outcome, not an error.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let fix = repo.rev_parse("topic~2")?;
    /// match repo.cherry_pick(&[fix], &rgit::PickOptions::new())? {
    ///     rgit::SequenceOutcome::Completed { head } => println!("now at {head:?}"),
    ///     other => println!("stopped: {other:?}"),
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::BareRepository`] without a work tree, [`Error::Conflict`]
    /// when the pick cannot start or a step cannot be applied (another
    /// operation in progress, unmerged paths, local changes, a merge
    /// commit without [`PickOptions::mainline`]), [`Error::ObjectNotFound`]
    /// for a commit that is not there, [`Error::Unsupported`] for an
    /// unknown strategy option, [`Error::Conversion`]
    /// when a `required` filter driver fails.
    pub fn cherry_pick(
        &self,
        commits: &[ObjectId],
        options: &PickOptions,
    ) -> Result<SequenceOutcome> {
        self.start_sequence(Action::Pick, commits, options)
    }

    /// Reverts the changes of `commits` (in this order), each with a new
    /// commit `Revert "<subject>"`, as `git revert` does without an
    /// editor and hooks. See [`Repository::cherry_pick`] for the sequence
    /// and the outcome.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let bad = repo.rev_parse("HEAD~1")?;
    /// repo.revert(&[bad], &rgit::PickOptions::new())?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// As [`Repository::cherry_pick`].
    pub fn revert(&self, commits: &[ObjectId], options: &PickOptions) -> Result<SequenceOutcome> {
        self.start_sequence(Action::Revert, commits, options)
    }

    fn start_sequence(
        &self,
        action: Action,
        commits: &[ObjectId],
        options: &PickOptions,
    ) -> Result<SequenceOutcome> {
        crate::cancel::check(options.cancel.as_ref())?;
        self.require_work_dir()?;
        self.refuse_in_progress()?;
        if commits.is_empty() {
            return Ok(SequenceOutcome::Completed {
                head: self.head_state()?.0,
            });
        }
        if commits.len() == 1 {
            return Ok(match self.pick(action, &commits[0], options)? {
                Step::Done => SequenceOutcome::Completed {
                    head: self.head_state()?.0,
                },
                Step::Stopped(outcome) => outcome,
            });
        }
        let dir = self.state_path("sequencer");
        std::fs::create_dir_all(&dir).map_err(|e| Error::io(&dir, e))?;
        let head = self.head_state()?.0;
        if let Some(h) = head {
            write_file(dir.join("head"), format!("{}\n", h.to_hex()).as_bytes())?;
            self.repo
                .shared()
                .apply(&dir.join("head"))
                .map_err(|e| Error::io(dir.join("head"), e))?;
        }
        let picks: Vec<Pick> = commits.iter().map(|c| self.pick_item(action, *c)).collect();
        engine::write_pick_todo(&dir, &picks, self.repo.shared())
            .map_err(|e| Error::io(dir.join("todo"), e))?;
        let opts = options_file(options);
        if opts.lines().count() > 1 {
            write_file(dir.join("opts"), opts.as_bytes())?;
        }
        engine::write_abort_safety(&dir, head)
            .map_err(|e| Error::io(dir.join("abort-safety"), e))?;
        self.run_sequence(&picks, options)
    }

    /// A line of `.git/sequencer/todo`: "<abbrev> <subject>" after the
    /// word.
    fn pick_item(&self, action: Action, commit: ObjectId) -> Pick {
        let subject = self
            .commit_object(&commit)
            .map(|c| String::from_utf8_lossy(subject_line(c.message())).into_owned())
            .unwrap_or_default();
        Pick {
            action,
            commit,
            line: format!("{} {subject}", self.abbrev(&commit)),
        }
    }

    /// Applies `picks` through the shared loop.
    fn run_sequence(&self, picks: &[Pick], options: &PickOptions) -> Result<SequenceOutcome> {
        let mut steps = PickRun {
            repo: self,
            options,
            dir: self.state_path("sequencer"),
        };
        engine::run_picks(&mut steps, picks)
    }

    /// Picks or reverts `id` onto `HEAD`: the step the command line runs
    /// ([`pick::pick`]), with the library's host.
    fn pick(&self, action: Action, id: &ObjectId, options: &PickOptions) -> Result<Step> {
        let reference = options.reference.unwrap_or_else(|| {
            self.config
                .bool("revert.reference")
                .ok()
                .flatten()
                .unwrap_or(false)
        });
        let cleanup = options.cleanup.map(super::pick_commit::cleanup_name);
        let flags = pick::PickFlags {
            no_commit: options.no_commit,
            edit: options.edit.is_some(),
            allow_empty_message: options.allow_empty_message,
            cleanup,
            resolve: options.strategy == Some(super::MergeStrategy::Resolve),
            allow_empty: options.allow_empty,
            keep_redundant: options.empty == PickEmpty::Keep,
            drop_redundant: options.empty == PickEmpty::Drop,
            signoff: options.signoff,
            record_origin: options.record_origin,
            allow_ff: options.fast_forward,
            mainline: options.mainline,
            reference,
            ..pick::PickFlags::default()
        };
        let mut host = PickHost {
            repo: self,
            action,
            options,
            refused: None,
        };
        Ok(match pick::pick(&mut host, &flags, action, id)? {
            pick::Picked::Done => Step::Done,
            pick::Picked::Stopped(pick::PickStop::Conflicts(result)) => {
                Step::Stopped(SequenceOutcome::Conflicts {
                    commit: *id,
                    conflicts: conflicts_of(&result),
                })
            }
            pick::Picked::Stopped(pick::PickStop::Failed) => {
                return Err(host
                    .refused
                    .take()
                    .unwrap_or_else(|| conflict(crate::messages::EMPTY_MESSAGE)));
            }
            pick::Picked::Stopped(_) => Step::Stopped(SequenceOutcome::Empty { commit: *id }),
        })
    }

    /// Rebases the current branch, as `git rebase <upstream>` (with the
    /// merge back end, or the `apply` back end of
    /// [`RebaseOptions::apply_backend`]; without an editor, and without
    /// hooks unless [`RebaseCallbacks::run_hooks`]) does: the commits of
    /// the branch that are not in the upstream (merges and commits whose
    /// change is upstream already left out; commits that are empty to
    /// begin with kept unless [`RebaseOptions::keep_empty`] says no) are
    /// replayed onto the upstream or [`RebaseOptions::onto`] in
    /// `.git/rebase-merge`, then the branch is moved to the result and
    /// the notes of the rewritten commits are copied as
    /// `notes.rewrite.rebase` says. With rerere on (`rerere.enabled`)
    /// conflicts are recorded and earlier resolutions replayed.
    /// Commits that become empty are dropped unless [`RebaseOptions::empty`]
    /// says otherwise. [`RebaseOptions::signoff`], the date options,
    /// [`RebaseOptions::trailer`] and signing ([`RebaseOptions::sign_with_key`],
    /// `commit.gpgSign`) change the replayed commits; the hooks of git
    /// (`pre-rebase`, `post-checkout`, the commit hooks, `post-rewrite`)
    /// run with [`RebaseCallbacks::run_hooks`] unless
    /// [`RebaseOptions::no_verify`]; [`RebaseOptions::autostash`] stashes
    /// local changes for the time of the rebase. With [`RebaseOptions::todo`]
    /// the given todo list is worked through instead, as `git rebase -i`
    /// does after the list was edited; [`RebaseOptions::rebase_merges`]
    /// and [`RebaseOptions::autosquash`] change the generated list;
    /// [`RebaseOptions::root`], [`RebaseOptions::fork_point`] and
    /// [`RebaseOptions::update_refs`] change the range and the refs moved
    /// with it. A `merge` of several heads (octopus) is made by the
    /// library's own merge. When a pick stops, `rebase-merge/patch` holds
    /// its diff, as git writes it. The editor and `exec` are the
    /// callbacks of [`RebaseOptions::callbacks`].
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// match repo.rebase(&rgit::RebaseOptions::new("main"))? {
    ///     rgit::RebaseOutcome::Conflicts { commit, conflicts } => {
    ///         println!("{commit}: {} conflicts", conflicts.len());
    ///     }
    ///     outcome => println!("{outcome:?}"),
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::BareRepository`] without a work tree,
    /// [`Error::RevisionNotFound`] / [`Error::Revision`] for an upstream
    /// that names no commit, [`Error::Conflict`] when the rebase cannot
    /// start (another operation in progress, an unborn branch, uncommitted
    /// changes), [`Error::HookFailed`] when the `pre-rebase` hook refuses,
    /// [`Error::InvalidArgument`] for options that do not go together,
    /// [`Error::Unsupported`] for an unknown strategy option or
    /// a todo list with commands the library does not run (`exec` without
    /// [`RebaseCallbacks::exec`]),
    /// [`Error::Conversion`] when a `required` filter
    /// driver fails.
    pub fn rebase(&self, options: &RebaseOptions) -> Result<RebaseOutcome> {
        crate::cancel::check(options.cancel.as_ref())?;
        self.require_work_dir()?;
        if options.apply_backend {
            let other = if options.todo.is_some() {
                Some("todo")
            } else if options.rebase_merges == Some(true) {
                Some("rebase_merges")
            } else if options.autosquash {
                Some("autosquash")
            } else if options.update_refs == Some(true) {
                Some("update_refs")
            } else if !options.strategy_options.is_empty() {
                Some("strategy_option")
            } else if options.root && options.onto.is_none() {
                Some("root")
            } else if options.empty.is_some() {
                Some("empty")
            } else if options.drop_empty {
                Some("keep_empty")
            } else if !options.trailers.is_empty() {
                Some("trailer")
            } else if options.reschedule_failed_exec == Some(true) {
                Some("reschedule_failed_exec")
            } else {
                None
            };
            if let Some(other) = other {
                return Err(Error::InvalidArgument {
                    argument: other.into(),
                    message: format!("{other} cannot be used with the apply back end"),
                });
            }
        }
        if options.keep_base && (options.onto.is_some() || options.root) {
            let other = if options.root { "root" } else { "onto" };
            return Err(Error::InvalidArgument {
                argument: "keep_base".into(),
                message: format!("keep_base cannot be used with {other}"),
            });
        }
        self.refuse_in_progress()?;
        let plan = self.plan_rebase(options)?;
        let index = self.require_merged_index("cannot rebase: You have unmerged paths.")?;
        let head_tree = self.merge_commit_tree(&plan.orig_head)?;
        let autostash = options.autostash.unwrap_or_else(|| {
            self.config
                .bool("rebase.autostash")
                .ok()
                .flatten()
                .unwrap_or(false)
        });
        let staged = self.require_index_at(
            &index,
            &head_tree,
            "cannot rebase: Your index contains uncommitted changes.",
        );
        drop(index);
        let status =
            self.status(crate::StatusOptions::new().untracked_files(crate::UntrackedFiles::No))?;
        let stash = if autostash && (staged.is_err() || !status.entries.is_empty()) {
            self.create_autostash()?
        } else {
            staged?;
            if !status.entries.is_empty() {
                return Err(Error::Conflict {
                    message: crate::messages::REBASE_UNSTAGED.into(),
                    paths: status.entries.into_iter().map(|e| e.path).collect(),
                    diagnostics: Vec::new(),
                });
            }
            None
        };
        let result = self.rebase_from(options, plan, head_tree, stash.as_deref());
        // Failed before the rebase recorded its state: the stash comes
        // back.
        if let (Err(_), Some(hex)) = (&result, &stash)
            && self.operation() != Some(Operation::Rebase)
        {
            self.apply_autostash(hex)?;
        }
        result
    }

    /// [`Repository::rebase`] after the checks: `stash` is the autostash.
    fn rebase_from(
        &self,
        options: &RebaseOptions,
        plan: RebasePlan,
        head_tree: ObjectId,
        stash: Option<&str>,
    ) -> Result<RebaseOutcome> {
        let orig_head = plan.orig_head;
        let onto = plan.onto;

        let commit_options = options.commit_options(self);
        // Up to date: the branch forks from the new base, without merges.
        if options.todo.is_none()
            && !commit_options.forces()
            && !options.force
            && !options.autosquash
            && !plan.merges
            && !options.root
            && let Some(restrict) = plan.restrict
            && self.merge_bases(&restrict, std::slice::from_ref(&orig_head))? == [onto]
        {
            if let Some(hex) = stash {
                self.apply_autostash(hex)?;
            }
            return Ok(RebaseOutcome::UpToDate);
        }
        let fast_forward =
            self.merge_bases(&orig_head, std::slice::from_ref(&onto))? == [orig_head];
        if !options.no_verify
            && let Some(mut hooks) = self.merge_hooks(options.callbacks.runs_hooks())?
        {
            let upstream = options
                .upstream
                .as_ref()
                .map(|u| String::from_utf8_lossy(u).into_owned());
            let args = steps::pre_rebase_args(
                upstream.as_deref(),
                options.root,
                (!options.root && upstream.is_none()).then_some("@{upstream}"),
                None,
            );
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            if !hooks.run(self, "pre-rebase", &args, None, false, "rebase")? {
                return Err(hooks.failed.take().unwrap_or_else(|| Error::HookFailed {
                    hook: "pre-rebase".to_owned(),
                    code: 1,
                    output: Default::default(),
                }));
            }
        }
        if options.apply_backend {
            let commits: Vec<ObjectId> = plan
                .todo
                .commands()
                .iter()
                .filter_map(|c| match c {
                    RebaseCommand::Pick(id) => Some(*id),
                    _ => None,
                })
                .collect();
            let head_name = plan
                .branch
                .clone()
                .unwrap_or_else(|| "detached HEAD".to_owned());
            return self.rebase_with_apply(
                &commits,
                super::am::ApplyPlan {
                    orig_head,
                    onto,
                    onto_arg: &plan.onto_arg,
                    head_tree,
                    head_name: &head_name,
                    fast_forward,
                    callbacks: &options.callbacks,
                    commit_options,
                    autostash: stash,
                    am: &options.am,
                    ignore_whitespace: options.ignore_whitespace,
                },
            );
        }
        let todo = self.todo_text(options.todo.as_ref().unwrap_or(&plan.todo))?;
        self.check_todo(&todo, &options.callbacks)?;

        // The state, then the checkout of the new base.
        let dir = self.state_path(REBASE_DIR);
        rgit_fs::create_dir_all_shared(&dir, self.repo.shared()).map_err(|e| Error::io(&dir, e))?;
        let head_name = plan
            .branch
            .clone()
            .unwrap_or_else(|| "detached HEAD".to_owned());
        let f = |name: &str| dir.join(name);
        // State files hold raw bytes; the names here are escaped.
        write_file(
            f("head-name"),
            &rgit_bstr::to_bytes(&format!("{head_name}\n")),
        )?;
        write_file(f("onto"), format!("{}\n", onto.to_hex()).as_bytes())?;
        write_file(
            f("orig-head"),
            format!("{}\n", orig_head.to_hex()).as_bytes(),
        )?;
        write_file(f("interactive"), b"")?;
        let mut xopts = options.strategy_options.clone();
        if options.ignore_whitespace {
            xopts.push("ignore-space-change".to_owned());
        }
        if !xopts.is_empty() {
            write_file(f("strategy_opts"), state::quoted_list(&xopts).as_bytes())?;
        }
        if let Some(sq) = plan.squash_onto {
            write_file(f("squash-onto"), format!("{}\n", sq.to_hex()).as_bytes())?;
        }
        commit_options.write(&dir).map_err(|e| Error::io(&dir, e))?;
        if let Some(hex) = stash {
            write_file(f("autostash"), format!("{hex}\n").as_bytes())?;
        }
        let text = todo.text();
        for name in ["git-rebase-todo.backup", "git-rebase-todo"] {
            engine::write_state_text(&f(name), &text).map_err(|e| Error::io(f(name), e))?;
            self.repo
                .shared()
                .apply(&f(name))
                .map_err(|e| Error::io(f(name), e))?;
        }
        update_refs::sync(&dir, self.object_format(), &todo, |name| {
            self.refs.resolve_oid(name).ok().flatten()
        })
        .map_err(|e| Error::io(f(update_refs::FILE), e))?;
        write_file(f("done"), b"")?;
        write_file(f("msgnum"), b"0\n")?;
        write_file(f("end"), format!("{}\n", todo.count()).as_bytes())?;

        let onto_tree = self.merge_commit_tree(&onto)?;
        if let Err(e) = self.move_to(head_tree, onto_tree, None, Move::Keep) {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(e);
        }
        self.write_orig_head(orig_head)?;
        let onto_name = crate::refs::backend_name(&plan.onto_arg);
        self.detach_head(onto, &format!("rebase (start): checkout {onto_name}"))?;
        self.rebase_post_checkout(options.callbacks.runs_hooks(), orig_head, onto)?;
        Ok(
            match self.run_rebase_forced(
                todo,
                &options.callbacks,
                options.cancel.as_ref(),
                options.force,
            )? {
                SequenceOutcome::Completed { head } => {
                    let head = head.unwrap_or(onto);
                    if fast_forward {
                        RebaseOutcome::FastForwarded { head }
                    } else {
                        RebaseOutcome::Rebased { head }
                    }
                }
                SequenceOutcome::Conflicts { commit, conflicts } => {
                    RebaseOutcome::Conflicts { commit, conflicts }
                }
                SequenceOutcome::Empty { commit } => RebaseOutcome::Conflicts {
                    commit,
                    conflicts: Vec::new(),
                },
                SequenceOutcome::Stopped { commit, head } => {
                    RebaseOutcome::Stopped { commit, head }
                }
                SequenceOutcome::ExecFailed { command, head } => {
                    RebaseOutcome::ExecFailed { command, head }
                }
                // Only `continue_operation` of an `am` session returns it.
                SequenceOutcome::Am { .. } => unreachable!("am outcome of a rebase"),
            },
        )
    }

    /// The todo list [`Repository::rebase`] would work through for
    /// `options`: a [`RebaseCommand::Pick`] for each commit of the branch
    /// that is not upstream (oldest first; merges left out, and empty
    /// commits too with [`RebaseOptions::keep_empty`] `false`), and in [`RebaseTodo::skipped`] the commits left out because
    /// their change is upstream already. Change it and pass it back with
    /// [`RebaseOptions::todo`].
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let todo = repo.rebase_todo(&rgit::RebaseOptions::new("main"))?;
    /// println!("{} commits to replay", todo.commands().len());
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::RevisionNotFound`] / [`Error::Revision`] for an upstream
    /// that names no commit, [`Error::Conflict`] on an unborn branch.
    pub fn rebase_todo(&self, options: &RebaseOptions) -> Result<RebaseTodo> {
        Ok(self.plan_rebase(options)?.todo)
    }

    /// What a rebase with `options` starts from.
    fn plan_rebase(&self, options: &RebaseOptions) -> Result<RebasePlan> {
        let (head, branch) = self.head_state()?;
        let Some(orig_head) = head else {
            return Err(conflict("cannot rebase an unborn branch"));
        };
        let commit_of = |arg: &[u8]| self.rev_parse([arg, b"^{commit}".as_slice()].concat());
        let (upstream, upstream_arg, onto, onto_arg, squash_onto) = if options.root {
            match &options.onto {
                Some(o) => (None, Vec::new(), commit_of(o)?, o.to_vec(), None),
                None => {
                    let id = self.squash_onto_commit()?;
                    (None, Vec::new(), id, id.to_hex().into_bytes(), Some(id))
                }
            }
        } else {
            let upstream_arg: Vec<u8> = options
                .upstream
                .as_ref()
                .map_or_else(|| b"@{upstream}".to_vec(), |u| u.to_vec());
            let upstream = commit_of(&upstream_arg)?;
            let (onto, onto_arg) = if options.keep_base {
                // The merge base of the upstream and the branch.
                let branch_name = branch
                    .as_deref()
                    .and_then(|b| b.strip_prefix("refs/heads/"))
                    .unwrap_or("HEAD");
                let name = format!("{}...{branch_name}", String::from_utf8_lossy(&upstream_arg));
                let bases = self.merge_bases(&upstream, std::slice::from_ref(&orig_head))?;
                let [base] = bases[..] else {
                    return Err(conflict(crate::messages::need_one_merge_base(&name)));
                };
                (base, name.into_bytes())
            } else {
                let onto_arg = options
                    .onto
                    .as_ref()
                    .map_or_else(|| upstream_arg.clone(), |o| o.to_vec());
                (commit_of(&onto_arg)?, onto_arg)
            };
            (Some(upstream), upstream_arg, onto, onto_arg, None)
        };
        // With --root and --onto, the commits already in the new base are
        // left out.
        let root_onto = (options.root && options.onto.is_some()).then_some(onto);
        let mut restrict = upstream.or(root_onto);
        let fork = match options.fork_point {
            Some(f) => f,
            None => {
                options.upstream.is_none()
                    && !options.root
                    && !options.keep_base
                    && self.config.bool("rebase.forkpoint").ok().flatten() != Some(false)
            }
        };
        if fork && upstream.is_some() {
            if let Some(fp) = self.rebase_fork_point(&upstream_arg, orig_head)? {
                restrict = Some(fp);
            }
        }
        let range = match restrict {
            Some(r) => format!("{}..{}", r.to_hex(), orig_head.to_hex()),
            None => orig_head.to_hex(),
        };
        let mut commits = Vec::new();
        let mut merges = false;
        for c in self.log(
            LogOptions::new()
                .rev(range)
                .order(Order::Topological)
                .reverse(true),
        )? {
            let c = c?;
            if c.parents.len() > 1 {
                merges = true;
                continue;
            }
            let parent_tree = match c.parents.first() {
                Some(p) => self.merge_commit_tree(p)?,
                None => ObjectId::empty_tree(self.object_format()),
            };
            // Commits that are empty to begin with stay, but for
            // `--no-keep-empty`.
            if c.tree != parent_tree || !options.drop_empty {
                commits.push((c.id, c.parents.first().copied(), c.tree));
            }
        }
        let skipped = match upstream.or(root_onto) {
            Some(up) if !options.reapply_cherry_picks.unwrap_or(options.keep_base) => {
                let changing: Vec<_> = commits
                    .iter()
                    .filter(|(_, p, t)| match p {
                        Some(p) => self.merge_commit_tree(p).is_ok_and(|pt| pt != *t),
                        None => *t != ObjectId::empty_tree(self.object_format()),
                    })
                    .copied()
                    .collect();
                self.upstream_equivalents(&changing, up, orig_head)?
            }
            _ => HashSet::new(),
        };
        let mut todo = RebaseTodo::new();
        for (id, _, _) in &commits {
            if skipped.contains(id) {
                todo.skipped.push(*id);
            } else {
                todo.commands.push(RebaseCommand::Pick(*id));
            }
        }
        if let Some(cousins) = options.rebase_merges {
            todo.commands =
                self.merges_todo(restrict, root_onto.is_some(), orig_head, &skipped, cousins)?;
        }
        if options.autosquash {
            let mut list = self.todo_text(&todo)?;
            let hash = self.object_format();
            rgit_porcelain::sequencer::todo::autosquash(
                &mut list,
                |id| {
                    let c = self.commit_object(id).ok()?;
                    Some(
                        String::from_utf8_lossy(&rgit_commit::message::subject(c.message()))
                            .into_owned(),
                    )
                },
                |name| {
                    self.rev_parse([name.as_bytes(), b"^{commit}"].concat())
                        .ok()
                        .filter(|id| id.kind() == hash)
                },
            );
            todo.commands = list.items().filter_map(command_of).collect();
        }
        let update_refs = options.update_refs.unwrap_or_else(|| {
            self.config
                .bool("rebase.updaterefs")
                .ok()
                .flatten()
                .unwrap_or(false)
        });
        if update_refs {
            todo.commands = self.with_update_refs(&todo, branch.as_deref())?;
        }
        Ok(RebasePlan {
            restrict,
            squash_onto,
            onto,
            onto_arg,
            orig_head,
            branch,
            merges,
            todo,
        })
    }

    /// The commits of `commits` (`(id, parent, tree)`, not merges) whose
    /// change is in `upstream` but not in `head` already: equal patch ids
    /// (`git rebase` without `--reapply-cherry-picks`).
    fn upstream_equivalents(
        &self,
        commits: &[(ObjectId, Option<ObjectId>, ObjectId)],
        upstream: ObjectId,
        head: ObjectId,
    ) -> Result<HashSet<ObjectId>> {
        let mut skipped = HashSet::new();
        if commits.is_empty() {
            return Ok(skipped);
        }
        let mut theirs = Vec::new();
        let range = format!("{}..{}", head.to_hex(), upstream.to_hex());
        for c in self.log(LogOptions::new().rev(range))? {
            let c = c?;
            if c.parents.len() <= 1 {
                theirs.push((c.id, c.parents.first().copied(), c.tree));
            }
        }
        if theirs.is_empty() {
            return Ok(skipped);
        }
        // The changed paths first: only commits whose paths (and kinds of
        // change) occur on the other side need a full patch id.
        let keyed = |list: &[(ObjectId, Option<ObjectId>, ObjectId)]| -> Result<Vec<_>> {
            let mut out = Vec::with_capacity(list.len());
            for (id, parent, tree) in list {
                let old = match parent {
                    Some(p) => Some(self.merge_commit_tree(p)?),
                    None => None,
                };
                let diff = self.diff(patch_id_diff(old, *tree))?;
                if diff.is_empty() {
                    // Commits without changes never match.
                    continue;
                }
                let mut key = Vec::new();
                for e in diff.entries() {
                    key.push(e.status().letter());
                    key.extend_from_slice(e.new_path());
                    key.push(0);
                }
                out.push((*id, old, *tree, key));
            }
            Ok(out)
        };
        let ours = keyed(commits)?;
        let theirs = keyed(&theirs)?;
        let their_keys: HashSet<&[u8]> = theirs.iter().map(|t| t.3.as_slice()).collect();
        let our_keys: HashSet<&[u8]> = ours.iter().map(|t| t.3.as_slice()).collect();
        let patch_id = |old: Option<ObjectId>, new: ObjectId| -> Result<Option<ObjectId>> {
            let diff = self.diff(patch_id_diff(old, new))?;
            let mut text = Vec::new();
            diff.write_patch(&mut text)?;
            Ok(rgit_porcelain::patch_id::of_text(
                &text,
                self.object_format(),
            ))
        };
        let mut upstream_ids = HashSet::new();
        for (_, old, new, key) in &theirs {
            if our_keys.contains(key.as_slice())
                && let Some(p) = patch_id(*old, *new)?
            {
                upstream_ids.insert(p);
            }
        }
        for (id, old, new, key) in &ours {
            if their_keys.contains(key.as_slice())
                && let Some(p) = patch_id(*old, *new)?
                && upstream_ids.contains(&p)
            {
                skipped.insert(*id);
            }
        }
        Ok(skipped)
    }

    /// The todo list of `--rebase-merges` for `^upstream head`
    /// (`skipped`: the commits already upstream).
    fn merges_todo(
        &self,
        restrict: Option<ObjectId>,
        root_onto: bool,
        head: ObjectId,
        skipped: &HashSet<ObjectId>,
        cousins: bool,
    ) -> Result<Vec<RebaseCommand>> {
        use rgit_porcelain::sequencer::merges::{self, Graph, MAX_LABEL_LENGTH, Node};
        let range = match restrict {
            Some(r) => format!("{}..{}", r.to_hex(), head.to_hex()),
            None => head.to_hex(),
        };
        let mut commits = Vec::new();
        let mut nodes = std::collections::HashMap::new();
        let mut dropped = HashSet::new();
        for c in self.log(LogOptions::new().rev(range).order(Order::Topological))? {
            let c = c?;
            if skipped.contains(&c.id) {
                dropped.insert(c.id);
            }
            let subject =
                String::from_utf8_lossy(&rgit_commit::message::subject(&c.message)).into_owned();
            commits.push(c.id);
            nodes.insert(
                c.id,
                Node {
                    parents: c.parents,
                    subject,
                },
            );
        }
        let max_label = self
            .config()
            .int("rebase.maxLabelLength")?
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(MAX_LABEL_LENGTH);
        let graph = Graph {
            commits,
            nodes,
            dropped,
            bases: match restrict {
                Some(r) => self.merge_bases(&r, &[head])?.into_iter().collect(),
                None => HashSet::new(),
            },
            branches: merges::branch_names(self.repo.refs.list("refs/heads/")),
            head,
            restricted: restrict.is_some(),
            cousins,
            root_onto,
            max_label,
            hex_len: self.object_format().hex_len(),
        };
        let list = merges::todo_list(&mut MergeNames { repo: self }, &graph)?;
        Ok(list.items().filter_map(command_of).collect())
    }

    /// The rest of the `pick` line of `id`: `# <subject>`, and the mark
    /// of an empty commit.
    fn pick_description(&self, id: &ObjectId) -> Result<String> {
        let commit = self.commit_object(id)?;
        let mut arg = format!(
            "# {}",
            String::from_utf8_lossy(&rgit_commit::message::subject(commit.message()))
        );
        let parent_tree = match commit.parents().map_err(Error::corrupt)?.first() {
            Some(p) => self.merge_commit_tree(p)?,
            None => ObjectId::empty_tree(self.object_format()),
        };
        if commit.tree().map_err(Error::corrupt)? == parent_tree {
            arg.push_str(&format!(" {} empty", self.comment_string()));
        }
        Ok(arg)
    }

    /// The todo list of `todo` as the merge back end writes it.
    pub(super) fn todo_text(&self, todo: &RebaseTodo) -> Result<Todo> {
        let mut items = Vec::with_capacity(todo.commands.len());
        for command in &todo.commands {
            let picked = |cmd: Cmd, id: ObjectId, flag: Option<char>| -> Result<Item> {
                Ok(Item {
                    cmd,
                    flag,
                    commit: Some(id),
                    arg: self.pick_description(&id)?,
                })
            };
            items.push(match command {
                RebaseCommand::Pick(id) => picked(Cmd::Pick, *id, None)?,
                RebaseCommand::Reword(id) => picked(Cmd::Reword, *id, None)?,
                RebaseCommand::Edit(id) => picked(Cmd::Edit, *id, None)?,
                RebaseCommand::Squash(id) => picked(Cmd::Squash, *id, None)?,
                RebaseCommand::Fixup { commit, message } => {
                    let flag = match message {
                        FixupMessage::Discard => None,
                        FixupMessage::Use => Some('C'),
                        FixupMessage::Edit => Some('c'),
                    };
                    picked(Cmd::Fixup, *commit, flag)?
                }
                RebaseCommand::Drop(id) => picked(Cmd::Drop, *id, None)?,
                RebaseCommand::Exec(command) => Item::new(Cmd::Exec, command.as_str()),
                RebaseCommand::Break => Item::new(Cmd::Break, ""),
                RebaseCommand::Label(name) => Item::new(Cmd::Label, name.as_str()),
                RebaseCommand::Reset(name) => Item::new(Cmd::Reset, name.as_str()),
                RebaseCommand::UpdateRef(name) => Item::new(Cmd::UpdateRef, name.as_str()),
                RebaseCommand::Merge {
                    commit,
                    edit,
                    heads,
                    message,
                } => {
                    let mut arg = heads.join(" ");
                    if let Some(m) = message {
                        arg.push_str(" # ");
                        arg.push_str(m);
                    }
                    Item {
                        cmd: Cmd::Merge,
                        flag: commit.map(|_| if *edit { 'c' } else { 'C' }),
                        commit: *commit,
                        arg,
                    }
                }
            });
        }
        Ok(Todo::from_items(items))
    }

    /// Works through `rebase-merge/git-rebase-todo` (`todo`) with the
    /// shared loop and steps.
    fn run_rebase(
        &self,
        todo: Todo,
        callbacks: &RebaseCallbacks,
        cancel: Option<&crate::Cancel>,
    ) -> Result<SequenceOutcome> {
        self.run_rebase_forced(todo, callbacks, cancel, false)
    }

    /// [`Repository::run_rebase`]; `force`: `--force-rebase`.
    fn run_rebase_forced(
        &self,
        todo: Todo,
        callbacks: &RebaseCallbacks,
        cancel: Option<&crate::Cancel>,
        force: bool,
    ) -> Result<SequenceOutcome> {
        let mut run = RebaseRun::new(self, callbacks);
        run.cancel = cancel.cloned();
        run.force = force;
        engine::run_todo(&mut run, todo)
    }

    /// Refuses a todo list with commands the library does not run:
    /// `exec` without [`RebaseCallbacks::exec`], `merge` of several heads.
    fn check_todo(&self, todo: &Todo, callbacks: &RebaseCallbacks) -> Result<()> {
        for item in todo.items() {
            let refused = match item.cmd {
                Cmd::Exec => !callbacks.runs_exec(),
                _ => false,
            };
            if refused {
                return Err(Error::Unsupported {
                    feature: "rebase todo command",
                    detail: item.line(),
                });
            }
        }
        Ok(())
    }

    /// The remaining todo list of the rebase in progress.
    pub(super) fn read_rebase_todo(&self, callbacks: &RebaseCallbacks) -> Result<Todo> {
        let path = self.state_path(REBASE_DIR).join("git-rebase-todo");
        let text = engine::read_state_text(&path).unwrap_or_default();
        let comment = self.comment_string();
        let resolve = &mut |name: &str| {
            let id = self
                .rev_parse([name.as_bytes(), b"^{commit}"].concat())
                .ok()?;
            let merge = self
                .commit_object(&id)
                .ok()?
                .parents()
                .is_ok_and(|p| p.len() > 1);
            Some(rgit_porcelain::sequencer::todo::Named { id, merge })
        };
        let mut todo =
            rgit_porcelain::sequencer::todo::parse(&text, &comment, resolve).map_err(|bad| {
                let lines: Vec<&str> = bad
                    .iter()
                    .flat_map(|b| b.errors.iter().map(String::as_str))
                    .collect();
                Error::corrupt_message(lines.join("\n"))
            })?;
        todo.strip_comments(&comment);
        // Commands the library does not run are refused before any of
        // the list is worked through.
        self.check_todo(&todo, callbacks)?;
        Ok(todo)
    }

    /// `HEAD` during a rebase.
    pub(super) fn rebase_head(&self) -> Result<ObjectId> {
        self.head_state()?
            .0
            .ok_or_else(|| Error::corrupt_message("could not read 'HEAD'"))
    }

    /// Moves the branch to the result, removes the labels of
    /// `--rebase-merges`, moves the refs of `update-ref` commands and
    /// removes the state.
    pub(super) fn finish_rebase(&self, callbacks: &RebaseCallbacks) -> Result<SequenceOutcome> {
        let dir = self.state_path(REBASE_DIR);
        let head = self.rebase_head()?;
        let head_name =
            rgit_bstr::from_vec(std::fs::read(dir.join("head-name")).unwrap_or_default())
                .trim_end()
                .to_owned();
        let onto = String::from_utf8_lossy(&std::fs::read(dir.join("onto")).unwrap_or_default())
            .trim()
            .to_owned();
        let ref_updates = update_refs::read(&dir, self.object_format());
        if head_name.starts_with("refs/") {
            let old = self.refs.resolve_oid(&head_name).map_err(Error::corrupt)?;
            let update = match old {
                Some(o) => rgit_refs::RefUpdate::update(head_name.as_str(), head, Some(o)),
                None => rgit_refs::RefUpdate::create(head_name.as_str(), head),
            };
            self.merge_update_ref(update, &format!("rebase (finish): {head_name} onto {onto}"))?;
            self.attach_head(
                &head_name,
                &format!("rebase (finish): returning to {head_name}"),
            )?;
        }
        let rewritten = std::fs::read(dir.join("rewritten-list")).unwrap_or_default();
        self.after_rewrite(
            &rewritten,
            callbacks.runs_hooks(),
            &rgit_porcelain::messages::notes::added_by("notes copy"),
        )?;
        self.delete_labels()?;
        for (name, r) in &ref_updates {
            let Some(new) = r.after else {
                continue;
            };
            let update = match r.before {
                Some(old) => rgit_refs::RefUpdate::update(name.as_str(), new, Some(old)),
                None => rgit_refs::RefUpdate::create(name.as_str(), new),
            };
            // A ref that cannot be updated keeps the state (as with git).
            self.merge_update_ref(update, "rewritten during rebase")?;
        }
        let stash = rebase_autostash(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        if let Some(hex) = stash {
            self.apply_autostash(&hex)?;
        }
        Ok(SequenceOutcome::Completed { head: Some(head) })
    }

    /// Removes the labels (`refs/rewritten/*`) of `--rebase-merges`.
    fn delete_labels(&self) -> Result<()> {
        for (name, id) in self.repo.refs.list("refs/rewritten/") {
            let update =
                rgit_refs::RefUpdate::delete(name.as_str(), self.object_format(), Some(id));
            self.merge_update_ref(update, "")?;
        }
        Ok(())
    }

    /// Goes on with the operation in progress after its conflicts were
    /// resolved (and the results added to the index): commits the merge,
    /// the pick or the revert with the message git prepared (in
    /// `MERGE_MSG`, without its comment lines), then continues the
    /// sequence or the rebase. An `am` session goes on as with
    /// [`Repository::am_continue`] (its outcome in
    /// [`SequenceOutcome::Am`] when it stops again). With rerere on
    /// (`rerere.enabled`) the resolutions are recorded first.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// // ... resolve the conflicts and stage the files ...
    /// let outcome = repo.continue_operation()?;
    /// println!("{outcome:?}");
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::Conflict`] when no operation is in progress, the index
    /// still has unmerged paths, [`Error::Unsupported`] for a
    /// rebase with todo commands the library does not run (`exec` without
    /// [`RebaseCallbacks::exec`], a `merge` of several heads), and the
    /// errors of the operation itself.
    pub fn continue_operation(&self) -> Result<SequenceOutcome> {
        self.continue_operation_with(&RebaseCallbacks::default())
    }

    /// [`Repository::continue_operation`] with the callbacks of the
    /// operation ([`OperationCallbacks`]): a `&`[`RebaseCallbacks`] for
    /// the rest of a rebase's todo list (the message editor of `reword`,
    /// `squash`, `fixup -c`, `merge`, the runner of `exec` commands, the
    /// hooks), a `&`[`PickCallbacks`] for a cherry-pick or revert (editor
    /// and signer), a `&`[`AmOptions`](crate::AmOptions) for the current
    /// mail of an `am` session. Callbacks of another kind than the
    /// operation in progress are not used.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let callbacks = rgit::RebaseCallbacks::new()
    ///     .message(|request| Some(b"New message\n".to_vec()));
    /// repo.continue_operation_with(&callbacks)?;
    /// let sign = rgit::PickCallbacks::new().sign(|_payload| Err("no key".to_owned()));
    /// repo.continue_operation_with(&sign)?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// As [`Repository::continue_operation`].
    pub fn continue_operation_with<'c>(
        &self,
        callbacks: impl Into<OperationCallbacks<'c>>,
    ) -> Result<SequenceOutcome> {
        self.require_work_dir()?;
        let callbacks = callbacks.into();
        let none = RebaseCallbacks::default();
        let rebase = callbacks.rebase().unwrap_or(&none);
        match self.operation() {
            None => Err(conflict(
                "There is no merge, cherry-pick, revert or rebase in progress.",
            )),
            Some(Operation::Merge) => self.continue_merge(),
            Some(Operation::Rebase) => self.continue_rebase(rebase),
            Some(Operation::Am) => {
                let defaults = super::AmOptions::new();
                let options = callbacks.am().unwrap_or(&defaults);
                Ok(SequenceOutcome::from_am(self.am_continue(options)?))
            }
            Some(op @ (Operation::CherryPick | Operation::Revert)) => {
                let action = if op == Operation::Revert {
                    Action::Revert
                } else {
                    Action::Pick
                };
                let options = callbacks.pick_options(self.read_sequencer_options());
                if let Some(id) = self.state_id(action.head_file()) {
                    if let Some(outcome) = self.commit_resolved_pick(action, &id, &options)? {
                        return Ok(outcome);
                    }
                }
                self.continue_sequence(&options)
            }
        }
    }

    /// The rest of the todo list of a sequence (the first item was done).
    fn continue_sequence(&self, options: &PickOptions) -> Result<SequenceOutcome> {
        if !self.state_path("sequencer").is_dir() {
            return Ok(SequenceOutcome::Completed {
                head: self.head_state()?.0,
            });
        }
        let picks = self.read_sequencer_todo()?;
        self.run_sequence(picks.get(1..).unwrap_or_default(), options)
    }

    fn read_sequencer_todo(&self) -> Result<Vec<Pick>> {
        let path = self.state_path("sequencer/todo");
        let data = std::fs::read(&path).map_err(|e| Error::io(&path, e))?;
        let picks = engine::parse_pick_todo(&data, |name| {
            self.rev_parse([name.as_bytes(), b"^{commit}"].concat())
                .ok()
        })
        .map_err(|bad| {
            let lines: Vec<&str> = bad
                .iter()
                .flat_map(|b| b.errors.iter().map(String::as_str))
                .collect();
            Error::corrupt_message(lines.join("\n"))
        })?;
        Ok(picks.into_iter().flatten().collect())
    }

    fn read_sequencer_options(&self) -> PickOptions {
        let mut options = PickOptions::new();
        let data = std::fs::read(self.state_path("sequencer/opts")).unwrap_or_default();
        for (key, value) in state::options_file_entries(&data) {
            let truth = || rgit_config::value::parse_bool(Some(value.as_bytes())).unwrap_or(false);
            match key.as_str() {
                "no-commit" => options.no_commit = truth(),
                "edit" => options.edit_recorded = truth(),
                "allow-empty" => options.allow_empty = truth(),
                "keep-redundant-commits" if truth() => options.empty = PickEmpty::Keep,
                "drop-redundant-commits" if truth() => options.empty = PickEmpty::Drop,
                "signoff" => options.signoff = truth(),
                "record-origin" => options.record_origin = truth(),
                "allow-ff" => options.fast_forward = truth(),
                "mainline" => options.mainline = value.parse().unwrap_or(0),
                "strategy-option" => options.strategy_options.push(value),
                "allow-empty-message" => options.allow_empty_message = truth(),
                "strategy" => options.strategy = super::pick_commit::strategy_named(&value),
                "default-msg-cleanup" => {
                    options.cleanup = super::pick_commit::cleanup_named(&value);
                }
                _ => {}
            }
        }
        options
    }

    /// The index as a tree, after checking that it has no unmerged paths.
    pub(super) fn resolved_tree(&self) -> Result<ObjectId> {
        let index = self.require_merged_index(crate::messages::UNMERGED_FILES)?;
        if index.entries().is_empty() {
            return Ok(ObjectId::empty_tree(self.object_format()));
        }
        rgit_commit::write_tree(&self.odb, &index, &rgit_commit::WriteTreeOptions::default())
            .map_err(Error::corrupt)
    }

    /// `MERGE_MSG` as `git commit` without editing leaves it with
    /// `--cleanup=strip`.
    fn prepared_message(&self, fallback: &[u8]) -> Vec<u8> {
        let raw = std::fs::read(self.state_path("MERGE_MSG")).unwrap_or_else(|_| fallback.to_vec());
        rgit_commit::message::cleanup(
            &raw,
            rgit_commit::message::Cleanup::Strip,
            &self.comment_string(),
        )
    }

    /// Commits a resolved pick; `Some` when it stopped again (empty).
    fn commit_resolved_pick(
        &self,
        action: Action,
        id: &ObjectId,
        options: &PickOptions,
    ) -> Result<Option<SequenceOutcome>> {
        let tree = self.resolved_tree()?;
        self.rerere_auto()?;
        let (head, _) = self.head_state()?;
        let head_tree = match head {
            Some(h) => self.merge_commit_tree(&h)?,
            None => ObjectId::empty_tree(self.object_format()),
        };
        if tree == head_tree && !options.allow_empty {
            return Ok(Some(SequenceOutcome::Empty { commit: *id }));
        }
        if let Some(edit) = options.edit.as_ref() {
            // The editor of `git commit` on `MERGE_MSG`, then the commit
            // (signed with the callback, if any).
            let done = self.finish_pick_commit(
                action,
                Some(edit),
                super::pick_commit::Finish {
                    allow_empty: options.allow_empty,
                    cleanup: options.cleanup,
                    signer: options.signer.as_ref(),
                    reflog: Some(match action {
                        Action::Pick => "commit (cherry-pick)",
                        Action::Revert => "commit",
                    }),
                },
            )?;
            state::post_commit_cleanup(self.git_dir());
            return Ok((!done).then_some(SequenceOutcome::Empty { commit: *id }));
        }
        let picked = self.commit_object(id)?;
        let author = match action {
            Action::Pick => picked.author().and_then(|a| a.to_owned()).ok_or_else(|| {
                Error::corrupt_message(format!("cannot get commit message for {id}"))
            })?,
            Action::Revert => self.identity(Role::Author)?,
        };
        let committer = self.identity(Role::Committer)?;
        let message = self.prepared_message(picked.message());
        let parents: Vec<ObjectId> = head.into_iter().collect();
        let what = match action {
            Action::Pick => "commit (cherry-pick)",
            Action::Revert => "commit",
        };
        let new = rgit_commit::NewCommit {
            tree,
            parents: &parents,
            author: &author,
            committer: &committer,
            encoding: None,
            message: &message,
        };
        let reflog = format!(
            "{what}: {}",
            String::from_utf8_lossy(rgit_commit::message::first_line(&message))
        );
        self.record_signed_commit(new.to_commit(), head, reflog, options.signer.as_ref())?;
        for f in ["MERGE_MSG", "AUTO_MERGE"] {
            self.remove_state(f);
        }
        state::post_commit_cleanup(self.git_dir());
        Ok(None)
    }

    fn continue_merge(&self) -> Result<SequenceOutcome> {
        let tree = self.resolved_tree()?;
        self.rerere_auto()?;
        let (head, _) = self.head_state()?;
        let head = head.ok_or_else(|| conflict("cannot conclude a merge on an unborn branch"))?;
        let text = rgit_refs::read_root_ref_text(self.git_dir(), "MERGE_HEAD")
            .map_err(|e| Error::io(self.state_path("MERGE_HEAD"), e))?;
        let mut parents = vec![head];
        for line in text.lines() {
            let id = ObjectId::from_hex(self.object_format(), line.trim().as_bytes())
                .map_err(Error::corrupt)?;
            parents.push(id);
        }
        let message = self.prepared_message(b"");
        let author = self.identity(Role::Author)?;
        let committer = self.identity(Role::Committer)?;
        let new = self.write_commit(tree, &parents, &author, &committer, &message)?;
        self.move_head(
            new,
            Some(head),
            &format!(
                "commit (merge): {}",
                String::from_utf8_lossy(rgit_commit::message::first_line(&message))
            ),
        )?;
        for f in ["MERGE_HEAD", "MERGE_MSG", "MERGE_MODE", "AUTO_MERGE"] {
            self.remove_state(f);
        }
        self.finish_merge_autostash()?;
        Ok(SequenceOutcome::Completed { head: Some(new) })
    }

    fn continue_rebase(&self, callbacks: &RebaseCallbacks) -> Result<SequenceOutcome> {
        let dir = self.state_path(REBASE_DIR);
        if !dir.is_dir() {
            return self.continue_rebase_apply(callbacks);
        }
        let tree = self.resolved_tree()?;
        self.rerere_auto_with(steps::Settings::read(&dir).rerere)?;
        let head = self.rebase_head()?;
        let staged = tree != self.merge_commit_tree(&head)?;
        let stopped = self.state_id("rebase-merge/stopped-sha");
        let amend = self.state_id("rebase-merge/amend");
        let in_chain = dir.join(steps::CURRENT_FIXUPS).exists();
        let next = self.read_rebase_todo(callbacks)?;
        let next_item = next.peek().cloned();
        let chain_ends = !next_item.as_ref().is_some_and(|i| i.cmd.melds());
        let mut run = RebaseRun::new(self, callbacks);
        if staged && !in_chain {
            if amend.is_some_and(|a| a != head) {
                return Err(conflict(
                    "You have uncommitted changes in your working tree. Please, commit them \
                     first and then continue the rebase again.",
                ));
            }
            if amend.is_none() && stopped.is_none() {
                return Err(conflict(crate::messages::STAGED_CHANGES));
            }
        }
        if staged {
            if in_chain {
                // A conflicted `squash`/`fixup`: the message of the chain,
                // edited.
                let (template, _) = steps::squash_message(&mut run, &self.comment_string())?;
                write_file(dir.join(steps::MESSAGE_SQUASH), &template)?;
                let edit = EditCommit::Meld {
                    what: "continue",
                    edit: true,
                    to_stderr: false,
                };
                if run.edit_commit(edit)? != 0 {
                    return Ok(SequenceOutcome::Stopped {
                        commit: stopped,
                        head,
                    });
                }
            } else if amend.is_some() {
                // `edit`: the staged changes amend the stopped commit.
                let old = self.commit_object(&head)?;
                let parents = old.parents().map_err(Error::corrupt)?;
                let author = old
                    .author()
                    .and_then(|a| a.to_owned())
                    .ok_or_else(|| Error::corrupt_message("could not read 'HEAD'"))?;
                // `commit --amend -n -e -F message` (the message of the stop).
                let message = std::fs::read(dir.join("message")).ok();
                let source: &[&str] = if message.is_some() {
                    &["message"]
                } else {
                    &["commit", "HEAD"]
                };
                let message = message.unwrap_or_else(|| old.message().to_vec());
                let comment = self.comment_string();
                let encoding = rgit_porcelain::commit::commit_encoding(&self.config);
                let made = run.commit_as_git(
                    super::rebase_steps::GitCommit {
                        tree,
                        parents: &parents,
                        author,
                        encoding: encoding.as_deref(),
                        message,
                        head: Some(head),
                        verify: false,
                        source,
                        amends: Some(head),
                    },
                    |m| {
                        let m = rgit_commit::message::cleanup(
                            &m,
                            rgit_commit::message::Cleanup::Strip,
                            &comment,
                        );
                        (!m.is_empty()).then_some(m)
                    },
                    continue_reflog,
                )?;
                if made.is_none() {
                    return Ok(SequenceOutcome::Stopped {
                        commit: stopped,
                        head,
                    });
                }
            } else {
                // A conflicted pick or merge: committed with the author and
                // message recorded at the stop.
                let picked = match stopped {
                    Some(s) => Some(self.commit_object(&s)?),
                    None => None,
                };
                let mut author = match self.script_author(&dir.join("author-script")) {
                    Some(a) => a,
                    None => picked
                        .as_ref()
                        .and_then(|p| p.author())
                        .and_then(|a| a.to_owned())
                        .ok_or_else(|| Error::corrupt_message("cannot read author-script"))?,
                };
                if run.options.ignore_date {
                    author.time = steps::now();
                }
                let raw = std::fs::read(dir.join("message"))
                    .ok()
                    .or_else(|| picked.as_ref().map(|p| p.message().to_vec()))
                    .unwrap_or_default();
                let comment = self.comment_string();
                let mut parents = vec![head];
                if let Ok(text) = rgit_refs::read_root_ref_text(self.git_dir(), "MERGE_HEAD") {
                    for line in text.lines() {
                        let id = ObjectId::from_hex(self.object_format(), line.trim().as_bytes())
                            .map_err(Error::corrupt)?;
                        parents.push(id);
                    }
                }
                // `commit -n -e -F message` with the author of the stop.
                let encoding = rgit_porcelain::commit::commit_encoding(&self.config);
                let made = run.commit_as_git(
                    super::rebase_steps::GitCommit {
                        tree,
                        parents: &parents,
                        author,
                        encoding: encoding.as_deref(),
                        message: raw,
                        head: Some(head),
                        verify: false,
                        source: &["message"],
                        amends: None,
                    },
                    |m| {
                        let m = rgit_commit::message::cleanup(
                            &m,
                            rgit_commit::message::Cleanup::Strip,
                            &comment,
                        );
                        (!m.is_empty()).then_some(m)
                    },
                    continue_reflog,
                )?;
                if made.is_none() {
                    return Ok(SequenceOutcome::Stopped {
                        commit: stopped,
                        head,
                    });
                }
            }
            let new = self.rebase_head()?;
            if let Some(old) = stopped {
                steps::record_rewritten(&run, &old, &new, next_item.as_ref())?;
            }
            if in_chain && chain_ends {
                steps::end_chain(&run);
            } else if in_chain {
                // The edited message starts the rest of the chain.
                let commit = self.commit_object(&new)?;
                write_file(dir.join(steps::SQUASH_FIRST), commit.message())?;
                let _ = std::fs::remove_file(dir.join(steps::CURRENT_FIXUPS));
            }
        } else if in_chain {
            steps::clear_stop(&run);
            if steps::drop_from_chain(&mut run, &next, "continue")?.is_some() {
                return Ok(SequenceOutcome::Stopped {
                    commit: stopped,
                    head,
                });
            }
        } else if let (Some(_), Some(old)) = (amend, stopped) {
            steps::record_rewritten(&run, &old, &head, next_item.as_ref())?;
        }
        steps::clear_stop(&run);
        self.run_rebase(next, callbacks, None)
    }

    /// `git rebase --skip`.
    fn skip_rebase(&self, callbacks: &RebaseCallbacks) -> Result<SequenceOutcome> {
        let dir = self.state_path(REBASE_DIR);
        if !dir.is_dir() {
            return self.skip_rebase_apply(callbacks);
        }
        self.rerere_clear()?;
        // A pick skipped after it stopped on conflicts counts as rewritten
        // to the commit it was dropped on; an `edit` stop was recorded
        // already, and an empty pick is not recorded.
        let skipped = self.state_id("rebase-merge/stopped-sha").filter(|_| {
            !dir.join("amend").exists()
                && !dir.join(steps::CURRENT_FIXUPS).exists()
                && !rgit_refs::root_ref_exists(self.git_dir(), "CHERRY_PICK_HEAD")
        });
        self.rollback_to_head()?;
        let head = self.head_state()?.0;
        let todo = self.read_rebase_todo(callbacks)?;
        let mut run = RebaseRun::new(self, callbacks);
        if let (Some(old), Some(new)) = (skipped, head) {
            steps::record_rewritten(&run, &old, &new, todo.peek())?;
        }
        steps::clear_stop(&run);
        self.remove_state("AUTO_MERGE");
        if steps::drop_from_chain(&mut run, &todo, "skip")?.is_some() {
            return Ok(SequenceOutcome::Stopped {
                commit: None,
                head: self.rebase_head()?,
            });
        }
        self.run_rebase(todo, callbacks, None)
    }

    /// The author an `author-script` names.
    fn script_author(&self, path: &std::path::Path) -> Option<rgit_object::Signature> {
        let text = String::from_utf8_lossy(&std::fs::read(path).ok()?).into_owned();
        let vars = state::parse_author_script(&text);
        let get = |k: &str| vars.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        let (name, email, date) = (
            get("GIT_AUTHOR_NAME")?,
            get("GIT_AUTHOR_EMAIL")?,
            get("GIT_AUTHOR_DATE")?,
        );
        let raw = format!("{name} <{email}> {}", date.trim_start_matches('@'));
        rgit_object::SignatureRef::parse(raw.as_bytes()).and_then(|s| s.to_owned())
    }

    fn clear_rebase_stop(&self) {
        for f in ["MERGE_MSG", "CHERRY_PICK_HEAD", "MERGE_HEAD"] {
            self.remove_state(f);
        }
        let dir = self.state_path(REBASE_DIR);
        for f in ["message", "author-script", "stopped-sha", "patch", "amend"] {
            let _ = std::fs::remove_file(dir.join(f));
        }
    }

    /// Drops the commit the operation stopped at and goes on with the
    /// next one (`git cherry-pick --skip`, `git revert --skip`, `git
    /// rebase --skip`): the index and the work tree go back to `HEAD`.
    /// An `am` session skips its current mail as with
    /// [`Repository::am_skip`] (its outcome in [`SequenceOutcome::Am`]
    /// when it stops again).
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// println!("{:?}", repo.skip_operation()?);
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::Conflict`] when no cherry-pick, revert, rebase or `am` is in
    /// progress (a merge cannot be skipped), and the errors of the
    /// operation itself.
    pub fn skip_operation(&self) -> Result<SequenceOutcome> {
        self.skip_operation_with(&RebaseCallbacks::default())
    }

    /// [`Repository::skip_operation`] with the callbacks of the
    /// operation for the commands after the skipped one, as with
    /// [`Repository::continue_operation_with`].
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// repo.skip_operation_with(&rgit::RebaseCallbacks::new().run_hooks(true))?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// As [`Repository::skip_operation`].
    pub fn skip_operation_with<'c>(
        &self,
        callbacks: impl Into<OperationCallbacks<'c>>,
    ) -> Result<SequenceOutcome> {
        self.require_work_dir()?;
        let callbacks = callbacks.into();
        let none = RebaseCallbacks::default();
        match self.operation() {
            None | Some(Operation::Merge) => Err(conflict(
                "There is no cherry-pick, revert or rebase in progress.",
            )),
            Some(Operation::Rebase) => self.skip_rebase(callbacks.rebase().unwrap_or(&none)),
            Some(Operation::Am) => {
                let defaults = super::AmOptions::new();
                let options = callbacks.am().unwrap_or(&defaults);
                Ok(SequenceOutcome::from_am(self.am_skip(options)?))
            }
            Some(_) => {
                let options = callbacks.pick_options(self.read_sequencer_options());
                self.rollback_to_head()?;
                self.continue_sequence(&options)
            }
        }
    }

    /// Throws away a stopped step: `reset --merge HEAD` and the
    /// pseudo-refs of the stop.
    pub(super) fn rollback_to_head(&self) -> Result<()> {
        for f in ["CHERRY_PICK_HEAD", "REVERT_HEAD", "MERGE_MSG", "AUTO_MERGE"] {
            self.remove_state(f);
        }
        if let Some(h) = self.head_state()?.0 {
            let tree = self.merge_commit_tree(&h)?;
            self.move_to(tree, tree, None, Move::DiscardUnmerged)?;
        }
        Ok(())
    }

    /// Ends the operation in progress and returns to where it started
    /// (`git merge --abort`, `git cherry-pick --abort`, `git revert
    /// --abort`, `git rebase --abort`): the branch, the index and the work
    /// tree go back, the state files are removed.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// if repo.operation().is_some() {
    ///     repo.abort_operation()?;
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::Conflict`] when no operation is in progress or local
    /// changes are in the way.
    pub fn abort_operation(&self) -> Result<()> {
        self.require_work_dir()?;
        match self.operation() {
            None => Err(conflict(
                "There is no merge, cherry-pick, revert or rebase in progress.",
            )),
            Some(Operation::Merge) => {
                self.rollback_to_head()?;
                // `reset --merge HEAD` records itself in the reflog.
                if let Some(h) = self.head_state()?.0 {
                    self.move_head(h, Some(h), "reset: moving to HEAD")?;
                }
                for f in ["MERGE_HEAD", "MERGE_MODE"] {
                    self.remove_state(f);
                }
                self.finish_merge_autostash()
            }
            Some(Operation::Am) => self.am_abort(),
            Some(Operation::Rebase) => {
                self.rerere_clear()?;
                let dir = self.state_path(REBASE_DIR);
                if !dir.is_dir() {
                    return self.abort_rebase_apply();
                }
                let orig = self.state_id("rebase-merge/orig-head").ok_or_else(|| {
                    Error::corrupt_message("could not read 'rebase-merge/orig-head'")
                })?;
                let head_name =
                    rgit_bstr::from_vec(std::fs::read(dir.join("head-name")).unwrap_or_default())
                        .trim_end()
                        .to_owned();
                self.reset_hard_to(orig)?;
                if head_name.starts_with("refs/") {
                    let what = format!("rebase (abort): returning to {head_name}");
                    self.attach_head(&head_name, &what)?;
                } else {
                    self.detach_head(orig, "rebase (abort): returning to detached HEAD")?;
                }
                self.clear_rebase_stop();
                self.delete_labels()?;
                self.remove_state("REBASE_HEAD");
                self.remove_state("AUTO_MERGE");
                let stash = rebase_autostash(&dir);
                let _ = std::fs::remove_dir_all(&dir);
                if let Some(hex) = stash {
                    self.apply_autostash(&hex)?;
                }
                Ok(())
            }
            Some(_) => {
                let dir = self.state_path("sequencer");
                if !dir.is_dir() {
                    return self.rollback_to_head();
                }
                let start = self.state_id("sequencer/head");
                let safety = self.state_id("sequencer/abort-safety");
                let head = self.head_state()?.0;
                if head != safety {
                    // HEAD moved since the sequence stopped: leave it.
                    let _ = std::fs::remove_dir_all(&dir);
                    return Err(conflict(crate::messages::HEAD_MOVED));
                }
                if let Some(start) = start {
                    self.rollback_to_head()?;
                    self.reset_to(start)?;
                }
                let _ = std::fs::remove_dir_all(&dir);
                Ok(())
            }
        }
    }

    /// `reset --merge <commit>`: the index and the work tree move to
    /// `commit` (keeping unrelated local changes) and `HEAD` follows.
    pub(super) fn reset_to(&self, commit: ObjectId) -> Result<()> {
        let head = self.head_state()?.0;
        let tree = self.merge_commit_tree(&commit)?;
        let old = match head {
            Some(h) => self.merge_commit_tree(&h)?,
            None => ObjectId::empty_tree(self.object_format()),
        };
        self.move_to(old, tree, None, Move::DiscardUnmerged)?;
        if let Some(h) = head {
            self.write_orig_head(h)?;
        }
        self.move_head(
            commit,
            head,
            &format!("reset: moving to {}", commit.to_hex()),
        )
    }

    /// The index and the work tree of `commit`, discarding the stop's
    /// conflicts (for `rebase --abort`; `HEAD` is set by the caller).
    pub(super) fn reset_hard_to(&self, commit: ObjectId) -> Result<()> {
        let tree = self.merge_commit_tree(&commit)?;
        let head = self.head_state()?.0;
        let old = match head {
            Some(h) => self.merge_commit_tree(&h)?,
            None => ObjectId::empty_tree(self.object_format()),
        };
        self.move_to(old, tree, None, Move::DiscardUnmerged)
    }
}

/// The `opts` file of a sequence, as the command line writes it.
fn options_file(options: &PickOptions) -> String {
    let mut out = String::from("[options]\n");
    let mut kv = |k: &str, v: &str| {
        out.push('\t');
        out.push_str(k);
        out.push_str(" = ");
        out.push_str(&state::config_quote(v));
        out.push('\n');
    };
    if options.no_commit {
        kv("no-commit", "true");
    }
    if options.edit.is_some() {
        kv("edit", "true");
    }
    if options.allow_empty {
        kv("allow-empty", "true");
    }
    if options.allow_empty_message {
        kv("allow-empty-message", "true");
    }
    match options.empty {
        PickEmpty::Keep => kv("keep-redundant-commits", "true"),
        PickEmpty::Drop => kv("drop-redundant-commits", "true"),
        PickEmpty::Stop => {}
    }
    if options.signoff {
        kv("signoff", "true");
    }
    if options.record_origin {
        kv("record-origin", "true");
    }
    if options.fast_forward {
        kv("allow-ff", "true");
    }
    if options.mainline > 0 {
        kv("mainline", &options.mainline.to_string());
    }
    if let Some(s) = options.strategy {
        kv("strategy", s.porcelain().name());
    }
    for x in &options.strategy_options {
        kv("strategy-option", x);
    }
    if let Some(c) = options.cleanup {
        kv("default-msg-cleanup", super::pick_commit::cleanup_name(c));
    }
    out
}

/// The command of a todo line (`None` for `noop`).
pub(super) fn command_of(item: &Item) -> Option<RebaseCommand> {
    let commit = item.commit;
    Some(match item.cmd {
        Cmd::Pick => RebaseCommand::Pick(commit?),
        Cmd::Reword => RebaseCommand::Reword(commit?),
        Cmd::Edit => RebaseCommand::Edit(commit?),
        Cmd::Squash => RebaseCommand::Squash(commit?),
        Cmd::Fixup => RebaseCommand::Fixup {
            commit: commit?,
            message: match item.flag {
                Some('C') => FixupMessage::Use,
                Some('c') => FixupMessage::Edit,
                _ => FixupMessage::Discard,
            },
        },
        Cmd::Drop => RebaseCommand::Drop(commit?),
        Cmd::Exec => RebaseCommand::Exec(item.arg.clone()),
        Cmd::Break => RebaseCommand::Break,
        Cmd::Label => RebaseCommand::Label(item.arg.clone()),
        Cmd::Reset => RebaseCommand::Reset(item.arg.clone()),
        Cmd::UpdateRef => RebaseCommand::UpdateRef(item.arg.clone()),
        Cmd::Merge => {
            let (heads, message) = match item.arg.split_once('#') {
                Some((h, m)) => (h, Some(m.trim().to_owned())),
                None => (item.arg.as_str(), None),
            };
            RebaseCommand::Merge {
                commit,
                edit: item.flag == Some('c'),
                heads: heads.split_whitespace().map(str::to_owned).collect(),
                message,
            }
        }
        Cmd::Noop => return None,
    })
}

/// The names [`rgit_porcelain::sequencer::merges::todo_list`] needs.
struct MergeNames<'r> {
    repo: &'r Repository,
}

impl rgit_porcelain::sequencer::merges::Names for MergeNames<'_> {
    type Error = Error;

    fn abbrev(&mut self, id: &ObjectId) -> String {
        self.repo.abbrev(id)
    }

    fn describe(&mut self, id: &ObjectId) -> String {
        self.repo
            .commit_object(id)
            .map(|c| {
                String::from_utf8_lossy(&rgit_commit::message::subject(c.message())).into_owned()
            })
            .unwrap_or_default()
    }

    fn pick_line(&mut self, id: &ObjectId) -> Result<Option<String>> {
        self.repo.pick_description(id).map(Some)
    }
}

/// The reflog message of a commit made by `--continue`.
/// The autostash a rebase recorded in its state directory `dir`.
pub(super) fn rebase_autostash(dir: &std::path::Path) -> Option<String> {
    let text = std::fs::read_to_string(dir.join("autostash")).ok()?;
    Some(text.trim().to_owned()).filter(|h| !h.is_empty())
}

fn continue_reflog(message: &[u8]) -> String {
    format!(
        "rebase (continue): {}",
        String::from_utf8_lossy(rgit_commit::message::first_line(message))
    )
}

fn write_file(path: PathBuf, data: &[u8]) -> Result<()> {
    std::fs::write(&path, data).map_err(|e| Error::io(path, e))
}

/// The diff a patch id is computed from: the first parent's tree against
/// the commit's, without rename detection, with full object names and
/// git's defaults whatever the configuration says.
fn patch_id_diff(old: Option<ObjectId>, new: ObjectId) -> crate::DiffOptions {
    crate::DiffOptions::tree_to_tree(old, Some(new))
        .renames(false)
        .full_index(true)
        .textconv(false)
        .context_lines(3)
        .interhunk_context(0)
        .algorithm(crate::DiffAlgorithm::Myers)
        .indent_heuristic(true)
        .prefixes("a/", "b/")
}

/// Where a rebase starts ([`Repository::rebase`]).
struct RebasePlan {
    /// The commits after it are rebased (`None`: all, `--root`).
    restrict: Option<ObjectId>,
    /// The empty root commit of `--root` without `--onto`.
    squash_onto: Option<ObjectId>,
    onto: ObjectId,
    /// How the new base was named (for the reflog).
    onto_arg: Vec<u8>,
    orig_head: ObjectId,
    branch: Option<String>,
    /// The branch has merges since the upstream.
    merges: bool,
    todo: RebaseTodo,
}

/// The library's steps of a cherry-pick or revert sequence.
struct PickRun<'r> {
    repo: &'r Repository,
    options: &'r PickOptions,
    dir: PathBuf,
}

impl engine::PickSteps for PickRun<'_> {
    type Stop = SequenceOutcome;
    type Error = Error;

    fn shared(&self) -> rgit_fs::SharedRepository {
        self.repo.shared()
    }

    fn dir(&self) -> &Path {
        &self.dir
    }

    fn io_error(&self, path: &Path, error: std::io::Error) -> Error {
        Error::io(path, error)
    }

    fn pick(&mut self, pick: &Pick) -> Result<Option<SequenceOutcome>> {
        crate::cancel::check(self.options.cancel.as_ref())?;
        Ok(
            match self.repo.pick(pick.action, &pick.commit, self.options)? {
                Step::Done => None,
                Step::Stopped(outcome) => Some(outcome),
            },
        )
    }

    fn head(&mut self) -> Result<Option<ObjectId>> {
        Ok(self.repo.head_state()?.0)
    }

    fn completed(&mut self) -> Result<SequenceOutcome> {
        Ok(SequenceOutcome::Completed {
            head: self.repo.head_state()?.0,
        })
    }
}

/// The library's side of a pick ([`pick::PickHost`]): no hooks or
/// messages; the editor and signing are the options' callbacks; refusals
/// become errors.
pub(super) struct PickHost<'r> {
    pub(super) repo: &'r Repository,
    pub(super) action: Action,
    pub(super) options: &'r PickOptions,
    /// Why the commit of an edited pick was not made.
    pub(super) refused: Option<Error>,
}

impl pick::PickHost for PickHost<'_> {
    type Error = Error;

    fn shared(&self) -> rgit_fs::SharedRepository {
        self.repo.shared()
    }

    fn rerere(&mut self) -> Result<()> {
        self.repo.rerere_auto()
    }

    fn git_dir(&self) -> &Path {
        self.repo.git_dir()
    }

    fn hash(&self) -> rgit_hash::HashKind {
        self.repo.object_format()
    }

    fn reflog_action(&self) -> &str {
        self.action.name()
    }

    fn io_error(&self, path: &Path, error: std::io::Error) -> Error {
        Error::io(path, error)
    }

    fn error(&self, message: String) -> Error {
        conflict(message)
    }

    fn fatal(&self, message: String) -> Error {
        Error::corrupt_message(message)
    }

    fn refuse(&mut self, refusal: pick::Refusal<'_>) -> Error {
        let repo = self.repo;
        match refusal {
            pick::Refusal::Unmerged { .. } => {
                let message = "your index file is unmerged.";
                match repo.require_merged_index(message) {
                    Err(e) => e,
                    Ok(_) => conflict(message),
                }
            }
            pick::Refusal::LocalChanges { action, head_tree } => {
                let message = crate::messages::pick_local_changes(action.name());
                match repo
                    .index_now()
                    .and_then(|index| repo.require_index_at(&index, &head_tree, &message))
                {
                    Err(e) => e,
                    Ok(()) => conflict(message),
                }
            }
            pick::Refusal::InvalidCleanup { mode } => {
                Error::config(format!("Invalid cleanup mode {mode}"))
            }
            _ => conflict(crate::messages::EMPTY_MESSAGE),
        }
    }

    fn repo(&mut self) -> Result<&rgit_porcelain::Repo> {
        Ok(&self.repo.repo)
    }

    fn head(&mut self) -> Result<Option<ObjectId>> {
        Ok(self.repo.head_state()?.0)
    }

    fn read_commit(&mut self, id: &ObjectId) -> Result<rgit_object::Commit> {
        self.repo.commit_object(id)
    }

    fn tree_of(&mut self, id: &ObjectId) -> Result<ObjectId> {
        self.repo.merge_commit_tree(id)
    }

    fn abbrev(&mut self, id: &ObjectId) -> Result<String> {
        Ok(self.repo.abbrev(id))
    }

    fn comment(&mut self) -> Result<String> {
        Ok(self.repo.comment_string())
    }

    fn ident(&mut self, role: Role) -> Result<rgit_object::Signature> {
        self.repo.identity(role)
    }

    fn trailer_config(&mut self) -> Result<rgit_trailer::Config> {
        rgit_trailer::Config::from_config(&self.repo.config)
            .map(|(config, _warnings)| config)
            .map_err(|entry| {
                Error::config(format!(
                    "missing value for '{}'",
                    String::from_utf8_lossy(&entry.name)
                ))
            })
    }

    fn date_context(&self) -> rgit_date::DateContext {
        rgit_date::DateContext::from_vars(|name| self.repo.env.var(name))
    }

    fn index(&mut self) -> Result<rgit_index::Index> {
        self.repo.index_now()
    }

    fn write_tree(&mut self, index: &rgit_index::Index) -> Result<ObjectId> {
        rgit_commit::write_tree(
            &self.repo.odb,
            index,
            &rgit_commit::WriteTreeOptions::default(),
        )
        .map_err(Error::corrupt)
    }

    fn index_matches(&mut self, index: &rgit_index::Index, tree: &ObjectId) -> Result<bool> {
        rgit_porcelain::merge::index_matches_tree(&*self.repo.odb, index, tree)
            .map_err(Error::corrupt)
    }

    fn merge_trees(
        &mut self,
        action: Action,
        base: &ObjectId,
        ours: &ObjectId,
        theirs: &ObjectId,
        labels: [&str; 3],
    ) -> Result<Option<rgit_merge::MergeResult>> {
        self.repo.pick_merge(
            self.options.strategy,
            &self.options.strategy_options,
            action,
            [base, ours, theirs],
            labels,
        )
    }

    fn checkout(
        &mut self,
        old: ObjectId,
        new: ObjectId,
        result: Option<&rgit_merge::MergeResult>,
    ) -> Result<()> {
        self.repo.move_to(old, new, result, Move::Keep)
    }

    fn finish_commit(&mut self, edit: bool, allow_empty: bool) -> Result<bool> {
        let options = self.options;
        let edit_fn = options.edit.as_ref().filter(|_| edit);
        let outcome = self.repo.finish_pick_commit(
            self.action,
            edit_fn,
            super::pick_commit::Finish {
                allow_empty,
                cleanup: options.cleanup,
                signer: options.signer.as_ref(),
                reflog: None,
            },
        );
        match outcome {
            Ok(done) => Ok(done),
            Err(e @ (Error::Refused { .. } | Error::Config { .. })) => {
                self.refused = Some(e);
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }

    fn record(
        &mut self,
        new: &rgit_commit::NewCommit<'_>,
        head: Option<ObjectId>,
        reflog: &str,
    ) -> Result<ObjectId> {
        self.repo.record_signed_commit(
            new.to_commit(),
            head,
            reflog.to_owned(),
            self.options.signer.as_ref(),
        )
    }

    fn move_head(&mut self, new: ObjectId, old: Option<ObjectId>, reflog: &str) -> Result<()> {
        self.repo.move_head(new, old, reflog)
    }
}

impl Repository {
    /// The merge of a pick with the built-in `ort` strategy.
    pub(super) fn pick_ort(
        &self,
        strategy_options: &[String],
        subtree: bool,
        [base, ours, theirs]: [&ObjectId; 3],
        labels: [&str; 3],
    ) -> Result<Option<rgit_merge::MergeResult>> {
        let mut opts = self.engine_options(
            strategy_options,
            [
                labels[0].as_bytes(),
                labels[1].as_bytes(),
                labels[2].as_bytes(),
            ],
            false,
        )?;
        if subtree && opts.subtree == rgit_merge::Subtree::None {
            opts.subtree = rgit_merge::Subtree::Guess;
        }
        rgit_merge::merge_trees(&*self.odb, base, ours, theirs, &opts)
            .map(Some)
            .map_err(merge_error)
    }
}
