// SPDX-License-Identifier: MIT
//! One step of `git cherry-pick` and `git revert` (#731), shared by the
//! command line and the library: the checks before the pick (unmerged
//! paths, local changes, `-m` for a merge commit), `--ff`, the three-way
//! merge of the commit's change with git's labels, the message (`-x`,
//! `Revert "<subject>"` with `This reverts commit <id>.` or the
//! `--reference` form, `-s`), the state a conflict leaves
//! (`CHERRY_PICK_HEAD`/`REVERT_HEAD`, `MERGE_MSG` with the conflicts,
//! `AUTO_MERGE`), `--no-commit`, empty results (`--allow-empty`,
//! `--empty=keep|drop`) and the commit with the original author
//! (cherry-pick) or the user (revert).
//!
//! [`pick`] runs one step. What depends on the caller is behind
//! [`PickHost`]: reading and writing the index and the work tree, the
//! merge strategy, the identities, hooks, signing, the summary, the
//! messages ([`PickNote`], [`Refusal`]) and `git commit` for an edited or
//! empty result. The host is a generic parameter (no dynamic dispatch);
//! its methods are called a few times per commit.

use std::path::Path;

use rgit_commit::message::{self as cmsg, Cleanup};
use rgit_hash::{HashKind, ObjectId};
use rgit_ident::ident::Role;
use rgit_index::Index;
use rgit_merge::MergeResult;
use rgit_object::{Commit, Object, Signature};

use super::engine::Action;
use super::subject_line;
use crate::messages::sequencer as msg;

/// The options of a pick (`git cherry-pick`/`git revert` and the
/// `opts` file of a sequence).
#[derive(Debug, Clone, Copy, Default)]
pub struct PickFlags<'a> {
    /// `-n`/`--no-commit`.
    pub no_commit: bool,
    /// `-e`: the user edits the message (through
    /// [`PickHost::finish_commit`]).
    pub edit: bool,
    /// `--allow-empty`.
    pub allow_empty: bool,
    /// `--allow-empty-message`.
    pub allow_empty_message: bool,
    /// `--empty=keep`, `--keep-redundant-commits`.
    pub keep_redundant: bool,
    /// `--empty=drop`.
    pub drop_redundant: bool,
    /// `-s`/`--signoff`.
    pub signoff: bool,
    /// `-x`.
    pub record_origin: bool,
    /// `--ff`.
    pub allow_ff: bool,
    /// `-m <parent>`; 0 when not given.
    pub mainline: usize,
    /// `revert --reference` (or `revert.reference`).
    pub reference: bool,
    /// `--cleanup=<mode>`; `None` follows `commit.cleanup`.
    pub cleanup: Option<&'a str>,
    /// `-s resolve`: a cherry-pick writes no `AUTO_MERGE`.
    pub resolve: bool,
    /// `GIT_CHERRY_PICK_HELP`: the advice after a conflict instead of
    /// git's (a cherry-pick then records no `CHERRY_PICK_HEAD`).
    pub help: Option<&'a str>,
    /// A pick after the first of a sequence: the index is compared with
    /// `HEAD` as the host held it after the previous step (a hook may have
    /// changed the file since), and the commit tree comes from the index
    /// after the update, which keeps what was staged meanwhile.
    pub later_pick: bool,
}

/// How a pick ended.
#[derive(Debug)]
pub enum Picked {
    /// Applied (and committed unless `--no-commit`), or dropped.
    Done,
    /// Stopped for the user.
    Stopped(PickStop),
}

/// Why a pick stopped.
#[derive(Debug)]
pub enum PickStop {
    /// The merge left conflicts (recorded in the index).
    Conflicts(MergeResult),
    /// The result is empty and empty commits are not allowed (`git
    /// commit` refused it).
    Empty,
    /// The commit was not made: a hook, the editor or the commit failed
    /// (reported).
    Failed,
}

/// A reason a pick does not start or cannot commit; the host reports it
/// and turns it into its error ([`PickHost::refuse`]).
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub enum Refusal<'a> {
    /// The index has unmerged paths.
    Unmerged {
        /// The command.
        action: Action,
    },
    /// The index differs from `HEAD` (without `--no-commit`).
    LocalChanges {
        /// The command.
        action: Action,
        /// The tree of `HEAD`.
        head_tree: ObjectId,
    },
    /// The cleaned-up message is empty (`Aborting commit due to empty
    /// commit message.`).
    EmptyMessage,
    /// `--cleanup` or `commit.cleanup` names no cleanup mode.
    InvalidCleanup {
        /// The mode.
        mode: &'a str,
    },
}

/// What a pick reports. The command line prints git's messages, the
/// library drops them.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub enum PickNote<'a> {
    /// `error: could not apply|revert <abbrev>... <subject>` and the
    /// advice after a conflict.
    Conflict {
        /// The command.
        action: Action,
        /// The commit, abbreviated.
        abbrev: &'a str,
        /// Its subject.
        subject: &'a str,
        /// `--no-commit`.
        no_commit: bool,
        /// [`PickFlags::help`].
        help: Option<&'a str>,
    },
    /// `--empty=drop`: the commit became empty and is dropped.
    Dropping {
        /// The commit.
        id: &'a ObjectId,
        /// Its subject.
        subject: &'a str,
    },
    /// A hook rejected the commit.
    HookFailed {
        /// The hook.
        hook: &'a str,
    },
}

/// The caller's side of a pick: see the module documentation.
pub trait PickHost {
    /// How a pick fails.
    type Error;

    /// The git directory.
    fn git_dir(&self) -> &Path;
    /// `core.sharedRepository` of the repository.
    fn shared(&self) -> rgit_fs::SharedRepository;
    /// The hash of the repository.
    fn hash(&self) -> HashKind;
    /// The word of the reflog entries of new commits
    /// (`GIT_REFLOG_ACTION`, by default the command).
    fn reflog_action(&self) -> &str;

    /// An error for a state file that could not be written.
    fn io_error(&self, path: &Path, error: std::io::Error) -> Self::Error;
    /// The pick fails with `error: <message>`.
    fn error(&self, message: String) -> Self::Error;
    /// The pick fails with `fatal: <message>`.
    fn fatal(&self, message: String) -> Self::Error;
    /// Reports `refusal` and returns the error the pick fails with.
    fn refuse(&mut self, refusal: Refusal<'_>) -> Self::Error;

    /// The repository handle for reading objects and the configuration.
    ///
    /// # Errors
    /// It cannot be opened.
    fn repo(&mut self) -> Result<&crate::Repo, Self::Error>;
    /// The commit `HEAD` points to.
    ///
    /// # Errors
    /// As the host decides.
    fn head(&mut self) -> Result<Option<ObjectId>, Self::Error>;
    /// The picked commit (its message in the commit encoding).
    ///
    /// # Errors
    /// It is not a commit.
    fn read_commit(&mut self, id: &ObjectId) -> Result<Commit, Self::Error>;
    /// The tree of a commit.
    ///
    /// # Errors
    /// It is not a commit.
    fn tree_of(&mut self, id: &ObjectId) -> Result<ObjectId, Self::Error>;
    /// The abbreviated name of `id`.
    ///
    /// # Errors
    /// As the host decides.
    fn abbrev(&mut self, id: &ObjectId) -> Result<String, Self::Error>;
    /// The comment string of commit messages.
    ///
    /// # Errors
    /// A bad configuration.
    fn comment(&mut self) -> Result<String, Self::Error>;
    /// The identity of `role`.
    ///
    /// # Errors
    /// No identity is configured.
    fn ident(&mut self, role: Role) -> Result<Signature, Self::Error>;
    /// The trailer configuration (`-x`, `-s`).
    ///
    /// # Errors
    /// A bad configuration.
    fn trailer_config(&mut self) -> Result<rgit_trailer::Config, Self::Error>;
    /// The dates of `--reference` (time zone, `now`).
    fn date_context(&self) -> rgit_date::DateContext;

    /// The index as it is now.
    ///
    /// # Errors
    /// It cannot be read.
    fn index(&mut self) -> Result<Index, Self::Error>;
    /// The index for the checks before a pick: for a later pick of a
    /// sequence the one the host holds from the previous step.
    ///
    /// # Errors
    /// It cannot be read.
    fn index_before(&mut self, later_pick: bool) -> Result<Index, Self::Error> {
        let _ = later_pick;
        self.index()
    }
    /// The tree of the index after the update to `result` (which it is
    /// unless something else was staged).
    ///
    /// # Errors
    /// The index cannot be read or the tree written.
    fn index_tree(&mut self, result: ObjectId) -> Result<ObjectId, Self::Error> {
        Ok(result)
    }
    /// Writes `index` (no unmerged paths) as a tree.
    ///
    /// # Errors
    /// The objects cannot be written.
    fn write_tree(&mut self, index: &Index) -> Result<ObjectId, Self::Error>;
    /// Whether the stage-0 entries of `index` are exactly `tree`.
    ///
    /// # Errors
    /// The tree cannot be read.
    fn index_matches(&mut self, index: &Index, tree: &ObjectId) -> Result<bool, Self::Error>;

    /// The three-way merge of a pick (`labels`: base, `HEAD`, the other
    /// side) with the strategy of `action`; `None` when the strategy
    /// failed (reported).
    ///
    /// # Errors
    /// The merge fails.
    fn merge_trees(
        &mut self,
        action: Action,
        base: &ObjectId,
        ours: &ObjectId,
        theirs: &ObjectId,
        labels: [&str; 3],
    ) -> Result<Option<MergeResult>, Self::Error>;
    /// Moves the index and the work tree from the tree `old` to `new`
    /// (keeping local changes, refusing to lose them), recording the
    /// conflicts of `result`.
    ///
    /// # Errors
    /// Local changes are in the way, or the index or work tree cannot be
    /// written.
    fn checkout(
        &mut self,
        old: ObjectId,
        new: ObjectId,
        result: Option<&MergeResult>,
    ) -> Result<(), Self::Error>;
    /// The messages of the merge, after the index and work tree were
    /// updated.
    ///
    /// # Errors
    /// As the host decides.
    fn merge_messages(&mut self, result: &MergeResult) -> Result<(), Self::Error> {
        let _ = result;
        Ok(())
    }
    /// Reports `note`.
    ///
    /// # Errors
    /// As the host decides.
    fn note(&mut self, note: PickNote<'_>) -> Result<(), Self::Error> {
        let _ = note;
        Ok(())
    }
    /// Records the conflicts with `rerere`.
    ///
    /// # Errors
    /// As the host decides.
    fn rerere(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
    /// `git commit -n` of `MERGE_MSG`: with `edit` the user edits the
    /// message, else a result that is empty without `allow_empty` is
    /// refused (and explained). `true` when the commit was made.
    ///
    /// # Errors
    /// It cannot run.
    fn finish_commit(&mut self, edit: bool, allow_empty: bool) -> Result<bool, Self::Error>;
    /// The `prepare-commit-msg` hook on the message; `None` when it
    /// failed.
    ///
    /// # Errors
    /// The hook cannot run.
    fn prepare_message(&mut self, message: Vec<u8>) -> Result<Option<Vec<u8>>, Self::Error> {
        Ok(Some(message))
    }
    /// The `encoding` header of new commits (`i18n.commitEncoding`).
    ///
    /// # Errors
    /// As the host decides.
    fn encoding(&mut self) -> Result<Option<Vec<u8>>, Self::Error> {
        Ok(crate::commit::commit_encoding(&self.repo()?.config))
    }
    /// Writes the commit `new` (signed if the pick signs) and moves
    /// `HEAD` from `head` to it with the reflog message `reflog`.
    ///
    /// # Errors
    /// The object or the reference cannot be written.
    fn record(
        &mut self,
        new: &rgit_commit::NewCommit<'_>,
        head: Option<ObjectId>,
        reflog: &str,
    ) -> Result<ObjectId, Self::Error>;
    /// Moves `HEAD` (its branch) from `old` to `new` (`--ff`).
    ///
    /// # Errors
    /// The update fails.
    fn move_head(
        &mut self,
        new: ObjectId,
        old: Option<ObjectId>,
        reflog: &str,
    ) -> Result<(), Self::Error>;
    /// After a new commit: the `post-commit` hook.
    ///
    /// # Errors
    /// As the host decides.
    fn post_commit(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
    /// The summary of the new commit `new` (`[<branch> <abbrev>]
    /// <subject>` and the diffstat against `head`).
    ///
    /// # Errors
    /// As the host decides.
    #[allow(clippy::too_many_arguments)]
    fn summary(
        &mut self,
        head: Option<ObjectId>,
        new: ObjectId,
        tree: ObjectId,
        author: &Signature,
        committer: &Signature,
        message: &[u8],
    ) -> Result<(), Self::Error> {
        let _ = (head, new, tree, author, committer, message);
        Ok(())
    }
}

fn lossy(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn write_state<H: PickHost>(host: &H, name: &str, data: &[u8]) -> Result<(), H::Error> {
    let path = host.git_dir().join(name);
    rgit_refs::write_root_ref_file(host.git_dir(), name, data, host.shared())
        .map_err(|e| host.io_error(&path, e))?;
    // A stopped pick or revert leaves `MERGE_MSG` with the shared
    // permissions (a stopped merge does not).
    if name == "MERGE_MSG" {
        host.shared()
            .apply(&path)
            .map_err(|e| host.io_error(&path, e))?;
    }
    Ok(())
}

fn remove_state<H: PickHost>(host: &H, name: &str) {
    let _ = rgit_refs::remove_root_ref_file(host.git_dir(), name);
}

/// Picks (cherry-pick) or reverts the commit `id` onto `HEAD`.
///
/// # Errors
/// The host's errors; a refusal ([`Refusal`]) before anything changed.
pub fn pick<H: PickHost>(
    host: &mut H,
    flags: &PickFlags<'_>,
    action: Action,
    id: &ObjectId,
) -> Result<Picked, H::Error> {
    let index = host.index_before(flags.later_pick)?;
    if index.has_conflicts() {
        return Err(host.refuse(Refusal::Unmerged { action }));
    }
    let head = host.head()?;
    let empty_tree = ObjectId::empty_tree(host.hash());
    let head_tree = match head {
        Some(h) => host.tree_of(&h)?,
        None => empty_tree,
    };
    // With --no-commit the index is "ours" (an empty index is the empty
    // tree, which is not written); otherwise it must match HEAD.
    let ours = if !flags.no_commit {
        head_tree
    } else if index.entries().is_empty() {
        empty_tree
    } else {
        host.write_tree(&index)?
    };
    let clean = flags.no_commit || host.index_matches(&index, &head_tree)?;
    drop(index);
    if !clean {
        return Err(host.refuse(Refusal::LocalChanges { action, head_tree }));
    }

    let commit = host.read_commit(id)?;
    let parents = commit.parents().unwrap_or_default();
    let abbrev = host.abbrev(id)?;
    let parent = if parents.len() > 1 {
        if flags.mainline == 0 {
            return Err(host.error(msg::merge_without_mainline(&id.to_hex())));
        }
        match parents.get(flags.mainline - 1) {
            Some(p) => Some(*p),
            None => return Err(host.error(msg::no_such_parent(&id.to_hex(), flags.mainline))),
        }
    } else if flags.mainline > 1 && flags.mainline > parents.len() {
        return Err(host.error(msg::no_such_parent(&id.to_hex(), flags.mainline)));
    } else {
        parents.first().copied()
    };

    // --ff: HEAD is the parent (or both are missing).
    if flags.allow_ff && action == Action::Pick && !flags.no_commit && parent == head {
        let tree = host.tree_of(id)?;
        host.checkout(head_tree, tree, None)?;
        // Logged under the command's name even with GIT_REFLOG_ACTION
        // set (observed).
        let what = msg::reflog(action.name(), msg::FAST_FORWARD);
        host.move_head(*id, head, &what)?;
        return Ok(Picked::Done);
    }

    let subject = lossy(subject_line(commit.message()));
    let label = format!("{abbrev} ({subject})");
    let commit_tree = commit.tree().map_err(|e| host.error(e.to_string()))?;
    let parent_tree = match parent {
        Some(p) => host.tree_of(&p)?,
        None => empty_tree,
    };
    let comment = host.comment()?;
    let parent_label = match parent {
        Some(_) => msg::parent_of(&label),
        None => msg::EMPTY_TREE_LABEL.to_owned(),
    };
    let (base, theirs, base_label, their_label, message) = match action {
        Action::Pick => (
            parent_tree,
            commit_tree,
            parent_label,
            label,
            pick_message(host, flags, id, &commit, &comment)?,
        ),
        Action::Revert => {
            let mainline = parent.filter(|_| parents.len() > 1);
            let m = revert_message(host, flags, id, &abbrev, &commit, mainline, &comment)?;
            (commit_tree, parent_tree, label, parent_label, m)
        }
    };
    let message = if flags.signoff {
        signoff(host, &message, &comment)?
    } else {
        message
    };

    let result = host.merge_trees(
        action,
        &base,
        &ours,
        &theirs,
        [&base_label, "HEAD", &their_label],
    )?;
    let Some(result) = result else {
        // The merge strategy failed to run.
        write_state(host, "MERGE_MSG", &message)?;
        return Err(host.error(match action {
            Action::Pick => msg::could_not_apply(&abbrev, &subject),
            Action::Revert => msg::could_not_revert(&abbrev, &subject),
        }));
    };
    if result.tree == empty_tree {
        let written = host
            .repo()?
            .odb()
            .write(rgit_object::ObjectKind::Tree, b"")
            .map_err(|e| e.to_string());
        if let Err(e) = written {
            return Err(host.fatal(e));
        }
    }
    // The index and work tree are updated before the messages appear.
    host.checkout(ours, result.tree, Some(&result))?;
    host.merge_messages(&result)?;
    let tree = if flags.later_pick && !flags.no_commit && result.clean {
        host.index_tree(result.tree)?
    } else {
        result.tree
    };
    // Only the built-in merge writes AUTO_MERGE.
    if action == Action::Revert || !flags.resolve {
        write_state(
            host,
            "AUTO_MERGE",
            format!("{}\n", result.tree.to_hex()).as_bytes(),
        )?;
    }

    let record_head = !flags.no_commit && flags.help.is_none();
    let cleanup = cleanup_mode(host, flags)?;
    let pseudo_head = format!("{}\n", id.to_hex());

    if !result.clean {
        let mut m = message;
        if cleanup == Cleanup::Scissors {
            m.push(b'\n');
            m.extend_from_slice(&crate::merge::session::scissors_block(&comment));
            m.extend_from_slice(comment.as_bytes());
        }
        let quote = host.repo()?.quote_path();
        m.extend_from_slice(&crate::merge::conflicts_block(
            &comment,
            result.conflicts.iter().map(|c| c.path.as_slice()),
            quote,
        ));
        write_state(host, "MERGE_MSG", &m)?;
        if record_head || (action == Action::Revert && flags.no_commit) {
            write_state(host, action.head_file(), pseudo_head.as_bytes())?;
        }
        host.note(PickNote::Conflict {
            action,
            abbrev: &abbrev,
            subject: &subject,
            no_commit: flags.no_commit,
            help: flags.help,
        })?;
        host.rerere()?;
        return Ok(Picked::Stopped(PickStop::Conflicts(result)));
    }

    if flags.no_commit {
        write_state(host, "MERGE_MSG", &message)?;
        if action == Action::Revert {
            write_state(host, action.head_file(), pseudo_head.as_bytes())?;
        }
        return Ok(Picked::Done);
    }

    // Empty results.
    let mut allow_empty = flags.allow_empty;
    let empty = tree == head_tree;
    if empty {
        let initially_empty = action == Action::Pick && commit_tree == parent_tree;
        if initially_empty {
            // Kept only with --allow-empty (or --empty=keep).
        } else if flags.drop_redundant {
            host.note(PickNote::Dropping {
                id,
                subject: &subject,
            })?;
            remove_state(host, "AUTO_MERGE");
            return Ok(Picked::Done);
        } else {
            allow_empty = flags.keep_redundant;
        }
    }

    if flags.edit || (empty && !allow_empty) {
        // `git commit` edits the message or explains why there is
        // nothing to commit.
        write_state(host, "MERGE_MSG", &message)?;
        // An empty revert is left to `git commit` without REVERT_HEAD
        // (observed with the git binary).
        if action == Action::Pick || flags.edit {
            write_state(host, action.head_file(), pseudo_head.as_bytes())?;
        }
        if host.finish_commit(flags.edit, allow_empty)? {
            return Ok(Picked::Done);
        }
        return Ok(Picked::Stopped(if empty && !allow_empty {
            PickStop::Empty
        } else {
            PickStop::Failed
        }));
    }

    write_state(host, "MERGE_MSG", &message)?;
    let author = match action {
        Action::Pick => match commit.author().and_then(|a| a.to_owned()) {
            Some(a) => a,
            None => return Err(host.error(msg::cannot_get_message(&id.to_hex()))),
        },
        Action::Revert => host.ident(Role::Author)?,
    };
    let committer = host.ident(Role::Committer)?;
    let message_was_empty = message.is_empty();
    let Some(edited) = host.prepare_message(message)? else {
        // The pick stays in progress (MERGE_MSG is written), for `git
        // commit` or `--skip`.
        write_state(host, action.head_file(), pseudo_head.as_bytes())?;
        host.note(PickNote::HookFailed {
            hook: "prepare-commit-msg",
        })?;
        return Ok(Picked::Stopped(PickStop::Failed));
    };
    let cleaned = cmsg::cleanup(&edited, cleanup.resolve(false), &comment);
    if cleaned.is_empty() && !message_was_empty && !flags.allow_empty_message {
        return Err(host.refuse(Refusal::EmptyMessage));
    }
    let parents: Vec<ObjectId> = head.into_iter().collect();
    let encoding = host.encoding()?;
    let new = rgit_commit::NewCommit {
        tree,
        parents: &parents,
        author: &author,
        committer: &committer,
        encoding: encoding.as_deref(),
        message: &cleaned,
    };
    let reflog = msg::reflog(host.reflog_action(), &lossy(cmsg::first_line(&cleaned)));
    let oid = host.record(&new, head, &reflog)?;
    host.post_commit()?;
    host.summary(head, oid, tree, &author, &committer, &cleaned)?;
    // A commit also ends a pick that stopped before.
    for f in ["MERGE_MSG", "CHERRY_PICK_HEAD", "REVERT_HEAD"] {
        remove_state(host, f);
    }
    Ok(Picked::Done)
}

/// The message of a cherry-picked commit, with `-x`.
fn pick_message<H: PickHost>(
    host: &mut H,
    flags: &PickFlags<'_>,
    id: &ObjectId,
    commit: &Commit,
    comment: &str,
) -> Result<Vec<u8>, H::Error> {
    let mut m = commit.message().to_vec();
    if flags.record_origin {
        if !m.is_empty() && !m.ends_with(b"\n") {
            m.push(b'\n');
        }
        if !has_conforming_footer(host, &m, comment)? {
            m.push(b'\n');
        }
        m.extend_from_slice(msg::cherry_picked_from(&id.to_hex()).as_bytes());
        m.push(b'\n');
    }
    Ok(m)
}

/// `Revert "<subject>"` (or `Reapply` for a revert of a revert) and the
/// reference to the reverted commit (and the mainline parent of a
/// merge).
fn revert_message<H: PickHost>(
    host: &mut H,
    flags: &PickFlags<'_>,
    id: &ObjectId,
    abbrev: &str,
    commit: &Commit,
    mainline_parent: Option<ObjectId>,
    comment: &str,
) -> Result<Vec<u8>, H::Error> {
    let mut m = Vec::new();
    if flags.reference {
        m.extend_from_slice(comment.as_bytes());
        m.extend_from_slice(msg::SAY_WHY.as_bytes());
    } else {
        m = super::revert_title(commit.message());
    }
    m.extend_from_slice(b"\n\n");
    let dates = flags.reference.then(|| host.date_context());
    let name = match &dates {
        Some(d) => reference_name(abbrev, commit, d),
        None => id.to_hex(),
    };
    let pname = match (mainline_parent, &dates) {
        (Some(p), Some(d)) => Some(match host.repo()?.read_object(&p) {
            Some(Object::Commit(pc)) => {
                let a = host.abbrev(&p)?;
                reference_name(&a, &pc, d)
            }
            _ => p.to_hex(),
        }),
        (Some(p), None) => Some(p.to_hex()),
        (None, _) => None,
    };
    m.extend_from_slice(&super::revert_body(&name, pname.as_deref()));
    Ok(m)
}

/// The `reference` pretty format of a commit: `<abbrev> (<subject>,
/// <short date>)`.
///
/// ```
/// let commit = rgit_object::Commit::parse(
///     rgit_hash::HashKind::Sha1,
///     b"tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904\n\
///       author A <a@x> 1700000000 +0100\n\
///       committer A <a@x> 1700000000 +0100\n\nfix it\n",
/// )
/// .unwrap();
/// let name = rgit_porcelain::sequencer::pick::reference_name(
///     "1234567",
///     &commit,
///     &rgit_date::DateContext::utc(0),
/// );
/// assert_eq!(name, "1234567 (fix it, 2023-11-14)");
/// ```
#[must_use]
pub fn reference_name(abbrev: &str, commit: &Commit, dates: &rgit_date::DateContext) -> String {
    let subject = lossy(&cmsg::subject(commit.message()));
    let date = commit
        .author()
        .and_then(|a| a.to_owned())
        .map(|a| {
            let mins = a.time.offset_minutes.abs();
            let mut tz = mins / 60 * 100 + mins % 60;
            if a.time.negative || a.time.offset_minutes < 0 {
                tz = -tz;
            }
            rgit_date::show_date(
                a.time.seconds.max(0) as u64,
                tz,
                &rgit_date::DateMode::new(rgit_date::DateStyle::Short),
                dates,
            )
            .unwrap_or_default()
        })
        .unwrap_or_default();
    format!("{abbrev} ({subject}, {date})")
}

/// Whether the message ends with a trailer block (`-x` then adds its line
/// without an empty line before it).
fn has_conforming_footer<H: PickHost>(
    host: &mut H,
    message: &[u8],
    comment: &str,
) -> Result<bool, H::Error> {
    let conf = host.trailer_config()?;
    let end = rgit_trailer::message_end(message, comment.as_bytes());
    let info = rgit_trailer::parse(
        &message[..end],
        &conf,
        &rgit_trailer::ParseOptions {
            comment: comment.as_bytes(),
            divider: false,
        },
    );
    Ok(info.found)
}

/// `message` with the committer's `Signed-off-by` trailer (`--signoff`).
fn signoff<H: PickHost>(host: &mut H, message: &[u8], comment: &str) -> Result<Vec<u8>, H::Error> {
    let committer = host.ident(Role::Committer)?;
    let line = crate::commit::signoff_line(&committer);
    let conf = host.trailer_config()?;
    Ok(rgit_trailer::append_signoff(
        message,
        &line,
        &conf,
        comment.as_bytes(),
    ))
}

/// `--cleanup`, else `commit.cleanup`, else verbatim (whitespace with
/// `-x`).
fn cleanup_mode<H: PickHost>(host: &mut H, flags: &PickFlags<'_>) -> Result<Cleanup, H::Error> {
    let configured;
    let name = match flags.cleanup {
        Some(c) => Some(c),
        None => {
            configured = host
                .repo()?
                .config
                .get("commit.cleanup")
                .and_then(|e| e.value.as_ref())
                .map(|v| lossy(v));
            configured.as_deref()
        }
    };
    match name {
        Some(m) => match Cleanup::parse(m) {
            Some(c) => Ok(c),
            None => Err(host.refuse(Refusal::InvalidCleanup { mode: m })),
        },
        None if flags.record_origin => Ok(Cleanup::Whitespace),
        None => Ok(Cleanup::Verbatim),
    }
}
