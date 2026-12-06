// SPDX-License-Identifier: MIT
//! The library's side of the rebase commands
//! ([`rgit_porcelain::sequencer::steps`]): the same step bodies as the
//! `rgit` command, with the library's merge, checkout and references, no
//! hooks and no messages. The editor is the message callback of
//! [`RebaseCallbacks`] (without one, messages are taken as git would show
//! them, with the comment lines stripped); `exec` runs only through the
//! exec callback.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rgit_hash::{HashKind, ObjectId};
use rgit_ident::ident::Role;
use rgit_merge::MergeResult;
use rgit_object::{Commit, Signature};
use rgit_porcelain::sequencer::engine::{self, Flow};
use rgit_porcelain::sequencer::steps::{self, EditCommit, Flags, Note, StepHost, Stop};
use rgit_porcelain::sequencer::todo::{Cmd, Item, Todo};

use super::sequence::SequenceOutcome;
use super::work::{Move, conflict};
use super::{conflicts_of, merge_error};
use crate::{Error, Repository, Result};

/// What a message callback is asked to edit ([`RebaseCallbacks::message`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum MessageKind {
    /// `reword`: the message of the commit just replayed.
    Reword,
    /// The end of a `squash` chain (or a stopped chain going on): the
    /// combined message, with git's `# This is a combination of N
    /// commits.` comments.
    Squash,
    /// The end of a chain with `fixup -c`: the combined message.
    Fixup,
    /// A new `merge` of the todo list, or `merge -c`: the merge message.
    /// For a merge of several heads (octopus) the message is edited
    /// before the merge, and `commit` is the first head.
    Merge,
    /// A cherry-pick or revert with [`PickOptions::edit`](crate::PickOptions::edit)
    /// (`-e`): the message of the new commit (`commit` is the picked or
    /// reverted commit).
    Pick,
}

/// A message for the callback to edit, as git would put it in the editor
/// (without git's help lines). The callback returns the new text; it is
/// cleaned up like an edited message (comment lines and surplus blank
/// lines removed). An empty result stops the rebase, as an empty message
/// does in git.
#[derive(Debug)]
#[non_exhaustive]
pub struct MessageRequest<'a> {
    /// What is edited.
    pub kind: MessageKind,
    /// The commit whose message the result replaces (it is amended).
    pub commit: ObjectId,
    /// The text.
    pub message: &'a [u8],
}

type MessageFn = dyn Fn(&MessageRequest<'_>) -> Option<Vec<u8>> + Send + Sync;
type ExecFn = dyn Fn(&str, &Path) -> bool + Send + Sync;

/// The parts of an interactive rebase that the caller plays: the editor
/// of commit messages and the commands of `exec`
/// ([`RebaseOptions::callbacks`](crate::RebaseOptions::callbacks),
/// [`Repository::continue_operation_with`](crate::Repository::continue_operation_with)).
///
/// ```
/// let callbacks = rgit::RebaseCallbacks::new()
///     .message(|request| Some(request.message.to_ascii_uppercase()))
///     .exec(|command, work_dir| {
///         std::process::Command::new("sh")
///             .arg("-c")
///             .arg(command)
///             .current_dir(work_dir)
///             .status()
///             .is_ok_and(|s| s.success())
///     });
/// # let _ = callbacks;
/// ```
#[derive(Clone, Default)]
pub struct RebaseCallbacks {
    message: Option<Arc<MessageFn>>,
    exec: Option<Arc<ExecFn>>,
    run_hooks: bool,
}

impl std::fmt::Debug for RebaseCallbacks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RebaseCallbacks")
            .field("message", &self.message.is_some())
            .field("exec", &self.exec.is_some())
            .field("run_hooks", &self.run_hooks)
            .finish()
    }
}

impl RebaseCallbacks {
    /// No callbacks: messages stay as git would show them (comment lines
    /// stripped), `exec` commands are refused.
    #[must_use]
    pub fn new() -> RebaseCallbacks {
        RebaseCallbacks::default()
    }

    /// The editor of messages (`reword`, the end of a `squash`/`fixup -c`
    /// chain, a new `merge` or `merge -c`): returns the edited text, or
    /// `None` to keep it.
    #[must_use]
    pub fn message(
        mut self,
        edit: impl Fn(&MessageRequest<'_>) -> Option<Vec<u8>> + Send + Sync + 'static,
    ) -> RebaseCallbacks {
        self.message = Some(Arc::new(edit));
        self
    }

    /// Runs the command of an `exec` line in the work tree (the second
    /// argument) and says whether it succeeded. Without this callback a
    /// todo list with `exec` is refused before anything runs: the library
    /// never starts programs on its own.
    #[must_use]
    pub fn exec(
        mut self,
        run: impl Fn(&str, &Path) -> bool + Send + Sync + 'static,
    ) -> RebaseCallbacks {
        self.exec = Some(Arc::new(run));
        self
    }

    /// Run the `post-rewrite` hook of the repository as git does: with
    /// `rebase` and the list of rewritten commits when the rebase
    /// finishes, with `amend` after a `squash`/`fixup` amended a commit.
    /// With the `apply` back end ([`RebaseOptions::apply_backend`](crate::RebaseOptions::apply_backend))
    /// `applypatch-msg`, `pre-applypatch` and `post-applypatch` run for
    /// each commit too, as with `git am`. Off by default. Pass the same
    /// callbacks to [`Repository::continue_operation_with`](crate::Repository::continue_operation_with)
    /// after a stop.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let callbacks = rgit::RebaseCallbacks::new().run_hooks(true);
    /// repo.rebase(&rgit::RebaseOptions::new("main").callbacks(callbacks))?;
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn run_hooks(mut self, run: bool) -> RebaseCallbacks {
        self.run_hooks = run;
        self
    }

    /// Whether the hooks run.
    pub(super) fn runs_hooks(&self) -> bool {
        self.run_hooks
    }

    /// The message callback on `message` (`None`: no callback, or it
    /// keeps the text).
    pub(super) fn edit_message(
        &self,
        kind: MessageKind,
        commit: ObjectId,
        message: &[u8],
    ) -> Option<Vec<u8>> {
        let edit = self.message.as_ref()?;
        edit(&MessageRequest {
            kind,
            commit,
            message,
        })
    }

    /// Whether `exec` commands can run.
    pub(super) fn runs_exec(&self) -> bool {
        self.exec.is_some()
    }
}

/// The library's steps of a rebase.
pub(super) struct RebaseRun<'r> {
    pub(super) repo: &'r Repository,
    pub(super) xopts: Vec<String>,
    pub(super) dir: PathBuf,
    pub(super) callbacks: &'r RebaseCallbacks,
    pub(super) squash_onto: Option<ObjectId>,
    /// Why the last command could not run (it is rescheduled).
    pub(super) refused: Option<Error>,
    /// [`crate::RebaseOptions::cancel`]: checked before each command.
    pub(super) cancel: Option<crate::Cancel>,
}

impl<'r> RebaseRun<'r> {
    pub(super) fn new(repo: &'r Repository, callbacks: &'r RebaseCallbacks) -> RebaseRun<'r> {
        let dir = repo.state_path(super::sequence::REBASE_DIR);
        let xopts = rgit_porcelain::sequencer::parse_quoted_list(&String::from_utf8_lossy(
            &std::fs::read(dir.join("strategy_opts")).unwrap_or_default(),
        ));
        let squash_onto = std::fs::read_to_string(dir.join("squash-onto"))
            .ok()
            .and_then(|s| ObjectId::from_hex(repo.object_format(), s.trim().as_bytes()).ok());
        RebaseRun {
            repo,
            xopts,
            dir,
            callbacks,
            squash_onto,
            refused: None,
            cancel: None,
        }
    }

    /// The outcome of a stop.
    fn outcome(&mut self, stop: Stop) -> Result<SequenceOutcome> {
        let head = self.repo.rebase_head()?;
        Ok(match stop {
            Stop::Conflicts { commit, result } => SequenceOutcome::Conflicts {
                commit: commit.unwrap_or(head),
                conflicts: conflicts_of(&result),
            },
            Stop::Edit { commit } => SequenceOutcome::Stopped {
                commit: Some(commit),
                head,
            },
            Stop::Exec { command } => SequenceOutcome::ExecFailed { command, head },
            Stop::Failed { commit } => SequenceOutcome::Stopped { commit, head },
            Stop::Break => SequenceOutcome::Stopped { commit: None, head },
        })
    }
}

impl engine::TodoSteps for RebaseRun<'_> {
    type Stop = SequenceOutcome;
    type Error = Error;

    fn dir(&self) -> &Path {
        &self.dir
    }

    fn io_error(&self, path: &Path, error: std::io::Error) -> Error {
        Error::io(path, error)
    }

    fn step(&mut self, item: &Item, todo: &mut Todo) -> Result<Flow<SequenceOutcome>> {
        self.refused = None;
        // A cancelled rebase stops before the command, which goes back on
        // the list: the rebase stays in progress, to be continued or
        // aborted.
        if let Err(e) = crate::cancel::check(self.cancel.as_ref()) {
            self.refused = Some(e);
            return Ok(Flow::Reschedule);
        }
        Ok(match steps::step(self, item, todo)? {
            steps::Step::Done => Flow::Next,
            steps::Step::Stop(stop) => Flow::Stop(self.outcome(stop)?),
            steps::Step::Rescheduled => Flow::Reschedule,
        })
    }

    fn reread(&mut self) -> Result<std::result::Result<Todo, SequenceOutcome>> {
        Ok(Ok(self.repo.read_rebase_todo(self.callbacks)?))
    }

    fn reschedule(&mut self, todo: &Todo) -> Result<SequenceOutcome> {
        // As git: the command goes back on the list, with the commit it
        // was about to apply in REBASE_HEAD.
        let path = self.dir.join("git-rebase-todo");
        engine::write_state_text(&path, &todo.text()).map_err(|e| Error::io(&path, e))?;
        if let Some(item) = todo.peek()
            && let Some(c) = item.commit
            && (item.cmd.picks() || item.cmd == Cmd::Merge)
        {
            self.repo
                .write_state("REBASE_HEAD", format!("{}\n", c.to_hex()).as_bytes())?;
            if let Some(a) = self
                .repo
                .commit_object(&c)
                .ok()
                .and_then(|cm| cm.author().and_then(|a| a.to_owned()))
            {
                let path = self.dir.join("author-script");
                std::fs::write(&path, rgit_porcelain::sequencer::author_script(&a))
                    .map_err(|e| Error::io(&path, e))?;
            }
        }
        Err(self.refused.take().unwrap_or_else(|| {
            conflict("could not run the next command of the rebase; it was rescheduled")
        }))
    }

    fn finish(&mut self) -> Result<SequenceOutcome> {
        self.repo.finish_rebase(self.callbacks)
    }
}

impl StepHost for RebaseRun<'_> {
    type Error = Error;

    fn rerere(&mut self) -> Result<()> {
        self.repo.rerere_auto()
    }

    fn post_rewrite_amend(&mut self, old: &ObjectId, new: &ObjectId) -> Result<()> {
        if let Some(mut hooks) = self.repo.merge_hooks(self.callbacks.runs_hooks())? {
            let list = format!("{} {}\n", old.to_hex(), new.to_hex());
            hooks.run_after(self.repo, "post-rewrite", &["amend"], list.as_bytes())?;
        }
        Ok(())
    }

    fn dir(&self) -> &Path {
        &self.dir
    }

    fn git_dir(&self) -> &Path {
        self.repo.git_dir()
    }

    fn hash(&self) -> HashKind {
        self.repo.object_format()
    }

    fn flags(&self) -> Flags {
        Flags {
            quiet: true,
            squash_onto: self.squash_onto,
            ..Flags::default()
        }
    }

    fn action(&self) -> &str {
        "rebase"
    }

    fn strategy(&self) -> Option<&str> {
        None
    }

    fn set_squash_onto(&mut self, id: ObjectId) {
        self.squash_onto = Some(id);
    }

    fn io_error(&self, path: &Path, error: std::io::Error) -> Error {
        Error::io(path, error)
    }

    fn error(&self, message: String) -> Error {
        Error::corrupt_message(message)
    }

    fn fatal(&self, message: String) -> Error {
        Error::corrupt_message(message)
    }

    fn repo(&mut self) -> Result<&rgit_porcelain::Repo> {
        Ok(&self.repo.repo)
    }

    fn head(&mut self) -> Result<Option<ObjectId>> {
        Ok(self.repo.head_state()?.0)
    }

    fn read_commit(&mut self, id: &ObjectId) -> Result<Commit> {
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

    fn ident(&mut self, role: Role) -> Result<Signature> {
        self.repo.identity(role)
    }

    fn now(&mut self) -> rgit_object::Time {
        self.repo
            .identity(Role::Committer)
            .map(|s| s.time)
            .unwrap_or_else(|_| rgit_object::Time::new(0, 0))
    }

    fn resolve(&mut self, name: &str) -> Result<Option<ObjectId>> {
        Ok(self
            .repo
            .rev_parse([name.as_bytes(), b"^{commit}"].concat())
            .ok())
    }

    fn is_ancestor(&mut self, a: &ObjectId, b: &ObjectId) -> Result<bool> {
        self.repo.is_ancestor(a, b)
    }

    fn new_root(&mut self) -> Result<ObjectId> {
        let author = self.repo.identity(Role::Author)?;
        let committer = self.repo.identity(Role::Committer)?;
        let empty = ObjectId::empty_tree(self.repo.object_format());
        self.repo.write_commit(empty, &[], &author, &committer, b"")
    }

    fn checkout(
        &mut self,
        old: ObjectId,
        new: ObjectId,
        result: Option<&MergeResult>,
    ) -> Result<bool> {
        match self.repo.move_to(old, new, result, Move::Keep) {
            Ok(()) => Ok(true),
            Err(e @ Error::Conflict { .. }) => {
                self.refused = Some(e);
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }

    fn move_head(&mut self, new: ObjectId, old: Option<ObjectId>, reflog: &str) -> Result<()> {
        self.repo.move_head(new, old, reflog)
    }

    fn detach_head(&mut self, new: ObjectId, reflog: &str) -> Result<()> {
        self.repo.detach_head(new, reflog)
    }

    fn set_ref(
        &mut self,
        name: &str,
        new: ObjectId,
        old: Option<ObjectId>,
        reflog: &str,
    ) -> Result<()> {
        let update = match old {
            Some(o) => rgit_refs::RefUpdate::update(name, new, Some(o)),
            None => rgit_refs::RefUpdate::create(name, new),
        };
        self.repo.merge_update_ref(update, reflog)
    }

    fn merge_trees(
        &mut self,
        base: &ObjectId,
        ours: &ObjectId,
        theirs: &ObjectId,
        labels: [&str; 3],
    ) -> Result<MergeResult> {
        let opts = self.repo.engine_options(
            &self.xopts,
            [
                labels[0].as_bytes(),
                labels[1].as_bytes(),
                labels[2].as_bytes(),
            ],
            false,
        )?;
        rgit_merge::merge_trees(&*self.repo.odb, base, ours, theirs, &opts).map_err(merge_error)
    }

    fn merge_commits(
        &mut self,
        head: &ObjectId,
        target: &ObjectId,
        name: &str,
    ) -> Result<MergeResult> {
        let mut opts =
            self.repo
                .engine_options(&self.xopts, [b"", b"HEAD", name.as_bytes()], true)?;
        opts.ancestor = Vec::new();
        let commits = self.repo.engine_commits();
        rgit_merge::merge_commits(&*self.repo.odb, &commits, head, target, &opts)
            .map_err(merge_error)
    }

    /// An octopus `merge` (or one with another strategy): the library's
    /// merge of `targets` without fast-forward, with the message of
    /// `rebase-merge/message` (edited by the message callback when
    /// `edit`) and the original author.
    fn merge_heads(
        &mut self,
        targets: &[ObjectId],
        strategy: &str,
        author: &Signature,
        edit: bool,
    ) -> Result<bool> {
        let Some(strategy) = super::pick_commit::strategy_named(strategy) else {
            self.refused = Some(Error::Unsupported {
                feature: "merge strategy of a rebase todo merge",
                detail: strategy.to_owned(),
            });
            return Ok(false);
        };
        let path = self.dir.join("message");
        let mut message = std::fs::read(&path).map_err(|e| Error::io(&path, e))?;
        if edit
            && let Some(first) = targets.first()
            && let Some(edited) = self
                .callbacks
                .edit_message(MessageKind::Merge, *first, &message)
        {
            message = edited;
        }
        let mut options = super::MergeOptions::new()
            .fast_forward(super::FastForward::Never)
            .allow_unrelated_histories(true)
            .strategy(strategy)
            .log(0)
            .autostash(false)
            .message(message);
        for x in &self.xopts {
            options = options.strategy_option(x.clone());
        }
        let revs: Vec<String> = targets.iter().map(ObjectId::to_hex).collect();
        match self
            .repo
            .merge_heads_as(&revs, &options, Some(author.clone()))
        {
            Ok(super::MergeOutcome::Merged { .. }) => Ok(true),
            Ok(super::MergeOutcome::Conflicts { .. }) => Ok(false),
            Ok(other) => {
                self.refused = Some(conflict(format!("merge did not commit: {other:?}")));
                Ok(false)
            }
            Err(e @ (Error::Conflict { .. } | Error::Unsupported { .. })) => {
                self.refused = Some(e);
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }

    fn record(
        &mut self,
        commit: Commit,
        head: Option<ObjectId>,
        reflog: String,
    ) -> Result<ObjectId> {
        self.repo.record_commit(commit, head, reflog)
    }

    fn edit_commit(&mut self, edit: EditCommit<'_>) -> Result<i32> {
        let (kind, what, from_file, edited) = match edit {
            EditCommit::Reword => (MessageKind::Reword, "reword", false, true),
            EditCommit::Merge => (MessageKind::Merge, "merge", false, true),
            EditCommit::Meld { what, edit, .. } => {
                let kind = if what == "fixup" {
                    MessageKind::Fixup
                } else {
                    MessageKind::Squash
                };
                (kind, what, true, edit)
            }
            // `commit` refuses an empty commit (no hooks change the index).
            EditCommit::StopEmpty | EditCommit::MeldEmpty { .. } => return Ok(1),
        };
        let head = self.repo.rebase_head()?;
        let old = self.repo.commit_object(&head)?;
        let shown = if from_file {
            let path = self.dir.join(steps::MESSAGE_SQUASH);
            std::fs::read(&path).map_err(|e| Error::io(&path, e))?
        } else {
            old.message().to_vec()
        };
        let text = match (&self.callbacks.message, edited) {
            (Some(edit), true) => edit(&MessageRequest {
                kind,
                commit: head,
                message: &shown,
            })
            .unwrap_or(shown),
            _ => shown,
        };
        let message = rgit_commit::message::cleanup(
            &text,
            rgit_commit::message::Cleanup::Strip,
            &self.repo.comment_string(),
        );
        if message.is_empty() {
            // git: "Aborting commit due to empty commit message."
            return Ok(1);
        }
        // `commit --amend` records the index.
        let tree = if from_file {
            self.repo.resolved_tree()?
        } else {
            old.tree().map_err(Error::corrupt)?
        };
        let parents = old.parents().map_err(Error::corrupt)?;
        let author = old
            .author()
            .and_then(|a| a.to_owned())
            .ok_or_else(|| Error::corrupt_message("could not read 'HEAD'"))?;
        let committer = self.repo.identity(Role::Committer)?;
        let encoding = rgit_porcelain::commit::commit_encoding(&self.repo.config);
        let commit = rgit_commit::NewCommit {
            tree,
            parents: &parents,
            author: &author,
            committer: &committer,
            encoding: encoding.as_deref(),
            message: &message,
        }
        .to_commit();
        let subject = String::from_utf8_lossy(rgit_commit::message::first_line(&message));
        let reflog = rgit_porcelain::messages::sequencer::step_reflog("rebase", what, &subject);
        self.repo.record_commit(commit, Some(head), reflog)?;
        Ok(0)
    }

    /// `rebase-merge/patch`: `git diff <parent> <id>` of the stop.
    fn write_patch(&mut self, parent: &ObjectId, id: &ObjectId) -> Result<()> {
        let empty = ObjectId::empty_tree(self.repo.object_format());
        let old = if *parent == empty {
            None
        } else {
            Some(*parent)
        };
        let diff = self
            .repo
            .diff(crate::DiffOptions::tree_to_tree(old, Some(*id)))?;
        let mut text = Vec::new();
        diff.write_patch(&mut text)?;
        let path = self.dir.join("patch");
        std::fs::write(&path, text).map_err(|e| Error::io(&path, e))
    }

    fn signoff(&mut self, message: &[u8], _comment: &str) -> Result<Vec<u8>> {
        Ok(message.to_vec())
    }

    fn exec(&mut self, command: &str) -> Result<bool> {
        let Some(run) = &self.callbacks.exec else {
            return Err(Error::Unsupported {
                feature: "rebase todo command",
                detail: "exec".to_owned(),
            });
        };
        let work_dir = self.repo.require_work_dir()?;
        Ok(run(command, work_dir))
    }

    fn local_changes(&mut self) -> Result<(bool, bool)> {
        use crate::status::{Change, State};
        let status = self
            .repo
            .status(crate::StatusOptions::new().untracked_files(crate::UntrackedFiles::No))?;
        let (mut unstaged, mut staged) = (false, false);
        for e in &status.entries {
            match e.state {
                State::Tracked { index, worktree } => {
                    staged |= index != Change::Unmodified;
                    unstaged |= worktree != Change::Unmodified;
                }
                State::Conflicted(_) => unstaged = true,
                _ => {}
            }
        }
        Ok((unstaged, staged))
    }

    fn note(&mut self, note: Note<'_>) -> Result<()> {
        // The reasons a command is rescheduled become its error.
        let message = match note {
            Note::InvalidLabel { name } => rgit_porcelain::messages::sequencer::invalid_label(name),
            Note::CouldNotResolve { name } => format!("could not resolve '{name}'"),
            _ => return Ok(()),
        };
        self.refused = Some(conflict(message));
        Ok(())
    }
}
