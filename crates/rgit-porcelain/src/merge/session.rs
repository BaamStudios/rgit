// SPDX-License-Identifier: MIT
//! A `git merge` from the named heads to the merge commit (#731): the
//! fast-forward decisions (`--ff`, `--no-ff`, `--ff-only`, `merge.ff` as
//! the caller resolved them), `--squash` with `SQUASH_MSG`, trying several
//! strategies in turn and keeping the best result, the trivial in-index
//! merge, the `ort`, `recursive`, `subtree`, `resolve`, `octopus` and
//! `ours` strategies, custom `git-merge-<name>` strategies, the state
//! files `MERGE_HEAD`, `MERGE_MSG`, `MERGE_MODE`, `AUTO_MERGE`, `ORIG_HEAD`
//! and `MERGE_AUTOSTASH`, the default message (with the messages of
//! annotated tags, their signatures checked, and the `merge.log`
//! shortlog) and the merge commit with its hooks.
//!
//! Everything that depends on the caller is a [`Host`] callback: moving
//! the index and the work tree, the reference transaction, hooks and the
//! editor, signing, stashing local changes (`--autostash`), running a
//! custom strategy, the diffstat, and the output. The command line prints
//! through it what `git merge` prints; the library runs no hooks and no
//! editor and reports what happened as an [`Outcome`].
//!
//! The behaviour was checked against the `git` binary with the
//! differential tests of the `merge` command.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use rgit_commit::message::{self as cmsg, Cleanup};
use rgit_diff::merge::ConflictStyle;
use rgit_hash::ObjectId;
use rgit_ident::ident::Role;
use rgit_index::{Index, PathOptions, Stage};
use rgit_merge::{MergeResult, ObjectCommits, PathMerge};
use rgit_object::Signature;
use rgit_refs::{RefHooks, RefStore, RefUpdate, Transaction};

use super::HeadKind;
use super::message::{self as core, Head, Ident};
use super::resolve::{self, Line};
use super::strategy;
use crate::Repo;
use crate::messages::merge as msg;

/// When the merge may move `HEAD` forward instead of creating a merge
/// commit (`--ff`, `--no-ff`, `--ff-only`, `merge.ff`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FastForward {
    /// Fast-forward when possible (git's default).
    #[default]
    Allow,
    /// Always create a merge commit (`--no-ff`).
    Never,
    /// Fast-forward or fail (`--ff-only`).
    Only,
}

/// How to merge: the command line's options with the configuration
/// already applied.
#[derive(Debug, Clone)]
pub struct Options {
    /// `HEAD`'s commit, `None` on an unborn branch.
    pub head: Option<ObjectId>,
    /// `HEAD`'s branch (full name), `None` when detached.
    pub branch: Option<String>,
    /// The reflog action (`GIT_REFLOG_ACTION`, else [`action`]).
    pub action: String,
    /// `--ff`, `--no-ff`, `--ff-only`, `merge.ff`.
    pub fast_forward: FastForward,
    /// `--squash`.
    pub squash: bool,
    /// Commit a clean merge (`false`: `--no-commit`).
    pub commit: bool,
    /// `--allow-unrelated-histories`.
    pub allow_unrelated: bool,
    /// `-s`: the strategies to try (empty: `pull.twohead` /
    /// `pull.octopus`, else `ort` / `octopus`).
    pub strategies: Vec<String>,
    /// `-X`: the strategy options.
    pub strategy_options: Vec<String>,
    /// `--quiet`.
    pub quiet: bool,
    /// Show the diffstat (`--stat`, `merge.stat`).
    pub show_stat: bool,
    /// Show the compact summary (`--compact-summary`, `merge.stat=compact`).
    pub compact: bool,
    /// `--cleanup`, `commit.cleanup`.
    pub cleanup: Cleanup,
    /// At most this many shortlog entries per head in the message
    /// (`--log`, `merge.log`).
    pub log: usize,
    /// `--signoff`.
    pub signoff: bool,
    /// Run `pre-merge-commit` and `commit-msg` (`false`: `--no-verify`).
    pub verify: bool,
    /// Edit the message of the merge commit.
    pub edit: bool,
    /// `--autostash`, `merge.autoStash`.
    pub autostash: bool,
    /// `--verify-signatures`, `merge.verifySignatures`.
    pub verify_signatures: bool,
    /// `--into-name`: the branch the message names.
    pub into_name: Option<String>,
    /// A message was given (`-m`): a fast-forward says it is ignored.
    pub message_given: bool,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            head: None,
            branch: None,
            action: "merge".to_owned(),
            fast_forward: FastForward::Allow,
            squash: false,
            commit: true,
            allow_unrelated: false,
            strategies: Vec::new(),
            strategy_options: Vec::new(),
            quiet: false,
            show_stat: false,
            compact: false,
            cleanup: Cleanup::Default,
            log: 0,
            signoff: false,
            verify: true,
            edit: false,
            autostash: false,
            verify_signatures: false,
            into_name: None,
            message_given: false,
        }
    }
}

/// How the merge ended.
#[derive(Debug)]
#[non_exhaustive]
pub enum Outcome {
    /// Every head is contained in `HEAD`.
    UpToDate,
    /// `HEAD` moved forward (`from` is `None` on an unborn branch).
    FastForward {
        /// Where `HEAD` was.
        from: Option<ObjectId>,
        /// Where it is now.
        to: ObjectId,
    },
    /// The merge commit was made.
    Merged {
        /// The merge commit.
        commit: ObjectId,
    },
    /// The index and the work tree hold the result, `HEAD` did not move
    /// (`--squash`, `--no-commit`).
    Staged {
        /// The merged tree.
        tree: ObjectId,
    },
    /// The merge stopped on conflicts (exit code 1).
    Conflicts {
        /// The result with its conflicted paths.
        result: MergeResult,
    },
    /// The index and the work tree could not move (local changes or
    /// untracked files in the way, reported by the host; exit code 1).
    Refused,
    /// A hook, the editor or an empty message stopped the merge commit;
    /// the merge state is left for `git commit` (exit code 1).
    NotCommitted,
    /// No strategy could handle the merge (exit code 2).
    Failed {
        /// What failed (the last line reported).
        message: String,
        /// The staged paths that made the strategy refuse, if that was
        /// why.
        paths: Vec<Vec<u8>>,
    },
}

impl Outcome {
    /// The exit code of `git merge` for this outcome.
    ///
    /// ```
    /// use rgit_porcelain::merge::session::Outcome;
    /// assert_eq!(Outcome::UpToDate.exit_code(), 0);
    /// assert_eq!(Outcome::NotCommitted.exit_code(), 1);
    /// ```
    #[must_use]
    pub fn exit_code(&self) -> i32 {
        match self {
            Outcome::UpToDate
            | Outcome::FastForward { .. }
            | Outcome::Merged { .. }
            | Outcome::Staged { .. } => 0,
            Outcome::Conflicts { .. } | Outcome::Refused | Outcome::NotCommitted => 1,
            Outcome::Failed { .. } => 2,
        }
    }
}

/// What a merge needs from its caller. The command line implements it
/// with `git merge`'s output, hooks and editor; the library quietly.
///
/// Errors are the host's: [`Host::fatal`] makes one from a message
/// (`fatal: <message>` on the command line).
pub trait Host {
    /// What the callbacks and the merge fail with.
    type Error;

    /// The repository.
    fn repo(&self) -> &Repo;
    /// The git directory (absolute, or relative to the current
    /// directory).
    fn git_dir(&self) -> &Path;
    /// An error with `message`.
    fn fatal(&mut self, message: String) -> Self::Error;
    /// An error with `message`, preceded by git's `error: cannot fix
    /// permission bits on <path>` line for each of `notes` (lock files
    /// whose `core.sharedRepository` bits could not be fixed).
    fn fatal_noted(&mut self, message: String, notes: Vec<PathBuf>) -> Self::Error {
        let _ = notes;
        self.fatal(message)
    }
    /// An error of the index or tree machinery.
    fn unpack_error(&mut self, error: rgit_unpack::Error) -> Self::Error;
    /// One line for standard output (without its line feed).
    fn out(&mut self, line: &str);
    /// Output that is already formatted (each line ends in a line feed).
    fn out_raw(&mut self, text: &[u8]);
    /// One line (or several) for standard error (without the final line
    /// feed); standard output is flushed first.
    fn err(&mut self, line: &str);
    /// The abbreviation of `id` in messages and conflict labels.
    fn abbrev(&self, id: &ObjectId) -> String;
    /// The path checks of the index (`core.protectNTFS` and friends).
    fn path_options(&self) -> PathOptions;
    /// Advice `diverging`, before [`msg::NOT_POSSIBLE_FF`].
    ///
    /// # Errors
    /// The host's.
    fn advise_diverging(&mut self) -> Result<(), Self::Error>;
    /// Checks the strategy names configured in `pull.twohead` or
    /// `pull.octopus` (custom ones must exist).
    ///
    /// # Errors
    /// An unknown strategy.
    fn check_strategies(&mut self, names: &[String]) -> Result<(), Self::Error>;
    /// `--verify-signatures`: every merged commit must have a good
    /// signature.
    ///
    /// # Errors
    /// A commit without a good signature.
    fn verify_signatures(&mut self, heads: &[Head]) -> Result<(), Self::Error>;
    /// Runs `f` with the reference store and the hooks of a reference
    /// update (reflog, `reference-transaction`).
    ///
    /// # Errors
    /// When the store cannot be opened.
    fn with_refs<R>(
        &mut self,
        f: impl FnOnce(&dyn RefStore, &mut dyn RefHooks) -> R,
    ) -> Result<R, Self::Error>;
    /// The index as it is now.
    ///
    /// # Errors
    /// When it cannot be read.
    fn index(&mut self) -> Result<Index, Self::Error>;
    /// Moves the index and the work tree from the tree `old` to `new` and
    /// records the conflicted stages of `result`; `commit` is the commit
    /// checked out (for filters). `Ok(false)` when local changes or
    /// untracked files are in the way (reported, nothing changed).
    ///
    /// # Errors
    /// When the index or a file cannot be written.
    fn checkout(
        &mut self,
        old: ObjectId,
        new: ObjectId,
        result: Option<&MergeResult>,
        commit: Option<&ObjectId>,
    ) -> Result<bool, Self::Error>;
    /// Checks the tree `tree` out on an unborn branch (what is in the
    /// index and the work tree stays).
    ///
    /// # Errors
    /// When the checkout is refused or fails.
    fn checkout_unborn(&mut self, tree: ObjectId) -> Result<(), Self::Error>;
    /// Takes the index and the work tree back to `HEAD` after a custom
    /// strategy changed them (`read-tree --reset -u HEAD`).
    ///
    /// # Errors
    /// The host's.
    fn rewind(&mut self) -> Result<(), Self::Error>;
    /// The first of `paths` (all merged entries when `None`) whose work
    /// tree file differs from the index.
    ///
    /// # Errors
    /// When the index cannot be read.
    fn first_changed(&mut self, paths: Option<&[Vec<u8>]>) -> Result<Option<Vec<u8>>, Self::Error>;
    /// After a merge refused because of local changes: what git leaves
    /// of them (`AUTO_MERGE`, unstat'ed index entries).
    ///
    /// # Errors
    /// The host's.
    fn keep_local_state(&mut self, head_tree: ObjectId) -> Result<(), Self::Error>;
    /// `merge.conflictStyle`.
    ///
    /// # Errors
    /// An invalid value.
    fn conflict_style(&mut self) -> Result<ConflictStyle, Self::Error>;
    /// The merge attributes and drivers for a merge with the tree
    /// `theirs` (`renormalize`: `merge.renormalize` or `-X renormalize`).
    ///
    /// # Errors
    /// The host's.
    fn path_merge(
        &mut self,
        renormalize: bool,
        theirs: &ObjectId,
    ) -> Result<Rc<dyn PathMerge>, Self::Error>;
    /// The `resolve` strategy was given the strategy option `option`
    /// (git hands it to `read-tree`, which rejects it): reports it; the
    /// strategy fails unless this returns an error.
    ///
    /// # Errors
    /// The host's.
    fn reject_resolve_option(&mut self, option: &str) -> Result<(), Self::Error>;
    /// Runs the custom strategy `name` (`git-merge-<name>`) with the
    /// strategy options, the merge bases, `--`, `HEAD` and the heads;
    /// returns its exit code (0 clean, 1 conflicts, else failed).
    ///
    /// # Errors
    /// The host's.
    fn run_strategy(
        &mut self,
        name: &str,
        options: &[String],
        bases: &[ObjectId],
        heads: &[Head],
        action: &str,
    ) -> Result<i32, Self::Error>;
    /// Reports what the result asks the user to do (submodules, the
    /// rename limit).
    ///
    /// # Errors
    /// The host's.
    fn advise_result(&mut self, result: &MergeResult) -> Result<(), Self::Error>;
    /// The comment string of messages (`core.commentChar`).
    ///
    /// # Errors
    /// An invalid setting.
    fn comment(&mut self) -> Result<String, Self::Error>;
    /// The comment string of the tag messages in the default message.
    fn tag_comment(&mut self) -> Vec<u8>;
    /// The message given (`-m`, `-F`), if any; the shortlog is added to
    /// it.
    ///
    /// # Errors
    /// When the message cannot be read.
    fn given_message(&mut self) -> Result<Option<Vec<u8>>, Self::Error>;
    /// Whether [`Host::given_message`] added the final line feed (`-m`
    /// text that did not end with one). git commits such a message
    /// without it when no editor runs; a message from a file (`-F`) is
    /// taken as it is.
    fn given_message_added_newline(&mut self) -> bool {
        false
    }
    /// The current author and committer (the shortlog credits others).
    fn current_idents(&mut self) -> [Option<Ident>; 2];
    /// Checks the signature `signature` of the tag `payload`
    /// ([`crate::signature::check`]); what to show below it, `None` when
    /// it cannot be checked.
    fn check_tag_signature(&mut self, payload: &[u8], signature: &[u8]) -> Option<Vec<u8>>;
    /// `SQUASH_MSG` for the commits of `theirs` not in `head`.
    ///
    /// # Errors
    /// The host's.
    fn squash_message(
        &mut self,
        theirs: &[ObjectId],
        head: ObjectId,
    ) -> Result<Vec<u8>, Self::Error>;
    /// The identity of `role`.
    ///
    /// # Errors
    /// No usable identity.
    fn ident(&mut self, role: Role) -> Result<Signature, Self::Error>;
    /// The trailer configuration for `--signoff`.
    ///
    /// # Errors
    /// An invalid setting.
    fn trailer_config(&mut self) -> Result<rgit_trailer::Config, Self::Error>;
    /// Signs the commit `payload` (`-S`, `commit.gpgSign`): the signature,
    /// `None` when not signing.
    ///
    /// # Errors
    /// When signing fails.
    fn sign(
        &mut self,
        payload: &[u8],
        committer: &Signature,
    ) -> Result<Option<Vec<u8>>, Self::Error>;
    /// Records the preimages of the conflicts (`rerere`).
    ///
    /// # Errors
    /// The host's.
    fn rerere(&mut self) -> Result<(), Self::Error>;
    /// Runs the hook `name` with `args` (`editor`: whether an editor
    /// follows, `index`: with `GIT_INDEX_FILE`); whether it succeeded (or
    /// there is none).
    ///
    /// # Errors
    /// When it cannot be run.
    fn hook(
        &mut self,
        name: &str,
        args: &[&str],
        editor: Option<bool>,
        index: bool,
        action: &str,
    ) -> Result<bool, Self::Error>;
    /// Lets the user edit the file `path`; `false` when the editor failed
    /// (reported).
    ///
    /// # Errors
    /// No usable editor setting.
    fn edit(&mut self, path: &Path) -> Result<bool, Self::Error>;
    /// The diffstat of the trees `old` and `new` (`compact`: the compact
    /// summary).
    ///
    /// # Errors
    /// The host's.
    fn print_stat(
        &mut self,
        old: ObjectId,
        new: ObjectId,
        compact: bool,
    ) -> Result<(), Self::Error>;
    /// `maintenance --auto` after the merge.
    fn auto_maintenance(&mut self, quiet: bool);
    /// `--autostash`: stashes the local changes; the stash, `None` when
    /// there were none.
    ///
    /// # Errors
    /// When stashing fails.
    fn stash(&mut self) -> Result<Option<String>, Self::Error>;
    /// Applies the stash `stash` (kept in the stash list on conflicts).
    ///
    /// # Errors
    /// The host's.
    fn apply_stash(&mut self, stash: &str) -> Result<(), Self::Error>;
}

/// The reflog action of merging `heads`: "merge" and the names of the
/// distinct heads.
///
/// ```
/// use rgit_porcelain::merge::session::action;
/// assert_eq!(action(&[]), "merge");
/// ```
#[must_use]
pub fn action(heads: &[Head]) -> String {
    let mut a = "merge".to_owned();
    let mut seen = Vec::new();
    for h in heads {
        if !seen.contains(&h.commit) {
            seen.push(h.commit);
            a.push(' ');
            a.push_str(&h.arg);
        }
    }
    a
}

/// The stash recorded in `MERGE_AUTOSTASH` of `git_dir`, which is
/// removed.
#[must_use]
pub fn take_autostash(git_dir: &Path) -> Option<String> {
    let data = rgit_refs::read_root_ref_text(git_dir, "MERGE_AUTOSTASH").ok()?;
    let _ = rgit_refs::remove_root_ref_file(git_dir, "MERGE_AUTOSTASH");
    let stash = data.trim();
    (!stash.is_empty()).then(|| stash.to_owned())
}

/// The scissors line and its explanation, as comments.
///
/// ```
/// let b = rgit_porcelain::merge::session::scissors_block("#");
/// assert!(b.starts_with(b"# ------------------------ >8"));
/// ```
#[must_use]
pub fn scissors_block(comment: &str) -> Vec<u8> {
    let mut out = cmsg::scissors_line(comment).into_bytes();
    out.push(b'\n');
    for l in msg::SCISSORS_HELP.lines() {
        out.extend_from_slice(comment.as_bytes());
        out.push(b' ');
        out.extend_from_slice(l.as_bytes());
        out.push(b'\n');
    }
    out
}

/// The strategies of the `ort` engine (they leave `AUTO_MERGE`).
fn is_ort(name: &str) -> bool {
    matches!(name, "ort" | "recursive" | "subtree")
}

fn lossy(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn clean(tree: ObjectId) -> MergeResult {
    MergeResult {
        tree,
        clean: true,
        conflicts: Vec::new(),
        messages: Vec::new(),
        rename_limit_needed: None,
    }
}

/// The engine's messages as output lines.
fn engine_lines(result: &MergeResult) -> Vec<Line> {
    result
        .messages
        .iter()
        .map(|m| Line {
            err: false,
            text: lossy(&m.text),
        })
        .collect()
}

/// The outcome of one strategy.
enum Attempt {
    /// The strategy could not handle the merge.
    Failed,
    /// A result computed in memory and the strategy's output.
    Memory(MergeResult, Vec<Line>),
    /// A custom strategy updated the index and work tree; whether it
    /// merged cleanly.
    Applied(bool),
}

/// Merges `heads` (as named on the command line, in order) into `HEAD`
/// as `git merge` does: the heads contained in `HEAD` or in another head
/// are dropped, one head left is fast-forwarded to or merged with the
/// strategies in turn, several with `octopus` (or the strategy chosen);
/// the result is committed, or the merge stops for the user.
///
/// # Errors
/// The host's errors and [`Host::fatal`] ones: `--ff-only` without a
/// fast-forward, unrelated histories, a merge into an unborn branch that
/// is not a single head, unreadable objects, a failed reference update.
pub fn run<H: Host>(host: &mut H, options: Options, heads: Vec<Head>) -> Result<Outcome, H::Error> {
    let strategy = "ort".to_owned();
    let mut s = Session {
        host,
        opts: options,
        strategy,
        strategies: Vec::new(),
        made_by: None,
        stash: None,
        trim_final: false,
    };
    s.merge(heads)
}

struct Session<'h, H: Host> {
    host: &'h mut H,
    opts: Options,
    /// The strategy at work (the one named in messages).
    strategy: String,
    /// The strategies to try, in order.
    strategies: Vec<String>,
    /// The reflog message and report of the commit when it is not "Merge
    /// made by the '<strategy>' strategy." (the trivial in-index merge).
    made_by: Option<String>,
    /// The stash made for `--autostash`.
    stash: Option<String>,
    /// The message's final line feed was added (to `-m` text, the default
    /// title or the shortlog): a commit without an editor drops it, as
    /// git does.
    trim_final: bool,
}

impl<H: Host> Session<'_, H> {
    fn fatal(&mut self, m: impl Into<String>) -> H::Error {
        self.host.fatal(m.into())
    }

    /// `fatal: <err>`, with the notes of the locks in its chain.
    fn fatal_err(&mut self, err: &(dyn std::error::Error + 'static)) -> H::Error {
        self.host
            .fatal_noted(err.to_string(), rgit_fs::permission_failures(err))
    }

    fn failed(&mut self, message: String) -> Outcome {
        Outcome::Failed {
            message,
            paths: Vec::new(),
        }
    }

    fn print_lines(&mut self, lines: &[Line]) {
        for l in lines {
            if l.err {
                self.host.err(&l.text);
            } else {
                self.host.out(&l.text);
            }
        }
    }

    fn shallow(&self) -> std::collections::HashSet<ObjectId> {
        self.host.repo().history().shallow().clone()
    }

    fn commits(&self) -> ObjectCommits<'_> {
        let host = &*self.host;
        ObjectCommits {
            objects: host.repo().odb(),
            shallow: self.shallow(),
            label: Box::new(move |id| host.abbrev(id).into_bytes()),
            graph: host.repo().merge_graph(),
        }
    }

    fn tree_of(&mut self, commit: &ObjectId) -> Result<ObjectId, H::Error> {
        match self.host.repo().read_object(commit) {
            Some(rgit_object::Object::Commit(c)) => match c.tree() {
                Ok(t) => Ok(t),
                Err(_) => Err(self.fatal(rgit_merge::messages::not_a_commit(&commit.to_hex()))),
            },
            _ => Err(self.fatal(rgit_merge::messages::not_a_commit(&commit.to_hex()))),
        }
    }

    /// The commits of `tips` that are not ancestors of another one, in
    /// their order.
    fn independent(&mut self, tips: &[ObjectId]) -> Result<Vec<ObjectId>, H::Error> {
        let r = strategy::independent(&self.commits(), tips);
        r.map_err(|e| self.fatal_err(&e))
    }

    fn merge_bases(&mut self, a: &ObjectId, b: &ObjectId) -> Result<Vec<ObjectId>, H::Error> {
        let r = rgit_merge::merge_bases(&self.commits(), a, b);
        r.map_err(|e| self.fatal_err(&e))
    }

    fn not_possible_ff(&mut self) -> H::Error {
        if let Err(e) = self.host.advise_diverging() {
            return e;
        }
        self.fatal(msg::NOT_POSSIBLE_FF)
    }

    fn merge(&mut self, mut heads: Vec<Head>) -> Result<Outcome, H::Error> {
        let Some(head) = self.opts.head else {
            if self.opts.verify_signatures {
                self.host.verify_signatures(&heads)?;
            }
            return self.merge_into_unborn(&heads);
        };
        self.write_orig_head(head)?;

        // Only the heads not contained in HEAD or in another head count
        // (and HEAD itself when it is not contained in a head).
        let mut tips: Vec<ObjectId> = vec![head];
        for h in &heads {
            if !tips.contains(&h.commit) {
                tips.push(h.commit);
            }
        }
        let independent = self.independent(&tips)?;
        let mut kept: Vec<Head> = Vec::new();
        for h in heads.drain(..) {
            if h.commit != head
                && independent.contains(&h.commit)
                && !kept.iter().any(|k| k.commit == h.commit)
            {
                kept.push(h);
            }
        }
        if kept.is_empty() {
            if !self.opts.quiet {
                self.host.out(msg::ALREADY_UP_TO_DATE);
            }
            return Ok(Outcome::UpToDate);
        }
        if self.opts.verify_signatures {
            self.host.verify_signatures(&kept)?;
        }
        self.strategies = match self.choose_strategies(kept.len() > 1)? {
            Ok(s) => s,
            Err(outcome) => return Ok(outcome),
        };
        self.strategy = self.strategies[0].clone();
        if kept.len() > 1 {
            if self.opts.fast_forward == FastForward::Only {
                return Err(self.not_possible_ff());
            }
            if !strategy::is_builtin(&self.strategy) {
                // A custom strategy gets all heads at once.
                let mut bases: Vec<ObjectId> = Vec::new();
                for h in &kept {
                    for b in self.merge_bases(&head, &h.commit)? {
                        if !bases.contains(&b) {
                            bases.push(b);
                        }
                    }
                }
                let bases = self.independent(&bases)?;
                return self.true_merge(head, kept, &bases);
            }
            return self.octopus(head, kept);
        }
        let theirs = kept.pop().expect("one head");
        let bases = self.merge_bases(&head, &theirs.commit)?;
        let ff_possible = bases.len() == 1 && bases[0] == head;
        // git-merge(1): an annotated tag that is not in its natural place
        // in refs/tags/ (from FETCH_HEAD) gets a merge commit, also with
        // --ff (checked against git); only --ff-only fast-forwards. So
        // does one whose name in refs/tags/ holds another object.
        let no_ff_tag = self.opts.fast_forward == FastForward::Allow
            && (theirs.misplaced_tag || self.untracked_tag(&theirs));
        if ff_possible
            && self.opts.fast_forward != FastForward::Never
            && !no_ff_tag
            && !self.strategies.iter().any(|s| s == "ours")
        {
            return self.fast_forward(head, &theirs);
        }
        if self.opts.fast_forward == FastForward::Only {
            return Err(self.not_possible_ff());
        }
        if bases.is_empty() && !self.opts.allow_unrelated {
            return Err(self.fatal(msg::UNRELATED_HISTORIES));
        }
        self.true_merge(head, vec![theirs], &bases)
    }

    /// The strategies for one head or several (`-s`, else `pull.twohead`
    /// or `pull.octopus`, else `ort` or `octopus`). One head tries them all
    /// in order; several heads use the first one that handles several.
    fn choose_strategies(
        &mut self,
        several: bool,
    ) -> Result<Result<Vec<String>, Outcome>, H::Error> {
        let mut names = self.opts.strategies.clone();
        if names.is_empty() {
            let key = if several {
                "pull.octopus"
            } else {
                "pull.twohead"
            };
            if let Some(v) = self
                .host
                .repo()
                .config
                .get(key)
                .and_then(|e| e.value.as_ref())
            {
                names = lossy(v).split_whitespace().map(str::to_owned).collect();
                self.host.check_strategies(&names)?;
            }
        }
        if names.is_empty() {
            return Ok(Ok(vec![if several { "octopus" } else { "ort" }.to_owned()]));
        }
        if !several {
            return Ok(Ok(names));
        }
        if let Some(n) = names
            .iter()
            .find(|n| matches!(n.as_str(), "octopus" | "ours") || !strategy::is_builtin(n))
        {
            return Ok(Ok(vec![n.clone()]));
        }
        if names
            .iter()
            .all(|n| matches!(n.as_str(), "ort" | "recursive"))
        {
            // These handle two heads only.
            self.create_autostash()?;
            let m = msg::strategy_failed(&names[0]);
            self.host.err(&m);
            self.restore_autostash()?;
            return Ok(Err(self.failed(m)));
        }
        // resolve, subtree: refused when a real merge is needed.
        Ok(Ok(vec![names[0].clone()]))
    }

    /// Whether `head` is an annotated tag from `FETCH_HEAD` (not stored
    /// under `refs/tags/`).
    fn untracked_tag(&self, head: &Head) -> bool {
        if head.kind != HeadKind::Fetch {
            return false;
        }
        let repo = self.host.repo();
        ObjectId::from_hex(repo.hash, head.arg.as_bytes())
            .ok()
            .and_then(|o| repo.read_object(&o))
            .is_some_and(|o| matches!(o, rgit_object::Object::Tag(_)))
    }

    /// `git merge <commit>` on an unborn branch: check the commit out and
    /// point the branch at it.
    fn merge_into_unborn(&mut self, heads: &[Head]) -> Result<Outcome, H::Error> {
        if self.opts.squash {
            return Err(self.fatal(msg::SQUASH_INTO_EMPTY));
        }
        if heads.len() != 1 {
            return Err(self.fatal(msg::ONLY_ONE_INTO_EMPTY));
        }
        let commit = heads[0].commit;
        let tree = self.tree_of(&commit)?;
        self.host.checkout_unborn(tree)?;
        self.update_head(commit, None, msg::REFLOG_INITIAL)?;
        Ok(Outcome::FastForward {
            from: None,
            to: commit,
        })
    }

    fn transaction(&mut self, update: RefUpdate) -> Result<(), H::Error> {
        self.transaction_as(update, false)
    }

    /// Like [`Self::transaction`]; `wrapped` words a failure as git's
    /// `update_ref failed for ref '<name>': ...`.
    fn transaction_as(&mut self, update: RefUpdate, wrapped: bool) -> Result<(), H::Error> {
        let name = update.name.clone();
        let r = self.host.with_refs(|store, hooks| {
            let mut tx = Transaction::new(store);
            tx.push(update).and_then(|()| tx.commit(hooks))
        })?;
        r.map_err(|e| {
            let notes = rgit_fs::permission_failures(&e);
            if wrapped && e.to_string().starts_with("cannot lock ref") {
                self.host
                    .fatal_noted(format!("update_ref failed for ref '{name}': {e}"), notes)
            } else {
                self.host.fatal_noted(e.to_string(), notes)
            }
        })
    }

    /// Moves `HEAD` (its branch) to `new` with the reflog message `what`.
    fn update_head(
        &mut self,
        new: ObjectId,
        old: Option<ObjectId>,
        what: &str,
    ) -> Result<(), H::Error> {
        let update = match old {
            Some(o) => RefUpdate::update("HEAD", new, Some(o)),
            None => RefUpdate::create("HEAD", new),
        };
        let message = if old.is_some() {
            msg::reflog(&self.opts.action, what)
        } else {
            what.to_owned()
        };
        self.transaction(update.message(message))
    }

    /// Records `ORIG_HEAD`.
    fn write_orig_head(&mut self, head: ObjectId) -> Result<(), H::Error> {
        self.transaction_as(
            RefUpdate::update("ORIG_HEAD", head, None)
                .no_deref(true)
                .message(msg::UPDATING_ORIG_HEAD),
            true,
        )
    }

    fn fast_forward(&mut self, head: ObjectId, theirs: &Head) -> Result<Outcome, H::Error> {
        if !self.opts.quiet {
            let line = msg::updating(&self.host.abbrev(&head), &self.host.abbrev(&theirs.commit));
            self.host.out(&line);
        }
        self.create_autostash()?;
        let old_tree = self.tree_of(&head)?;
        let new_tree = self.tree_of(&theirs.commit)?;
        match self
            .host
            .checkout(old_tree, new_tree, None, Some(&theirs.commit))
        {
            Ok(true) => {}
            Ok(false) => {
                self.restore_autostash()?;
                return Ok(Outcome::Refused);
            }
            Err(e) => {
                self.restore_autostash()?;
                return Err(e);
            }
        }
        if !self.opts.quiet {
            self.host.out(if self.opts.message_given {
                msg::FAST_FORWARD_MESSAGE_IGNORED
            } else {
                msg::FAST_FORWARD
            });
        }
        if self.opts.squash {
            if !self.opts.quiet {
                self.host.out(msg::SQUASH_NOT_UPDATING);
            }
            self.write_squash_msg(&[theirs.commit], head)?;
        } else {
            self.update_head(theirs.commit, Some(head), msg::FAST_FORWARD)?;
        }
        if self.opts.show_stat && !self.opts.quiet {
            self.host
                .print_stat(old_tree, new_tree, self.opts.compact)?;
        }
        self.post_merge()?;
        Ok(if self.opts.squash {
            Outcome::Staged { tree: new_tree }
        } else {
            Outcome::FastForward {
                from: Some(head),
                to: theirs.commit,
            }
        })
    }

    /// The paths that differ between the index and `HEAD`'s tree.
    fn staged_changes(&mut self, head_tree: ObjectId) -> Result<Vec<Vec<u8>>, H::Error> {
        let tree = match rgit_unpack::tree_entries(self.host.repo().odb(), &head_tree) {
            Ok(t) => t,
            Err(e) => return Err(self.host.unpack_error(e)),
        };
        let index = self.host.index()?;
        Ok(staged_paths(&index, &tree))
    }

    fn engine_options(&mut self, theirs: &Head) -> Result<rgit_merge::Options, H::Error> {
        let style = self.host.conflict_style()?;
        let config = &self.host.repo().config;
        let mut opts = rgit_merge::Options {
            branch1: b"HEAD".to_vec(),
            branch2: theirs.arg.as_bytes().to_vec(),
            style,
            allow_unrelated_histories: self.opts.allow_unrelated,
            renormalize: super::renormalize_config(config),
            ..rgit_merge::Options::default()
        };
        super::apply_rename_config(config, &mut opts);
        for x in &self.opts.strategy_options {
            use super::StrategyOptionError as E;
            match super::apply_strategy_option(&mut opts, x) {
                Ok(()) => {}
                Err(E::Unknown) => return Err(self.host.fatal(msg::unknown_strategy_option(x))),
                Err(E::Unsupported) => {
                    return Err(self
                        .host
                        .fatal(msg::option_not_supported(&format!("-X{x}"))));
                }
            }
        }
        let their_tree = self.tree_of(&theirs.commit)?;
        opts.path_merge = Some(self.host.path_merge(opts.renormalize, &their_tree)?);
        Ok(opts)
    }

    /// Reports the paths `staged` that differ between the index and
    /// `HEAD` the way `merge` refuses them.
    fn print_staged(&mut self, staged: &[Vec<u8>]) {
        let mut text = format!("error: {}", msg::LOCAL_CHANGES);
        for p in staged {
            text.push_str("\n  ");
            text.push_str(&lossy(p));
        }
        self.host.err(&text);
    }

    /// A merge that is not a fast-forward of `theirs` (one head, or
    /// several for a custom strategy) into `head`: the trivial in-index
    /// merge where the strategies allow it, then each strategy in turn
    /// until one merges cleanly; with several strategies the one with the
    /// fewest conflicts prepares the result for resolving by hand.
    fn true_merge(
        &mut self,
        head: ObjectId,
        theirs: Vec<Head>,
        bases: &[ObjectId],
    ) -> Result<Outcome, H::Error> {
        self.create_autostash()?;
        let head_tree = self.tree_of(&head)?;
        let several = self.strategies.len() > 1;
        let strategies = self.strategies.clone();
        if !several {
            let staged = self.staged_changes(head_tree)?;
            if !staged.is_empty() {
                self.print_staged(&staged);
                let mut message = msg::LOCAL_CHANGES.to_owned();
                if is_ort(&self.strategy) {
                    message = msg::strategy_failed(&self.strategy);
                    self.host.err(&message);
                    self.host.keep_local_state(head_tree)?;
                }
                return Ok(Outcome::Failed {
                    message,
                    paths: staged,
                });
            }
        }
        let mut parents = vec![head];
        parents.extend(theirs.iter().map(|h| h.commit));

        // The trivial in-index merge (resolve and octopus allow it).
        if theirs.len() == 1
            && bases.len() == 1
            && !self.opts.squash
            && self.opts.commit
            && strategies.iter().all(|s| s == "resolve" || s == "octopus")
        {
            self.host.out(msg::TRYING_TRIVIAL);
            let base_tree = self.tree_of(&bases[0])?;
            let their_tree = self.tree_of(&theirs[0].commit)?;
            let mut changed = Vec::new();
            let paths = self.host.path_options();
            let tree = resolve::trivial(
                self.host.repo().odb(),
                paths,
                &base_tree,
                &head_tree,
                &their_tree,
                &mut changed,
            );
            let tree = tree.map_err(|e| self.resolve_error(e))?;
            if let Some(p) = self.first_not_uptodate(&changed)? {
                self.host.err(&format!(
                    "error: {}",
                    rgit_unpack::messages::not_uptodate_file(&lossy(&p))
                ));
                self.host.out(msg::NOPE);
            } else if let Some(tree) = tree {
                self.host.out(msg::WONDERFUL);
                self.made_by = Some(msg::IN_INDEX_MERGE.to_owned());
                return self.finish(head, parents, &theirs, clean(tree), None, false);
            } else {
                self.host
                    .err(&format!("error: {}", msg::FILE_LEVEL_MERGING));
                self.host.out(msg::NOPE);
            }
        }

        // With several strategies git saves local changes first and puts
        // them back before each further attempt.
        let saved = several && self.has_local_changes(head_tree)?;
        // The last attempt that did not fail, and the best one so far
        // (index, conflict count).
        let mut last: Option<(usize, Attempt)> = None;
        let mut best: Option<(usize, usize)> = None;
        for (i, name) in strategies.iter().enumerate() {
            if several {
                if i > 0 {
                    self.host.out(msg::REWINDING);
                    let applied = matches!(last, Some((_, Attempt::Applied(_))));
                    self.restore_state(head, applied, saved)?;
                }
                self.host.out(&msg::trying_strategy(name));
            }
            self.strategy = name.clone();
            let attempt = self.attempt(name, head, head_tree, &theirs, bases, several)?;
            let count = match &attempt {
                Attempt::Failed => {
                    if !several {
                        let m = msg::strategy_failed(name);
                        self.host.err(&m);
                        self.restore_autostash()?;
                        return Ok(self.failed(m));
                    }
                    last = None;
                    continue;
                }
                Attempt::Memory(r, lines) => {
                    if !several {
                        let (r, lines) = (r.clone(), lines.clone());
                        return self.finish(head, parents, &theirs, r, Some(&lines), false);
                    }
                    let lines = lines.clone();
                    self.print_lines(&lines);
                    if r.clean {
                        let r = r.clone();
                        return self.finish(head, parents, &theirs, r, None, false);
                    }
                    r.conflicts
                        .iter()
                        .map(|c| c.stages.iter().flatten().count())
                        .sum()
                }
                Attempt::Applied(clean) => {
                    if !several || *clean {
                        let clean = *clean;
                        return self.finish_applied(head, parents, &theirs, clean);
                    }
                    self.unmerged_count()?
                }
            };
            // Of equally good results, the later one wins (as with git).
            if best.is_none_or(|(_, c)| count <= c) {
                best = Some((i, count));
            }
            last = Some((i, attempt));
        }
        let Some((best, _)) = best else {
            let applied = matches!(last, Some((_, Attempt::Applied(_))));
            self.restore_state(head, applied, saved)?;
            self.host.err(msg::NO_STRATEGY_HANDLED);
            self.restore_autostash()?;
            return Ok(self.failed(msg::NO_STRATEGY_HANDLED.to_owned()));
        };
        let name = strategies[best].clone();
        self.strategy = name.clone();
        let attempt = match last {
            Some((i, a)) if i == best => a,
            last => {
                self.host.out(msg::REWINDING);
                let applied = matches!(last, Some((_, Attempt::Applied(_))));
                self.restore_state(head, applied, saved)?;
                self.host.out(&msg::using_strategy(&name));
                let a = self.attempt(&name, head, head_tree, &theirs, bases, true)?;
                if let Attempt::Memory(_, lines) = &a {
                    let lines = lines.clone();
                    self.print_lines(&lines);
                }
                a
            }
        };
        match attempt {
            Attempt::Memory(r, _) => self.finish(head, parents, &theirs, r, None, false),
            Attempt::Applied(clean) => self.finish_applied(head, parents, &theirs, clean),
            Attempt::Failed => {
                self.host.err(msg::NO_STRATEGY_HANDLED);
                Ok(self.failed(msg::NO_STRATEGY_HANDLED.to_owned()))
            }
        }
    }

    fn resolve_error(&mut self, e: resolve::Error) -> H::Error {
        match e {
            resolve::Error::Unpack(e) => self.host.unpack_error(e),
            resolve::Error::MissingObject(m) | resolve::Error::Write(m) => self.fatal(m),
        }
    }

    /// One strategy: an in-memory result with its output, the index and
    /// work tree already updated by a custom strategy, or a failure (its
    /// output reported).
    fn attempt(
        &mut self,
        name: &str,
        head: ObjectId,
        head_tree: ObjectId,
        theirs: &[Head],
        bases: &[ObjectId],
        several: bool,
    ) -> Result<Attempt, H::Error> {
        let staged = if several {
            self.staged_changes(head_tree)?
        } else {
            Vec::new()
        };
        match name {
            "ours" => Ok(Attempt::Memory(clean(head_tree), Vec::new())),
            "ort" | "recursive" | "subtree" => {
                if !staged.is_empty() {
                    self.print_staged(&staged);
                    return Ok(Attempt::Failed);
                }
                let mut opts = self.engine_options(&theirs[0])?;
                if name == "subtree" && opts.subtree == rgit_merge::Subtree::None {
                    opts.subtree = rgit_merge::Subtree::Guess;
                }
                let r = rgit_merge::merge_commits_with_bases(
                    self.host.repo().odb(),
                    &self.commits(),
                    &head,
                    &theirs[0].commit,
                    bases,
                    &opts,
                );
                let r = match r {
                    Ok(r) => r,
                    Err(rgit_merge::Error::Driver(m)) => {
                        self.host.err(&format!("error: {m}"));
                        return Ok(Attempt::Failed);
                    }
                    Err(e @ rgit_merge::Error::Collect(_)) => {
                        for line in e.collect_errors().into_iter().flatten() {
                            self.host.err(&format!("error: {line}"));
                        }
                        return Ok(Attempt::Failed);
                    }
                    Err(e) => return Err(self.fatal_err(&e)),
                };
                let lines = engine_lines(&r);
                Ok(Attempt::Memory(r, lines))
            }
            "resolve" => {
                if let Some(x) = self.opts.strategy_options.first().cloned() {
                    // git's resolve hands strategy options to `read-tree`,
                    // which rejects them with its usage.
                    self.host.reject_resolve_option(&x)?;
                    return Ok(Attempt::Failed);
                }
                if !staged.is_empty() {
                    let paths: Vec<String> = staged.iter().map(|p| lossy(p)).collect();
                    self.host.out(&msg::resolve_local_changes(&paths));
                    return Ok(Attempt::Failed);
                }
                let base_trees = bases
                    .iter()
                    .map(|b| self.tree_of(b))
                    .collect::<Result<Vec<_>, _>>()?;
                let their_tree = self.tree_of(&theirs[0].commit)?;
                let style = self.host.conflict_style()?;
                let paths = self.host.path_options();
                let r = resolve::resolve(
                    self.host.repo().odb(),
                    paths,
                    &base_trees,
                    &head_tree,
                    &their_tree,
                    style,
                );
                let (r, lines, changed) = r.map_err(|e| self.resolve_error(e))?;
                if let Some(p) = self.first_not_uptodate(&changed)? {
                    self.host.err(&format!(
                        "error: {}",
                        rgit_unpack::messages::not_uptodate_file(&lossy(&p))
                    ));
                    return Ok(Attempt::Failed);
                }
                Ok(Attempt::Memory(r, lines))
            }
            "octopus" => Ok(Attempt::Failed),
            _ => {
                let xopts = self.opts.strategy_options.clone();
                let action = self.opts.action.clone();
                let code = self
                    .host
                    .run_strategy(name, &xopts, bases, theirs, &action)?;
                match code {
                    0 => Ok(Attempt::Applied(true)),
                    1 => Ok(Attempt::Applied(false)),
                    _ => {
                        if !several {
                            self.host.rewind()?;
                        }
                        Ok(Attempt::Failed)
                    }
                }
            }
        }
    }

    /// Between attempts: the index and work tree go back to `HEAD` when a
    /// custom strategy changed them, and saved local changes come back
    /// (git resets to `HEAD`, which shows in the reflog, and applies them).
    fn restore_state(
        &mut self,
        head: ObjectId,
        applied: bool,
        saved: bool,
    ) -> Result<(), H::Error> {
        if applied {
            self.host.rewind()?;
        }
        if saved {
            self.update_head(head, Some(head), msg::UPDATING_HEAD)?;
        }
        Ok(())
    }

    /// Whether the index or the work tree differ from `HEAD`.
    fn has_local_changes(&mut self, head_tree: ObjectId) -> Result<bool, H::Error> {
        if !self.staged_changes(head_tree)?.is_empty() {
            return Ok(true);
        }
        Ok(self.host.first_changed(None)?.is_some())
    }

    /// The number of unmerged index entries.
    fn unmerged_count(&mut self) -> Result<usize, H::Error> {
        let index = self.host.index()?;
        Ok(index
            .entries()
            .iter()
            .filter(|e| e.stage() != Stage::MERGED)
            .count())
    }

    /// The first of `paths` whose work tree file differs from its index
    /// entry.
    fn first_not_uptodate(&mut self, paths: &[Vec<u8>]) -> Result<Option<Vec<u8>>, H::Error> {
        if paths.is_empty() {
            return Ok(None);
        }
        self.host.first_changed(Some(paths))
    }

    /// The end of a merge by a custom strategy: the result is what it
    /// left in the index; `clean` is what its exit code said.
    fn finish_applied(
        &mut self,
        head: ObjectId,
        parents: Vec<ObjectId>,
        theirs: &[Head],
        clean: bool,
    ) -> Result<Outcome, H::Error> {
        let index = self.host.index()?;
        let mut conflicts: Vec<rgit_merge::ConflictedPath> = Vec::new();
        for e in index.entries() {
            let stage = e.stage().get();
            if stage == 0 {
                continue;
            }
            if conflicts.last().is_none_or(|c| c.path != e.path()) {
                conflicts.push(rgit_merge::ConflictedPath {
                    path: e.path().to_vec(),
                    stages: [None; 3],
                });
            }
            let c = conflicts.last_mut().expect("just pushed");
            c.stages[usize::from(stage) - 1] = Some(rgit_merge::Version {
                mode: e.mode.0,
                oid: e.id,
            });
        }
        let clean = clean && conflicts.is_empty();
        let tree = if clean {
            let r = rgit_commit::write_tree(
                self.host.repo().odb(),
                &index,
                &rgit_commit::WriteTreeOptions::default(),
            );
            r.map_err(|e| self.fatal_err(&e))?
        } else {
            self.tree_of(&head)?
        };
        let result = MergeResult {
            tree,
            clean,
            conflicts,
            messages: Vec::new(),
            rename_limit_needed: None,
        };
        self.finish(head, parents, theirs, result, None, true)
    }

    /// The common end of a merge that was not a fast-forward: the index
    /// and work tree move from `HEAD` (`head`) to `result`, then the
    /// state files, the commit with `parents` (or the stop before it)
    /// and the messages.
    ///
    /// `lines` is the output of the strategy (`None`: reported already);
    /// `applied` when the index and work tree hold the result already.
    fn finish(
        &mut self,
        head: ObjectId,
        parents: Vec<ObjectId>,
        theirs: &[Head],
        result: MergeResult,
        lines: Option<&[Line]>,
        applied: bool,
    ) -> Result<Outcome, H::Error> {
        let head_tree = self.tree_of(&head)?;
        let their_ids: Vec<ObjectId> = theirs.iter().map(|h| h.commit).collect();
        // The index and work tree are updated before the messages appear.
        if !applied
            && !self
                .host
                .checkout(head_tree, result.tree, Some(&result), None)?
        {
            let m = msg::strategy_failed(&self.strategy);
            self.host.err(&m);
            self.host.keep_local_state(head_tree)?;
            self.restore_autostash()?;
            return Ok(self.failed(m));
        }
        if let Some(lines) = lines {
            self.print_lines(lines);
        }
        self.host.advise_result(&result)?;
        if is_ort(&self.strategy) {
            self.write_file(
                "AUTO_MERGE",
                format!("{}\n", result.tree.to_hex()).as_bytes(),
            )?;
        }

        let comment = self.host.comment()?;
        let mut message = self.message(theirs, head)?;
        if self.opts.signoff {
            message = self.signoff(&message, &comment)?;
            self.trim_final = false;
        }
        if !result.clean {
            if parents[0] != head {
                // An octopus fast-forwarded to its first head before the
                // conflict.
                self.update_head(parents[0], Some(head), msg::FAST_FORWARD)?;
            }
            let mut block = Vec::new();
            if self.opts.cleanup == Cleanup::Scissors {
                // config/merge: scissors go before the conflicts so that the
                // block is cut off when the message is edited.
                block.push(b'\n');
                block.extend_from_slice(&scissors_block(&comment));
                block.extend_from_slice(comment.as_bytes());
            }
            block.extend_from_slice(&super::conflicts_block(
                &comment,
                result.conflicts.iter().map(|c| c.path.as_slice()),
                self.host.repo().quote_path(),
            ));
            if self.opts.squash {
                self.write_squash_msg(&their_ids, head)?;
                self.write_file("MERGE_MSG", &block)?;
                self.host.out(msg::SQUASH_NOT_UPDATING);
            } else {
                let mut m = message.clone();
                m.extend_from_slice(&block);
                self.write_merge_state(&parents[1..], &m)?;
            }
            self.host.rerere()?;
            self.host.out(msg::AUTOMATIC_FAILED);
            self.autostash_pending();
            return Ok(Outcome::Conflicts { result });
        }
        if self.opts.squash {
            self.write_squash_msg(&their_ids, head)?;
            if !self.opts.quiet {
                self.host.out(msg::SQUASH_NOT_UPDATING);
            }
            self.post_merge()?;
            self.host.err(msg::WENT_WELL);
            return Ok(Outcome::Staged { tree: result.tree });
        }
        if !self.opts.commit {
            self.write_merge_state(&parents[1..], &message)?;
            self.host.err(msg::WENT_WELL);
            self.autostash_pending();
            return Ok(Outcome::Staged { tree: result.tree });
        }
        let mergetags = core::mergetags(theirs, &parents);
        self.commit(
            head,
            head_tree,
            &parents,
            result.tree,
            message,
            &comment,
            mergetags,
        )
    }

    /// The octopus strategy: the heads are merged one after the other
    /// (fast-forwarding while nothing was merged yet); only the last one
    /// may leave conflicts (git-merge(1), MERGE STRATEGIES).
    fn octopus(&mut self, head: ObjectId, heads: Vec<Head>) -> Result<Outcome, H::Error> {
        self.create_autostash()?;
        let head_tree = self.tree_of(&head)?;
        if self.strategy == "ours" {
            let mut parents = vec![head];
            parents.extend(heads.iter().map(|h| h.commit));
            return self.finish(head, parents, &heads, clean(head_tree), Some(&[]), false);
        }
        let staged = self.staged_changes(head_tree)?;
        if !staged.is_empty() {
            self.print_staged(&staged);
            let m = msg::strategy_failed(&self.strategy);
            self.host.err(&m);
            return Ok(Outcome::Failed {
                message: m,
                paths: staged,
            });
        }
        let named: Vec<(ObjectId, &str)> =
            heads.iter().map(|h| (h.commit, h.arg.as_str())).collect();
        let fast_forward = self.opts.fast_forward != FastForward::Never;
        let run = {
            let odb = Arc::clone(&self.host.repo().odb);
            let commits = ObjectCommits {
                objects: &*odb,
                shallow: self.shallow(),
                // Only merge bases are asked for.
                label: Box::new(|id: &ObjectId| id.to_hex().into_bytes()),
                graph: None,
            };
            let not_a_commit = |c: &ObjectId| rgit_merge::messages::not_a_commit(&c.to_hex());
            let run = strategy::octopus(
                &*odb,
                &commits,
                head,
                head_tree,
                &named,
                fast_forward,
                |i| self.engine_options(&heads[i]).map_err(Err),
                |c| match odb.read_object(c) {
                    Ok(Some(rgit_object::Object::Commit(commit))) => {
                        commit.tree().map_err(|_| Ok(not_a_commit(c)))
                    }
                    _ => Err(Ok(not_a_commit(c))),
                },
                |e| Ok(e.to_string()),
            );
            match run {
                Ok(r) => r,
                Err(Err(e)) => return Err(e),
                Err(Ok(m)) => return Err(self.fatal(m)),
            }
        };
        if run.failed {
            self.host.out_raw(&run.out);
            self.host
                .err(&format!("fatal: {}", msg::MERGE_PROGRAM_FAILED));
            let m = msg::strategy_failed(&self.strategy);
            self.host.err(&m);
            return Ok(self.failed(m));
        }
        self.host.out_raw(&run.out);
        let merged = run.merged;
        let result = match run.conflicted {
            Some(r) => r,
            None => clean(run.tree),
        };
        if merged.len() == 1 {
            // Every head was a fast-forward.
            let theirs = heads
                .into_iter()
                .find(|h| h.commit == merged[0])
                .expect("the head fast-forwarded to");
            return self.fast_forward(head, &theirs);
        }
        let theirs: Vec<Head> = heads
            .into_iter()
            .filter(|h| merged.contains(&h.commit))
            .collect();
        let lines = engine_lines(&result);
        self.finish(head, merged, &theirs, result, Some(&lines), false)
    }

    /// The shortlog part of the message.
    fn log_part(&mut self, theirs: &[Head], head: ObjectId) -> Vec<u8> {
        if self.opts.log == 0 {
            return Vec::new();
        }
        let me = self.host.current_idents();
        let comment = self.host.comment().unwrap_or_else(|_| "#".to_owned());
        core::log_part(
            self.host.repo(),
            theirs,
            Some(&head),
            self.opts.log,
            &me,
            &comment,
        )
    }

    /// The messages of the annotated tags among `theirs`, signatures
    /// checked.
    fn tag_part(&mut self, theirs: &[Head]) -> Vec<u8> {
        let comment = self.host.tag_comment();
        let host = &mut *self.host;
        core::tag_part(theirs, &comment, |raw| {
            let (payload, signature) = crate::signature::tag_signature(raw)?;
            host.check_tag_signature(&payload, &signature)
        })
    }

    /// The message of the merge commit before editing.
    fn message(&mut self, theirs: &[Head], head: ObjectId) -> Result<Vec<u8>, H::Error> {
        if let Some(mut m) = self.host.given_message()? {
            let log = self.log_part(theirs, head);
            self.trim_final = self.host.given_message_added_newline() || !log.is_empty();
            m.extend_from_slice(&log);
            return Ok(m);
        }
        self.trim_final = true;
        let into = match &self.opts.into_name {
            Some(n) => n.clone(),
            None => match self.opts.branch.as_deref() {
                Some(b) => b.strip_prefix("refs/heads/").unwrap_or(b).to_owned(),
                None => "HEAD".to_owned(),
            },
        };
        // Branch names that are not UTF-8 go into the message as their
        // bytes.
        let title = core::title(&self.host.repo().config, theirs, &into);
        let mut out = rgit_bstr::to_bytes(&title).into_owned();
        out.push(b'\n');
        out.extend_from_slice(&self.tag_part(theirs));
        out.extend_from_slice(&self.log_part(theirs, head));
        Ok(out)
    }

    fn signoff(&mut self, message: &[u8], comment: &str) -> Result<Vec<u8>, H::Error> {
        let committer = self.host.ident(Role::Committer)?;
        let line = crate::commit::signoff_line(&committer);
        let conf = self.host.trailer_config()?;
        Ok(rgit_trailer::append_signoff(
            message,
            &line,
            &conf,
            comment.as_bytes(),
        ))
    }

    /// Writes the state file `name`; a root reference (`AUTO_MERGE`,
    /// `MERGE_AUTOSTASH`) goes into the stack of a reftable repository.
    fn write_file(&mut self, name: &str, data: &[u8]) -> Result<(), H::Error> {
        let r = rgit_refs::write_root_ref_file(
            self.host.git_dir(),
            name,
            data,
            self.host.repo().shared(),
        );
        r.map_err(|e| self.fatal_err(&e))
    }

    /// `MERGE_HEAD`, `MERGE_MSG` and `MERGE_MODE`.
    fn write_merge_state(&mut self, theirs: &[ObjectId], message: &[u8]) -> Result<(), H::Error> {
        let ids: String = theirs.iter().map(|t| format!("{}\n", t.to_hex())).collect();
        self.write_file("MERGE_HEAD", ids.as_bytes())?;
        self.write_file("MERGE_MSG", message)?;
        let mode: &[u8] = if self.opts.fast_forward == FastForward::Never {
            b"no-ff"
        } else {
            b""
        };
        self.write_file("MERGE_MODE", mode)
    }

    fn write_squash_msg(&mut self, theirs: &[ObjectId], head: ObjectId) -> Result<(), H::Error> {
        let m = self.host.squash_message(theirs, head)?;
        self.write_file("SQUASH_MSG", &m)
    }

    fn post_merge(&mut self) -> Result<(), H::Error> {
        let flag = if self.opts.squash { "1" } else { "0" };
        let action = self.opts.action.clone();
        self.host
            .hook("post-merge", &[flag], None, false, &action)?;
        // A squash leaves the commit (and the autostash) to the user.
        if self.opts.squash {
            self.autostash_pending();
        } else {
            self.host.auto_maintenance(self.opts.quiet);
            if self.stash.is_some() {
                if let Some(stash) = take_autostash(self.host.git_dir()) {
                    self.host.apply_stash(&stash)?;
                }
                // Unlike `commit` and `--abort`, a merge that is done
                // leaves no AUTO_MERGE from applying the stash.
                let _ = rgit_refs::remove_root_ref_file(self.host.git_dir(), "AUTO_MERGE");
            }
        }
        Ok(())
    }

    /// `--autostash`: stashes the local changes, if any, before the index
    /// and work tree move; the stash is recorded in `MERGE_AUTOSTASH`.
    fn create_autostash(&mut self) -> Result<(), H::Error> {
        if !self.opts.autostash || self.stash.is_some() {
            return Ok(());
        }
        if let Some(hex) = self.host.stash()? {
            self.write_file("MERGE_AUTOSTASH", format!("{hex}\n").as_bytes())?;
            self.stash = Some(hex);
        }
        Ok(())
    }

    /// The merge failed: the local changes come back from the stash (the
    /// application's `AUTO_MERGE` stays, as with git).
    fn restore_autostash(&mut self) -> Result<(), H::Error> {
        if let Some(hex) = self.stash.take() {
            let _ = rgit_refs::remove_root_ref_file(self.host.git_dir(), "MERGE_AUTOSTASH");
            self.host.apply_stash(&hex)?;
        }
        Ok(())
    }

    /// The merge stopped before its commit: the stash waits for it.
    fn autostash_pending(&mut self) {
        if self.stash.is_some() {
            self.host.out(msg::APPLY_STASH_WHEN_FINISHED);
        }
    }

    /// Creates the merge commit of a clean merge, with the `mergetag`
    /// headers of merged signed tags.
    #[allow(clippy::too_many_arguments)]
    fn commit(
        &mut self,
        head: ObjectId,
        head_tree: ObjectId,
        parents: &[ObjectId],
        tree: ObjectId,
        message: Vec<u8>,
        comment: &str,
        mergetags: Vec<rgit_object::Header>,
    ) -> Result<Outcome, H::Error> {
        let use_editor = self.opts.edit;
        let action = self.opts.action.clone();
        if self.opts.verify
            && !self
                .host
                .hook("pre-merge-commit", &[], Some(use_editor), true, &action)?
        {
            self.write_merge_state(&parents[1..], &message)?;
            self.host.err(msg::NOT_COMMITTING);
            return Ok(Outcome::NotCommitted);
        }
        let mut message = message;
        if self.trim_final && !use_editor && message.ends_with(b"\n") {
            message.pop();
        }
        let mut file = message.clone();
        if use_editor {
            if self.opts.cleanup == Cleanup::Scissors {
                file.extend_from_slice(&scissors_block(comment));
            }
            file.extend_from_slice(msg::edit_template(comment).as_bytes());
        }
        self.write_merge_state(&parents[1..], &file)?;
        let merge_msg = rgit_fs::path::join(&self.host.repo().setup.git_dir, "MERGE_MSG");
        let merge_msg_arg = merge_msg.to_string_lossy().into_owned();
        if !self.host.hook(
            "prepare-commit-msg",
            &[&merge_msg_arg, "merge"],
            Some(use_editor),
            true,
            &action,
        )? {
            self.host.err(msg::NOT_COMMITTING);
            return Ok(Outcome::NotCommitted);
        }
        let path = rgit_fs::path::join(self.host.git_dir(), "MERGE_MSG");
        if use_editor && !self.host.edit(&path)? {
            self.host.err(msg::NOT_COMMITTING);
            return Ok(Outcome::NotCommitted);
        }
        if self.opts.verify
            && !self.host.hook(
                "commit-msg",
                &[&merge_msg_arg],
                Some(use_editor),
                true,
                &action,
            )?
        {
            self.host.err(msg::NOT_COMMITTING);
            return Ok(Outcome::NotCommitted);
        }
        let edited = match std::fs::read(&path) {
            Ok(m) => m,
            Err(e) => return Err(self.fatal_err(&e)),
        };
        let cleanup = self.opts.cleanup;
        let mode = cleanup.resolve(use_editor);
        let mut cleaned = edited;
        if use_editor && cleanup == Cleanup::Scissors {
            cmsg::cut_at_scissors(&mut cleaned, comment);
        }
        let cleaned = cmsg::cleanup(&cleaned, mode, comment);
        let strip = (mode == Cleanup::Strip).then_some(comment.as_bytes());
        if cmsg::is_empty(&cleaned, strip) {
            self.host.err(&format!("error: {}", msg::EMPTY_MESSAGE));
            self.host.err(msg::NOT_COMMITTING);
            return Ok(Outcome::NotCommitted);
        }

        let author = self.host.ident(Role::Author)?;
        let committer = self.host.ident(Role::Committer)?;
        let encoding = crate::commit::commit_encoding(&self.host.repo().config);
        // A message that is not UTF-8 (a branch name in Latin-1) is
        // warned about and stored with its bytes read as Latin-1, as
        // `commit` does.
        let cleaned = if encoding.is_none() && !cmsg::is_utf8(&cleaned) {
            self.host.err(rgit_commit::messages::NOT_UTF8_WARNING);
            cmsg::fix_utf8(&cleaned)
        } else {
            cleaned
        };
        let mut new = rgit_object::Commit::new(
            tree,
            parents,
            &author,
            &committer,
            encoding.as_deref(),
            mergetags,
            cleaned,
        );
        if let Some(signature) = self.host.sign(&new.serialize(), &committer)? {
            crate::commit::add_signature(&mut new, self.host.repo().hash, signature);
        }
        let made_by = self
            .made_by
            .clone()
            .unwrap_or_else(|| msg::made_by(&self.strategy));
        let odb = Arc::clone(&self.host.repo().odb);
        let reflog = msg::reflog(&action, &made_by);
        let recorded = self.host.with_refs(|store, hooks| {
            crate::commit::write_and_move_head::<std::convert::Infallible>(
                &odb,
                store,
                hooks,
                &new,
                Some(head),
                reflog,
            )
        })?;
        let oid = match recorded {
            Ok(oid) => oid,
            Err(crate::commit::RecordError::Write(e)) => return Err(self.fatal_err(&e)),
            Err(crate::commit::RecordError::Ref(e)) => return Err(self.fatal_err(&e)),
            Err(crate::commit::RecordError::Sign(never)) => match never {},
        };
        for f in ["MERGE_HEAD", "MERGE_MSG", "MERGE_MODE", "AUTO_MERGE"] {
            let _ = rgit_refs::remove_root_ref_file(self.host.git_dir(), f);
        }
        if !self.opts.quiet {
            self.host.out(&made_by);
            if self.opts.show_stat {
                self.host.print_stat(head_tree, tree, self.opts.compact)?;
            }
        }
        self.post_merge()?;
        Ok(Outcome::Merged { commit: oid })
    }
}

/// The paths of `index` that differ from the entries `tree` (of `HEAD`'s
/// tree), in order: staged changes.
fn staged_paths(index: &Index, tree: &[rgit_index::Entry]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let entries = index.entries();
    let (mut i, mut t) = (0, 0);
    while i < entries.len() || t < tree.len() {
        let order = match (entries.get(i), tree.get(t)) {
            (Some(e), Some(x)) => e.path().cmp(x.path()),
            (Some(_), None) => std::cmp::Ordering::Less,
            _ => std::cmp::Ordering::Greater,
        };
        match order {
            std::cmp::Ordering::Less => {
                out.push(entries[i].path().to_vec());
                i += 1;
            }
            std::cmp::Ordering::Greater => {
                out.push(tree[t].path().to_vec());
                t += 1;
            }
            std::cmp::Ordering::Equal => {
                let (e, x) = (&entries[i], &tree[t]);
                if e.mode != x.mode || e.id != x.id || e.flags.intent_to_add {
                    out.push(e.path().to_vec());
                }
                i += 1;
                t += 1;
            }
        }
    }
    out
}
