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
//! The merges use the `ort` strategy of `rgit-merge` with the options of
//! the configuration (`merge.renames`, `merge.conflictStyle`, ...) and the
//! strategy options (`-X`) given. The library never runs hooks or an
//! editor and does not run merge drivers (filter drivers run as in a
//! checkout): the message of a
//! commit is the one given or git's default.

mod sequence;
mod work;

use bstr::BString;
use rgit_hash::ObjectId;
use rgit_merge::MergeResult;
use rgit_object::ObjectKind;
use rgit_porcelain::merge::HeadKind;
use rgit_refs::RefStore;

use self::work::{Move, conflict};
use crate::object::EntryMode;
use crate::{Error, Repository, Result};

pub use self::sequence::{
    Operation, PickOptions, RebaseCommand, RebaseOptions, RebaseOutcome, RebaseTodo,
    SequenceOutcome,
};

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
}

impl MergeOptions {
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
    /// the `ort` strategy that updates the index and the work tree and
    /// commits the result with git's default message ("Merge branch
    /// 'topic'") or the one given.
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
        self.require_work_dir()?;
        self.refuse_in_progress()?;
        let arg = rev.as_ref();
        // Bytes that are not UTF-8 escaped, as the reflog and the message
        // helpers take them.
        let name = crate::refs::backend_name(arg).into_owned();
        let object = self.rev_parse(arg)?;
        let theirs = self.rev_parse([arg, b"^{commit}".as_slice()].concat())?;
        let index = self.require_merged_index(MERGING_UNMERGED)?;
        let (head, branch) = self.head_state()?;
        let reflog_action = format!("merge {name}");

        let Some(head) = head else {
            // An unborn branch: the commit becomes its first.
            if options.squash {
                return Err(conflict("Squash commit into empty head not supported yet"));
            }
            if options.fast_forward == FastForward::Never {
                return Err(conflict(
                    "Non-fast-forward commit does not make sense into an empty head",
                ));
            }
            let tree = self.merge_commit_tree(&theirs)?;
            self.move_to(
                ObjectId::empty_tree(self.object_format()),
                tree,
                None,
                Move::Keep,
            )?;
            self.move_head(theirs, None, "initial pull")?;
            return Ok(MergeOutcome::FastForward {
                from: None,
                to: theirs,
            });
        };
        self.write_orig_head(head)?;
        if head == theirs {
            return Ok(MergeOutcome::UpToDate);
        }
        let bases = self.merge_bases(&head, std::slice::from_ref(&theirs))?;
        if bases.contains(&theirs) {
            return Ok(MergeOutcome::UpToDate);
        }
        let head_tree = self.merge_commit_tree(&head)?;
        if bases == [head] && options.fast_forward != FastForward::Never {
            let tree = self.merge_commit_tree(&theirs)?;
            self.move_to(head_tree, tree, None, Move::Keep)?;
            if options.squash {
                self.write_state("SQUASH_MSG", &self.squash_message(head, theirs)?)?;
                return Ok(MergeOutcome::Staged { tree });
            }
            self.move_head(
                theirs,
                Some(head),
                &format!("{reflog_action}: Fast-forward"),
            )?;
            return Ok(MergeOutcome::FastForward {
                from: Some(head),
                to: theirs,
            });
        }
        if options.fast_forward == FastForward::Only {
            return Err(conflict("Not possible to fast-forward, aborting."));
        }
        self.require_index_at(&index, &head_tree, LOCAL_CHANGES)?;
        drop(index);

        let mut opts = self.engine_options(
            &options.strategy_options,
            [b"", b"HEAD", arg],
            options.allow_unrelated_histories,
        )?;
        // The engine names the merge base(s) itself.
        opts.ancestor = rgit_merge::Options::default().ancestor;
        let result = rgit_merge::merge_commits_with_bases(
            &*self.odb,
            &self.engine_commits(),
            &head,
            &theirs,
            &bases,
            &opts,
        )
        .map_err(merge_error)?;
        self.move_to(head_tree, result.tree, Some(&result), Move::Keep)?;
        self.write_state(
            "AUTO_MERGE",
            format!("{}\n", result.tree.to_hex()).as_bytes(),
        )?;

        let comment = self.comment_string();
        let message = match &options.message {
            Some(m) => {
                let mut m = m.to_vec();
                if !m.ends_with(b"\n") {
                    m.push(b'\n');
                }
                m
            }
            None => self.default_merge_message(&name, object, theirs, branch.as_deref())?,
        };
        let merge_state = |message: &[u8]| -> Result<()> {
            self.write_state("MERGE_HEAD", format!("{}\n", theirs.to_hex()).as_bytes())?;
            self.write_state("MERGE_MSG", message)?;
            let mode: &[u8] = if options.fast_forward == FastForward::Never {
                b"no-ff"
            } else {
                b""
            };
            self.write_state("MERGE_MODE", mode)
        };
        if !result.clean {
            let block = rgit_porcelain::merge::conflicts_block(
                &comment,
                result.conflicts.iter().map(|c| c.path.as_slice()),
                self.quote_path(),
            );
            if options.squash {
                self.write_state("SQUASH_MSG", &self.squash_message(head, theirs)?)?;
                self.write_state("MERGE_MSG", &block)?;
            } else {
                merge_state(&[message.as_slice(), &block].concat())?;
            }
            return Ok(MergeOutcome::Conflicts {
                conflicts: conflicts_of(&result),
            });
        }
        if options.squash {
            self.write_state("SQUASH_MSG", &self.squash_message(head, theirs)?)?;
            return Ok(MergeOutcome::Staged { tree: result.tree });
        }
        if options.no_commit {
            merge_state(&message)?;
            return Ok(MergeOutcome::Staged { tree: result.tree });
        }
        let commit =
            self.commit_merge(head, &[head, theirs], result.tree, &message, &reflog_action)?;
        Ok(MergeOutcome::Merged { commit })
    }

    /// Creates the merge commit of `tree` with `parents` and moves `HEAD`
    /// from `head` to it; removes the merge state.
    pub(crate) fn commit_merge(
        &self,
        head: ObjectId,
        parents: &[ObjectId],
        tree: ObjectId,
        message: &[u8],
        reflog_action: &str,
    ) -> Result<ObjectId> {
        use rgit_commit::message::cleanup;
        use rgit_ident::ident::Role;
        let comment = self.comment_string();
        let cleaned = cleanup(message, commit_cleanup(self, false)?, &comment);
        let author = self.identity(Role::Author)?;
        let committer = self.identity(Role::Committer)?;
        let commit = self.write_commit(tree, parents, &author, &committer, &cleaned)?;
        self.move_head(
            commit,
            Some(head),
            &format!("{reflog_action}: Merge made by the 'ort' strategy."),
        )?;
        for f in ["MERGE_HEAD", "MERGE_MSG", "MERGE_MODE", "AUTO_MERGE"] {
            self.remove_state(f);
        }
        Ok(commit)
    }

    /// git's default message for merging `name` (resolved to `object`,
    /// peeled to `commit`) into the branch `branch`.
    fn default_merge_message(
        &self,
        name: &str,
        object: ObjectId,
        commit: ObjectId,
        branch: Option<&str>,
    ) -> Result<Vec<u8>> {
        let annotated = object != commit
            && matches!(self.odb.read(&object), Ok(Some(raw)) if raw.kind == ObjectKind::Tag);
        let (kind, shown) = rgit_porcelain::merge::name_head(name, &commit, annotated, |r| {
            self.refs.resolve_oid(r).ok().flatten()
        });
        let into = match branch {
            Some(b) => b.strip_prefix("refs/heads/").unwrap_or(b),
            None => "HEAD",
        };
        let kinds: [(&HeadKind, &str); 1] = [(&kind, shown.as_str())];
        let title = rgit_porcelain::merge::title(&self.config, kinds, into);
        let mut out = rgit_bstr::to_bytes(&title).into_owned();
        out.push(b'\n');
        Ok(out)
    }

    /// `SQUASH_MSG`: the commits of `theirs` not in `head`, in the format
    /// of `git log --no-merges` (medium).
    fn squash_message(&self, head: ObjectId, theirs: ObjectId) -> Result<Vec<u8>> {
        let mut out = b"Squashed commit of the following:\n".to_vec();
        let range = format!("{}..{}", head.to_hex(), theirs.to_hex());
        let ctx = rgit_date::DateContext::from_vars(|name| self.env.var(name));
        let mode = rgit_date::DateMode::default();
        for commit in self.log(crate::LogOptions::new().rev(range))? {
            let commit = commit?;
            if commit.parents.len() > 1 {
                continue;
            }
            out.extend_from_slice(format!("\ncommit {}\n", commit.id).as_bytes());
            out.extend_from_slice(b"Author: ");
            out.extend_from_slice(&commit.author.name);
            out.extend_from_slice(b" <");
            out.extend_from_slice(&commit.author.email);
            out.extend_from_slice(b">\n");
            if let Some(t) = commit.author.time {
                let tz = rgit_date::secs_to_tz(i64::from(t.offset_minutes) * 60);
                if let Ok(date) =
                    rgit_date::show_date(u64::try_from(t.seconds).unwrap_or(0), tz, &mode, &ctx)
                {
                    out.extend_from_slice(format!("Date:   {date}\n").as_bytes());
                }
            }
            out.push(b'\n');
            let message = commit
                .message
                .strip_suffix(b"\n")
                .unwrap_or(&commit.message);
            for line in message.split(|&b| b == b'\n') {
                if !line.is_empty() {
                    out.extend_from_slice(b"    ");
                    out.extend_from_slice(line);
                }
                out.push(b'\n');
            }
        }
        Ok(out)
    }
}

/// The cleanup of a commit message made without an editor:
/// `commit.cleanup`, else `whitespace` (`default` without an editor).
pub(crate) fn commit_cleanup(
    repo: &Repository,
    record_origin: bool,
) -> Result<rgit_commit::message::Cleanup> {
    use rgit_commit::message::Cleanup;
    let configured = repo
        .config
        .get("commit.cleanup")
        .and_then(|e| e.value.as_ref())
        .map(|v| String::from_utf8_lossy(v).into_owned());
    match configured.as_deref() {
        Some(m) => Cleanup::parse(m)
            .map(|c| c.resolve(false))
            .ok_or_else(|| Error::config(format!("Invalid cleanup mode {m}"))),
        None if record_origin => Ok(Cleanup::Whitespace),
        None => Ok(Cleanup::Default.resolve(false)),
    }
}

pub(crate) fn merge_error(e: rgit_merge::Error) -> Error {
    match e {
        rgit_merge::Error::UnrelatedHistories => conflict(e.to_string()),
        e => Error::corrupt(e),
    }
}

const MERGING_UNMERGED: &str = "Merging is not possible because you have unmerged files.";
const LOCAL_CHANGES: &str =
    "Your local changes to the following files would be overwritten by merge";
