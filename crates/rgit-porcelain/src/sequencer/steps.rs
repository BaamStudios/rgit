// SPDX-License-Identifier: MIT
//! The commands of a rebase todo list (#731), shared by the command line
//! and the library: `pick`, `reword`, `edit`, `squash` and `fixup` with
//! the message of the chain (`# This is a combination of N commits`,
//! `fixup -C`/`-c`), `exec`, `break`, `label`, `reset`, `merge [-C|-c]`
//! and `update-ref`, and the state files they leave below
//! `.git/rebase-merge` (`message`, `author-script`, `stopped-sha`,
//! `amend`, `current-fixups`, `message-squash`, `rewritten-list`, ...).
//!
//! [`step`] runs one command. What depends on the caller is behind
//! [`StepHost`]: merging (strategies), updating the index and the work
//! tree, writing references, the hooks, signing, the editor (or the
//! library's message callback), running `exec` commands and reporting
//! ([`Note`]). The host is a generic parameter (no dynamic dispatch); its
//! methods are called a few times per command.

use std::io::Write as _;
use std::path::Path;

use rgit_hash::{HashKind, ObjectId};
use rgit_ident::ident::Role;
use rgit_merge::MergeResult;
use rgit_object::{Commit, Object, Signature};

use super::todo::{Cmd, Item, Todo};
use super::{author_script, subject_line, write_state};
use crate::messages::sequencer as msg;

/// `rebase-merge/current-fixups`: the `squash`/`fixup` chain so far.
pub const CURRENT_FIXUPS: &str = "current-fixups";
/// `rebase-merge/message-squash`: the message of the chain.
pub const MESSAGE_SQUASH: &str = "message-squash";
/// `rebase-merge/message-squash-first`: the message the chain melds into.
pub const SQUASH_FIRST: &str = "message-squash-first";
/// `rebase-merge/rewritten-pending`: commits waiting for the end of a
/// chain to be listed as rewritten.
pub const REWRITTEN_PENDING: &str = "rewritten-pending";

/// What happens to commits that become empty (`--empty`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Empty {
    /// Leave them out (the default).
    #[default]
    Drop,
    /// Commit them empty.
    Keep,
    /// Stop for the user.
    Stop,
}

/// The settings of the rebase in progress the commands follow.
#[derive(Debug, Clone, Copy, Default)]
pub struct Flags {
    /// `--force-rebase`: replay commits that would fit as they are.
    pub force: bool,
    /// `--signoff`.
    pub signoff: bool,
    /// `--reset-author-date`.
    pub ignore_date: bool,
    /// `--committer-date-is-author-date`.
    pub cdate_is_adate: bool,
    /// `--empty`.
    pub empty: Empty,
    /// `--quiet` (no `Executing: ...`).
    pub quiet: bool,
    /// `--reschedule-failed-exec`.
    pub reschedule_failed_exec: bool,
    /// The empty root commit of `--root` (`squash-onto`).
    pub squash_onto: Option<ObjectId>,
}

/// The options of a rebase that its commands follow, as the state files
/// of `.git/rebase-merge` record them for `--continue`: `signoff`,
/// `cdate_is_adate`, `ignore_date`, `drop_redundant_commits` or
/// `keep_redundant_commits` (neither: `--empty=stop`), `gpg_sign_opt`,
/// `trailer`, `allow_rerere_autoupdate` and
/// `[no-]reschedule-failed-exec`. The command line and the library write
/// and read them the same way, so either can go on with a rebase the
/// other started.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    /// `--signoff`.
    pub signoff: bool,
    /// `--committer-date-is-author-date`.
    pub cdate_is_adate: bool,
    /// `--reset-author-date` (`--ignore-date`).
    pub ignore_date: bool,
    /// `--empty`.
    pub empty: Empty,
    /// `-S[<keyid>]` as given (`gpg_sign_opt`): sign the new commits.
    pub gpg_sign: Option<String>,
    /// `--trailer <trailer>`s, in order.
    pub trailers: Vec<String>,
    /// `--[no-]rerere-autoupdate` (`None`: `rerere.autoUpdate`).
    pub rerere: Option<bool>,
    /// `--reschedule-failed-exec`.
    pub reschedule_failed_exec: bool,
}

impl Settings {
    /// Whether the options make the rebase replay commits that would fit
    /// as they are (no fast-forward, no "up to date"): `--signoff`,
    /// `--trailer` and the date options, as git's `--force-rebase`.
    pub fn forces(&self) -> bool {
        self.signoff || self.cdate_is_adate || self.ignore_date || !self.trailers.is_empty()
    }

    /// Writes the state files of the options into `dir`.
    ///
    /// # Errors
    /// A file cannot be written.
    pub fn write(&self, dir: &Path) -> std::io::Result<()> {
        let f = |name: &str| dir.join(name);
        if self.signoff {
            std::fs::write(f("signoff"), "--signoff\n")?;
        }
        if self.cdate_is_adate {
            std::fs::write(f("cdate_is_adate"), "")?;
        }
        if self.ignore_date {
            std::fs::write(f("ignore_date"), "")?;
        }
        match self.empty {
            Empty::Drop => std::fs::write(f("drop_redundant_commits"), "")?,
            Empty::Keep => std::fs::write(f("keep_redundant_commits"), "")?,
            Empty::Stop => {}
        }
        if let Some(sign) = &self.gpg_sign {
            std::fs::write(f("gpg_sign_opt"), format!("{sign}\n"))?;
        }
        if !self.trailers.is_empty() {
            let lines: String = self.trailers.iter().map(|t| format!("{t}\n")).collect();
            std::fs::write(f("trailer"), lines)?;
        }
        if let Some(r) = self.rerere {
            let opt = if r {
                "--rerere-autoupdate"
            } else {
                "--no-rerere-autoupdate"
            };
            std::fs::write(f("allow_rerere_autoupdate"), format!("{opt}\n"))?;
        }
        if self.reschedule_failed_exec {
            std::fs::write(f("reschedule-failed-exec"), "")?;
        } else {
            std::fs::write(f("no-reschedule-failed-exec"), "")?;
        }
        Ok(())
    }

    /// Reads the options from the state files in `dir`.
    pub fn read(dir: &Path) -> Settings {
        let exists = |name: &str| dir.join(name).exists();
        let read = |name: &str| {
            std::fs::read(dir.join(name))
                .ok()
                .map(|d| String::from_utf8_lossy(&d).into_owned())
        };
        Settings {
            signoff: exists("signoff"),
            cdate_is_adate: exists("cdate_is_adate"),
            ignore_date: exists("ignore_date"),
            empty: if exists("keep_redundant_commits") {
                Empty::Keep
            } else if exists("drop_redundant_commits") {
                Empty::Drop
            } else {
                Empty::Stop
            },
            gpg_sign: read("gpg_sign_opt").map(|s| s.trim_end_matches('\n').to_owned()),
            trailers: read("trailer")
                .map(|s| s.lines().map(str::to_owned).collect())
                .unwrap_or_default(),
            rerere: match read("allow_rerere_autoupdate").as_deref().map(str::trim) {
                Some("--rerere-autoupdate") => Some(true),
                Some("--no-rerere-autoupdate") => Some(false),
                _ => None,
            },
            reschedule_failed_exec: exists("reschedule-failed-exec"),
        }
    }
}

/// `--trailer`: `message` with `trailers` added as `interpret-trailers
/// --trailer` adds them, following `trailer.*` (`conf`); what goes wrong
/// on the way is reported to `on_error`.
pub fn add_trailers(
    message: &[u8],
    trailers: &[String],
    conf: &rgit_trailer::Config,
    comment: &str,
    on_error: &mut dyn FnMut(&str),
) -> Vec<u8> {
    if trailers.is_empty() {
        return message.to_vec();
    }
    let opts = rgit_trailer::Options {
        comment: comment.as_bytes().into(),
        ..rgit_trailer::Options::default()
    };
    let args: Vec<rgit_trailer::NewTrailer> = trailers
        .iter()
        .map(|t| rgit_trailer::NewTrailer::new(t.as_bytes()))
        .collect();
    rgit_trailer::process(message, conf, &opts, &args, on_error).to_vec()
}

/// The current time with the local offset, as `--reset-author-date`
/// takes it: the clock, not `GIT_AUTHOR_DATE` or `GIT_COMMITTER_DATE`,
/// as with git.
pub fn now() -> rgit_object::Time {
    let (secs, tz) = rgit_ident::ident::now();
    let minutes = tz / 100 * 60 + tz % 100;
    rgit_object::Time::new(secs as i64, minutes)
}

/// The key of a `-S[<keyid>]` option (`gpg_sign_opt`): `None` for the
/// default key (`-S`), `Some(key)` for `-S<keyid>`; `None` as well for
/// anything else.
pub fn sign_key(opt: &str) -> Option<&str> {
    opt.strip_prefix("-S").filter(|k| !k.is_empty())
}

/// The arguments of the `pre-rebase` hook: the upstream as given (else
/// `--root` for a rebase of the root, else the configured upstream
/// `upstream_name`), then the branch to rebase when one was given.
pub fn pre_rebase_args(
    upstream: Option<&str>,
    root: bool,
    upstream_name: Option<&str>,
    branch: Option<&str>,
) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(u) = upstream {
        args.push(u.to_owned());
    } else if root {
        args.push("--root".to_owned());
    } else if let Some(u) = upstream_name {
        args.push(u.to_owned());
    }
    if let Some(b) = branch {
        args.push(b.to_owned());
    }
    args
}

/// How a command ended.
#[derive(Debug)]
pub enum Step {
    /// Done: go on.
    Done,
    /// The rebase stops.
    Stop(Stop),
    /// The command could not run (local changes in the way, a label that
    /// does not resolve): it goes back to the front of the todo list.
    Rescheduled,
}

/// Why the rebase stopped.
#[derive(Debug)]
pub enum Stop {
    /// Applying `commit` left conflicts (for a new `merge` without
    /// `-C`/`-c`, `commit` is `None`).
    Conflicts {
        /// The commit being applied.
        commit: Option<ObjectId>,
        /// The merge.
        result: MergeResult,
    },
    /// `edit`: the commit was applied, amend it.
    Edit {
        /// The original commit.
        commit: ObjectId,
    },
    /// `break`.
    Break,
    /// An `exec` command failed or left changes behind.
    Exec {
        /// The command.
        command: String,
    },
    /// Something else stopped the command (a commit that would be empty,
    /// a failed hook, editor or signature, a failed merge): the reason
    /// was reported.
    Failed {
        /// The commit being applied, if any.
        commit: Option<ObjectId>,
    },
}

impl Stop {
    /// The exit code of `git rebase` for this stop: 0 for `edit` and
    /// `break`, 1 otherwise.
    #[must_use]
    pub fn exit_code(&self) -> i32 {
        match self {
            Stop::Edit { .. } | Stop::Break => 0,
            _ => 1,
        }
    }
}

/// What a command reports. The command line prints git's messages, the
/// library drops them.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub enum Note<'a> {
    /// `break`: `Stopped at <abbrev> (<subject>)`.
    StoppedAt {
        /// `HEAD`, abbreviated.
        abbrev: &'a str,
        /// Its subject.
        subject: &'a str,
    },
    /// `edit`: `Stopped at <abbrev>...  <rest>`.
    StoppedAtEdit {
        /// The commit, abbreviated.
        abbrev: &'a str,
        /// The rest of the todo line.
        rest: &'a str,
    },
    /// How to amend the commit and go on.
    EditAdvice,
    /// `error: could not apply <abbrev>... <subject>` and the conflict
    /// advice.
    Conflict {
        /// The commit, abbreviated.
        abbrev: &'a str,
        /// Its subject.
        subject: &'a str,
    },
    /// `Could not apply <label>... <rest>`.
    CouldNotApply {
        /// The commit (abbreviated) or label.
        label: &'a str,
        /// The rest of the todo line.
        rest: &'a str,
    },
    /// A commit that became empty is dropped.
    Dropping {
        /// The commit.
        id: &'a ObjectId,
        /// Its subject.
        subject: &'a str,
    },
    /// `exec`: the command starts.
    Executing {
        /// The command.
        command: &'a str,
    },
    /// `exec`: the command failed.
    ExecFailed {
        /// The command.
        command: &'a str,
    },
    /// `exec` (`--reschedule-failed-exec`): the command goes back on the
    /// list.
    Rescheduled {
        /// The todo line.
        line: &'a str,
    },
    /// `exec`: the command left changes behind.
    ExecLeftChanges {
        /// The command.
        command: &'a str,
        /// There are unstaged changes (else staged ones).
        unstaged: bool,
    },
    /// `label` with a name that is not a valid ref name.
    InvalidLabel {
        /// The name.
        name: &'a str,
    },
    /// `reset`/`merge` with a label or revision that does not resolve.
    CouldNotResolve {
        /// The name.
        name: &'a str,
    },
    /// `merge` with a label that does not resolve (after
    /// [`Note::CouldNotResolve`]).
    UnableToParse {
        /// The name.
        name: &'a str,
    },
}

/// A commit the editor (the library: the message callback) finishes.
/// Each is `git commit` with the options noted, run with
/// `GIT_REFLOG_ACTION="<action> (<what>)"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditCommit<'a> {
    /// `reword`: `--amend --allow-empty -e` (hooks run).
    Reword,
    /// `--empty=stop`: `-n --no-edit` with `MERGE_MSG` (refuses an empty
    /// commit and says so; its output goes to standard error).
    StopEmpty,
    /// A meld that leaves the commit empty: `--amend -n --cleanup=strip
    /// -F message-squash` (refused unless a hook changed the index).
    MeldEmpty {
        /// `squash` or `fixup`.
        what: &'a str,
        /// Its output goes to standard error.
        to_stderr: bool,
    },
    /// The end of a chain: `--amend --allow-empty -n` with `-e` (`edit`)
    /// or `--cleanup=strip`, `-F message-squash`.
    Meld {
        /// `squash`, `fixup`, `continue` or `skip`.
        what: &'a str,
        /// The user edits the message.
        edit: bool,
        /// Its output goes to standard error.
        to_stderr: bool,
    },
    /// `merge -c` or a new merge: `--amend --allow-empty -n -e`.
    Merge,
}

/// The caller's side of the commands of a rebase: see the module
/// documentation.
pub trait StepHost {
    /// How a command fails.
    type Error;

    /// `.git/rebase-merge`.
    fn dir(&self) -> &Path;
    /// The git directory.
    fn git_dir(&self) -> &Path;
    /// `core.sharedRepository` of the repository.
    fn shared(&self) -> rgit_fs::SharedRepository;
    /// The hash of the repository.
    fn hash(&self) -> HashKind;
    /// The settings of the rebase.
    fn flags(&self) -> Flags;
    /// `GIT_REFLOG_ACTION`, by default `rebase`.
    fn action(&self) -> &str;
    /// `-s <strategy>`.
    fn strategy(&self) -> Option<&str>;
    /// Records the empty root commit of `[new root]`.
    fn set_squash_onto(&mut self, id: ObjectId);

    /// An error for a state file that could not be written.
    fn io_error(&self, path: &Path, error: std::io::Error) -> Self::Error;
    /// A command fails with `error: <message>`.
    fn error(&self, message: String) -> Self::Error;
    /// The rebase fails with `fatal: <message>`.
    fn fatal(&self, message: String) -> Self::Error;

    /// The repository handle for reading objects, references and the
    /// configuration.
    ///
    /// # Errors
    /// It cannot be opened.
    fn repo(&mut self) -> Result<&crate::Repo, Self::Error>;
    /// The commit `HEAD` points to.
    ///
    /// # Errors
    /// As the host decides.
    fn head(&mut self) -> Result<Option<ObjectId>, Self::Error>;
    /// A commit whose message is reused (in the commit encoding).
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
    /// The current time (`--reset-author-date`).
    fn now(&mut self) -> rgit_object::Time;
    /// The commit a revision names (`reset`/`merge` with something that
    /// is not a label); a name of something else is reported.
    ///
    /// # Errors
    /// As the host decides.
    fn resolve(&mut self, name: &str) -> Result<Option<ObjectId>, Self::Error>;
    /// Whether `a` is an ancestor of `b`.
    ///
    /// # Errors
    /// The history cannot be read.
    fn is_ancestor(&mut self, a: &ObjectId, b: &ObjectId) -> Result<bool, Self::Error>;
    /// The empty root commit `[new root]` stands for.
    ///
    /// # Errors
    /// It cannot be written.
    fn new_root(&mut self) -> Result<ObjectId, Self::Error>;

    /// Moves the index and the work tree from the tree `old` to `new`
    /// (keeping local changes), recording the conflicts of `result`;
    /// `false` when local changes are in the way (reported).
    ///
    /// # Errors
    /// The index or work tree cannot be written.
    fn checkout(
        &mut self,
        old: ObjectId,
        new: ObjectId,
        result: Option<&MergeResult>,
    ) -> Result<bool, Self::Error>;
    /// Moves `HEAD` (its branch) from `old` to `new`.
    ///
    /// # Errors
    /// The update fails.
    fn move_head(
        &mut self,
        new: ObjectId,
        old: Option<ObjectId>,
        reflog: &str,
    ) -> Result<(), Self::Error>;
    /// Detaches `HEAD` at `new`.
    ///
    /// # Errors
    /// The update fails.
    fn detach_head(&mut self, new: ObjectId, reflog: &str) -> Result<(), Self::Error>;
    /// Sets the reference `name` from `old` to `new`.
    ///
    /// # Errors
    /// The update fails.
    fn set_ref(
        &mut self,
        name: &str,
        new: ObjectId,
        old: Option<ObjectId>,
        reflog: &str,
    ) -> Result<(), Self::Error>;

    /// A pick with a strategy the host runs itself (a `git-merge-<name>`
    /// program): `None` to use [`StepHost::merge_trees`], `Some(None)`
    /// when the strategy failed (reported; the pick is rescheduled),
    /// `Some(Some(result))` with the index and work tree updated.
    ///
    /// # Errors
    /// The strategy cannot run.
    fn custom_pick(
        &mut self,
        parent: Option<ObjectId>,
        id: &ObjectId,
        head_tree: ObjectId,
        label: &str,
    ) -> Result<Option<Option<MergeResult>>, Self::Error> {
        let _ = (parent, id, head_tree, label);
        Ok(None)
    }
    /// The three-way merge of a pick: `labels` are those of the base,
    /// `HEAD` and the commit.
    ///
    /// # Errors
    /// The merge fails.
    fn merge_trees(
        &mut self,
        base: &ObjectId,
        ours: &ObjectId,
        theirs: &ObjectId,
        labels: [&str; 3],
    ) -> Result<MergeResult, Self::Error>;
    /// The merge of the commit `target` (named `name`) into `head` for a
    /// todo `merge` (strategy `ort`).
    ///
    /// # Errors
    /// The merge fails.
    fn merge_commits(
        &mut self,
        head: &ObjectId,
        target: &ObjectId,
        name: &str,
    ) -> Result<MergeResult, Self::Error>;
    /// The messages of a merge (shown when `show`), after the index and
    /// work tree were updated.
    ///
    /// # Errors
    /// As the host decides.
    fn merge_messages(&mut self, result: &MergeResult, show: bool) -> Result<(), Self::Error> {
        let _ = (result, show);
        Ok(())
    }
    /// A todo `merge` of several heads (octopus) or with a strategy other
    /// than `ort`/`recursive`: `git merge --no-ff -F rebase-merge/message`
    /// of `targets` as `author`, with `strategy`; `edit` lets the user
    /// edit the message. `true` when it committed; after a failure
    /// `MERGE_HEAD` tells conflicts from a merge that did not start.
    ///
    /// # Errors
    /// The merge cannot run.
    fn merge_heads(
        &mut self,
        targets: &[ObjectId],
        strategy: &str,
        author: &Signature,
        edit: bool,
    ) -> Result<bool, Self::Error>;

    /// The `prepare-commit-msg` hook on the message of a new commit.
    ///
    /// # Errors
    /// The hook failed (reported).
    fn prepare_message(&mut self, message: Vec<u8>, comment: &str) -> Result<Vec<u8>, Self::Error> {
        let _ = comment;
        Ok(message)
    }
    /// Signs `commit` (made by `committer`) if the rebase signs: `false`
    /// when signing failed (reported).
    ///
    /// # Errors
    /// A bad signing configuration.
    fn sign(&mut self, commit: &mut Commit, committer: &Signature) -> Result<bool, Self::Error> {
        let _ = (commit, committer);
        Ok(true)
    }
    /// Writes `commit` and moves `HEAD` from `head` to it
    /// ([`crate::commit::record_head`]).
    ///
    /// # Errors
    /// The object or the reference cannot be written.
    fn record(
        &mut self,
        commit: Commit,
        head: Option<ObjectId>,
        reflog: String,
    ) -> Result<ObjectId, Self::Error>;
    /// After a new commit: the `post-commit` hook.
    ///
    /// # Errors
    /// As the host decides.
    fn post_commit(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
    /// After a meld amended `old` as `new`: the `post-rewrite` hook.
    ///
    /// # Errors
    /// As the host decides.
    fn post_rewrite_amend(&mut self, old: &ObjectId, new: &ObjectId) -> Result<(), Self::Error> {
        let _ = (old, new);
        Ok(())
    }
    /// A commit the editor finishes ([`EditCommit`]); 0 when it was
    /// made, else the exit code of `git commit`.
    ///
    /// # Errors
    /// It cannot run.
    fn edit_commit(&mut self, edit: EditCommit<'_>) -> Result<i32, Self::Error>;
    /// `--signoff`: `message` with the committer's `Signed-off-by`.
    ///
    /// # Errors
    /// A bad configuration.
    fn signoff(&mut self, message: &[u8], comment: &str) -> Result<Vec<u8>, Self::Error>;
    /// `--trailer`: `message` with the trailers of the rebase.
    ///
    /// # Errors
    /// A bad configuration.
    fn add_trailers(&mut self, message: Vec<u8>, comment: &str) -> Result<Vec<u8>, Self::Error> {
        let _ = comment;
        Ok(message)
    }
    /// Writes `rebase-merge/patch` for a stop at `id` (the diff from
    /// `parent`, a commit or the empty tree).
    ///
    /// # Errors
    /// As the host decides.
    fn write_patch(&mut self, parent: &ObjectId, id: &ObjectId) -> Result<(), Self::Error> {
        let _ = (parent, id);
        Ok(())
    }
    /// Records the conflicts with `rerere`.
    ///
    /// # Errors
    /// As the host decides.
    fn rerere(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
    /// Runs the command of an `exec` in the work tree: `true` when it
    /// succeeded (a failure to start it is reported).
    ///
    /// # Errors
    /// The host does not run commands.
    fn exec(&mut self, command: &str) -> Result<bool, Self::Error>;
    /// Whether the work tree has unstaged changes and the index staged
    /// ones (after `exec`).
    ///
    /// # Errors
    /// The index cannot be read.
    fn local_changes(&mut self) -> Result<(bool, bool), Self::Error>;
    /// Reports `note`.
    ///
    /// # Errors
    /// As the host decides.
    fn note(&mut self, note: Note<'_>) -> Result<(), Self::Error> {
        let _ = note;
        Ok(())
    }
}

fn lossy(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn write<H: StepHost>(host: &H, path: &Path, data: impl AsRef<[u8]>) -> Result<(), H::Error> {
    write_state(path, data).map_err(|e| host.io_error(path, e))?;
    // git gives these state files (and only these) the shared permissions.
    let adjusted = matches!(
        path.file_name().and_then(|n| n.to_str()),
        Some(
            "MERGE_MSG"
                | "message"
                | "author-script"
                | "stopped-sha"
                | "git-rebase-todo"
                | "git-rebase-todo.backup"
        )
    );
    if adjusted {
        host.shared()
            .apply(path)
            .map_err(|e| host.io_error(path, e))?;
    }
    Ok(())
}

fn write_root_ref<H: StepHost>(host: &H, name: &str, data: &[u8]) -> Result<(), H::Error> {
    rgit_refs::write_root_ref_file(host.git_dir(), name, data, host.shared())
        .map_err(|e| host.io_error(&host.git_dir().join(name), e))
}

/// Removes the root reference (or file) `name` of the git directory.
pub fn remove_git_file<H: StepHost>(host: &H, name: &str) {
    let _ = rgit_refs::remove_root_ref_file(host.git_dir(), name);
}

fn require_head<H: StepHost>(host: &mut H) -> Result<ObjectId, H::Error> {
    match host.head()? {
        Some(h) => Ok(h),
        None => Err(host.error(msg::could_not_read("HEAD"))),
    }
}

/// The subject of the commit `id` as stored (lossy).
fn subject_of<H: StepHost>(host: &mut H, id: &ObjectId) -> Result<String, H::Error> {
    Ok(match host.repo()?.read_object(id) {
        Some(Object::Commit(c)) => lossy(subject_line(c.message())),
        _ => String::new(),
    })
}

fn parse_oid(hash: HashKind, text: &str) -> Option<ObjectId> {
    ObjectId::from_hex(hash, text.trim().as_bytes()).ok()
}

fn read_text(path: &Path) -> String {
    super::engine::read_state_text(path).unwrap_or_default()
}

/// Runs one command of the todo list (`todo` holds the rest).
///
/// # Errors
/// The host's errors.
pub fn step<H: StepHost>(host: &mut H, item: &Item, todo: &mut Todo) -> Result<Step, H::Error> {
    // Every command starts without the stop of the one before (git
    // removes REBASE_HEAD even for `break` and `drop`).
    for f in ["AUTO_MERGE", "REBASE_HEAD"] {
        remove_git_file(host, f);
    }
    match item.cmd {
        Cmd::Pick | Cmd::Reword | Cmd::Edit => pick(host, item, todo),
        Cmd::Squash | Cmd::Fixup => meld(host, item, todo),
        Cmd::Exec => exec(host, item, todo),
        Cmd::Break => {
            if let Some(h) = host.head()? {
                let subject = subject_of(host, &h)?;
                let abbrev = host.abbrev(&h)?;
                host.note(Note::StoppedAt {
                    abbrev: &abbrev,
                    subject: &subject,
                })?;
            }
            Ok(Step::Stop(Stop::Break))
        }
        Cmd::Drop | Cmd::Noop => Ok(Step::Done),
        Cmd::Label => label(host, item),
        Cmd::Reset => reset(host, item),
        Cmd::Merge => merge(host, item, todo),
        Cmd::UpdateRef => {
            let head = match host.head()? {
                Some(h) => h,
                None => return Err(host.fatal(msg::could_not_read("HEAD"))),
            };
            let (dir, hash) = (host.dir().to_path_buf(), host.hash());
            let repo = host.repo()?;
            let r =
                super::update_refs::record(&dir, hash, &item.arg, head, |n| repo.refs.resolve(n));
            r.map_err(|e| host.io_error(&dir.join(super::update_refs::FILE), e))?;
            Ok(Step::Done)
        }
    }
}

/// The author of the replayed commit (`--reset-author-date`: now).
fn author_of<H: StepHost>(
    host: &mut H,
    commit: &Commit,
    id: &ObjectId,
    reset_date: bool,
) -> Result<Signature, H::Error> {
    let Some(mut author) = commit.author().and_then(|a| a.to_owned()) else {
        return Err(host.error(msg::cannot_get_message(&id.to_hex())));
    };
    if reset_date {
        author.time = host.now();
    }
    Ok(author)
}

/// Applies the change of `id` onto `HEAD` (a cherry-pick without the
/// commit): `None` when the work tree could not be updated.
fn apply<H: StepHost>(
    host: &mut H,
    id: &ObjectId,
    commit: &Commit,
    head_tree: ObjectId,
) -> Result<Option<MergeResult>, H::Error> {
    let parent = commit.parents().unwrap_or_default().first().copied();
    let empty_tree = ObjectId::empty_tree(host.hash());
    let abbrev = host.abbrev(id)?;
    let subject = lossy(subject_line(commit.message()));
    let label = format!("{abbrev} ({subject})");
    let commit_tree = match commit.tree() {
        Ok(t) => t,
        Err(e) => return Err(host.error(e.to_string())),
    };
    let parent_tree = match parent {
        Some(p) => host.tree_of(&p)?,
        None => empty_tree,
    };
    let parent_label = match parent {
        Some(_) => msg::parent_of(&label),
        None => msg::EMPTY_TREE_LABEL.to_owned(),
    };
    if let Some(result) = host.custom_pick(parent, id, head_tree, &label)? {
        return Ok(result);
    }
    let result = host.merge_trees(
        &parent_tree,
        &head_tree,
        &commit_tree,
        [&parent_label, "HEAD", &label],
    )?;
    let Some(result) = land(host, head_tree, result)? else {
        return Ok(None);
    };
    // A clean pick is silent (as in git).
    host.merge_messages(&result, !result.clean)?;
    write_auto_merge(host, &result)?;
    Ok(Some(result))
}

/// Writes the merged tree when it is the empty tree and moves the index
/// and work tree from `head_tree` to it: `None` when local changes are in
/// the way.
fn land<H: StepHost>(
    host: &mut H,
    head_tree: ObjectId,
    result: MergeResult,
) -> Result<Option<MergeResult>, H::Error> {
    if result.tree == ObjectId::empty_tree(host.hash()) {
        let written = host
            .repo()?
            .odb()
            .write(rgit_object::ObjectKind::Tree, b"")
            .map_err(|e| e.to_string());
        if let Err(e) = written {
            return Err(host.fatal(e));
        }
    }
    if !host.checkout(head_tree, result.tree, Some(&result))? {
        return Ok(None);
    }
    Ok(Some(result))
}

fn write_auto_merge<H: StepHost>(host: &H, result: &MergeResult) -> Result<(), H::Error> {
    write_root_ref(
        host,
        "AUTO_MERGE",
        format!("{}\n", result.tree.to_hex()).as_bytes(),
    )
}

/// Records a stop at `id`: the message, author, patch and `REBASE_HEAD`
/// (and `CHERRY_PICK_HEAD` for an `empty` result).
///
/// # Errors
/// The state files cannot be written.
pub fn write_stopped<H: StepHost>(
    host: &mut H,
    id: &ObjectId,
    message: &[u8],
    author: &Signature,
    empty: bool,
) -> Result<(), H::Error> {
    let dir = host.dir().to_path_buf();
    write(host, &dir.join("message"), message)?;
    write(host, &host.git_dir().join("MERGE_MSG"), message)?;
    write(host, &dir.join("author-script"), author_script(author))?;
    let hex = format!("{}\n", id.to_hex());
    write(host, &dir.join("stopped-sha"), &hex)?;
    write_root_ref(host, "REBASE_HEAD", hex.as_bytes())?;
    if empty {
        write_root_ref(host, "CHERRY_PICK_HEAD", hex.as_bytes())?;
    }
    let parent = match host.repo()?.read_object(id) {
        Some(Object::Commit(c)) => c.parents().unwrap_or_default().first().copied(),
        _ => None,
    }
    .unwrap_or_else(|| ObjectId::empty_tree(host.hash()));
    host.write_patch(&parent, id)
}

/// Records a conflicted stop at `id` and reports it; `rest` is the rest
/// of the todo line (`None` for a meld: the message gets no conflict
/// list and the advice is how to amend).
fn stop_conflicted<H: StepHost>(
    host: &mut H,
    id: &ObjectId,
    result: MergeResult,
    message: &[u8],
    author: &Signature,
    rest: Option<&str>,
) -> Result<Step, H::Error> {
    let comment = host.comment()?;
    let mut m = message.to_vec();
    if rest.is_some() {
        let quote = host.repo()?.quote_path();
        m.extend_from_slice(&crate::merge::conflicts_block(
            &comment,
            result.conflicts.iter().map(|c| c.path.as_slice()),
            quote,
        ));
    }
    write_stopped(host, id, &m, author, false)?;
    let abbrev = host.abbrev(id)?;
    let subject = subject_of(host, id)?;
    host.note(Note::Conflict {
        abbrev: &abbrev,
        subject: &subject,
    })?;
    host.rerere()?;
    match rest {
        Some(rest) => host.note(Note::CouldNotApply {
            label: &abbrev,
            rest,
        })?,
        None => host.note(Note::EditAdvice)?,
    }
    Ok(Step::Stop(Stop::Conflicts {
        commit: Some(*id),
        result,
    }))
}

/// `pick`, `reword` and `edit`: replays one commit onto `HEAD`.
fn pick<H: StepHost>(host: &mut H, item: &Item, todo: &Todo) -> Result<Step, H::Error> {
    remove_git_file(host, "REBASE_HEAD");
    let id = item.commit.expect("pick has a commit");
    let flags = host.flags();
    let head = require_head(host)?;
    let head_tree = host.tree_of(&head)?;
    let commit = host.read_commit(&id)?;
    let parent = commit.parents().unwrap_or_default().first().copied();

    let ff = !flags.force
        && match parent {
            Some(p) => p == head,
            None => Some(head) == flags.squash_onto,
        };
    if ff {
        let tree = host.tree_of(&id)?;
        if !host.checkout(head_tree, tree, None)? {
            return Ok(Step::Rescheduled);
        }
        host.move_head(id, Some(head), &msg::reflog("rebase", msg::FAST_FORWARD))?;
        return after_pick(host, item, id, todo, true);
    }

    let Some(result) = apply(host, &id, &commit, head_tree)? else {
        return Ok(Step::Rescheduled);
    };
    let comment = host.comment()?;
    let mut message = commit.message().to_vec();
    if flags.signoff {
        message = host.signoff(&message, &comment)?;
    }
    message = host.add_trailers(message, &comment)?;
    let original_author = author_of(host, &commit, &id, false)?;
    let author = author_of(host, &commit, &id, flags.ignore_date)?;
    let subject = lossy(subject_line(commit.message()));

    if !result.clean {
        return stop_conflicted(
            host,
            &id,
            result,
            &message,
            &original_author,
            Some(&item.arg),
        );
    }

    let commit_tree = match commit.tree() {
        Ok(t) => t,
        Err(e) => return Err(host.error(e.to_string())),
    };
    let parent_tree = match parent {
        Some(p) => host.tree_of(&p)?,
        None => ObjectId::empty_tree(host.hash()),
    };
    if result.tree == head_tree && commit_tree != parent_tree {
        match flags.empty {
            Empty::Drop => {
                host.note(Note::Dropping {
                    id: &id,
                    subject: &subject,
                })?;
                return Ok(Step::Done);
            }
            Empty::Keep => {}
            Empty::Stop => {
                write_stopped(host, &id, &message, &original_author, true)?;
                host.edit_commit(EditCommit::StopEmpty)?;
                let abbrev = host.abbrev(&id)?;
                host.note(Note::CouldNotApply {
                    label: &abbrev,
                    rest: &item.arg,
                })?;
                return Ok(Step::Stop(Stop::Failed { commit: Some(id) }));
            }
        }
    }

    // With --root, the empty placeholder commit is not a parent: the
    // first commit becomes a root.
    let parents: &[ObjectId] = if Some(head) == flags.squash_onto {
        &[]
    } else {
        std::slice::from_ref(&head)
    };
    let new = commit_step(
        host,
        parents,
        result.tree,
        commit.encoding(),
        &author,
        message.clone(),
        &comment,
        item.cmd.name(),
    )?;
    if new.is_none() {
        // Signing failed: stop like git (with `CHERRY_PICK_HEAD`) so
        // that `--continue` commits.
        write_stopped(host, &id, &message, &original_author, true)?;
        let abbrev = host.abbrev(&id)?;
        host.note(Note::CouldNotApply {
            label: &abbrev,
            rest: &item.arg,
        })?;
        return Ok(Step::Stop(Stop::Failed { commit: Some(id) }));
    }
    after_pick(host, item, id, todo, false)
}

/// After `id` was replayed as `HEAD`: `reword` lets the user edit the
/// message, `edit` stops.
fn after_pick<H: StepHost>(
    host: &mut H,
    item: &Item,
    id: ObjectId,
    todo: &Todo,
    fast_forward: bool,
) -> Result<Step, H::Error> {
    let new = require_head(host)?;
    match item.cmd {
        Cmd::Reword => {
            // The pre-commit and commit-msg hooks run, as in git (rebase
            // --no-verify only skips pre-rebase).
            let code = host.edit_commit(EditCommit::Reword)?;
            remove_git_file(host, "AUTO_MERGE");
            if code != 0 {
                return Ok(Step::Stop(Stop::Failed { commit: Some(id) }));
            }
            let new = host.head()?.unwrap_or(new);
            record_rewritten(host, &id, &new, todo.peek())?;
            Ok(Step::Done)
        }
        Cmd::Edit => {
            let commit = host.read_commit(&id)?;
            let author = author_of(host, &commit, &id, false)?;
            let dir = host.dir().to_path_buf();
            write(host, &dir.join("amend"), format!("{}\n", new.to_hex()))?;
            let mut message = commit.message().to_vec();
            if fast_forward {
                message.push(b'\n');
            } else {
                // The recorded message is the one the pick used, with the
                // sign-off and trailers, so amending at `--continue` keeps
                // them.
                let comment = host.comment()?;
                if host.flags().signoff {
                    message = host.signoff(&message, &comment)?;
                }
                message = host.add_trailers(message, &comment)?;
            }
            write_stopped(host, &id, &message, &author, false)?;
            let _ = std::fs::remove_file(host.git_dir().join("MERGE_MSG"));
            let abbrev = host.abbrev(&id)?;
            host.note(Note::StoppedAtEdit {
                abbrev: &abbrev,
                rest: &item.arg,
            })?;
            host.note(Note::EditAdvice)?;
            Ok(Step::Stop(Stop::Edit { commit: id }))
        }
        _ => {
            record_rewritten(host, &id, &new, todo.peek())?;
            Ok(Step::Done)
        }
    }
}

/// Creates a commit and moves `HEAD` to it: the `prepare-commit-msg`
/// hook, `commit.cleanup`, signing, the reflog entry `<action> (<what>):
/// <subject>` and the `post-commit` hook. `None`: signing failed
/// (reported).
///
/// # Errors
/// The host's errors.
#[allow(clippy::too_many_arguments)]
pub fn commit_step<H: StepHost>(
    host: &mut H,
    parents: &[ObjectId],
    tree: ObjectId,
    encoding: Option<&[u8]>,
    author: &Signature,
    message: Vec<u8>,
    comment: &str,
    what: &str,
) -> Result<Option<ObjectId>, H::Error> {
    let head = host.head()?;
    let mut committer = host.ident(Role::Committer)?;
    if host.flags().cdate_is_adate {
        committer.time = author.time;
    }
    let message = host.prepare_message(message, comment)?;
    // `commit.cleanup` applies to the replayed messages.
    use rgit_commit::message::{Cleanup, cleanup};
    let mode = host
        .repo()?
        .config
        .string("commit.cleanup")
        .ok()
        .flatten()
        .map(|v| v.to_string());
    let message = match mode.as_deref() {
        Some("strip") => cleanup(&message, Cleanup::Strip.resolve(false), comment),
        Some("whitespace") => cleanup(&message, Cleanup::Whitespace.resolve(false), comment),
        _ => message,
    };
    let new = rgit_commit::NewCommit {
        tree,
        parents,
        author,
        committer: &committer,
        encoding,
        message: &message,
    };
    let mut object = new.to_commit();
    if !host.sign(&mut object, &committer)? {
        return Ok(None);
    }
    let subject = lossy(rgit_commit::message::first_line(&message));
    let reflog = msg::step_reflog(host.action(), what, &subject);
    let oid = host.record(object, head, reflog)?;
    host.post_commit()?;
    Ok(Some(oid))
}

/// `squash` and `fixup`: melds a commit into `HEAD`.
fn meld<H: StepHost>(host: &mut H, item: &Item, todo: &Todo) -> Result<Step, H::Error> {
    remove_git_file(host, "REBASE_HEAD");
    let id = item.commit.expect("meld has a commit");
    let head = require_head(host)?;
    let head_commit = host.read_commit(&head)?;
    let head_tree = host.tree_of(&head)?;
    let commit = host.read_commit(&id)?;
    let dir = host.dir().to_path_buf();

    // The chain so far.
    let mut chain = read_text(&dir.join(CURRENT_FIXUPS));
    if chain.is_empty() {
        write(host, &dir.join(SQUASH_FIRST), head_commit.message())?;
    }
    let flag = item.flag.map(|f| format!(" -{f}")).unwrap_or_default();
    chain.push_str(&format!("{}{flag} {}\n", item.cmd.name(), id.to_hex()));
    write(host, &dir.join(CURRENT_FIXUPS), &chain)?;
    let comment = host.comment()?;
    let (template, wants_editor) = squash_message(host, &comment)?;
    write(host, &dir.join(MESSAGE_SQUASH), &template)?;
    let last = !todo.peek().is_some_and(|i| i.cmd.melds());

    let Some(result) = apply(host, &id, &commit, head_tree)? else {
        // Not applied: the chain is as before.
        let before = chain.lines().count() - 1;
        if before == 0 {
            end_chain(host);
        } else {
            let kept: Vec<&str> = chain.lines().take(before).collect();
            write(host, &dir.join(CURRENT_FIXUPS), kept.join("\n") + "\n")?;
            let (t, _) = squash_message(host, &comment)?;
            write(host, &dir.join(MESSAGE_SQUASH), &t)?;
        }
        return Ok(Step::Rescheduled);
    };
    let Some(author) = head_commit.author().and_then(|a| a.to_owned()) else {
        return Err(host.error(msg::cannot_get_message(&head.to_hex())));
    };
    if !result.clean {
        let original = author_of(host, &commit, &id, false)?;
        write(host, &dir.join("amend"), format!("{}\n", head.to_hex()))?;
        return stop_conflicted(host, &id, result, &template, &original, None);
    }

    // `--empty=drop`: a meld whose changes `HEAD` has already is dropped
    // like a pick that became empty. It leaves the chain without amending
    // `HEAD` and is not listed for `post-rewrite` (observed, t5407); when
    // it ended the chain, the commits that waited for the final one get
    // `HEAD`.
    let commit_parent_tree = match commit.parents().unwrap_or_default().first() {
        Some(p) => host.tree_of(p)?,
        None => ObjectId::empty_tree(host.hash()),
    };
    let commit_tree = match commit.tree() {
        Ok(t) => t,
        Err(e) => return Err(host.error(e.to_string())),
    };
    if matches!(host.flags().empty, Empty::Drop)
        && result.tree == head_tree
        && commit_tree != commit_parent_tree
    {
        let subject = lossy(subject_line(commit.message()));
        host.note(Note::Dropping {
            id: &id,
            subject: &subject,
        })?;
        let kept: Vec<&str> = chain.lines().take(chain.lines().count() - 1).collect();
        if kept.is_empty() || last {
            end_chain(host);
        } else {
            write(host, &dir.join(CURRENT_FIXUPS), kept.join("\n") + "\n")?;
            let (t, _) = squash_message(host, &comment)?;
            write(host, &dir.join(MESSAGE_SQUASH), &t)?;
        }
        if last {
            flush_rewritten_pending(host, &head)?;
        }
        return Ok(Step::Done);
    }

    // A meld that leaves the (non-empty) commit empty stops: `commit
    // --amend` refuses it, and the user decides.
    let head_parent_tree = match head_commit.parents().unwrap_or_default().first() {
        Some(p) => host.tree_of(p)?,
        None => ObjectId::empty_tree(host.hash()),
    };
    if result.tree == head_parent_tree && head_tree != head_parent_tree {
        let original = author_of(host, &commit, &id, false)?;
        write(host, &dir.join("amend"), format!("{}\n", head.to_hex()))?;
        write_stopped(host, &id, &template, &original, false)?;
        // git shows the refusal on standard output when the message would
        // be edited (a squash), else on standard error.
        let to_stderr = !(last && wants_editor);
        let code = host.edit_commit(EditCommit::MeldEmpty {
            what: item.cmd.name(),
            to_stderr,
        })?;
        if code == 0 {
            // Not refused after all (a hook changed the index).
            let new = host.head()?.unwrap_or(head);
            clear_stop(host);
            if last {
                end_chain(host);
            }
            record_rewritten(host, &id, &new, todo.peek())?;
            return Ok(Step::Done);
        }
        host.note(Note::EditAdvice)?;
        return Ok(Step::Stop(Stop::Failed { commit: Some(id) }));
    }

    if last && wants_editor {
        write_root_ref(host, "REBASE_HEAD", format!("{}\n", id.to_hex()).as_bytes())?;
        write(host, &host.git_dir().join("MERGE_MSG"), &template)?;
        let code = host.edit_commit(EditCommit::Meld {
            what: item.cmd.name(),
            edit: true,
            to_stderr: false,
        })?;
        remove_git_file(host, "AUTO_MERGE");
        remove_git_file(host, "MERGE_MSG");
        if code != 0 {
            return Ok(Step::Stop(Stop::Failed { commit: Some(id) }));
        }
        let new = host.head()?.unwrap_or(head);
        end_chain(host);
        record_rewritten(host, &id, &new, todo.peek())?;
        return Ok(Step::Done);
    }

    let message = if last {
        let m = rgit_commit::message::cleanup(
            &template,
            rgit_commit::message::Cleanup::Strip.resolve(false),
            &comment,
        );
        // The `--trailer`s go into the final message of the chain.
        host.add_trailers(m, &comment)?
    } else {
        template
    };
    let parents = head_commit.parents().unwrap_or_default();
    let new = commit_step(
        host,
        &parents,
        result.tree,
        head_commit.encoding(),
        &author,
        message,
        &comment,
        item.cmd.name(),
    )?;
    let Some(new) = new else {
        return Ok(Step::Stop(Stop::Failed { commit: Some(id) }));
    };
    // The commit amended `HEAD`.
    host.post_rewrite_amend(&head, &new)?;
    if last {
        end_chain(host);
    }
    record_rewritten(host, &id, &new, todo.peek())?;
    Ok(Step::Done)
}

/// A `squash`/`fixup` that stopped is not applied after all (`--skip`,
/// or `--continue` with nothing staged; `what` names it for the reflog):
/// it leaves the chain, and when the chain ends here, the commit gets the
/// message of the rest. `Some(code)` when that commit failed.
///
/// # Errors
/// The host's errors.
pub fn drop_from_chain<H: StepHost>(
    host: &mut H,
    todo: &Todo,
    what: &str,
) -> Result<Option<i32>, H::Error> {
    let dir = host.dir().to_path_buf();
    let chain = read_text(&dir.join(CURRENT_FIXUPS));
    if chain.is_empty() {
        return Ok(None);
    }
    let all: Vec<&str> = chain.lines().collect();
    let kept = &all[..all.len().saturating_sub(1)];
    if kept.is_empty() {
        end_chain(host);
        return Ok(None);
    }
    write(host, &dir.join(CURRENT_FIXUPS), kept.join("\n") + "\n")?;
    if todo.peek().is_some_and(|i| i.cmd.melds()) {
        return Ok(None);
    }
    let comment = host.comment()?;
    let (template, wants_editor) = squash_message(host, &comment)?;
    write(host, &dir.join(MESSAGE_SQUASH), &template)?;
    let code = host.edit_commit(EditCommit::Meld {
        what,
        edit: wants_editor,
        to_stderr: true,
    })?;
    if code != 0 {
        return Ok(Some(code));
    }
    end_chain(host);
    Ok(None)
}

/// Forgets the `squash`/`fixup` chain.
pub fn end_chain<H: StepHost>(host: &H) {
    for f in [CURRENT_FIXUPS, MESSAGE_SQUASH, SQUASH_FIRST] {
        let _ = std::fs::remove_file(host.dir().join(f));
    }
}

/// Forgets the stop: the pseudo-refs and the stopped commit's files.
/// `REBASE_HEAD` stays until the next command starts.
pub fn clear_stop<H: StepHost>(host: &H) {
    for f in ["MERGE_MSG", "CHERRY_PICK_HEAD", "MERGE_HEAD"] {
        remove_git_file(host, f);
    }
    for f in ["message", "author-script", "stopped-sha", "patch", "amend"] {
        let _ = std::fs::remove_file(host.dir().join(f));
    }
}

/// The message of the `squash`/`fixup` chain in progress, and whether
/// the user edits it at the end.
///
/// # Errors
/// A commit of the chain cannot be read.
pub fn squash_message<H: StepHost>(
    host: &mut H,
    comment: &str,
) -> Result<(Vec<u8>, bool), H::Error> {
    let dir = host.dir().to_path_buf();
    let first = std::fs::read(dir.join(SQUASH_FIRST)).unwrap_or_default();
    let chain = read_text(&dir.join(CURRENT_FIXUPS));
    let hash = host.hash();
    let mut members: Vec<(Cmd, Option<char>, Vec<u8>)> = Vec::new();
    for line in chain.lines() {
        let mut words = line.split(' ');
        let cmd = match words.next() {
            Some("squash") => Cmd::Squash,
            _ => Cmd::Fixup,
        };
        let mut next = words.next().unwrap_or_default();
        let mut flag = None;
        if let Some(f) = next.strip_prefix('-') {
            flag = f.chars().next();
            next = words.next().unwrap_or_default();
        }
        let Some(id) = parse_oid(hash, next) else {
            continue;
        };
        let commit = host.read_commit(&id)?;
        members.push((cmd, flag, commit.message().to_vec()));
    }
    // --signoff: the replaced messages carry the trailer.
    if host.flags().signoff {
        let n = members.len();
        for (k, m) in members.iter_mut().enumerate() {
            if m.1.is_some() && k + 1 < n {
                m.2 = host.signoff(&m.2, comment)?;
            }
        }
    }
    Ok(squash_template(comment, &first, &members))
}

/// The message of a `squash`/`fixup` chain: `first` is the message of
/// the commit the others meld into; `members` the melded commits with
/// their command, `-C`/`-c` flag and message. Also whether the user
/// edits it (a `squash` or `fixup -c` took part).
///
/// ```
/// use rgit_porcelain::sequencer::{steps::squash_template, todo::Cmd};
/// let (text, edit) = squash_template("#", b"one\n", &[(Cmd::Fixup, None, b"two\n".to_vec())]);
/// assert!(!edit);
/// assert!(text.starts_with(b"# This is a combination of 2 commits.\n"));
/// ```
pub fn squash_template(
    comment: &str,
    first: &[u8],
    members: &[(Cmd, Option<char>, Vec<u8>)],
) -> (Vec<u8>, bool) {
    let n = members.len() + 1;
    let mut shown = vec![true; n];
    let mut squash_seen = false;
    let mut edit = false;
    for (k, (cmd, flag, _)) in members.iter().enumerate() {
        let i = k + 1;
        match (cmd, flag) {
            (Cmd::Squash, _) => {
                squash_seen = true;
                edit = true;
            }
            (_, None) => shown[i] = false,
            (_, Some(f)) => {
                if *f == 'c' {
                    edit = true;
                }
                if !squash_seen {
                    for s in shown.iter_mut().take(i) {
                        *s = false;
                    }
                }
            }
        }
    }
    let mut out = Vec::new();
    let line = |out: &mut Vec<u8>, text: &str| {
        out.extend_from_slice(comment.as_bytes());
        out.push(b' ');
        out.extend_from_slice(text.as_bytes());
        out.push(b'\n');
    };
    line(&mut out, &msg::combination(n));
    for i in 0..n {
        let message: &[u8] = if i == 0 { first } else { &members[i - 1].2 };
        let header = match (i, shown[i]) {
            (0, true) => msg::FIRST_MESSAGE.to_owned(),
            (0, false) => msg::FIRST_SKIPPED.to_owned(),
            (_, true) => msg::nth_message(i + 1),
            (_, false) => msg::nth_skipped(i + 1),
        };
        if i > 0 {
            out.push(b'\n');
        }
        line(&mut out, &header);
        out.push(b'\n');
        let mut body = message.to_vec();
        if !body.ends_with(b"\n") {
            body.push(b'\n');
        }
        if shown[i] {
            let marked = i > 0
                && [&b"squash! "[..], b"fixup! ", b"amend! "]
                    .iter()
                    .any(|p| body.starts_with(p));
            if marked {
                let end = body.iter().position(|&b| b == b'\n').unwrap_or(body.len());
                out.extend_from_slice(comment.as_bytes());
                out.push(b' ');
                out.extend_from_slice(&body[..end]);
                out.extend_from_slice(&body[end..]);
            } else {
                out.extend_from_slice(&body);
            }
        } else {
            for l in body.split_inclusive(|&b| b == b'\n') {
                out.extend_from_slice(comment.as_bytes());
                if l != b"\n" {
                    out.push(b' ');
                }
                out.extend_from_slice(l);
            }
        }
    }
    (out, edit)
}

/// `exec`: runs a shell command; stops when it fails or leaves changes
/// behind.
fn exec<H: StepHost>(host: &mut H, item: &Item, todo: &mut Todo) -> Result<Step, H::Error> {
    let command = item.arg.as_str();
    let flags = host.flags();
    if !flags.quiet {
        host.note(Note::Executing { command })?;
    }
    let stop = || {
        Ok(Step::Stop(Stop::Exec {
            command: command.to_owned(),
        }))
    };
    if !host.exec(command)? {
        host.note(Note::ExecFailed { command })?;
        if flags.reschedule_failed_exec {
            todo.push_front(item.clone());
            let path = host.dir().join("git-rebase-todo");
            write(host, &path, todo.text())?;
            host.note(Note::Rescheduled { line: &item.line() })?;
        }
        return stop();
    }
    let (unstaged, staged) = host.local_changes()?;
    if unstaged || staged {
        host.note(Note::ExecLeftChanges { command, unstaged })?;
        return stop();
    }
    Ok(Step::Done)
}

/// `label <name>`: `refs/rewritten/<name>` at `HEAD`.
fn label<H: StepHost>(host: &mut H, item: &Item) -> Result<Step, H::Error> {
    let name = item.arg.split([' ', '\t']).next().unwrap_or_default();
    let full = format!("refs/rewritten/{name}");
    let Some(head) = host.head()? else {
        return Err(host.fatal(msg::could_not_read("HEAD")));
    };
    if !rgit_refs::name::is_valid_refname(full.as_bytes(), Default::default()) {
        host.note(Note::InvalidLabel { name })?;
        return Ok(Step::Rescheduled);
    }
    let old = host.repo()?.refs.resolve(&full);
    let what = msg::step_reflog(host.action(), "label", name);
    host.set_ref(&full, head, old, &what)?;
    Ok(Step::Done)
}

/// The commit a `reset` or `merge` names: a label or a revision.
fn resolve_label<H: StepHost>(host: &mut H, name: &str) -> Result<Option<ObjectId>, H::Error> {
    if name == "[new root]" {
        // Without `--root` the placeholder is made when first needed.
        if host.flags().squash_onto.is_none() {
            let Ok(id) = host.new_root() else {
                return Ok(None);
            };
            let path = host.dir().join("squash-onto");
            if write_state(&path, format!("{}\n", id.to_hex())).is_err() {
                return Ok(None);
            }
            host.set_squash_onto(id);
        }
        return Ok(host.flags().squash_onto);
    }
    if let Some(id) = host.repo()?.refs.resolve(&format!("refs/rewritten/{name}")) {
        return Ok(Some(id));
    }
    host.resolve(name)
}

/// `reset <label>`: moves `HEAD`, the index and the work tree.
fn reset<H: StepHost>(host: &mut H, item: &Item) -> Result<Step, H::Error> {
    let name = if item.arg.starts_with("[new root]") {
        "[new root]"
    } else {
        item.arg.split([' ', '\t']).next().unwrap_or_default()
    };
    let Some(target) = resolve_label(host, name)? else {
        host.note(Note::CouldNotResolve { name })?;
        return Ok(Step::Rescheduled);
    };
    let old_tree = match host.head()? {
        Some(h) => host.tree_of(&h)?,
        None => ObjectId::empty_tree(host.hash()),
    };
    let new_tree = host.tree_of(&target)?;
    if !host.checkout(old_tree, new_tree, None)? {
        return Ok(Step::Rescheduled);
    }
    let what = msg::step_reflog(host.action(), "reset", &msg::reset_label(name));
    host.detach_head(target, &what)?;
    Ok(Step::Done)
}

/// `merge [-C <commit> | -c <commit>] <label>... [# <oneline>]`.
fn merge<H: StepHost>(host: &mut H, item: &Item, todo: &Todo) -> Result<Step, H::Error> {
    let (labels, oneline) = match item.arg.split_once('#') {
        Some((l, o)) => (l.trim(), Some(o.trim())),
        None => (item.arg.trim(), None),
    };
    let names: Vec<&str> = labels.split_whitespace().collect();
    let mut targets = Vec::new();
    for name in &names {
        let Some(target) = resolve_label(host, name)? else {
            host.note(Note::CouldNotResolve { name })?;
            host.note(Note::UnableToParse { name })?;
            return Ok(Step::Rescheduled);
        };
        targets.push(target);
    }
    let name = names[0];
    let target = targets[0];
    let flags = host.flags();
    let head = require_head(host)?;
    let original = match item.commit {
        Some(c) => Some(host.read_commit(&c)?),
        None => None,
    };
    let mut wanted = vec![head];
    wanted.extend(&targets);
    // The original merge with the same parents is reused.
    let reuse = item.commit.filter(|_| {
        !flags.force
            && original
                .as_ref()
                .is_some_and(|o| o.parents().unwrap_or_default() == wanted)
    });
    // A merge into the placeholder of `[new root]` is a fast-forward.
    let into_root = (Some(head) == flags.squash_onto && targets.len() == 1)
        .then_some(target)
        .filter(|_| reuse.is_none());
    if let Some(c) = reuse.or(into_root) {
        let head_tree = host.tree_of(&head)?;
        let tree = host.tree_of(&c)?;
        if !host.checkout(head_tree, tree, None)? {
            return Ok(Step::Rescheduled);
        }
        host.move_head(c, Some(head), &msg::reflog("rebase", msg::FAST_FORWARD))?;
        let mut new = c;
        if item.flag == Some('c') {
            // `-c`: the user rewords the reused merge.
            if host.edit_commit(EditCommit::Merge)? != 0 {
                return Ok(Step::Stop(Stop::Failed {
                    commit: item.commit,
                }));
            }
            new = host.head()?.unwrap_or(new);
        }
        if let Some(orig) = item.commit {
            record_rewritten(host, &orig, &new, todo.peek())?;
        }
        return Ok(Step::Done);
    }
    // Nothing to merge when every head is already part of `HEAD`.
    let mut merged = true;
    for t in &targets {
        merged &= host.is_ancestor(t, &head)?;
    }
    let message: Vec<u8> = match &original {
        Some(o) => o.message().to_vec(),
        None => match oneline.filter(|o| !o.is_empty()) {
            Some(o) => o.as_bytes().to_vec(),
            None if names.len() > 1 => msg::merge_branches(&names.join(" ")).into_bytes(),
            None => msg::merge_branch(name).into_bytes(),
        },
    };
    let author = original
        .as_ref()
        .and_then(|o| o.author())
        .and_then(|a| a.to_owned());
    let mut author = match author {
        Some(a) => a,
        None => host.ident(Role::Author)?,
    };
    if flags.ignore_date {
        author.time = host.now();
    }
    if merged {
        // git leaves the message of a new merge it did not make.
        if item.commit.is_none() {
            write(host, &host.git_dir().join("MERGE_MSG"), &message)?;
        }
        return Ok(Step::Done);
    }
    let custom = host
        .strategy()
        .is_some_and(|s| !matches!(s, "ort" | "recursive"));
    if targets.len() > 1 || custom {
        return merge_heads(host, item, todo, &targets, &message, &author);
    }
    let head_tree = host.tree_of(&head)?;
    let result = host.merge_commits(&head, &target, name)?;
    let Some(result) = land(host, head_tree, result)? else {
        return Ok(Step::Rescheduled);
    };
    host.merge_messages(&result, true)?;
    write_auto_merge(host, &result)?;
    if !result.clean {
        write(host, &host.git_dir().join("MERGE_HEAD"), target.to_hex())?;
        write_merge_stop(host, item, &message, &author)?;
        if let Some(c) = item.commit {
            // git records the merge as rewritten to the old `HEAD`.
            record_rewritten(host, &c, &head, None)?;
        }
        let label = match item.commit {
            Some(c) => host.abbrev(&c)?,
            None => name.to_owned(),
        };
        host.rerere()?;
        host.note(Note::CouldNotApply {
            label: &label,
            rest: &item.arg,
        })?;
        return Ok(Step::Stop(Stop::Conflicts {
            commit: item.commit,
            result,
        }));
    }
    let comment = host.comment()?;
    let new = commit_step(
        host,
        &[head, target],
        result.tree,
        original.as_ref().and_then(|o| o.encoding()),
        &author,
        message,
        &comment,
        "merge",
    )?;
    let Some(mut new) = new else {
        return Ok(Step::Stop(Stop::Failed {
            commit: item.commit,
        }));
    };
    if item.commit.is_none() || item.flag == Some('c') {
        // A new merge, or `-c`: the user edits the message.
        let code = host.edit_commit(EditCommit::Merge)?;
        remove_git_file(host, "AUTO_MERGE");
        if code != 0 {
            return Ok(Step::Stop(Stop::Failed {
                commit: item.commit,
            }));
        }
        new = host.head()?.unwrap_or(new);
    }
    if let Some(c) = item.commit {
        record_rewritten(host, &c, &new, todo.peek())?;
    }
    Ok(Step::Done)
}

/// The state of a `merge` that stopped with conflicts.
fn write_merge_stop<H: StepHost>(
    host: &mut H,
    item: &Item,
    message: &[u8],
    author: &Signature,
) -> Result<(), H::Error> {
    match item.commit {
        Some(c) => write_stopped(host, &c, message, author, false),
        None => {
            let dir = host.dir().to_path_buf();
            write(host, &host.git_dir().join("MERGE_MSG"), message)?;
            write(host, &dir.join("message"), message)?;
            write(host, &dir.join("author-script"), author_script(author))
        }
    }
}

/// An octopus `merge`, or one with a strategy the built-in merge does
/// not implement: the host's [`StepHost::merge_heads`], with the original
/// author.
fn merge_heads<H: StepHost>(
    host: &mut H,
    item: &Item,
    todo: &Todo,
    targets: &[ObjectId],
    message: &[u8],
    author: &Signature,
) -> Result<Step, H::Error> {
    let edit = item.commit.is_none() || item.flag == Some('c');
    let mut text = message.to_vec();
    // Like git, a line break separates the message from the help below
    // it in the editor.
    if edit || !text.ends_with(b"\n") {
        text.push(b'\n');
    }
    let dir = host.dir().to_path_buf();
    write(host, &dir.join("message"), text)?;
    let strategy = host
        .strategy()
        .map(str::to_owned)
        .unwrap_or_else(|| if targets.len() > 1 { "octopus" } else { "ort" }.to_owned());
    if !host.merge_heads(targets, &strategy, author, edit)? {
        if !host.git_dir().join("MERGE_HEAD").exists() {
            return Ok(Step::Rescheduled);
        }
        write_merge_stop(host, item, message, author)?;
        let label = match item.commit {
            Some(c) => host.abbrev(&c)?,
            None => item
                .arg
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .to_owned(),
        };
        host.note(Note::CouldNotApply {
            label: &label,
            rest: &item.arg,
        })?;
        return Ok(Step::Stop(Stop::Failed {
            commit: item.commit,
        }));
    }
    if let (Some(c), Some(new)) = (item.commit, host.head()?) {
        record_rewritten(host, &c, &new, todo.peek())?;
    }
    Ok(Step::Done)
}

fn append(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
}

/// Records in `rewritten-list` that `old` became `new`; while a
/// `squash`/`fixup` chain goes on (`next` melds) the old commits wait in
/// `rewritten-pending` for the final one.
///
/// # Errors
/// The files cannot be written.
pub fn record_rewritten<H: StepHost>(
    host: &H,
    old: &ObjectId,
    new: &ObjectId,
    next: Option<&Item>,
) -> Result<(), H::Error> {
    let dir = host.dir();
    let pending_path = dir.join(REWRITTEN_PENDING);
    if next.is_some_and(|i| i.cmd.melds()) {
        return append(&pending_path)
            .and_then(|mut f| writeln!(f, "{}", old.to_hex()))
            .map_err(|e| host.io_error(&pending_path, e));
    }
    let list = dir.join("rewritten-list");
    let pending = read_text(&pending_path);
    append(&list)
        .and_then(|mut f| {
            for p in pending.lines().filter(|l| !l.is_empty()) {
                writeln!(f, "{p} {}", new.to_hex())?;
            }
            let _ = std::fs::remove_file(&pending_path);
            writeln!(f, "{} {}", old.to_hex(), new.to_hex())
        })
        .map_err(|e| host.io_error(&list, e))
}

/// Lists the commits waiting in a `squash`/`fixup` chain as rewritten to
/// `new`.
///
/// # Errors
/// The files cannot be written.
pub fn flush_rewritten_pending<H: StepHost>(host: &H, new: &ObjectId) -> Result<(), H::Error> {
    let dir = host.dir();
    let pending_path = dir.join(REWRITTEN_PENDING);
    let pending = read_text(&pending_path);
    if pending.is_empty() {
        return Ok(());
    }
    let list = dir.join("rewritten-list");
    append(&list)
        .and_then(|mut f| {
            for p in pending.lines().filter(|l| !l.is_empty()) {
                writeln!(f, "{p} {}", new.to_hex())?;
            }
            Ok(())
        })
        .map_err(|e| host.io_error(&list, e))?;
    let _ = std::fs::remove_file(&pending_path);
    Ok(())
}
