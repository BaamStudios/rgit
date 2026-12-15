// SPDX-License-Identifier: MIT
//! `git am` and the `apply` back end of `git rebase` for the library: the
//! session of [`rgit_porcelain::am`] (`.git/rebase-apply` in git's layout)
//! with a host that applies the patches ([`Repository::apply`]), merges
//! and commits in-process.

use rgit_porcelain::sequencer::steps;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bstr::ByteSlice as _;
use rgit_hash::ObjectId;
use rgit_merge::MergeResult;
use rgit_object::ObjectKind;
use rgit_porcelain::am::{self as session, Author, Given, Keep, Settings, mailbox, state};
use rgit_porcelain::messages::am as msg;

use super::custom::MergeHooks;
use super::sequence::{RebaseOutcome, SequenceOutcome};
use super::work::{Move, conflict};
use super::{MergeConflict, conflicts_of, merge_error};
use crate::{
    ApplyOptions, ApplyTarget, Diagnostic, Error, Level, Repository, Result, WhitespaceAction,
};

/// The state directory of `git am` and of `git rebase --apply`.
const DIR: &str = "rebase-apply";

/// What [`Repository::am`] does with a mail that has no patch
/// (`--empty`).
///
/// ```
/// let options = rgit::AmOptions::new().empty(rgit::AmEmpty::Drop);
/// # let _ = options;
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum AmEmpty {
    /// Stop with [`AmOutcome::Empty`] (git's default).
    #[default]
    Stop,
    /// Leave the mail out (`--empty=drop`).
    Drop,
    /// Record an empty commit with the mail's message (`--empty=keep`).
    Keep,
}

/// The format of the mailbox given to [`Repository::am`]
/// (`--patch-format`).
///
/// ```
/// let options = rgit::AmOptions::new().format(rgit::AmFormat::Mboxrd);
/// # let _ = options;
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum AmFormat {
    /// An mbox: mails that start with a `From ` line (or a single mail).
    Mbox,
    /// An mboxrd: an mbox whose `>From ` lines in the bodies are quoted
    /// (`git format-patch --pretty=mboxrd`).
    Mboxrd,
    /// One StGit patch.
    Stgit,
    /// One `hg export` patch.
    Hg,
}

/// How [`Repository::am`] applies a mailbox, and the options of
/// [`Repository::am_continue`] and [`Repository::am_skip`] for the
/// current mail.
///
/// Options set for [`Repository::am`] are kept in the session and hold
/// for every mail; options set for a continue or skip hold for the
/// current mail only (as with `git am --continue <options>`). Options not
/// set come from the session or from the configuration (`am.threeWay`,
/// `am.messageId`, `am.keepCR`).
///
/// ```
/// let options = rgit::AmOptions::new()
///     .three_way(true)
///     .signoff(true)
///     .whitespace(rgit::WhitespaceAction::Fix);
/// # let _ = options;
/// ```
#[derive(Debug, Clone, Default)]
#[must_use]
pub struct AmOptions {
    three_way: Option<bool>,
    signoff: Option<bool>,
    keep: Option<Keep>,
    message_id: Option<bool>,
    scissors: Option<bool>,
    utf8: Option<bool>,
    empty: AmEmpty,
    ignore_date: bool,
    committer_date_is_author_date: bool,
    apply_opts: Option<Vec<String>>,
    format: Option<AmFormat>,
    keep_cr: Option<bool>,
    run_hooks: bool,
    cancel: Option<crate::Cancel>,
    /// The signature of a rebase with the apply back end: its callback,
    /// else its `-S[<key>]`.
    signer: Option<super::pick_commit::Signer>,
    gpg_sign: Option<String>,
    /// `--[no-]rerere-autoupdate` of a rebase.
    rerere: Option<bool>,
}

impl AmOptions {
    /// The options of the `am` session of a rebase with the apply back
    /// end, as git passes them on (`--signoff`, the date options, `-S`).
    fn for_rebase(
        options: &steps::Settings,
        callbacks: &super::RebaseCallbacks,
        apply: Option<(&AmOptions, bool)>,
    ) -> AmOptions {
        let mut am = AmOptions::new()
            .run_hooks(callbacks.runs_hooks())
            .ignore_date(options.ignore_date)
            .committer_date_is_author_date(options.cdate_is_adate);
        if options.signoff {
            am = am.signoff(true);
        }
        // The `apply` options at the start; the session keeps them.
        if let Some((given, ignore_whitespace)) = apply {
            am.apply_opts.clone_from(&given.apply_opts);
            if ignore_whitespace {
                am = am.ignore_space_change(true);
            }
        }
        am.signer = callbacks.signer().cloned();
        am.gpg_sign.clone_from(&options.gpg_sign);
        am.rerere = options.rerere;
        am
    }

    /// The defaults: no three-way merge (unless `am.threeWay`), no
    /// sign-off, the mail's subject cleaned, the format detected, no
    /// hooks.
    pub fn new() -> AmOptions {
        AmOptions::default()
    }

    /// `-3`: when a patch does not apply, merge it three-way from the
    /// blobs its `index` lines name (if the repository has them); the
    /// conflicts stop the session with [`AmOutcome::Conflicts`].
    pub fn three_way(mut self, yes: bool) -> AmOptions {
        self.three_way = Some(yes);
        self
    }

    /// `--signoff`: add the committer's `Signed-off-by` trailer to each
    /// message.
    pub fn signoff(mut self, yes: bool) -> AmOptions {
        self.signoff = Some(yes);
        self
    }

    /// `-k`: keep the subject as it is (`[PATCH]` and the like are not
    /// removed).
    pub fn keep_subject(mut self, yes: bool) -> AmOptions {
        self.keep = Some(if yes { Keep::Yes } else { Keep::No });
        self
    }

    /// `--keep-non-patch`: remove only `[PATCH]` from the subject.
    pub fn keep_non_patch(mut self, yes: bool) -> AmOptions {
        self.keep = Some(if yes { Keep::NonPatch } else { Keep::No });
        self
    }

    /// `-m`: add the mail's `Message-ID` to the commit message.
    pub fn message_id(mut self, yes: bool) -> AmOptions {
        self.message_id = Some(yes);
        self
    }

    /// `-c` / `--no-scissors`: whether the message starts after a
    /// scissors line (`-- >8 --`); unset, `mailinfo.scissors` decides.
    pub fn scissors(mut self, yes: bool) -> AmOptions {
        self.scissors = Some(yes);
        self
    }

    /// `--no-utf8` with `false`: keep the message's bytes instead of
    /// re-coding it to `i18n.commitEncoding`.
    pub fn utf8(mut self, yes: bool) -> AmOptions {
        self.utf8 = Some(yes);
        self
    }

    /// `--empty`: what happens to a mail without a patch.
    pub fn empty(mut self, empty: AmEmpty) -> AmOptions {
        self.empty = empty;
        self
    }

    /// `--ignore-date`: the author date is the current time, not the
    /// mail's `Date`.
    pub fn ignore_date(mut self, yes: bool) -> AmOptions {
        self.ignore_date = yes;
        self
    }

    /// `--committer-date-is-author-date`.
    pub fn committer_date_is_author_date(mut self, yes: bool) -> AmOptions {
        self.committer_date_is_author_date = yes;
        self
    }

    fn push_apply(mut self, opt: String) -> AmOptions {
        self.apply_opts.get_or_insert_with(Vec::new).push(opt);
        self
    }

    /// `--whitespace`: what applying does with whitespace errors in the
    /// added lines ([`ApplyOptions::whitespace`]).
    pub fn whitespace(self, action: WhitespaceAction) -> AmOptions {
        let name = match action {
            WhitespaceAction::Ignore => "nowarn",
            WhitespaceAction::Warn => "warn",
            WhitespaceAction::Fix => "fix",
            WhitespaceAction::Error => "error-all",
            WhitespaceAction::ErrorFirst => "error",
        };
        self.push_apply(format!("--whitespace={name}"))
    }

    /// `-p<n>`: remove `n` leading path components ([`ApplyOptions::strip`]).
    pub fn strip(self, n: usize) -> AmOptions {
        self.push_apply(format!("-p{n}"))
    }

    /// `-C<n>`: require only `n` lines of context ([`ApplyOptions::context`]).
    pub fn context(self, n: usize) -> AmOptions {
        self.push_apply(format!("-C{n}"))
    }

    /// `--ignore-space-change` ([`ApplyOptions::ignore_space_change`]).
    pub fn ignore_space_change(self, yes: bool) -> AmOptions {
        if yes {
            self.push_apply("--ignore-space-change".into())
        } else {
            self
        }
    }

    /// `--directory=<root>`: put `root` before every path
    /// ([`ApplyOptions::directory`]).
    pub fn directory(self, root: impl Into<String>) -> AmOptions {
        let root = root.into();
        self.push_apply(format!("--directory={root}"))
    }

    /// `--include=<pattern>` ([`ApplyOptions::include`]).
    pub fn include(self, pattern: impl Into<String>) -> AmOptions {
        let pattern = pattern.into();
        self.push_apply(format!("--include={pattern}"))
    }

    /// `--exclude=<pattern>` ([`ApplyOptions::exclude`]).
    pub fn exclude(self, pattern: impl Into<String>) -> AmOptions {
        let pattern = pattern.into();
        self.push_apply(format!("--exclude={pattern}"))
    }

    /// `--patch-format`: the format of the mailbox; unset, it is
    /// detected from the first lines.
    pub fn format(mut self, format: AmFormat) -> AmOptions {
        self.format = Some(format);
        self
    }

    /// `--keep-cr`: keep the carriage returns at the ends of the lines
    /// of an mbox; unset, `am.keepCR` decides.
    pub fn keep_cr(mut self, yes: bool) -> AmOptions {
        self.keep_cr = Some(yes);
        self
    }

    /// Run the hooks of the repository: `applypatch-msg` (with the
    /// message file; a failure stops before the patch is applied) and
    /// `pre-applypatch` (a failure stops before the commit), both as
    /// [`Error::HookFailed`] with the session still in progress, and
    /// `post-applypatch`. Off by default.
    pub fn run_hooks(mut self, yes: bool) -> AmOptions {
        self.run_hooks = yes;
        self
    }

    /// Stop with [`Error::Cancelled`] once `cancel` is cancelled. The
    /// token is checked before the operation starts, so a cancelled
    /// operation leaves the repository as it was.
    ///
    /// ```
    /// let cancel = rgit::Cancel::new();
    /// let options = rgit::AmOptions::new().cancel(cancel.clone());
    /// cancel.cancel();
    /// # let _ = options;
    /// ```
    pub fn cancel(mut self, cancel: crate::Cancel) -> AmOptions {
        self.cancel = Some(cancel);
        self
    }

    fn given(&self) -> Given {
        Given {
            threeway: self.three_way,
            sign: self.signoff,
            keep: self.keep,
            message_id: self.message_id,
            scissors: self.scissors,
            utf8: self.utf8,
            apply_opts: self.apply_opts.clone(),
            rerere: self.rerere,
            ..Given::default()
        }
    }
}

/// What [`Repository::am`], [`Repository::am_continue`] and
/// [`Repository::am_skip`] did.
///
/// When the session stops, it stays in progress
/// ([`Operation::Am`](crate::Operation::Am)): fix things and call
/// [`Repository::am_continue`], or call [`Repository::am_skip`] or
/// [`Repository::am_abort`]. `patch` counts the mails from 1, `subject`
/// is the first line of the message the commit would get.
///
/// ```no_run
/// # fn main() -> rgit::Result<()> {
/// let repo = rgit::Repository::open(".")?;
/// let mbox = std::fs::read("series.mbox").unwrap();
/// if let rgit::AmOutcome::Conflicts { patch, conflicts, .. } =
///     repo.am(&mbox, &rgit::AmOptions::new().three_way(true))?
/// {
///     for c in &conflicts {
///         println!("patch {patch}: {}", c.path);
///     }
/// }
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum AmOutcome {
    /// Every mail was applied and committed.
    Applied {
        /// The commit `HEAD` points to now.
        head: Option<ObjectId>,
    },
    /// The patch did not apply and the three-way merge left conflicts in
    /// the index and the work tree. Resolve them, add the results to the
    /// index and call [`Repository::am_continue`].
    Conflicts {
        /// The number of the mail.
        patch: usize,
        /// Its subject.
        subject: String,
        /// The conflicted paths.
        conflicts: Vec<MergeConflict>,
    },
    /// The patch did not apply (without [`AmOptions::three_way`], or
    /// without the blobs a three-way merge needs); the diagnostics say
    /// why. Apply it by hand, add the result to the index and call
    /// [`Repository::am_continue`].
    Failed {
        /// The number of the mail.
        patch: usize,
        /// Its subject.
        subject: String,
    },
    /// The mail has no patch ([`AmEmpty::Stop`]), or a continue found
    /// nothing added to the index. Skip it with [`Repository::am_skip`].
    Empty {
        /// The number of the mail.
        patch: usize,
        /// Its subject.
        subject: String,
    },
}

/// How a run of the session ended.
enum Ended {
    Done,
    Stopped {
        conflicts: Option<Vec<MergeConflict>>,
        empty: bool,
    },
}

/// The library's side of an `am` session.
struct Lib<'r> {
    repo: &'r Repository,
    ignore_date: bool,
    cdate_is_adate: bool,
    hooks: Option<MergeHooks>,
    /// The signature of a rebase: its callback, else its `-S` option.
    signer: Option<super::pick_commit::Signer>,
    gpg_sign: Option<String>,
    /// The first word of the reflog messages (`am`, `rebase (pick)`).
    action: String,
    /// The three-way merge left conflicts.
    conflicts: Option<Vec<MergeConflict>>,
    /// The mail had no patch, or nothing was added on a continue.
    empty: bool,
}

/// The `apply` options of the session as [`ApplyOptions`].
fn apply_options(opts: &[String]) -> ApplyOptions {
    let mut o = ApplyOptions::new();
    for a in opts {
        if let Some(v) = a.strip_prefix("--whitespace=") {
            o = o.whitespace(match v {
                "nowarn" => WhitespaceAction::Ignore,
                "fix" | "strip" => WhitespaceAction::Fix,
                "error" | "error-all" => WhitespaceAction::Error,
                _ => WhitespaceAction::Warn,
            });
        } else if let Some(v) = a.strip_prefix("--directory=") {
            o = o.directory(v);
        } else if let Some(v) = a.strip_prefix("--include=") {
            o = o.include(v);
        } else if let Some(v) = a.strip_prefix("--exclude=") {
            o = o.exclude(v);
        } else if a == "--ignore-space-change" || a == "--ignore-whitespace" {
            o = o.ignore_space_change(true);
        } else if a == "--reject" {
            o = o.reject(true);
        } else if let Some(n) = a.strip_prefix("-C").and_then(|n| n.parse().ok()) {
            o = o.context(n);
        } else if let Some(n) = a.strip_prefix("-p").and_then(|n| n.parse().ok()) {
            o = o.strip(n);
        }
    }
    o
}

/// Whether `apply` refused the patch (as opposed to failing to run).
fn refused(e: &Error) -> bool {
    matches!(
        e,
        Error::Conflict { .. } | Error::Refused { .. } | Error::InvalidArgument { .. }
    )
}

/// Bytes as an environment value.
fn os(bytes: &[u8]) -> OsString {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt as _;
        OsString::from_vec(bytes.to_vec())
    }
    #[cfg(not(unix))]
    {
        OsString::from(String::from_utf8_lossy(bytes).into_owned())
    }
}

impl Lib<'_> {
    fn dir(&self) -> PathBuf {
        self.repo.state_path(DIR)
    }

    /// The diagnostics of a refused `apply` (`error: ...`).
    fn report(&self, e: Error) {
        let (message, mut notes) = match e {
            Error::Conflict {
                message,
                diagnostics,
                ..
            }
            | Error::Refused {
                message,
                diagnostics,
            } => (message, diagnostics),
            other => (other.to_string(), Vec::new()),
        };
        notes.push(Diagnostic {
            level: Level::Error,
            text: message,
        });
        self.repo.push_diagnostics(notes);
    }

    fn apply_with(&self, repo: &Repository, patch: &Path, options: &ApplyOptions) -> Result<bool> {
        let data = std::fs::read(patch).map_err(|e| Error::io(patch, e))?;
        match repo.apply(&data, options) {
            Ok(_) => Ok(true),
            Err(e) if refused(&e) => {
                self.report(e);
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }

    fn signature(
        &self,
        env: &dyn rgit_config::Environment,
        role: rgit_ident::ident::Role,
    ) -> Result<rgit_object::Signature> {
        use rgit_ident::ident::{IdentConfig, Resolver, Strictness};
        let config = IdentConfig::from_config(&self.repo.config)
            .map_err(|p| Error::config(p.stderr_text().trim_end()))?;
        let ident = Resolver::new(&config, env)
            .ident(role, Strictness::Strict)
            .map_err(|e| Error::config(e.stderr_text().trim_end()))?;
        let raw = ident.to_bstring();
        rgit_object::SignatureRef::parse(&raw)
            .and_then(|s| s.to_owned())
            .ok_or_else(|| Error::config(String::from_utf8_lossy(&raw)))
    }
}

impl session::Host for Lib<'_> {
    type Error = Error;

    fn shared(&self) -> rgit_fs::SharedRepository {
        self.repo.shared()
    }

    fn fatal(&mut self, message: String) -> Error {
        conflict(message)
    }

    fn exit(&mut self, _code: i32) -> Error {
        conflict(msg::PATCH_IS_EMPTY)
    }

    fn error(&mut self, message: String, _code: i32) -> Error {
        Error::Refused {
            message,
            diagnostics: Vec::new(),
        }
    }

    fn io_error(&mut self, error: std::io::Error) -> Error {
        Error::io(self.dir(), error)
    }

    fn out(&mut self, line: &str) {
        if line == msg::PATCH_IS_EMPTY || line == msg::NO_CHANGES {
            self.empty = true;
        }
    }

    fn out_raw(&mut self, _text: &[u8]) {}

    fn err(&mut self, line: &str) {
        let (level, text) = if let Some(t) = line.strip_prefix("warning: ") {
            (Level::Warning, t)
        } else {
            (Level::Error, line.strip_prefix("error: ").unwrap_or(line))
        };
        self.repo.push_diagnostics([Diagnostic {
            level,
            text: text.to_owned(),
        }]);
    }

    fn advise(&mut self, _text: &str) -> Result<()> {
        Ok(())
    }

    fn head(&mut self) -> Result<Option<ObjectId>> {
        Ok(self.repo.head_state()?.0)
    }

    fn tree_of(&mut self, commit: &ObjectId) -> Result<ObjectId> {
        self.repo.merge_commit_tree(commit)
    }

    fn original(&mut self, commit: &ObjectId) -> Option<(Vec<u8>, rgit_object::Signature)> {
        let c = self.repo.commit_object(commit).ok()?;
        let author = c.author().and_then(|a| a.to_owned())?;
        Some((c.message().to_vec(), author))
    }

    fn signoff(&mut self, message: &[u8]) -> Result<Vec<u8>> {
        let comment = self.repo.comment_string();
        self.repo.append_signoff(message, &comment)
    }

    fn apply_index(&mut self, patch: &Path, opts: &[String], quiet: bool) -> Result<bool> {
        let options = apply_options(opts).target(ApplyTarget::Both);
        if !quiet {
            return self.apply_with(self.repo, patch, &options);
        }
        let data = std::fs::read(patch).map_err(|e| Error::io(patch, e))?;
        match self.repo.apply(&data, &options) {
            Ok(_) => Ok(true),
            Err(e) if refused(&e) => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn build_fake_ancestor(&mut self, patch: &Path, opts: &[String], index: &Path) -> Result<bool> {
        let options = apply_options(opts).build_fake_ancestor(index);
        self.apply_with(self.repo, patch, &options)
    }

    fn apply_cached(&mut self, patch: &Path, opts: &[String], index: &Path) -> Result<bool> {
        let other = self.repo.with_index_file(index)?;
        let options = apply_options(opts).target(ApplyTarget::Index);
        let ok = self.apply_with(&other, patch, &options);
        self.repo.push_diagnostics(other.take_diagnostics());
        ok
    }

    fn write_tree(&mut self, index: &Path) -> Result<Option<ObjectId>> {
        let other = self.repo.with_index_file(index)?;
        let index = other.read_index()?;
        if index.has_conflicts() {
            return Ok(None);
        }
        let tree = rgit_commit::write_tree(
            &self.repo.odb,
            &index,
            &rgit_commit::WriteTreeOptions::default(),
        )
        .map_err(Error::corrupt)?;
        Ok(Some(tree))
    }

    fn index_info(&mut self, _base: &ObjectId, _head_tree: &ObjectId) -> Result<String> {
        // Printed only, and the library prints nothing.
        Ok(String::new())
    }

    fn three_way_merge(
        &mut self,
        base: &ObjectId,
        head_tree: &ObjectId,
        theirs: &ObjectId,
        subject: &str,
    ) -> Result<Option<MergeResult>> {
        let repo = self.repo;
        let mut opts = repo.engine_options(
            &[],
            [
                msg::FAKE_ANCESTOR_LABEL.as_bytes(),
                b"HEAD",
                subject.as_bytes(),
            ],
            false,
        )?;
        // The constructed base holds only the patched files, so git's am
        // does not look for directory renames.
        opts.directory_renames = rgit_merge::DirectoryRenames::False;
        opts.path_merge = Some(repo.merge_drivers(opts.renormalize, theirs)?);
        let result = rgit_merge::merge_trees(&*repo.odb, base, head_tree, theirs, &opts)
            .map_err(merge_error)?;
        if result.tree == ObjectId::empty_tree(repo.object_format()) {
            repo.odb
                .write(ObjectKind::Tree, b"")
                .map_err(Error::corrupt)?;
        }
        repo.move_to(*head_tree, result.tree, Some(&result), Move::Keep)?;
        if !result.clean {
            self.conflicts = Some(conflicts_of(&result));
        }
        Ok(Some(result))
    }

    fn rerere(&mut self, autoupdate: Option<bool>) -> Result<()> {
        self.repo.rerere_auto_with(autoupdate)
    }

    fn rerere_clear(&mut self) -> Result<()> {
        self.repo.rerere_clear()
    }

    fn commit(&mut self, message: &[u8], a: &Author) -> Result<ObjectId> {
        use rgit_ident::ident::Role;
        let repo = self.repo;
        let index = repo.require_merged_index(msg::UNMERGED)?;
        let tree =
            rgit_commit::write_tree(&repo.odb, &index, &rgit_commit::WriteTreeOptions::default())
                .map_err(Error::corrupt)?;
        drop(index);
        let head = repo.head_state()?.0;
        let mut author_env = rgit_config::OverlayEnv::new(Arc::clone(&repo.env));
        author_env
            .set("GIT_AUTHOR_NAME", os(&a.name))
            .set("GIT_AUTHOR_EMAIL", os(&a.email))
            .set(
                "GIT_AUTHOR_DATE",
                if self.ignore_date {
                    OsString::new()
                } else {
                    os(&a.date)
                },
            );
        let mut author = self.signature(&author_env, Role::Author)?;
        if self.ignore_date {
            // `--ignore-date` takes the clock, as git does.
            author.time = steps::now();
        }
        let mut committer_env = rgit_config::OverlayEnv::new(Arc::clone(&repo.env));
        if self.cdate_is_adate {
            committer_env.set("GIT_COMMITTER_DATE", format!("@{}", author.time));
        }
        let committer = self.signature(&committer_env, Role::Committer)?;
        let encoding = repo
            .config
            .string("i18n.commitencoding")
            .ok()
            .flatten()
            .map(|v| v.to_string())
            .filter(|e| {
                let e = e.to_ascii_lowercase().replace('-', "");
                !e.is_empty() && e != "utf8"
            })
            .map(String::into_bytes);
        let parents: Vec<ObjectId> = head.into_iter().collect();
        let new = rgit_commit::NewCommit {
            tree,
            parents: &parents,
            author: &author,
            committer: &committer,
            encoding: encoding.as_deref(),
            message,
        };
        let subject = String::from_utf8_lossy(state::first_line(message)).into_owned();
        let mut commit = new.to_commit();
        if !repo.sign_rebase_commit(
            self.signer.as_ref(),
            self.gpg_sign.as_deref(),
            &mut commit,
            &committer,
        )? {
            return Err(Error::Refused {
                message: rgit_porcelain::messages::FAILED_TO_WRITE_COMMIT.to_owned(),
                diagnostics: Vec::new(),
            });
        }
        repo.record_commit(commit, head, format!("{}: {subject}", self.action))
    }

    fn hook(&mut self, name: &str, args: &[String]) -> Result<bool> {
        let repo = self.repo;
        let action = self.action.clone();
        match self.hooks.as_mut() {
            Some(hooks) => {
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                hooks.run(repo, name, &args, None, false, &action)
            }
            None => Ok(true),
        }
    }

    fn rewritten(&mut self, list: &[u8]) -> Result<()> {
        // The notes as `notes.rewrite.rebase` says, `post-rewrite` with
        // the hooks.
        let run_hooks = self.hooks.is_some();
        self.repo.after_rewrite(
            list,
            run_hooks,
            &rgit_porcelain::messages::notes::added_by("rebase"),
        )
    }

    fn refresh_index(&mut self) -> Result<()> {
        Ok(())
    }

    fn dirty_paths(&mut self) -> Result<Vec<String>> {
        let repo = self.repo;
        let tree = match repo.head_state()?.0 {
            Some(h) => repo.merge_commit_tree(&h)?,
            None => ObjectId::empty_tree(repo.object_format()),
        };
        let index = repo.index_now()?;
        match repo.require_index_at(&index, &tree, "") {
            Ok(()) => Ok(Vec::new()),
            Err(Error::Conflict { paths, .. }) => Ok(paths
                .iter()
                .map(|p| p.to_str_lossy().into_owned())
                .collect()),
            Err(e) => Err(e),
        }
    }

    fn index_state(&mut self, head_tree: &ObjectId) -> Result<(bool, bool)> {
        let index = self.repo.index_now()?;
        if index.has_conflicts() {
            return Ok((true, false));
        }
        let same = rgit_porcelain::merge::index_matches_tree(&*self.repo.odb, &index, head_tree)
            .map_err(Error::corrupt)?;
        Ok((false, same))
    }

    fn reset_to_head(&mut self) -> Result<i32> {
        self.repo.rollback_to_head()?;
        Ok(0)
    }

    fn safe_to_reset(&mut self) -> Result<bool> {
        Ok(true)
    }

    fn reset_to_orig(&mut self, orig: Option<&str>) -> Result<i32> {
        let repo = self.repo;
        match orig {
            Some(o) => {
                let id = ObjectId::from_hex(repo.object_format(), o.as_bytes())
                    .map_err(Error::corrupt)?;
                // `reset --merge`, recorded as `am --abort`.
                let head = repo.head_state()?.0;
                let old = match head {
                    Some(h) => repo.merge_commit_tree(&h)?,
                    None => ObjectId::empty_tree(repo.object_format()),
                };
                let tree = repo.merge_commit_tree(&id)?;
                // `ORIG_HEAD` stays where the session started.
                repo.move_to(old, tree, None, Move::DiscardUnmerged)?;
                repo.move_head(id, head, "am --abort")?;
            }
            None => {
                // The session started on an unborn branch: back to an
                // empty index and no branch.
                let index = repo.index_now()?;
                let empty = ObjectId::empty_tree(repo.object_format());
                let tree = rgit_commit::write_tree(
                    &repo.odb,
                    &index,
                    &rgit_commit::WriteTreeOptions::default(),
                )
                .unwrap_or(empty);
                repo.move_to(tree, empty, None, Move::DiscardUnmerged)?;
                if let (None, Some(branch)) = repo.head_state()? {
                    let update =
                        rgit_refs::RefUpdate::delete(branch.as_str(), repo.object_format(), None);
                    let _ = repo.merge_update_ref(update, "am --abort");
                }
            }
        }
        Ok(0)
    }
}

/// What to run in a session.
enum Run {
    Start(Vec<Vec<u8>>),
    Continue,
    Skip,
}

impl Repository {
    /// Applies the mails of `mailbox` (an mbox as `git format-patch`
    /// writes it, an mboxrd, a StGit patch or an `hg export`) one commit
    /// each, as `git am` does: the author, the date and the message come
    /// from the mail, the patch is applied to the index and the work
    /// tree. The session is kept in `.git/rebase-apply`, in git's layout,
    /// so `git am --continue` can go on with it and the other way round.
    /// The library prints nothing: what `git am` reports goes to the
    /// diagnostics ([`Repository::take_diagnostics`]).
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let mbox = std::fs::read("series.mbox").unwrap();
    /// match repo.am(&mbox, &rgit::AmOptions::new().three_way(true))? {
    ///     rgit::AmOutcome::Applied { head } => println!("now at {head:?}"),
    ///     rgit::AmOutcome::Conflicts { patch, conflicts, .. } => {
    ///         println!("patch {patch}: {} conflicts", conflicts.len());
    ///     }
    ///     other => println!("stopped: {other:?}"),
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::BareRepository`] without a work tree, [`Error::Conflict`]
    /// when another operation is in progress or the index differs from
    /// `HEAD` (its paths), [`Error::InvalidArgument`] when the format of
    /// the mailbox cannot be told, [`Error::Refused`] for a message with a
    /// NUL byte, [`Error::HookFailed`] when a hook of
    /// [`AmOptions::run_hooks`] refuses (the session stays in progress),
    /// [`Error::Config`] without a committer identity.
    pub fn am(&self, mailbox: &[u8], options: &AmOptions) -> Result<AmOutcome> {
        crate::cancel::check(options.cancel.as_ref())?;
        self.require_work_dir()?;
        self.refuse_in_progress()?;
        let format = options.format.map(|f| match f {
            AmFormat::Mbox => mailbox::Format::Mbox,
            AmFormat::Mboxrd => mailbox::Format::Mboxrd,
            AmFormat::Stgit => mailbox::Format::Stgit,
            AmFormat::Hg => mailbox::Format::Hg,
        });
        let keep_cr = options
            .keep_cr
            .or_else(|| self.config.bool("am.keepcr").ok().flatten())
            .unwrap_or(false);
        let dates = rgit_date::DateContext::from_vars(|name| self.env.var(name));
        let mails = mailbox::split(
            vec![(None, mailbox.to_vec())],
            format,
            keep_cr,
            &dates,
            |p| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    p.display().to_string(),
                ))
            },
        )
        .map_err(|e| Error::io(self.git_dir(), e))?
        .ok_or_else(|| Error::InvalidArgument {
            argument: "mailbox".into(),
            message: msg::FORMAT_DETECTION_FAILED.into(),
        })?;
        let head = self.head_state()?.0;
        let tree = match head {
            Some(h) => self.merge_commit_tree(&h)?,
            None => ObjectId::empty_tree(self.object_format()),
        };
        let index = self.require_merged_index(msg::UNMERGED)?;
        self.require_index_at(&index, &tree, crate::messages::AM_DIRTY_INDEX)?;
        drop(index);
        let ended = self.run_am(Run::Start(mails), options, false, "am")?;
        self.am_outcome(ended)
    }

    /// Goes on with the `am` session after a stop (`git am --continue`):
    /// the index (with the conflicts resolved, or the patch applied by
    /// hand) is committed with the mail's message, then the remaining
    /// mails are applied. `options` hold for the current mail only.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// // ... resolve the conflicts and add the files ...
    /// repo.am_continue(&rgit::AmOptions::new())?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::Conflict`] when no `am` session is in progress or the
    /// index still has unmerged paths, and the errors of
    /// [`Repository::am`].
    pub fn am_continue(&self, options: &AmOptions) -> Result<AmOutcome> {
        self.require_am()?;
        crate::cancel::check(options.cancel.as_ref())?;
        self.require_merged_index(msg::UNMERGED)?;
        let ended = self.run_am(Run::Continue, options, false, "am")?;
        self.am_outcome(ended)
    }

    /// Drops the current mail and goes on with the next one (`git am
    /// --skip`): the index and the work tree go back to `HEAD`.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// repo.am_skip(&rgit::AmOptions::new())?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::Conflict`] when no `am` session is in progress or local
    /// changes are in the way, and the errors of [`Repository::am`].
    pub fn am_skip(&self, options: &AmOptions) -> Result<AmOutcome> {
        self.require_am()?;
        crate::cancel::check(options.cancel.as_ref())?;
        let ended = self.run_am(Run::Skip, options, false, "am")?;
        self.am_outcome(ended)
    }

    /// Ends the `am` session and returns to where it started (`git am
    /// --abort`): the branch, the index and the work tree go back. When
    /// `HEAD` moved since the session stopped, only the session is
    /// removed (with a warning in the diagnostics), as in git.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// repo.am_abort()?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::Conflict`] when no `am` session is in progress or local
    /// changes are in the way.
    pub fn am_abort(&self) -> Result<()> {
        self.require_am()?;
        let mut host = self.am_host(&AmOptions::new(), "am")?;
        let mut s = self.am_session(&mut host, Settings::default());
        s.load_settings();
        s.abort()?;
        Ok(())
    }

    /// Refuses when no `am` session (of `git am`, not of a rebase) is in
    /// progress.
    fn require_am(&self) -> Result<()> {
        self.require_work_dir()?;
        let dir = self.state_path(DIR);
        if !state::in_progress(&dir) || dir.join("rebasing").exists() {
            return Err(conflict(msg::NOT_RESUMING));
        }
        Ok(())
    }

    fn am_host(&self, options: &AmOptions, action: &str) -> Result<Lib<'_>> {
        Ok(Lib {
            repo: self,
            ignore_date: options.ignore_date,
            cdate_is_adate: options.committer_date_is_author_date,
            hooks: self.merge_hooks(options.run_hooks)?,
            signer: options.signer.clone(),
            gpg_sign: options.gpg_sign.clone(),
            action: action.to_owned(),
            conflicts: None,
            empty: false,
        })
    }

    fn am_session<'h, 'r>(
        &self,
        host: &'h mut Lib<'r>,
        settings: Settings,
    ) -> session::Session<'h, Lib<'r>> {
        session::Session::new(
            host,
            self.state_path(DIR),
            self.git_dir().to_path_buf(),
            self.config.clone(),
            self.object_format(),
            settings,
        )
    }

    /// Runs the session: a new one with the mails, or a continue or skip.
    fn run_am(&self, run: Run, options: &AmOptions, rebasing: bool, action: &str) -> Result<Ended> {
        let mut host = self.am_host(options, action)?;
        let flag = |key: &str| self.config.bool(key).ok().flatten().unwrap_or(false);
        let defaults = Settings {
            threeway: rebasing || flag("am.threeway"),
            message_id: flag("am.messageid"),
            ..Settings::default()
        };
        let mut s = self.am_session(&mut host, defaults);
        s.no_verify = !options.run_hooks;
        s.rebasing = rebasing;
        s.empty = match options.empty {
            AmEmpty::Stop => session::Empty::Stop,
            AmEmpty::Drop => session::Empty::Drop,
            AmEmpty::Keep => session::Empty::Keep,
        };
        let given = options.given();
        let result = match run {
            Run::Start(mails) => {
                s.saved.apply(&given);
                s.cur = s.saved.clone();
                s.start(&mails)
            }
            Run::Continue | Run::Skip => {
                s.load_settings();
                s.cur.apply(&given);
                s.rebasing |= s.dir.join("rebasing").exists();
                if matches!(run, Run::Continue) {
                    s.resolved(false)
                } else {
                    s.skip()
                }
            }
        };
        drop(s);
        match result {
            Ok(0) => Ok(Ended::Done),
            Ok(1) => Err(host
                .hooks
                .as_mut()
                .and_then(|h| h.failed.take())
                .unwrap_or_else(|| conflict("a hook refused the patch"))),
            Ok(_) => Ok(Ended::Stopped {
                conflicts: host.conflicts,
                empty: host.empty,
            }),
            Err(_) if host.empty => Ok(Ended::Stopped {
                conflicts: None,
                empty: true,
            }),
            Err(e) => Err(e),
        }
    }

    /// The mail the session stopped at: its number and subject.
    fn am_current(&self) -> (usize, String) {
        let dir = self.state_path(DIR);
        let message = std::fs::read(dir.join("final-commit")).unwrap_or_default();
        (
            state::number(&dir, "next"),
            String::from_utf8_lossy(state::first_line(&message)).into_owned(),
        )
    }

    fn am_outcome(&self, ended: Ended) -> Result<AmOutcome> {
        Ok(match ended {
            Ended::Done => AmOutcome::Applied {
                head: self.head_state()?.0,
            },
            Ended::Stopped { conflicts, empty } => {
                let (patch, subject) = self.am_current();
                match conflicts {
                    _ if empty => AmOutcome::Empty { patch, subject },
                    Some(conflicts) => AmOutcome::Conflicts {
                        patch,
                        subject,
                        conflicts,
                    },
                    None => AmOutcome::Failed { patch, subject },
                }
            }
        })
    }

    // ------------------------------------------------------------------
    // The apply back end of rebase.

    /// `git rebase --apply`: the commits as mails (as `format-patch
    /// --full-index --no-renames` writes them), replayed by an `am`
    /// session in rebasing mode after `HEAD` was detached at `onto`.
    pub(super) fn rebase_with_apply(
        &self,
        commits: &[ObjectId],
        plan: ApplyPlan<'_>,
    ) -> Result<RebaseOutcome> {
        let mut mails = Vec::new();
        for id in commits {
            mails.push(self.rebase_mail(id)?);
        }
        let onto_tree = self.merge_commit_tree(&plan.onto)?;
        self.move_to(plan.head_tree, onto_tree, None, Move::Keep)?;
        self.write_orig_head(plan.orig_head)?;
        let onto_name = crate::refs::backend_name(plan.onto_arg);
        self.detach_head(plan.onto, &format!("rebase (start): checkout {onto_name}"))?;
        self.rebase_post_checkout(plan.callbacks.runs_hooks(), plan.orig_head, plan.onto)?;
        let dir = self.state_path(DIR);
        std::fs::create_dir_all(&dir).map_err(|e| Error::io(&dir, e))?;
        let f = |name: &str, data: String| {
            let path = dir.join(name);
            std::fs::write(&path, rgit_bstr::to_bytes(&data)).map_err(|e| Error::io(path, e))
        };
        f("head-name", format!("{}\n", plan.head_name))?;
        f("onto", format!("{}\n", plan.onto.to_hex()))?;
        f("orig-head", format!("{}\n", plan.orig_head.to_hex()))?;
        // The options for `--continue` (the apply back end has no
        // `--empty`).
        let commit_options = steps::Settings {
            empty: steps::Empty::Stop,
            ..plan.commit_options.clone()
        };
        commit_options.write(&dir).map_err(|e| Error::io(&dir, e))?;
        let names = RebaseNames {
            head_name: plan.head_name.to_owned(),
            onto: plan.onto,
            autostash: plan.autostash.map(str::to_owned),
        };
        if let Some(hex) = plan.autostash {
            f("autostash", format!("{hex}\n"))?;
        }
        let options = AmOptions::for_rebase(
            &commit_options,
            plan.callbacks,
            Some((plan.am, plan.ignore_whitespace)),
        );
        let ended = self.run_am(Run::Start(mails), &options, true, "rebase (pick)")?;
        Ok(match self.rebase_apply_outcome(ended, &names)? {
            SequenceOutcome::Completed { head } => {
                let head = head.unwrap_or(plan.onto);
                if plan.fast_forward {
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
            SequenceOutcome::Stopped { commit, head } => RebaseOutcome::Stopped { commit, head },
            SequenceOutcome::ExecFailed { command, head } => {
                RebaseOutcome::ExecFailed { command, head }
            }
            // Only `continue_operation` of an `am` session returns it.
            SequenceOutcome::Am { .. } => unreachable!("am outcome of a rebase"),
        })
    }

    /// The mail of commit `id` for the apply back end: the `From <id>`
    /// line (the session takes the message and the author from the
    /// commit), the subject and the patch.
    fn rebase_mail(&self, id: &ObjectId) -> Result<Vec<u8>> {
        let commit = self.commit_object(id)?;
        let tree = commit.tree().map_err(Error::corrupt)?;
        let parents = commit.parents().map_err(Error::corrupt)?;
        let parent = match parents.first() {
            Some(p) => Some(self.merge_commit_tree(p)?),
            None => None,
        };
        let diff = self.diff(
            crate::DiffOptions::tree_to_tree(parent, Some(tree))
                .renames(false)
                .binary_patch(true)
                .full_index(true),
        )?;
        let mut patch = Vec::new();
        diff.write_patch(&mut patch)?;
        let mut mail = crate::messages::mbox_from_line(id).into_bytes();
        if let Some(a) = commit.author() {
            mail.extend_from_slice(b"From: ");
            mail.extend_from_slice(a.name);
            mail.extend_from_slice(b" <");
            mail.extend_from_slice(a.email);
            mail.extend_from_slice(b">\n");
        }
        mail.extend_from_slice(b"Subject: [PATCH] ");
        mail.extend_from_slice(rgit_porcelain::sequencer::subject_line(commit.message()));
        mail.extend_from_slice(b"\n\n---\n");
        mail.extend_from_slice(&patch);
        Ok(mail)
    }

    /// `head-name` and `onto` of the rebase in progress.
    fn rebase_apply_names(&self) -> Result<RebaseNames> {
        let dir = self.state_path(DIR);
        let head_name =
            rgit_bstr::from_vec(std::fs::read(dir.join("head-name")).unwrap_or_default())
                .trim_end()
                .to_owned();
        let onto = self
            .state_id("rebase-apply/onto")
            .ok_or_else(|| Error::corrupt_message("could not read 'rebase-apply/onto'"))?;
        Ok(RebaseNames {
            head_name,
            onto,
            autostash: super::sequence::rebase_autostash(&dir),
        })
    }

    /// `git rebase --continue` of the apply back end.
    pub(super) fn continue_rebase_apply(
        &self,
        callbacks: &super::RebaseCallbacks,
    ) -> Result<SequenceOutcome> {
        self.require_merged_index(msg::UNMERGED)?;
        let names = self.rebase_apply_names()?;
        let options = AmOptions::for_rebase(
            &steps::Settings::read(&self.state_path(DIR)),
            callbacks,
            None,
        );
        let ended = self.run_am(Run::Continue, &options, true, "rebase (pick)")?;
        self.rebase_apply_outcome(ended, &names)
    }

    /// `git rebase --skip` of the apply back end.
    pub(super) fn skip_rebase_apply(
        &self,
        callbacks: &super::RebaseCallbacks,
    ) -> Result<SequenceOutcome> {
        let names = self.rebase_apply_names()?;
        let options = AmOptions::for_rebase(
            &steps::Settings::read(&self.state_path(DIR)),
            callbacks,
            None,
        );
        let ended = self.run_am(Run::Skip, &options, true, "rebase (pick)")?;
        self.rebase_apply_outcome(ended, &names)
    }

    /// `git rebase --abort` of the apply back end.
    pub(super) fn abort_rebase_apply(&self) -> Result<()> {
        let dir = self.state_path(DIR);
        let names = self.rebase_apply_names()?;
        let orig = self
            .state_id("rebase-apply/orig-head")
            .ok_or_else(|| Error::corrupt_message("could not read 'rebase-apply/orig-head'"))?;
        self.reset_hard_to(orig)?;
        if names.head_name.starts_with("refs/") {
            let what = format!("rebase (abort): returning to {}", names.head_name);
            self.attach_head(&names.head_name, &what)?;
        } else {
            self.detach_head(orig, "rebase (abort): returning to detached HEAD")?;
        }
        let stash = super::sequence::rebase_autostash(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        if let Some(hex) = stash {
            self.apply_autostash(&hex)?;
        }
        Ok(())
    }

    /// After the session of a rebase ran: done (the branch is moved to
    /// the result), or stopped at the commit `original-commit` names.
    fn rebase_apply_outcome(&self, ended: Ended, names: &RebaseNames) -> Result<SequenceOutcome> {
        match ended {
            Ended::Done => self.finish_rebase_apply(names),
            Ended::Stopped { conflicts, empty } => {
                let commit = self
                    .state_id("rebase-apply/original-commit")
                    .ok_or_else(|| {
                        Error::corrupt_message("could not read 'rebase-apply/original-commit'")
                    })?;
                Ok(if empty {
                    SequenceOutcome::Empty { commit }
                } else {
                    SequenceOutcome::Conflicts {
                        commit,
                        conflicts: conflicts.unwrap_or_default(),
                    }
                })
            }
        }
    }

    /// Moves the branch to the replayed commits and goes back to it.
    fn finish_rebase_apply(&self, names: &RebaseNames) -> Result<SequenceOutcome> {
        let head = self
            .head_state()?
            .0
            .ok_or_else(|| Error::corrupt_message("could not read 'HEAD'"))?;
        let head_name = &names.head_name;
        if head_name.starts_with("refs/") {
            let old =
                rgit_refs::RefStore::resolve_oid(&self.refs, head_name).map_err(Error::corrupt)?;
            let update = match old {
                Some(o) => rgit_refs::RefUpdate::update(head_name.as_str(), head, Some(o)),
                None => rgit_refs::RefUpdate::create(head_name.as_str(), head),
            };
            let onto = names.onto.to_hex();
            self.merge_update_ref(update, &format!("rebase (finish): {head_name} onto {onto}"))?;
            self.attach_head(
                head_name,
                &format!("rebase (finish): returning to {head_name}"),
            )?;
        } else {
            let what = format!("rebase (finish): returning to {}", head.to_hex());
            self.detach_head(head, &what)?;
        }
        let _ = std::fs::remove_dir_all(self.state_path(DIR));
        if let Some(hex) = &names.autostash {
            self.apply_autostash(hex)?;
        }
        Ok(SequenceOutcome::Completed { head: Some(head) })
    }
}

/// What a rebase with the apply back end starts from.
pub(super) struct ApplyPlan<'a> {
    pub(super) orig_head: ObjectId,
    pub(super) onto: ObjectId,
    pub(super) onto_arg: &'a [u8],
    pub(super) head_tree: ObjectId,
    pub(super) head_name: &'a str,
    pub(super) fast_forward: bool,
    /// The callbacks (hooks, signing).
    pub(super) callbacks: &'a super::RebaseCallbacks,
    /// The options that change the commits.
    pub(super) commit_options: steps::Settings,
    /// The autostash.
    pub(super) autostash: Option<&'a str>,
    /// The `apply` options.
    pub(super) am: &'a AmOptions,
    pub(super) ignore_whitespace: bool,
}

/// `head-name` and `onto` of a rebase.
struct RebaseNames {
    head_name: String,
    onto: ObjectId,
    /// The autostash (the session removes the state directory at its
    /// end, so it is read before).
    autostash: Option<String>,
}
