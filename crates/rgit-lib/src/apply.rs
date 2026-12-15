// SPDX-License-Identifier: MIT
//! Applying patches (`git apply`, #731): a unified diff or a git diff
//! (also binary patches, renames, copies and mode changes) applied to the
//! work tree, the index, or both.
//!
//! Parsing and hunk matching are `rgit-apply`; the three-way fallback,
//! binary results and whitespace checks are shared with the `rgit apply`
//! command through `rgit_porcelain::apply`. As git does, every patch of
//! the input is checked before anything is written: a patch that does not
//! apply leaves the repository unchanged (unless rejected hunks are
//! allowed with [`ApplyOptions::reject`]).

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use bstr::BString;
use rgit_apply::ParseOptions;
use rgit_attr::Order;
use rgit_diff::ws_rule::WsRule;
use rgit_hash::ObjectId;
use rgit_index::Index;
use rgit_odb::ObjectDatabase;
use rgit_porcelain::apply::WsAction;
use rgit_porcelain::apply::session::{self, Session, Settings};
use rgit_porcelain::messages::apply as msg;
use rgit_porcelain::worktree_content::Converter;
use rgit_progress::callback::Sink;
use rgit_worktree::stat::Checker;

use crate::{Diagnostic, Error, Level, Repository, Result};

#[path = "apply_tree.rs"]
mod apply_tree;
pub use apply_tree::{ApplyConflict, ConflictStage, FileRejects, TreeApplyOutcome};

/// Where a patch is applied ([`ApplyOptions::target`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum ApplyTarget {
    /// The work tree files (`git apply`).
    #[default]
    WorkTree,
    /// Only the index (`git apply --cached`); works in a bare repository.
    Index,
    /// The index and the work tree, which must match the index for the
    /// paths the patch touches (`git apply --index`).
    Both,
}

/// What to do about whitespace errors in added lines (`--whitespace`;
/// the errors are those of `core.whitespace` and the `whitespace`
/// attribute).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum WhitespaceAction {
    /// Do not look (`nowarn`).
    #[default]
    Ignore,
    /// Report them as warnings ([`Repository::take_diagnostics`]) and
    /// apply (`warn`).
    Warn,
    /// Fix the added lines and apply (`fix`).
    Fix,
    /// Refuse the patch ([`Error::Refused`]), reporting every error
    /// (`error-all`).
    Error,
    /// Refuse the patch, reporting only the first few errors in full
    /// (`error`).
    ErrorFirst,
}

/// Which side a three-way merge of [`ApplyOptions::three_way`] takes for
/// the conflicting lines (`--ours`, `--theirs`, `--union`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum ApplyFavor {
    /// Leave the conflicts with markers (git's default).
    #[default]
    None,
    /// Take the version of the index or the work tree (`--ours`).
    Ours,
    /// Take the version of the patch (`--theirs`).
    Theirs,
    /// Take both, ours first (`--union`).
    Union,
}

/// How [`Repository::apply`] applies a patch.
///
/// ```
/// let options = rgit::ApplyOptions::new()
///     .target(rgit::ApplyTarget::Both)
///     .three_way(true);
/// # let _ = options;
/// ```
#[derive(Debug, Clone, Default)]
#[must_use]
pub struct ApplyOptions {
    target: ApplyTarget,
    three_way: bool,
    reverse: bool,
    reject: bool,
    whitespace: WhitespaceAction,
    ignore_space_change: bool,
    context: Option<usize>,
    unidiff_zero: bool,
    recount: bool,
    strip: Option<usize>,
    directory: Option<BString>,
    allow_empty: bool,
    check: bool,
    stat: bool,
    numstat: bool,
    summary: bool,
    filters: Vec<(bool, String)>,
    intent_to_add: bool,
    reject_files: bool,
    cancel: Option<crate::Cancel>,
    fake_ancestor: Option<std::path::PathBuf>,
    inaccurate_eof: bool,
    allow_overlap: bool,
    unsafe_paths: bool,
    no_add: bool,
    nul: bool,
    verbose: bool,
    favor: ApplyFavor,
}

impl ApplyOptions {
    /// Stop with [`Error::Cancelled`](crate::Error::Cancelled) once
    /// `cancel` is cancelled. The token is checked before the operation
    /// starts and before it writes, so a cancelled operation leaves the
    /// repository as it was.
    ///
    /// ```
    /// let cancel = rgit::Cancel::new();
    /// let options = rgit::ApplyOptions::new().cancel(cancel.clone());
    /// // Any thread can stop the operation with `cancel.cancel()`.
    /// cancel.cancel();
    /// # let _ = options;
    /// ```
    pub fn cancel(mut self, cancel: crate::Cancel) -> ApplyOptions {
        self.cancel = Some(cancel);
        self
    }

    /// Apply to the work tree; no fallback, no rejects.
    pub fn new() -> ApplyOptions {
        ApplyOptions::default()
    }

    /// Where to apply (default [`ApplyTarget::WorkTree`]).
    pub fn target(mut self, target: ApplyTarget) -> ApplyOptions {
        self.target = target;
        self
    }

    /// `--3way`: merge each file's change from the preimage blob named
    /// on its `index` line, as git does (a created or deleted file, or a
    /// missing blob, is applied directly); conflicts are left in the file
    /// and in index stages 1-3. Implies [`ApplyTarget::Both`] unless the
    /// target is [`ApplyTarget::Index`]. Cannot go with
    /// [`ApplyOptions::reject`].
    pub fn three_way(mut self, yes: bool) -> ApplyOptions {
        self.three_way = yes;
        self
    }

    /// `-R`: apply the patch in reverse.
    pub fn reverse(mut self, yes: bool) -> ApplyOptions {
        self.reverse = yes;
        self
    }

    /// `--reject`: apply the hunks that apply and report the others in
    /// the outcome ([`FileResult::Rejected`]) instead of refusing the
    /// whole patch. `.rej` files are only written with
    /// [`ApplyOptions::reject_files`].
    pub fn reject(mut self, yes: bool) -> ApplyOptions {
        self.reject = yes;
        self
    }

    /// What to do about whitespace errors (default: nothing).
    pub fn whitespace(mut self, action: WhitespaceAction) -> ApplyOptions {
        self.whitespace = action;
        self
    }

    /// `--ignore-space-change`: context lines match regardless of the
    /// amount of whitespace.
    pub fn ignore_space_change(mut self, yes: bool) -> ApplyOptions {
        self.ignore_space_change = yes;
        self
    }

    /// `-C<n>`: at least `n` lines of context must match.
    pub fn context(mut self, n: usize) -> ApplyOptions {
        self.context = Some(n);
        self
    }

    /// `--unidiff-zero`: hunks without context are fine.
    pub fn unidiff_zero(mut self, yes: bool) -> ApplyOptions {
        self.unidiff_zero = yes;
        self
    }

    /// `--recount`: ignore the line counts of the hunk headers.
    pub fn recount(mut self, yes: bool) -> ApplyOptions {
        self.recount = yes;
        self
    }

    /// `-p<n>`: leading components removed from traditional patch names
    /// (default 1).
    pub fn strip(mut self, n: usize) -> ApplyOptions {
        self.strip = Some(n);
        self
    }

    /// `--directory=<root>`: prepended to every path of the patch.
    pub fn directory(mut self, root: impl AsRef<[u8]>) -> ApplyOptions {
        self.directory = Some(root.as_ref().into());
        self
    }

    /// `--allow-empty`: an input without patches is not an error.
    pub fn allow_empty(mut self, yes: bool) -> ApplyOptions {
        self.allow_empty = yes;
        self
    }

    /// With [`ApplyOptions::reject`]: also write the rejected hunks of
    /// each file to `<path>.rej` in the work tree, as `git apply
    /// --reject` does.
    pub fn reject_files(mut self, yes: bool) -> ApplyOptions {
        self.reject_files = yes;
        self
    }

    /// `--check`: only see whether the patch applies; nothing is written.
    /// A patch that does not apply is the same [`Error::Conflict`].
    pub fn check(mut self, yes: bool) -> ApplyOptions {
        self.check = yes;
        self
    }

    /// `--stat`: describe the patch in [`ApplyOutcome::report`] (as
    /// `git apply --stat` prints it) instead of applying it.
    pub fn stat(mut self, yes: bool) -> ApplyOptions {
        self.stat = yes;
        self
    }

    /// `--numstat`: added and deleted lines per file in
    /// [`ApplyOutcome::report`] instead of applying the patch.
    pub fn numstat(mut self, yes: bool) -> ApplyOptions {
        self.numstat = yes;
        self
    }

    /// `--summary`: created, deleted, renamed files and mode changes in
    /// [`ApplyOutcome::report`] instead of applying the patch.
    pub fn summary(mut self, yes: bool) -> ApplyOptions {
        self.summary = yes;
        self
    }

    /// `--include=<pattern>`: apply only the files whose path matches
    /// (`*` also matches `/`). Together with [`ApplyOptions::exclude`]
    /// the first matching pattern, in the order given, decides; with
    /// any include pattern, files no pattern matches are left out.
    pub fn include(mut self, pattern: impl Into<String>) -> ApplyOptions {
        self.filters.push((true, pattern.into()));
        self
    }

    /// `--exclude=<pattern>`: leave out the files whose path matches
    /// (see [`ApplyOptions::include`]).
    pub fn exclude(mut self, pattern: impl Into<String>) -> ApplyOptions {
        self.filters.push((false, pattern.into()));
        self
    }

    /// `--intent-to-add`: with [`ApplyTarget::WorkTree`], files the
    /// patch creates get intent-to-add entries in the index (as `git add
    /// -N`).
    pub fn intent_to_add(mut self, yes: bool) -> ApplyOptions {
        self.intent_to_add = yes;
        self
    }

    /// `--build-fake-ancestor=<file>`: write an index file to `file` with
    /// the preimages of the patch (the blobs its `index` lines name; a
    /// pure mode change takes the current index entry), as `git am -3`
    /// uses it; the patch is then not applied (unless with
    /// [`ApplyOptions::check`], which still checks it). A relative path is
    /// taken from the top of the work tree (the git directory of a bare
    /// repository). Fails with [`Error::Refused`] when a blob is missing
    /// (`sha1 information is lacking or useless`).
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let patch = std::fs::read("fix.patch").unwrap();
    /// let options = rgit::ApplyOptions::new().build_fake_ancestor("/tmp/fake-index");
    /// repo.apply(&patch, &options)?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn build_fake_ancestor(mut self, file: impl Into<std::path::PathBuf>) -> ApplyOptions {
        self.fake_ancestor = Some(file.into());
        self
    }

    /// `--inaccurate-eof`: the patch may lack the line feed at the end of
    /// the last line of a file (patches made by some `diff` tools).
    ///
    /// ```
    /// let options = rgit::ApplyOptions::new().inaccurate_eof(true);
    /// # let _ = options;
    /// ```
    pub fn inaccurate_eof(mut self, yes: bool) -> ApplyOptions {
        self.inaccurate_eof = yes;
        self
    }

    /// `--allow-overlap`: hunks may overlap (a hunk may match lines an
    /// earlier hunk of the same file produced).
    ///
    /// ```
    /// let options = rgit::ApplyOptions::new().allow_overlap(true);
    /// # let _ = options;
    /// ```
    pub fn allow_overlap(mut self, yes: bool) -> ApplyOptions {
        self.allow_overlap = yes;
        self
    }

    /// `--unsafe-paths`: with [`ApplyTarget::WorkTree`], paths outside
    /// the work tree (`../x`, absolute paths after
    /// [`ApplyOptions::directory`]) are allowed. Ignored for the index.
    ///
    /// ```
    /// let options = rgit::ApplyOptions::new().unsafe_paths(true);
    /// # let _ = options;
    /// ```
    pub fn unsafe_paths(mut self, yes: bool) -> ApplyOptions {
        self.unsafe_paths = yes;
        self
    }

    /// `--no-add`: apply only the removed lines of the patch, leave out
    /// the added ones.
    ///
    /// ```
    /// let options = rgit::ApplyOptions::new().no_add(true);
    /// # let _ = options;
    /// ```
    pub fn no_add(mut self, yes: bool) -> ApplyOptions {
        self.no_add = yes;
        self
    }

    /// `-z`: with [`ApplyOptions::numstat`], paths in
    /// [`ApplyOutcome::report`] are not quoted and end with NUL bytes.
    ///
    /// ```
    /// let options = rgit::ApplyOptions::new().numstat(true).nul_terminated(true);
    /// # let _ = options;
    /// ```
    pub fn nul_terminated(mut self, yes: bool) -> ApplyOptions {
        self.nul = yes;
        self
    }

    /// `--verbose`: report each file as it is checked and applied
    /// (`Checking patch a.txt...`, `Applied patch a.txt cleanly.`, the
    /// offsets hunks were found at) as [`Level::Warning`] lines of
    /// [`Repository::take_diagnostics`]. (`git apply --reject` implies
    /// it; [`ApplyOptions::reject`] does not.)
    ///
    /// ```
    /// let options = rgit::ApplyOptions::new().verbose(true);
    /// # let _ = options;
    /// ```
    pub fn verbose(mut self, yes: bool) -> ApplyOptions {
        self.verbose = yes;
        self
    }

    /// `--ours`, `--theirs`, `--union`: how
    /// [`ApplyOptions::three_way`] settles conflicting lines (default
    /// [`ApplyFavor::None`]: conflict markers).
    ///
    /// ```
    /// let options = rgit::ApplyOptions::new()
    ///     .three_way(true)
    ///     .favor(rgit::ApplyFavor::Theirs);
    /// # let _ = options;
    /// ```
    pub fn favor(mut self, favor: ApplyFavor) -> ApplyOptions {
        self.favor = favor;
        self
    }
}

/// One hunk [`ApplyOptions::reject`] left out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RejectedHunk {
    /// Its number in the file's patch, from 1.
    pub number: usize,
    /// Where the patch expected it (`@@ -<line>`).
    pub old_start: usize,
    /// The hunk as it appeared in the patch (what git writes to the
    /// `.rej` file).
    pub text: BString,
}

/// What happened to one file of a patch.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum FileResult {
    /// Applied as it is.
    Applied,
    /// Merged by [`ApplyOptions::three_way`] without conflicts.
    Merged,
    /// Merged by [`ApplyOptions::three_way`] with conflicts: the file has
    /// conflict markers, the index stages 1-3.
    Conflicted,
    /// Applied without the hunks listed ([`ApplyOptions::reject`]).
    Rejected {
        /// The hunks left out.
        hunks: Vec<RejectedHunk>,
    },
}

/// One file of an applied patch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedFile {
    /// The path before the patch; `None` for a created file.
    pub old_path: Option<BString>,
    /// The path after the patch; `None` for a deleted file.
    pub path: Option<BString>,
    /// What happened.
    pub result: FileResult,
}

/// The outcome of [`Repository::apply`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ApplyOutcome {
    /// The files of the patch, in patch order.
    pub files: Vec<AppliedFile>,
    /// Added lines with whitespace errors ([`ApplyOptions::whitespace`]).
    pub whitespace_errors: usize,
    /// Added lines fixed by [`WhitespaceAction::Fix`].
    pub whitespace_fixed: usize,
    /// The output of [`ApplyOptions::stat`], [`ApplyOptions::numstat`]
    /// and [`ApplyOptions::summary`], in that order, as `git apply`
    /// prints it.
    pub report: BString,
}

impl ApplyOutcome {
    /// Whether every file applied without conflicts and rejected hunks.
    #[must_use]
    pub fn is_clean(&self) -> bool {
        self.files
            .iter()
            .all(|f| matches!(f.result, FileResult::Applied | FileResult::Merged))
    }
}

impl ApplyOptions {
    /// How the patch names are read (`-p<n>`, `--directory`, `--recount`).
    pub(crate) fn parse_options(&self) -> ParseOptions {
        let options = self;
        let mut parse = ParseOptions {
            recount: options.recount,
            ..ParseOptions::default()
        };
        if let Some(n) = options.strip {
            parse.p_value = n;
            parse.p_explicit = true;
        }
        if let Some(d) = &options.directory {
            let mut root: Vec<u8> = d
                .split(|&b| b == b'/')
                .filter(|c| !c.is_empty() && *c != b".")
                .collect::<Vec<_>>()
                .join(&b'/');
            if !root.is_empty() {
                root.push(b'/');
            }
            parse.root = root;
        }
        parse
    }
}

impl Repository {
    /// The settings of an apply session for `options`.
    pub(crate) fn apply_settings(
        &self,
        options: &ApplyOptions,
        target: ApplyTarget,
        ita: bool,
        applies: bool,
    ) -> Settings {
        let flag = |key: &str| self.config.bool(key).ok().flatten().unwrap_or(true);
        Settings {
            stat: options.stat,
            numstat: options.numstat,
            summary: options.summary,
            check: options.check,
            index: target == ApplyTarget::Both,
            cached: target == ApplyTarget::Index,
            ita,
            apply: applies,
            reverse: options.reverse,
            reject: options.reject,
            write_rej: options.reject && options.reject_files,
            allow_empty: options.allow_empty,
            match_opts: rgit_apply::ApplyOptions {
                min_context: options.context.unwrap_or(usize::MAX),
                unidiff_zero: options.unidiff_zero,
                allow_overlap: options.allow_overlap,
                ignore_whitespace: options.ignore_space_change,
            },
            filters: options.filters.clone(),
            quote_path: flag("core.quotepath"),
            file_mode: flag("core.filemode"),
            symlinks: flag("core.symlinks"),
            threeway: options.three_way,
            conflict_style: rgit_porcelain::merge::conflict_style(&self.config).unwrap_or_default(),
            ws_action: match options.whitespace {
                WhitespaceAction::Ignore => WsAction::NoWarn,
                WhitespaceAction::Warn => WsAction::Warn,
                WhitespaceAction::Fix => WsAction::Fix,
                WhitespaceAction::Error => WsAction::ErrorAll,
                WhitespaceAction::ErrorFirst => WsAction::Error,
            },
            ws_rule: match self.config.string("core.whitespace") {
                Ok(Some(v)) => {
                    WsRule::parse(&String::from_utf8_lossy(v.as_ref())).unwrap_or_default()
                }
                _ => WsRule::default(),
            },
            paths: rgit_index::PathOptions::DEFAULT,
            fake_ancestor: options.fake_ancestor.as_ref().map(|f| {
                let top = self.work_dir().unwrap_or_else(|| self.git_dir());
                top.join(f).to_string_lossy().into_owned()
            }),
            inaccurate_eof: options.inaccurate_eof,
            unsafe_paths: options.unsafe_paths,
            no_add: options.no_add,
            nul: options.nul,
            verbose: options.verbose,
            favor: match options.favor {
                ApplyFavor::None => rgit_diff::merge::Favor::None,
                ApplyFavor::Ours => rgit_diff::merge::Favor::Ours,
                ApplyFavor::Theirs => rgit_diff::merge::Favor::Theirs,
                ApplyFavor::Union => rgit_diff::merge::Favor::Union,
            },
            ..Settings::default()
        }
    }
}

pub(crate) type Conv = Converter<Arc<ObjectDatabase>, Rc<Index>>;

/// The library's [`session::Host`]: what the session reports becomes
/// diagnostics, the statistics are kept for [`ApplyOutcome::report`].
pub(crate) struct Host<'r> {
    pub(crate) repo: &'r Repository,
    pub(crate) conv: Conv,
    pub(crate) sink: Sink,
    pub(crate) notes: RefCell<Vec<Diagnostic>>,
    pub(crate) report: RefCell<Vec<u8>>,
    /// The first filter that failed.
    pub(crate) conversion: RefCell<Option<Error>>,
}

impl Host<'_> {
    fn fail_conversion(&self, path: &[u8], e: rgit_porcelain::Error) {
        let mut slot = self.conversion.borrow_mut();
        if slot.is_none() {
            *slot = Some(crate::worktree_content::conversion_error(
                path,
                e,
                Vec::new(),
            ));
        }
    }
}

impl session::Host for Host<'_> {
    fn repo(&self) -> Option<&rgit_porcelain::Repo> {
        Some(&self.repo.repo)
    }

    fn out(&self, text: &[u8]) {
        self.report.borrow_mut().extend_from_slice(text);
    }

    fn err(&self, text: &str) {
        let (level, text) = if let Some(t) = text.strip_prefix("error: ") {
            (Level::Error, t)
        } else if let Some(t) = text.strip_prefix("warning: ") {
            (Level::Warning, t)
        } else {
            (Level::Warning, text)
        };
        self.notes.borrow_mut().push(Diagnostic {
            level,
            text: text.to_owned(),
        });
    }

    fn to_git(&self, path: &[u8], data: Vec<u8>) -> Option<Vec<u8>> {
        match self.conv.to_git(path, data, rgit_convert::Options::QUIET) {
            Ok(d) => Some(d),
            Err(e) => {
                self.fail_conversion(path, e);
                None
            }
        }
    }

    fn to_worktree(&self, path: &[u8], id: &ObjectId, data: Vec<u8>) -> Vec<u8> {
        match self.conv.to_worktree(path, data.clone(), Some(id)) {
            Ok(d) => d,
            Err(e) => {
                self.fail_conversion(path, e);
                data
            }
        }
    }

    fn attr(&self, path: &[u8], name: &[u8]) -> rgit_attr::State {
        self.conv.attr(path, name)
    }

    fn sink(&self) -> &Sink {
        &self.sink
    }
}

impl From<session::FileResult> for FileResult {
    fn from(r: session::FileResult) -> FileResult {
        match r {
            session::FileResult::Applied => FileResult::Applied,
            session::FileResult::Merged => FileResult::Merged,
            session::FileResult::Conflicted => FileResult::Conflicted,
            session::FileResult::Rejected { hunks } => FileResult::Rejected {
                hunks: hunks
                    .into_iter()
                    .map(|h| RejectedHunk {
                        number: h.number,
                        old_start: h.old_start,
                        text: h.text.into(),
                    })
                    .collect(),
            },
        }
    }
}

pub(crate) fn refused(message: String, diagnostics: Vec<Diagnostic>) -> Error {
    Error::Refused {
        message,
        diagnostics,
    }
}

impl Repository {
    /// Applies `patch` (the output of `git diff`, `git format-patch` or
    /// `diff -u`) as `git apply` does: to the work tree, the index or
    /// both ([`ApplyOptions::target`]). Every file of the patch is
    /// checked first; when one does not apply nothing is written, unless
    /// [`ApplyOptions::three_way`] merges it or [`ApplyOptions::reject`]
    /// leaves its failing hunks out. With [`ApplyOptions::check`],
    /// [`ApplyOptions::stat`], [`ApplyOptions::numstat`] or
    /// [`ApplyOptions::summary`] nothing is written. Warnings (a mode that
    /// differs from the patch, whitespace errors with
    /// [`WhitespaceAction::Warn`], the messages of `--3way` and
    /// `--reject`) go to [`Repository::take_diagnostics`].
    ///
    /// The command line's `rgit apply` runs the same loop
    /// (`rgit_porcelain::apply::session`).
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let patch = std::fs::read("fix.patch").unwrap();
    /// let outcome = repo.apply(&patch, &rgit::ApplyOptions::new().three_way(true))?;
    /// for file in &outcome.files {
    ///     println!("{:?}: {:?}", file.path, file.result);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::InvalidArgument`] for a patch that cannot be parsed (or
    /// has no files, without [`ApplyOptions::allow_empty`]) or names an
    /// invalid path; [`Error::Conflict`] when a file does not apply (the
    /// failing paths, git's messages as diagnostics); [`Error::Refused`]
    /// for whitespace errors with [`WhitespaceAction::Error`] or a file that
    /// cannot be written; [`Error::Locked`] when another writer holds
    /// the index; [`Error::Conversion`] for a failing filter driver.
    #[allow(clippy::too_many_lines)]
    pub fn apply(&self, patch: &[u8], options: &ApplyOptions) -> Result<ApplyOutcome> {
        crate::cancel::check(options.cancel.as_ref())?;
        if options.three_way && options.reject {
            return Err(Error::InvalidArgument {
                argument: "reject".into(),
                message: msg::REJECT_AND_3WAY.into(),
            });
        }
        let target = match options.target {
            ApplyTarget::WorkTree if options.three_way => ApplyTarget::Both,
            t => t,
        };
        let worktree = target != ApplyTarget::Index;
        let to_index = target != ApplyTarget::WorkTree;
        let root = if worktree {
            self.require_work_dir()?.to_path_buf()
        } else {
            self.work_dir()
                .map_or_else(|| self.git_dir().to_path_buf(), Path::to_path_buf)
        };
        let describe =
            options.stat || options.numstat || options.summary || options.fake_ancestor.is_some();
        let applies = !(describe || options.check);
        let ita = options.intent_to_add && target == ApplyTarget::WorkTree && worktree;

        let parse = options.parse_options();

        let (index, lock, mtime) = if applies && (to_index || ita) {
            let (i, l, m) = self.read_index_locked()?;
            (i, Some(l), m)
        } else {
            let path = self.index_file();
            let mtime = rgit_worktree::stat::index_mtime(&path).ok().flatten();
            (self.read_index()?, None, mtime)
        };
        let conv = Conv::new(
            &self.config,
            &self.attribute_options(),
            self.work_dir().map(Path::to_path_buf),
            self.git_dir(),
            Arc::clone(&self.odb),
            None,
            Order::WorkTreeFirst,
        )
        .map_err(Error::config)?
        .attributes_from_index(&index);
        let checker = self.work_dir().map(|t| {
            Checker::new(
                t,
                self.object_format(),
                crate::status::stat_options(self),
                mtime,
            )
        });
        let settings = self.apply_settings(options, target, ita, applies);
        let host = Host {
            repo: self,
            conv,
            sink: self.credential_sink(),
            notes: RefCell::new(Vec::new()),
            report: RefCell::new(Vec::new()),
            conversion: RefCell::new(None),
        };
        let mut s = Session::new(&settings, &host, root, Vec::new(), parse);
        s.index = Some(index);
        s.checker = checker;
        s.index_mtime = mtime;
        crate::cancel::check(options.cancel.as_ref())?;
        let result = s.input(patch, "<stdin>");
        let failures = std::mem::take(&mut s.failures);
        let fatal_ws = result.is_ok() && s.ws_summary() == 128;
        host.conv.finish();
        let mut notes = host.notes.take();
        notes.extend(
            host.conv
                .take_diagnostics()
                .into_iter()
                .map(crate::worktree_content::diagnostic),
        );
        if let Some(e) = host.conversion.take() {
            self.push_diagnostics(notes);
            return Err(e);
        }
        match result {
            Ok(_) => {}
            Err(session::Error::Input(message)) => {
                self.push_diagnostics(notes);
                return Err(Error::InvalidArgument {
                    argument: "patch".into(),
                    message,
                });
            }
            Err(session::Error::Error(message) | session::Error::Fatal(message)) => {
                notes.retain(|d| d.text != message);
                return Err(refused(message, notes));
            }
            Err(session::Error::Exit(_)) => {
                let message = failures.last().map(|f| f.1.clone()).unwrap_or_default();
                if notes.last().is_some_and(|d| d.text == message) {
                    notes.pop();
                }
                return Err(Error::Conflict {
                    message,
                    paths: failures.into_iter().map(|f| f.0.into()).collect(),
                    diagnostics: notes,
                });
            }
        }
        if fatal_ws {
            let message = msg::ws_lines_add(s.whitespace_errors());
            notes.retain(|d| d.text != message);
            return Err(refused(message, notes));
        }
        self.push_diagnostics(notes);
        if let (Some(lock), Some(mut index)) = (lock, s.index.take()) {
            if s.index_changed {
                self.write_locked_index(&mut index, mtime, lock)?;
            }
        }
        Ok(ApplyOutcome {
            whitespace_errors: s.whitespace_errors(),
            whitespace_fixed: s.whitespace_fixed(),
            files: std::mem::take(&mut s.files)
                .into_iter()
                .map(|f| AppliedFile {
                    old_path: f.old_path.map(Into::into),
                    path: f.path.map(Into::into),
                    result: f.result.into(),
                })
                .collect(),
            report: host.report.take().into(),
        })
    }
}
