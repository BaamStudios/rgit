// SPDX-License-Identifier: MIT
//! Cherry-pick, revert and (non-interactive) rebase, and going on with,
//! skipping or aborting an operation that stopped. The state files are
//! the ones `git` and the `rgit` command write, so either can take over.

use std::io::Write as _;
use std::path::PathBuf;

use bstr::BString;
use rgit_hash::ObjectId;
use rgit_ident::ident::Role;
use rgit_merge::MergeResult;
use rgit_porcelain::messages::sequencer as msg;
use rgit_porcelain::sequencer::{self as state, subject_line};
use rgit_refs::RefStore;

use super::work::{Move, conflict};
use super::{MergeConflict, commit_cleanup, conflicts_of, merge_error};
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
    strategy_options: Vec<String>,
}

impl PickOptions {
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

    /// `--allow-empty`: commit a change that is empty (or became empty).
    /// Without it such a pick stops with [`SequenceOutcome::Empty`].
    #[must_use]
    pub fn allow_empty(mut self, allow: bool) -> PickOptions {
        self.allow_empty = allow;
        self
    }

    /// A strategy option of the `ort` strategy (`-X<option>`, see
    /// [`MergeOptions::strategy_option`](crate::MergeOptions::strategy_option)).
    #[must_use]
    pub fn strategy_option(mut self, option: impl Into<String>) -> PickOptions {
        self.strategy_options.push(option.into());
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
}

impl RebaseOptions {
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Pick,
    Revert,
}

impl Action {
    fn name(self) -> &'static str {
        match self {
            Action::Pick => "cherry-pick",
            Action::Revert => "revert",
        }
    }

    fn word(self) -> &'static str {
        match self {
            Action::Pick => "pick",
            Action::Revert => "revert",
        }
    }

    fn head_file(self) -> &'static str {
        match self {
            Action::Pick => "CHERRY_PICK_HEAD",
            Action::Revert => "REVERT_HEAD",
        }
    }
}

/// How one step ended.
enum Step {
    Done,
    Stopped(SequenceOutcome),
}

const REBASE_DIR: &str = "rebase-merge";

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
        if dir(REBASE_DIR) || dir("rebase-apply") {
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
            Some(Operation::Merge) => "You have not concluded your merge (MERGE_HEAD exists).",
            Some(Operation::CherryPick) => "a cherry-pick is already in progress",
            Some(Operation::Revert) => "a revert is already in progress",
            Some(Operation::Rebase) => "a rebase is already in progress",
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
    /// unknown strategy option or a sparse checkout, [`Error::Conversion`]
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
        }
        let items: Vec<(Action, ObjectId)> = commits.iter().map(|c| (action, *c)).collect();
        self.write_sequencer_todo(&items)?;
        let opts = options_file(options);
        if opts.lines().count() > 1 {
            write_file(dir.join("opts"), opts.as_bytes())?;
        }
        self.write_abort_safety(head)?;
        self.run_sequence(items, options)
    }

    /// `.git/sequencer/todo`: "<word> <abbrev> <subject>" per item.
    fn write_sequencer_todo(&self, items: &[(Action, ObjectId)]) -> Result<()> {
        let mut out = Vec::new();
        for (action, id) in items {
            let subject = self
                .commit_object(id)
                .map(|c| subject_line(c.message()).to_vec())
                .unwrap_or_default();
            out.extend_from_slice(format!("{} {} ", action.word(), self.abbrev(id)).as_bytes());
            out.extend_from_slice(&subject);
            out.push(b'\n');
        }
        write_file(self.state_path("sequencer/todo"), &out)
    }

    fn write_abort_safety(&self, head: Option<ObjectId>) -> Result<()> {
        let dir = self.state_path("sequencer");
        if !dir.is_dir() {
            return Ok(());
        }
        let data = head
            .map(|h| format!("{}\n", h.to_hex()))
            .unwrap_or_default();
        write_file(dir.join("abort-safety"), data.as_bytes())
    }

    /// Applies the items one after the other, keeping the todo list (with
    /// the current item first) up to date; removes the state at the end.
    fn run_sequence(
        &self,
        mut items: Vec<(Action, ObjectId)>,
        options: &PickOptions,
    ) -> Result<SequenceOutcome> {
        while let Some(&(action, id)) = items.first() {
            self.write_sequencer_todo(&items)?;
            let step = self.pick(action, &id, options);
            self.write_abort_safety(self.head_state()?.0)?;
            match step? {
                Step::Done => {
                    items.remove(0);
                }
                Step::Stopped(outcome) => return Ok(outcome),
            }
        }
        let _ = std::fs::remove_dir_all(self.state_path("sequencer"));
        Ok(SequenceOutcome::Completed {
            head: self.head_state()?.0,
        })
    }

    /// Picks or reverts `id` onto `HEAD`.
    fn pick(&self, action: Action, id: &ObjectId, options: &PickOptions) -> Result<Step> {
        let unmerged = match action {
            Action::Pick => "your index file is unmerged.",
            Action::Revert => "your index file is unmerged.",
        };
        let index = self.require_merged_index(unmerged)?;
        let head = self.head_state()?.0;
        let empty_tree = ObjectId::empty_tree(self.object_format());
        let head_tree = match head {
            Some(h) => self.merge_commit_tree(&h)?,
            None => empty_tree,
        };
        let ours = if options.no_commit {
            if index.entries().is_empty() {
                empty_tree
            } else {
                rgit_commit::write_tree(
                    &self.odb,
                    &index,
                    &rgit_commit::WriteTreeOptions::default(),
                )
                .map_err(Error::corrupt)?
            }
        } else {
            self.require_index_at(
                &index,
                &head_tree,
                &format!(
                    "your local changes would be overwritten by {}.",
                    action.name()
                ),
            )?;
            head_tree
        };
        drop(index);

        let commit = self.commit_object(id)?;
        let parents = commit.parents().map_err(Error::corrupt)?;
        let parent = if parents.len() > 1 {
            if options.mainline == 0 {
                return Err(conflict(format!(
                    "commit {} is a merge but no -m option was given.",
                    id.to_hex()
                )));
            }
            match parents.get(options.mainline - 1) {
                Some(p) => Some(*p),
                None => {
                    return Err(conflict(format!(
                        "commit {} does not have parent {}",
                        id.to_hex(),
                        options.mainline
                    )));
                }
            }
        } else {
            parents.first().copied()
        };
        let subject = subject_line(commit.message()).to_vec();
        let label = format!(
            "{} ({})",
            self.abbrev(id),
            String::from_utf8_lossy(&subject)
        );
        let commit_tree = commit.tree().map_err(Error::corrupt)?;
        let parent_tree = match parent {
            Some(p) => self.merge_commit_tree(&p)?,
            None => empty_tree,
        };
        let parent_label = match parent {
            Some(_) => msg::parent_of(&label),
            None => msg::EMPTY_TREE_LABEL.to_owned(),
        };
        let comment = self.comment_string();
        let (base, theirs, base_label, their_label, mut message) = match action {
            Action::Pick => {
                let mut m = commit.message().to_vec();
                if options.record_origin {
                    if !m.is_empty() && !m.ends_with(b"\n") {
                        m.push(b'\n');
                    }
                    m.push(b'\n');
                    m.extend_from_slice(msg::cherry_picked_from(&id.to_hex()).as_bytes());
                    m.push(b'\n');
                }
                (parent_tree, commit_tree, parent_label, label, m)
            }
            Action::Revert => {
                let mut m = state::revert_title(commit.message());
                m.extend_from_slice(b"\n\n");
                let mainline = parent.filter(|_| parents.len() > 1).map(|p| p.to_hex());
                m.extend_from_slice(&state::revert_body(&id.to_hex(), mainline.as_deref()));
                (commit_tree, parent_tree, label, parent_label, m)
            }
        };
        let opts = self.engine_options(
            &options.strategy_options,
            [base_label.as_bytes(), b"HEAD", their_label.as_bytes()],
            false,
        )?;
        let result = rgit_merge::merge_trees(&*self.odb, &base, &ours, &theirs, &opts)
            .map_err(merge_error)?;
        if result.tree == empty_tree {
            self.odb
                .write(rgit_object::ObjectKind::Tree, b"")
                .map_err(super::work::odb_error)?;
        }
        self.move_to(ours, result.tree, Some(&result), Move::Keep)?;
        self.write_state(
            "AUTO_MERGE",
            format!("{}\n", result.tree.to_hex()).as_bytes(),
        )?;
        let pseudo_head = format!("{}\n", id.to_hex());

        if !result.clean {
            let mut m = message.clone();
            m.extend_from_slice(&rgit_porcelain::merge::conflicts_block(
                &comment,
                result.conflicts.iter().map(|c| c.path.as_slice()),
                self.quote_path(),
            ));
            self.write_state("MERGE_MSG", &m)?;
            if !options.no_commit || action == Action::Revert {
                self.write_state(action.head_file(), pseudo_head.as_bytes())?;
            }
            return Ok(Step::Stopped(SequenceOutcome::Conflicts {
                commit: *id,
                conflicts: conflicts_of(&result),
            }));
        }
        if options.no_commit {
            self.write_state("MERGE_MSG", &message)?;
            if action == Action::Revert {
                self.write_state(action.head_file(), pseudo_head.as_bytes())?;
            }
            return Ok(Step::Done);
        }
        if result.tree == head_tree && !options.allow_empty {
            self.write_state("MERGE_MSG", &message)?;
            if action == Action::Pick {
                self.write_state(action.head_file(), pseudo_head.as_bytes())?;
            }
            return Ok(Step::Stopped(SequenceOutcome::Empty { commit: *id }));
        }
        let author = match action {
            Action::Pick => commit.author().and_then(|a| a.to_owned()).ok_or_else(|| {
                Error::corrupt_message(format!("cannot get commit message for {id}"))
            })?,
            Action::Revert => self.identity(Role::Author)?,
        };
        let committer = self.identity(Role::Committer)?;
        let cleanup = commit_cleanup(self, options.record_origin)?;
        message = rgit_commit::message::cleanup(&message, cleanup, &comment);
        let parents: Vec<ObjectId> = head.into_iter().collect();
        let new = self.write_commit(result.tree, &parents, &author, &committer, &message)?;
        let reflog = msg::reflog(
            action.name(),
            &String::from_utf8_lossy(rgit_commit::message::first_line(&message)),
        );
        self.move_head(new, head, &reflog)?;
        for f in ["MERGE_MSG", "CHERRY_PICK_HEAD", "REVERT_HEAD"] {
            self.remove_state(f);
        }
        Ok(Step::Done)
    }

    /// Rebases the current branch, as `git rebase <upstream>` (with the
    /// merge back end, without `--interactive`, hooks or an editor) does:
    /// the commits of the branch that are not in the upstream (merges and
    /// commits that are empty left out) are replayed onto the upstream or
    /// [`RebaseOptions::onto`] in `.git/rebase-merge`, then the branch is
    /// moved to the result. Commits that become empty are dropped.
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
    /// changes), [`Error::Unsupported`] for an unknown strategy option or a
    /// sparse checkout, [`Error::Conversion`] when a `required` filter
    /// driver fails.
    pub fn rebase(&self, options: &RebaseOptions) -> Result<RebaseOutcome> {
        self.require_work_dir()?;
        self.refuse_in_progress()?;
        let upstream_arg: Vec<u8> = options
            .upstream
            .as_ref()
            .map_or_else(|| b"@{upstream}".to_vec(), |u| u.to_vec());
        let upstream = self.rev_parse([upstream_arg.as_slice(), b"^{commit}"].concat())?;
        let onto_arg = options
            .onto
            .as_ref()
            .map_or(upstream_arg.as_slice(), |o| o.as_slice());
        let onto = self.rev_parse([onto_arg, b"^{commit}".as_slice()].concat())?;
        let (head, branch) = self.head_state()?;
        let Some(orig_head) = head else {
            return Err(conflict("cannot rebase an unborn branch"));
        };
        let index = self.require_merged_index("cannot rebase: You have unmerged paths.")?;
        let head_tree = self.merge_commit_tree(&orig_head)?;
        self.require_index_at(
            &index,
            &head_tree,
            "cannot rebase: Your index contains uncommitted changes.",
        )?;
        drop(index);
        let status =
            self.status(crate::StatusOptions::new().untracked_files(crate::UntrackedFiles::No))?;
        if !status.entries.is_empty() {
            return Err(Error::Conflict {
                message: "cannot rebase: You have unstaged changes.".into(),
                paths: status.entries.into_iter().map(|e| e.path).collect(),
                diagnostics: Vec::new(),
            });
        }

        // Up to date: the branch forks from the new base, without merges.
        let range = format!("{}..{}", upstream.to_hex(), orig_head.to_hex());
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
            if c.tree != parent_tree {
                commits.push((c.id, c.summary().to_vec()));
            }
        }
        if !merges && self.merge_bases(&upstream, std::slice::from_ref(&orig_head))? == [onto] {
            return Ok(RebaseOutcome::UpToDate);
        }
        let fast_forward =
            self.merge_bases(&orig_head, std::slice::from_ref(&onto))? == [orig_head];

        // The state, then the checkout of the new base.
        let dir = self.state_path(REBASE_DIR);
        std::fs::create_dir_all(&dir).map_err(|e| Error::io(&dir, e))?;
        let head_name = branch.clone().unwrap_or_else(|| "detached HEAD".to_owned());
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
        if !options.strategy_options.is_empty() {
            write_file(
                f("strategy_opts"),
                state::quoted_list(&options.strategy_options).as_bytes(),
            )?;
        }
        write_file(f("no-reschedule-failed-exec"), b"")?;
        let mut todo = Vec::new();
        for (id, subject) in &commits {
            todo.extend_from_slice(format!("pick {} # ", id.to_hex()).as_bytes());
            todo.extend_from_slice(subject);
            todo.push(b'\n');
        }
        write_file(f("git-rebase-todo.backup"), &todo)?;
        write_file(f("git-rebase-todo"), &todo)?;
        write_file(f("done"), b"")?;
        write_file(f("msgnum"), b"0\n")?;
        write_file(f("end"), format!("{}\n", commits.len()).as_bytes())?;

        let onto_tree = self.merge_commit_tree(&onto)?;
        if let Err(e) = self.move_to(head_tree, onto_tree, None, Move::Keep) {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(e);
        }
        self.write_orig_head(orig_head)?;
        let onto_name = crate::refs::backend_name(onto_arg);
        self.detach_head(onto, &format!("rebase (start): checkout {onto_name}"))?;
        Ok(match self.run_rebase()? {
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
        })
    }

    /// Works through `rebase-merge/git-rebase-todo`.
    fn run_rebase(&self) -> Result<SequenceOutcome> {
        let dir = self.state_path(REBASE_DIR);
        let read = |name: &str| std::fs::read(dir.join(name)).unwrap_or_default();
        let xopts = state::parse_quoted_list(&String::from_utf8_lossy(&read("strategy_opts")));
        let mut done = String::from_utf8_lossy(&read("msgnum"))
            .trim()
            .parse::<usize>()
            .unwrap_or(0);
        loop {
            let todo = read("git-rebase-todo");
            let mut lines: Vec<&[u8]> = todo.split_inclusive(|&b| b == b'\n').collect();
            // Comment and blank lines go to `done` with the next command.
            let mut skipped: Vec<&[u8]> = Vec::new();
            while lines.first().is_some_and(|l| {
                let t = l.trim_ascii();
                t.is_empty() || t.starts_with(b"#")
            }) {
                skipped.push(lines.remove(0));
            }
            if lines.is_empty() {
                break;
            }
            let line = lines.remove(0);
            let mut words = line.trim_ascii().splitn(3, |&b| b == b' ');
            let cmd = words.next().unwrap_or_default();
            let name = words.next().unwrap_or_default();
            if !matches!(cmd, b"pick" | b"p") {
                return Err(Error::Unsupported {
                    feature: "rebase todo command",
                    detail: String::from_utf8_lossy(cmd).into_owned(),
                });
            }
            let id = self.rev_parse([name, b"^{commit}".as_slice()].concat())?;
            let mut done_file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join("done"))
                .map_err(|e| Error::io(dir.join("done"), e))?;
            for l in skipped.iter().chain(std::iter::once(&line)) {
                done_file
                    .write_all(l)
                    .map_err(|e| Error::io(dir.join("done"), e))?;
            }
            if !line.ends_with(b"\n") {
                let _ = done_file.write_all(b"\n");
            }
            drop(done_file);
            write_file(dir.join("git-rebase-todo"), &lines.concat())?;
            done += 1;
            let rest = lines
                .iter()
                .filter(|l| {
                    let t = l.trim_ascii();
                    !t.is_empty() && !t.starts_with(b"#")
                })
                .count();
            write_file(dir.join("msgnum"), format!("{done}\n").as_bytes())?;
            write_file(dir.join("end"), format!("{}\n", done + rest).as_bytes())?;
            self.remove_state("AUTO_MERGE");
            if let Some(outcome) = self.rebase_pick(&id, &xopts)? {
                return Ok(outcome);
            }
        }
        self.finish_rebase()
    }

    /// Replays `id` onto `HEAD`; `Some` when it stopped.
    fn rebase_pick(&self, id: &ObjectId, xopts: &[String]) -> Result<Option<SequenceOutcome>> {
        self.remove_state("REBASE_HEAD");
        let head = self
            .head_state()?
            .0
            .ok_or_else(|| Error::corrupt_message("could not read 'HEAD'"))?;
        let head_tree = self.merge_commit_tree(&head)?;
        let commit = self.commit_object(id)?;
        let parent = commit.parents().map_err(Error::corrupt)?.first().copied();
        if parent == Some(head) {
            // The commit fits as it is.
            let tree = self.merge_commit_tree(id)?;
            self.move_to(head_tree, tree, None, Move::Keep)?;
            self.move_head(*id, Some(head), &msg::reflog("rebase", msg::FAST_FORWARD))?;
            self.record_rewritten(id, id)?;
            return Ok(None);
        }
        let empty_tree = ObjectId::empty_tree(self.object_format());
        let subject = subject_line(commit.message()).to_vec();
        let label = format!(
            "{} ({})",
            self.abbrev(id),
            String::from_utf8_lossy(&subject)
        );
        let commit_tree = commit.tree().map_err(Error::corrupt)?;
        let parent_tree = match parent {
            Some(p) => self.merge_commit_tree(&p)?,
            None => empty_tree,
        };
        let parent_label = match parent {
            Some(_) => msg::parent_of(&label),
            None => msg::EMPTY_TREE_LABEL.to_owned(),
        };
        let opts = self.engine_options(
            xopts,
            [parent_label.as_bytes(), b"HEAD", label.as_bytes()],
            false,
        )?;
        let result =
            rgit_merge::merge_trees(&*self.odb, &parent_tree, &head_tree, &commit_tree, &opts)
                .map_err(merge_error)?;
        if result.tree == empty_tree {
            self.odb
                .write(rgit_object::ObjectKind::Tree, b"")
                .map_err(super::work::odb_error)?;
        }
        self.move_to(head_tree, result.tree, Some(&result), Move::Keep)?;
        self.write_state(
            "AUTO_MERGE",
            format!("{}\n", result.tree.to_hex()).as_bytes(),
        )?;
        let message = commit.message().to_vec();
        let author = commit
            .author()
            .and_then(|a| a.to_owned())
            .ok_or_else(|| Error::corrupt_message(format!("cannot get commit message for {id}")))?;
        if !result.clean {
            self.stop_rebase(id, &message, &author, &result)?;
            return Ok(Some(SequenceOutcome::Conflicts {
                commit: *id,
                conflicts: conflicts_of(&result),
            }));
        }
        if result.tree == head_tree && commit_tree != parent_tree {
            // Its change is upstream already: dropped.
            return Ok(None);
        }
        let committer = self.identity(Role::Committer)?;
        let new = self.write_commit(result.tree, &[head], &author, &committer, &message)?;
        self.move_head(
            new,
            Some(head),
            &format!(
                "rebase (pick): {}",
                String::from_utf8_lossy(rgit_commit::message::first_line(&message))
            ),
        )?;
        self.record_rewritten(id, &new)?;
        Ok(None)
    }

    /// The files of a pick that stopped on conflicts.
    fn stop_rebase(
        &self,
        id: &ObjectId,
        message: &[u8],
        author: &rgit_object::Signature,
        result: &MergeResult,
    ) -> Result<()> {
        let dir = self.state_path(REBASE_DIR);
        let mut m = message.to_vec();
        m.extend_from_slice(&rgit_porcelain::merge::conflicts_block(
            &self.comment_string(),
            result.conflicts.iter().map(|c| c.path.as_slice()),
            self.quote_path(),
        ));
        write_file(dir.join("message"), &m)?;
        self.write_state("MERGE_MSG", &m)?;
        write_file(
            dir.join("author-script"),
            state::author_script(author).as_bytes(),
        )?;
        let hex = format!("{}\n", id.to_hex());
        write_file(dir.join("stopped-sha"), hex.as_bytes())?;
        self.write_state("REBASE_HEAD", hex.as_bytes())
    }

    /// Appends "<old> <new>" to `rebase-merge/rewritten-list`.
    fn record_rewritten(&self, old: &ObjectId, new: &ObjectId) -> Result<()> {
        let path = self.state_path(REBASE_DIR).join("rewritten-list");
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| Error::io(&path, e))?;
        writeln!(file, "{} {}", old.to_hex(), new.to_hex()).map_err(|e| Error::io(&path, e))
    }

    /// Moves the branch to the result and removes the state.
    fn finish_rebase(&self) -> Result<SequenceOutcome> {
        let dir = self.state_path(REBASE_DIR);
        let head = self
            .head_state()?
            .0
            .ok_or_else(|| Error::corrupt_message("could not read 'HEAD'"))?;
        let head_name =
            rgit_bstr::from_vec(std::fs::read(dir.join("head-name")).unwrap_or_default())
                .trim_end()
                .to_owned();
        let onto = String::from_utf8_lossy(&std::fs::read(dir.join("onto")).unwrap_or_default())
            .trim()
            .to_owned();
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
        let _ = std::fs::remove_dir_all(&dir);
        Ok(SequenceOutcome::Completed { head: Some(head) })
    }

    /// Goes on with the operation in progress after its conflicts were
    /// resolved (and the results added to the index): commits the merge,
    /// the pick or the revert with the message git prepared (in
    /// `MERGE_MSG`, without its comment lines), then continues the
    /// sequence or the rebase.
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
    /// [`Error::Conflict`] when no operation is in progress or the index
    /// still has unmerged paths, [`Error::Unsupported`] for a rebase of
    /// the `apply` back end or with todo commands other than `pick`, and
    /// the errors of the operation itself.
    pub fn continue_operation(&self) -> Result<SequenceOutcome> {
        self.require_work_dir()?;
        match self.operation() {
            None => Err(conflict(
                "There is no merge, cherry-pick, revert or rebase in progress.",
            )),
            Some(Operation::Merge) => self.continue_merge(),
            Some(Operation::Rebase) => self.continue_rebase(),
            Some(op @ (Operation::CherryPick | Operation::Revert)) => {
                let action = if op == Operation::Revert {
                    Action::Revert
                } else {
                    Action::Pick
                };
                let options = self.read_sequencer_options();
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
        let mut items = self.read_sequencer_todo()?;
        if !items.is_empty() {
            items.remove(0);
        }
        self.run_sequence(items, options)
    }

    fn read_sequencer_todo(&self) -> Result<Vec<(Action, ObjectId)>> {
        let path = self.state_path("sequencer/todo");
        let data = std::fs::read(&path).map_err(|e| Error::io(&path, e))?;
        let mut out = Vec::new();
        for line in data.split(|&b| b == b'\n') {
            let line = line.trim_ascii();
            if line.is_empty() || line.starts_with(b"#") {
                continue;
            }
            let mut words = line.splitn(3, |&b| b == b' ');
            let action = match words.next() {
                Some(b"pick" | b"p") => Action::Pick,
                Some(b"revert") => Action::Revert,
                _ => {
                    return Err(Error::corrupt_message(format!(
                        "invalid line in {}",
                        path.display()
                    )));
                }
            };
            let name = words.next().unwrap_or_default();
            let id = self.rev_parse([name, b"^{commit}".as_slice()].concat())?;
            out.push((action, id));
        }
        Ok(out)
    }

    fn read_sequencer_options(&self) -> PickOptions {
        let mut options = PickOptions::new();
        let data = std::fs::read(self.state_path("sequencer/opts")).unwrap_or_default();
        for (key, value) in state::options_file_entries(&data) {
            let truth = || rgit_config::value::parse_bool(Some(value.as_bytes())).unwrap_or(false);
            match key.as_str() {
                "no-commit" => options.no_commit = truth(),
                "allow-empty" => options.allow_empty = truth(),
                "record-origin" => options.record_origin = truth(),
                "mainline" => options.mainline = value.parse().unwrap_or(0),
                "strategy-option" => options.strategy_options.push(value),
                _ => {}
            }
        }
        options
    }

    /// The index as a tree, after checking that it has no unmerged paths.
    fn resolved_tree(&self) -> Result<ObjectId> {
        let index = self
            .require_merged_index("Committing is not possible because you have unmerged files.")?;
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
        let (head, _) = self.head_state()?;
        let head_tree = match head {
            Some(h) => self.merge_commit_tree(&h)?,
            None => ObjectId::empty_tree(self.object_format()),
        };
        if tree == head_tree && !options.allow_empty {
            return Ok(Some(SequenceOutcome::Empty { commit: *id }));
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
        let new = self.write_commit(tree, &parents, &author, &committer, &message)?;
        let what = match action {
            Action::Pick => "commit (cherry-pick)",
            Action::Revert => "commit",
        };
        self.move_head(
            new,
            head,
            &format!(
                "{what}: {}",
                String::from_utf8_lossy(rgit_commit::message::first_line(&message))
            ),
        )?;
        for f in ["MERGE_MSG", "AUTO_MERGE"] {
            self.remove_state(f);
        }
        state::post_commit_cleanup(self.git_dir());
        Ok(None)
    }

    fn continue_merge(&self) -> Result<SequenceOutcome> {
        let tree = self.resolved_tree()?;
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
        Ok(SequenceOutcome::Completed { head: Some(new) })
    }

    fn continue_rebase(&self) -> Result<SequenceOutcome> {
        let dir = self.state_path(REBASE_DIR);
        if !dir.is_dir() {
            return Err(Error::Unsupported {
                feature: "rebase with the apply back end",
                detail: "rebase-apply".into(),
            });
        }
        if let Some(stopped) = self.state_id("rebase-merge/stopped-sha") {
            let tree = self.resolved_tree()?;
            let head = self
                .head_state()?
                .0
                .ok_or_else(|| Error::corrupt_message("could not read 'HEAD'"))?;
            if tree != self.merge_commit_tree(&head)? {
                let picked = self.commit_object(&stopped)?;
                let author = match self.script_author(&dir.join("author-script")) {
                    Some(a) => a,
                    None => picked
                        .author()
                        .and_then(|a| a.to_owned())
                        .ok_or_else(|| Error::corrupt_message("cannot read author-script"))?,
                };
                let committer = self.identity(Role::Committer)?;
                let raw = std::fs::read(dir.join("message"))
                    .unwrap_or_else(|_| picked.message().to_vec());
                let message = rgit_commit::message::cleanup(
                    &raw,
                    rgit_commit::message::Cleanup::Strip,
                    &self.comment_string(),
                );
                let new = self.write_commit(tree, &[head], &author, &committer, &message)?;
                self.move_head(
                    new,
                    Some(head),
                    &format!(
                        "rebase (continue): {}",
                        String::from_utf8_lossy(rgit_commit::message::first_line(&message))
                    ),
                )?;
                self.record_rewritten(&stopped, &new)?;
            }
            self.clear_rebase_stop();
        }
        self.run_rebase()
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
    ///
    /// # Errors
    /// [`Error::Conflict`] when no cherry-pick, revert or rebase is in
    /// progress (a merge cannot be skipped), and the errors of the
    /// operation itself.
    pub fn skip_operation(&self) -> Result<SequenceOutcome> {
        self.require_work_dir()?;
        match self.operation() {
            None | Some(Operation::Merge) => Err(conflict(
                "There is no cherry-pick, revert or rebase in progress.",
            )),
            Some(Operation::Rebase) => {
                if !self.state_path(REBASE_DIR).is_dir() {
                    return Err(Error::Unsupported {
                        feature: "rebase with the apply back end",
                        detail: "rebase-apply".into(),
                    });
                }
                self.rollback_to_head()?;
                self.clear_rebase_stop();
                self.run_rebase()
            }
            Some(_) => {
                let options = self.read_sequencer_options();
                self.rollback_to_head()?;
                self.continue_sequence(&options)
            }
        }
    }

    /// Throws away a stopped step: `reset --merge HEAD` and the
    /// pseudo-refs of the stop.
    fn rollback_to_head(&self) -> Result<()> {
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
    /// changes are in the way, [`Error::Unsupported`] for a rebase of the
    /// `apply` back end.
    pub fn abort_operation(&self) -> Result<()> {
        self.require_work_dir()?;
        match self.operation() {
            None => Err(conflict(
                "There is no merge, cherry-pick, revert or rebase in progress.",
            )),
            Some(Operation::Merge) => {
                self.rollback_to_head()?;
                for f in ["MERGE_HEAD", "MERGE_MODE"] {
                    self.remove_state(f);
                }
                Ok(())
            }
            Some(Operation::Rebase) => {
                let dir = self.state_path(REBASE_DIR);
                if !dir.is_dir() {
                    return Err(Error::Unsupported {
                        feature: "rebase with the apply back end",
                        detail: "rebase-apply".into(),
                    });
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
                self.remove_state("REBASE_HEAD");
                self.remove_state("AUTO_MERGE");
                let _ = std::fs::remove_dir_all(&dir);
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
                    return Err(conflict(
                        "You seem to have moved HEAD. Not rewinding, check your HEAD!",
                    ));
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
    fn reset_to(&self, commit: ObjectId) -> Result<()> {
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
    fn reset_hard_to(&self, commit: ObjectId) -> Result<()> {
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
    if options.allow_empty {
        kv("allow-empty", "true");
    }
    if options.record_origin {
        kv("record-origin", "true");
    }
    if options.mainline > 0 {
        kv("mainline", &options.mainline.to_string());
    }
    for x in &options.strategy_options {
        kv("strategy-option", x);
    }
    out
}

fn write_file(path: PathBuf, data: &[u8]) -> Result<()> {
    std::fs::write(&path, data).map_err(|e| Error::io(path, e))
}
