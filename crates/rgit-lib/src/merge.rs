// SPDX-License-Identifier: MIT
//! Merging, cherry-picking, reverting and rebasing (step 9 of ADR 0005,
//! #731).
//!
//! Conflicts are an outcome, not an error: an operation that stops on
//! conflicts leaves the repository in the state `git` leaves it in
//! (`MERGE_HEAD`, `CHERRY_PICK_HEAD`, `.git/sequencer`,
//! `.git/rebase-merge`, the conflicted stages in the index, conflict
//! markers in the files), so that the caller, the `rgit` command or `git`
//! can resolve the conflicts and go on with
//! [`Repository::continue_operation`], [`Repository::skip_operation`] or
//! [`Repository::abort_operation`] (or `git merge --continue`, ...).
//!
//! The merges use the `ort` strategy of `rgit-merge` (or the strategy
//! chosen, [`MergeStrategy`]) with the options of the configuration
//! (`merge.renames`, `merge.conflictStyle`, ...) and the strategy options
//! (`-X`) given. [`Repository::merge`] and [`Repository::merge_heads`]
//! honour the `merge` attributes (`binary`, `union`, configured merge
//! drivers); filter drivers run as in a checkout. The library never opens
//! an editor: the message of a commit is the one given or git's default
//! (with the messages of annotated tags and the `merge.log` shortlog),
//! unless a message callback edits it ([`PickOptions::edit`],
//! [`RebaseCallbacks`]). A merge runs git's hooks only with
//! [`MergeOptions::run_hooks`], a rebase only with
//! [`RebaseCallbacks::run_hooks`]; rerere and the notes copy of a rebase
//! follow the configuration as in git; custom strategies
//! ([`MergeOptions::custom_strategy`]) and signing ([`PickOptions::sign`])
//! are callbacks too.

mod am;
mod custom;
mod heads;
mod pick_commit;
mod rebase_plan;
mod rebase_steps;
mod sequence;
mod work;

use bstr::BString;
use rgit_hash::ObjectId;
use rgit_merge::MergeResult;
use rgit_object::ObjectKind;

pub(crate) use self::work::Move;
use self::work::conflict;
use crate::object::EntryMode;
use crate::{Error, Repository, Result};

pub use self::am::{AmEmpty, AmFormat, AmOptions, AmOutcome};
pub use self::custom::{StrategyRequest, StrategyResult};
pub use self::rebase_steps::{MessageKind, MessageRequest, RebaseCallbacks};
pub use self::sequence::FixupMessage;
pub use self::sequence::{
    Operation, PickEmpty, PickOptions, RebaseCommand, RebaseEmpty, RebaseOptions, RebaseOutcome,
    RebaseTodo, SequenceOutcome,
};
pub use self::sequence::{OperationCallbacks, PickCallbacks};

/// When [`Repository::merge`] may move `HEAD` forward instead of creating
/// a merge commit (`--ff`, `--ff-only`, `--no-ff`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum FastForward {
    /// Fast-forward when possible, else merge (git's default).
    #[default]
    Allow,
    /// Fast-forward or fail with [`Error::Conflict`] (`--ff-only`).
    Only,
    /// Always create a merge commit (`--no-ff`).
    Never,
}

/// How to merge ([`Repository::merge`], [`Repository::merge_trees`]).
///
/// ```
/// use rgit::{FastForward, MergeOptions};
///
/// let options = MergeOptions::new()
///     .strategy_option("ignore-space-change")
///     .fast_forward(FastForward::Never)
///     .message("Merge the topic");
/// # let _ = options;
/// ```
#[derive(Debug, Clone, Default)]
pub struct MergeOptions {
    pub(crate) strategy_options: Vec<String>,
    pub(crate) fast_forward: FastForward,
    pub(crate) no_commit: bool,
    pub(crate) squash: bool,
    pub(crate) message: Option<BString>,
    pub(crate) allow_unrelated_histories: bool,
    pub(crate) labels: Option<[BString; 3]>,
    pub(crate) strategy: Option<MergeStrategy>,
    pub(crate) log: Option<usize>,
    cancel: Option<crate::Cancel>,
    pub(crate) custom: Option<custom::Custom>,
    pub(crate) run_hooks: bool,
    pub(crate) autostash: Option<bool>,
}

/// A merge strategy (git-merge(1), MERGE STRATEGIES) for
/// [`Repository::merge`] and [`Repository::merge_heads`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum MergeStrategy {
    /// `ort`, the default for one head.
    Ort,
    /// `recursive`, the same as `ort` in today's git.
    Recursive,
    /// `resolve`: the trivial in-index merge, else file by file without
    /// rename detection.
    Resolve,
    /// `octopus`, the default for several heads: merges them one after
    /// the other; only the last one may leave conflicts.
    Octopus,
    /// `ours`: records a merge whose tree is that of `HEAD`.
    Ours,
    /// `subtree`: `ort` with one tree shifted to match the other.
    Subtree,
}

impl MergeStrategy {
    pub(crate) fn porcelain(self) -> rgit_porcelain::merge::strategy::Strategy {
        use rgit_porcelain::merge::strategy::Strategy as S;
        match self {
            MergeStrategy::Ort => S::Ort,
            MergeStrategy::Recursive => S::Recursive,
            MergeStrategy::Resolve => S::Resolve,
            MergeStrategy::Octopus => S::Octopus,
            MergeStrategy::Ours => S::Ours,
            MergeStrategy::Subtree => S::Subtree,
        }
    }
}

impl MergeOptions {
    /// Stop with [`Error::Cancelled`](crate::Error::Cancelled) once
    /// `cancel` is cancelled. The token is checked before the operation
    /// starts and before it writes, so a cancelled operation leaves the
    /// repository as it was.
    ///
    /// ```
    /// let cancel = rgit::Cancel::new();
    /// let options = rgit::MergeOptions::new().cancel(cancel.clone());
    /// // Any thread can stop the operation with `cancel.cancel()`.
    /// cancel.cancel();
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn cancel(mut self, cancel: crate::Cancel) -> MergeOptions {
        self.cancel = Some(cancel);
        self
    }

    /// git's defaults: fast-forward when possible, commit the merge, the
    /// default message.
    #[must_use]
    pub fn new() -> MergeOptions {
        MergeOptions::default()
    }

    /// Adds a strategy option of the `ort` strategy (`-X<option>`):
    /// `ours`, `theirs`, `ignore-space-change`, `ignore-all-space`,
    /// `ignore-space-at-eol`, `ignore-cr-at-eol`, `renormalize`,
    /// `no-renormalize`, `find-renames[=<n>]`, `rename-threshold=<n>`,
    /// `no-renames`, `diff-algorithm=<name>`, `patience`, `histogram`,
    /// `subtree[=<path>]`. An unknown option makes the operation fail with
    /// [`Error::Unsupported`].
    #[must_use]
    pub fn strategy_option(mut self, option: impl Into<String>) -> MergeOptions {
        self.strategy_options.push(option.into());
        self
    }

    /// When a fast-forward is allowed (default [`FastForward::Allow`]).
    #[must_use]
    pub fn fast_forward(mut self, fast_forward: FastForward) -> MergeOptions {
        self.fast_forward = fast_forward;
        self
    }

    /// `false`: stop before the merge commit (`--no-commit`); the index
    /// and the work tree hold the result, `MERGE_HEAD` is written and
    /// [`Repository::continue_operation`] commits. Default `true`.
    #[must_use]
    pub fn commit(mut self, commit: bool) -> MergeOptions {
        self.no_commit = !commit;
        self
    }

    /// `--squash`: put the result into the index and the work tree, write
    /// `SQUASH_MSG`, and neither commit nor record a merge.
    #[must_use]
    pub fn squash(mut self, squash: bool) -> MergeOptions {
        self.squash = squash;
        self
    }

    /// The message of the merge commit instead of git's default ("Merge
    /// branch 'topic'").
    #[must_use]
    pub fn message(mut self, message: impl Into<BString>) -> MergeOptions {
        self.message = Some(message.into());
        self
    }

    /// `--allow-unrelated-histories`: merge commits without a common
    /// ancestor (against the empty tree).
    #[must_use]
    pub fn allow_unrelated_histories(mut self, allow: bool) -> MergeOptions {
        self.allow_unrelated_histories = allow;
        self
    }

    /// The strategy (`-s`); by default `pull.twohead` (one head) or
    /// `pull.octopus` (several heads) when they name a built-in strategy,
    /// else [`MergeStrategy::Ort`] or [`MergeStrategy::Octopus`].
    #[must_use]
    pub fn strategy(mut self, strategy: MergeStrategy) -> MergeOptions {
        self.strategy = Some(strategy);
        self
    }

    /// At most `n` subjects of the merged commits in the default message
    /// (`--log=<n>`; 0 for none). By default `merge.log` decides (`true`
    /// means 20).
    #[must_use]
    pub fn log(mut self, n: usize) -> MergeOptions {
        self.log = Some(n);
        self
    }

    /// Merge with the custom strategy `name` (`-s <name>` for a
    /// `git-merge-<name>` program): `run` gets the bases and the heads
    /// ([`StrategyRequest`]), leaves the merge in the index and the work
    /// tree and says how it went ([`StrategyResult`]); the library then
    /// commits the index (or stops at the conflicts) as git does after
    /// such a program. Overrides [`MergeOptions::strategy`]. The library
    /// runs no `git-merge-<name>` program itself; the callback may
    /// ([`StrategyRequest::program_args`]).
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// use rgit::{MergeOptions, StrategyResult};
    /// let repo = rgit::Repository::open(".")?;
    /// // A strategy that keeps the index as it is (like `-s ours`).
    /// let options = MergeOptions::new().custom_strategy("keep", |_request| StrategyResult::Clean);
    /// repo.merge("topic", &options)?;
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn custom_strategy(
        mut self,
        name: impl Into<String>,
        run: impl Fn(&StrategyRequest<'_>) -> StrategyResult + Send + Sync + 'static,
    ) -> MergeOptions {
        self.custom = Some(custom::Custom {
            name: name.into(),
            run: std::sync::Arc::new(run),
        });
        self
    }

    /// Run the hooks of `git merge`: `pre-merge-commit` and `commit-msg`
    /// before the merge commit (a failing one stops the merge with
    /// [`Error::HookFailed`], leaving `MERGE_HEAD` and `MERGE_MSG` as git
    /// does), `prepare-commit-msg` on `MERGE_MSG`, and `post-merge` after
    /// the merge (its failure is ignored). What the hooks write goes to
    /// [`Repository::take_diagnostics`] as [`Level::HookOutput`](crate::Level::HookOutput)
    /// lines. Off by default: a library call runs no programs unless asked
    /// to.
    ///
    /// ```
    /// let options = rgit::MergeOptions::new().run_hooks(true);
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn run_hooks(mut self, run: bool) -> MergeOptions {
        self.run_hooks = run;
        self
    }

    /// `--autostash` (`true`) or `--no-autostash` (`false`); by default
    /// `merge.autoStash` decides. Local changes are stashed (a stash
    /// commit "autostash", recorded in `MERGE_AUTOSTASH`) before the merge
    /// and applied again after it; when the merge stops, the stash waits
    /// for [`Repository::continue_operation`] or
    /// [`Repository::abort_operation`]. If applying it conflicts, it is
    /// kept in the stash list and a warning is left in
    /// [`Repository::take_diagnostics`].
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// repo.merge("topic", &rgit::MergeOptions::new().autostash(true))?;
    /// for d in repo.take_diagnostics() {
    ///     eprintln!("{}{}", d.level.prefix(), d.text);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn autostash(mut self, autostash: bool) -> MergeOptions {
        self.autostash = Some(autostash);
        self
    }

    /// The labels of the conflict markers of [`Repository::merge_trees`]
    /// (default `base`, `ours`, `theirs`). [`Repository::merge`] uses
    /// `HEAD` and the revision as given, like git.
    #[must_use]
    pub fn labels(
        mut self,
        base: impl Into<BString>,
        ours: impl Into<BString>,
        theirs: impl Into<BString>,
    ) -> MergeOptions {
        self.labels = Some([base.into(), ours.into(), theirs.into()]);
        self
    }
}

/// What [`Repository::merge`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum MergeOutcome {
    /// The commit is already contained in `HEAD` ("Already up to date.").
    /// Nothing changed.
    UpToDate,
    /// `HEAD` (its branch) moved forward from `from` (`None`: the branch
    /// was unborn) to `to`; the index and the work tree followed.
    FastForward {
        /// Where `HEAD` was.
        from: Option<ObjectId>,
        /// Where it is now.
        to: ObjectId,
    },
    /// A merge commit was created and `HEAD` moved to it.
    Merged {
        /// The merge commit.
        commit: ObjectId,
    },
    /// The merge was clean, but not committed (with
    /// [`MergeOptions::commit`]`(false)` or [`MergeOptions::squash`]): the
    /// index and the work tree hold `tree`.
    Staged {
        /// The merged tree.
        tree: ObjectId,
    },
    /// The merge stopped with conflicts: the index holds their stages, the
    /// files their conflict markers, and `MERGE_HEAD` and `MERGE_MSG` are
    /// written (unless squashing). Resolve them, add the results to the
    /// index and call [`Repository::continue_operation`], or call
    /// [`Repository::abort_operation`].
    Conflicts {
        /// The conflicted paths.
        conflicts: Vec<MergeConflict>,
    },
}

/// One side of a conflicted path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConflictSide {
    /// The mode of the entry.
    pub mode: EntryMode,
    /// The object of the entry.
    pub id: ObjectId,
}

/// A path the merge could not resolve, with what the three sides hold
/// there (the index stages 1 to 3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeConflict {
    /// The path, relative to the top of the tree.
    pub path: BString,
    /// The merge base's version (stage 1), if it has one.
    pub base: Option<ConflictSide>,
    /// Our version (stage 2), if we have one.
    pub ours: Option<ConflictSide>,
    /// Their version (stage 3), if they have one.
    pub theirs: Option<ConflictSide>,
}

/// The result of [`Repository::merge_trees`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeMerge {
    /// The merged tree. Conflicted files hold their conflict markers in
    /// it, as `git merge-tree` writes them.
    pub tree: ObjectId,
    /// The paths that could not be merged; empty for a clean merge.
    pub conflicts: Vec<MergeConflict>,
    /// The messages of the merge ("Auto-merging a.txt", "CONFLICT
    /// (content): Merge conflict in a.txt"), one per line.
    pub messages: Vec<BString>,
}

impl TreeMerge {
    /// Whether the merge had no conflicts.
    #[must_use]
    pub fn is_clean(&self) -> bool {
        self.conflicts.is_empty()
    }
}

pub(crate) fn conflicts_of(result: &MergeResult) -> Vec<MergeConflict> {
    let side = |v: &Option<rgit_merge::Version>| {
        v.map(|v| ConflictSide {
            mode: EntryMode::from_bits(v.mode),
            id: v.oid,
        })
    };
    result
        .conflicts
        .iter()
        .map(|c| MergeConflict {
            path: c.path.as_slice().into(),
            base: side(&c.stages[0]),
            ours: side(&c.stages[1]),
            theirs: side(&c.stages[2]),
        })
        .collect()
}

impl Repository {
    /// The engine options for a merge with `labels` (base, ours, theirs):
    /// configuration, then the strategy options.
    pub(crate) fn engine_options(
        &self,
        strategy_options: &[String],
        labels: [&[u8]; 3],
        allow_unrelated_histories: bool,
    ) -> Result<rgit_merge::Options> {
        let style = rgit_porcelain::merge::conflict_style(&self.config).map_err(|e| {
            use rgit_porcelain::merge::ConflictStyleError as E;
            Error::config(match e {
                E::Value { message, .. } => message,
                E::Unknown { value, .. } => {
                    format!("unknown style '{value}' given for 'merge.conflictstyle'")
                }
            })
        })?;
        let mut opts = rgit_merge::Options {
            ancestor: labels[0].to_vec(),
            branch1: labels[1].to_vec(),
            branch2: labels[2].to_vec(),
            style,
            renormalize: rgit_porcelain::merge::renormalize_config(&self.config),
            allow_unrelated_histories,
            ..rgit_merge::Options::default()
        };
        rgit_porcelain::merge::apply_rename_config(&self.config, &mut opts);
        for x in strategy_options {
            if rgit_porcelain::merge::apply_strategy_option(&mut opts, x).is_err() {
                return Err(Error::Unsupported {
                    feature: "strategy option",
                    detail: format!("-X{x}"),
                });
            }
        }
        Ok(opts)
    }

    /// The tree `id` names: a tree, or the tree of a commit (through
    /// tags).
    fn peel_to_tree(&self, id: ObjectId) -> Result<ObjectId> {
        let mut id = id;
        loop {
            let raw = match self.odb.read(&id) {
                Ok(Some(raw)) => raw,
                Ok(None) => return Err(Error::ObjectNotFound { id }),
                Err(e) => return Err(Error::corrupt(e)),
            };
            match raw.kind {
                ObjectKind::Tree => return Ok(id),
                ObjectKind::Commit => return self.merge_commit_tree(&id),
                ObjectKind::Tag => {
                    let tag = rgit_object::Tag::parse(self.object_format(), &raw.data)
                        .map_err(Error::corrupt)?;
                    id = tag.object().map_err(Error::corrupt)?;
                }
                ObjectKind::Blob => {
                    return Err(Error::corrupt_message(format!(
                        "object {id} is a blob, not a tree"
                    )));
                }
            }
        }
    }

    /// Merges the trees `ours` and `theirs` against `base` in memory,
    /// without touching the index, the work tree or a reference (like
    /// `git merge-tree --merge-base`). Commits and tags are peeled to
    /// their trees. The merged blobs and trees are written to the object
    /// database; the conflicted files hold conflict markers there.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let base = repo.rev_parse("main~1")?;
    /// let ours = repo.rev_parse("main")?;
    /// let theirs = repo.rev_parse("topic")?;
    /// let merged = repo.merge_trees(base, ours, theirs, &rgit::MergeOptions::new())?;
    /// for c in &merged.conflicts {
    ///     println!("conflict in {}", c.path);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::ObjectNotFound`] or [`Error::Corrupt`] when an object
    /// cannot be read, [`Error::Unsupported`] for an unknown strategy
    /// option, [`Error::Config`] for an invalid `merge.conflictStyle`.
    pub fn merge_trees(
        &self,
        base: ObjectId,
        ours: ObjectId,
        theirs: ObjectId,
        options: &MergeOptions,
    ) -> Result<TreeMerge> {
        let base = self.peel_to_tree(base)?;
        let ours = self.peel_to_tree(ours)?;
        let theirs = self.peel_to_tree(theirs)?;
        let default = [BString::from("base"), "ours".into(), "theirs".into()];
        let labels = options.labels.as_ref().unwrap_or(&default);
        let opts = self.engine_options(
            &options.strategy_options,
            [&labels[0], &labels[1], &labels[2]],
            true,
        )?;
        let result = rgit_merge::merge_trees(&*self.odb, &base, &ours, &theirs, &opts)
            .map_err(merge_error)?;
        Ok(TreeMerge {
            tree: result.tree,
            conflicts: conflicts_of(&result),
            messages: result
                .messages
                .iter()
                .map(|m| m.text.as_slice().into())
                .collect(),
        })
    }

    /// Merges the commit `rev` names into `HEAD`, as `git merge <rev>`
    /// does without an editor and hooks: a fast-forward when possible
    /// (see [`MergeOptions::fast_forward`]), else a three-way merge with
    /// the `ort` strategy (or the one of [`MergeOptions::strategy`]) that
    /// updates the index and the work tree and commits the result with
    /// git's default message ("Merge branch 'topic'", the message of an
    /// annotated tag, the `merge.log` shortlog) or the one given. Several
    /// heads: [`Repository::merge_heads`].
    ///
    /// `ORIG_HEAD` records the commit `HEAD` was at; a merge that stops
    /// writes `MERGE_HEAD`, `MERGE_MSG`, `MERGE_MODE` and `AUTO_MERGE` like
    /// git.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// match repo.merge("topic", &rgit::MergeOptions::new())? {
    ///     rgit::MergeOutcome::Conflicts { conflicts } => {
    ///         for c in conflicts {
    ///             println!("CONFLICT in {}", c.path);
    ///         }
    ///     }
    ///     outcome => println!("{outcome:?}"),
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::BareRepository`] without a work tree,
    /// [`Error::RevisionNotFound`] / [`Error::Revision`] if `rev` does not
    /// name a commit, [`Error::Conflict`] when the merge cannot start
    /// (another operation in progress, unmerged paths, staged changes,
    /// local changes the merge would overwrite, no fast-forward with
    /// [`FastForward::Only`], unrelated histories), [`Error::Unsupported`]
    /// for an unknown strategy option,
    /// [`Error::Conversion`] when a `required` filter driver fails.
    pub fn merge(&self, rev: impl AsRef<[u8]>, options: &MergeOptions) -> Result<MergeOutcome> {
        self.merge_heads(&[rev], options)
    }
}

pub(crate) fn merge_error(e: rgit_merge::Error) -> Error {
    match e {
        rgit_merge::Error::UnrelatedHistories => conflict(e.to_string()),
        e => Error::corrupt(e),
    }
}

pub(crate) use crate::messages::{MERGE_LOCAL_CHANGES as LOCAL_CHANGES, MERGING_UNMERGED};
