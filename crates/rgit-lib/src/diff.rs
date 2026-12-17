// SPDX-License-Identifier: MIT
//! [`Repository::diff`]: what `git diff` compares, as data and as a
//! patch.
//!
//! Four comparisons: the index with the work tree (`git diff`), a tree
//! with the index (`git diff --cached <tree>`), a tree with the work tree
//! (`git diff <tree>`) and two trees (`git diff <a> <b>`). The changed
//! paths come back as [`DiffEntry`]s after rename detection; the hunks of
//! an entry are computed when [`Diff::patch`] asks for them, and
//! [`Diff::write_patch`] writes what `git diff` prints.
//!
//! The machinery is the command line's (`rgit_porcelain::diff`, over
//! `rgit_diff`): the patch and the other formats ([`Diff::write_stat`],
//! [`Diff::write_raw`], ...) are byte for byte what `rgit diff` and `git
//! diff` write for the same options, without colours.

use std::borrow::Cow;
use std::cell::{OnceCell, RefCell};
use std::io::Write;
use std::rc::Rc;

use bstr::{BStr, BString, ByteSlice};
use rgit_diff::diffcore::{self, Detect};
use rgit_diff::ws_rule::WsRule;
use rgit_diff::{PatchOptions, Whitespace};
use rgit_hash::ObjectId;
use rgit_index::Index;
use rgit_object::ObjectKind;
use rgit_pathspec::{ImplicitBase, ParseOptions, Pathspec};
use rgit_porcelain::diff::collect::{self, Pair, TREE_MODE, TreeDiff, WorkTree};
use rgit_porcelain::diff::color;
use rgit_porcelain::diff::combined::{self, UnmergedAs};
use rgit_porcelain::diff::driver::{self, DiffAttr, Drivers};
use rgit_porcelain::diff::external;
use rgit_porcelain::diff::format::{self, PathStyle};
use rgit_porcelain::diff::moved;
use rgit_porcelain::diff::patch::{self, BlobSource, Contents, PairOptions};
use rgit_porcelain::diff::settings::Settings;
use rgit_porcelain::diff::stat::{self, FileStat, StatKind, StatLayout};
use rgit_porcelain::diff::textconv_cache;
use rgit_porcelain::diff::words::{self, Words};
use rgit_porcelain::diff::{DiffError, TreeSource};
use rgit_worktree::stat::{Checker, ContentFilter, index_mtime};

use crate::convert::Filter;
use crate::{Cancel, EntryMode, Error, Repository, Result};

/// The line-diff algorithm (`--diff-algorithm`, `diff.algorithm`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum DiffAlgorithm {
    /// Myers' algorithm, git's default.
    Myers,
    /// Myers' algorithm, spending extra time for the smallest diff
    /// (`--minimal`).
    Minimal,
    /// Patience diff: lines that occur once on both sides first.
    Patience,
    /// Histogram diff: rare lines first.
    Histogram,
}

/// What [`Repository::diff`] compares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sides {
    IndexToWorkTree,
    TreeToIndex(ObjectId),
    TreeToWorkTree(ObjectId),
    TreeToTree(Option<ObjectId>, Option<ObjectId>),
}

/// What [`Repository::diff`] compares and how.
///
/// The defaults are those of `git diff`: the settings `diff.renames`,
/// `diff.renameLimit`, `diff.algorithm`, `diff.context`,
/// `diff.interHunkContext`, `diff.indentHeuristic`, `diff.noprefix`,
/// `diff.srcPrefix`, `diff.dstPrefix`, `diff.mnemonicPrefix`, `core.quotePath` and `core.abbrev`
/// of the repository apply; the setters override them.
///
/// ```
/// use rgit::{DiffAlgorithm, DiffOptions};
///
/// let options = DiffOptions::index_to_work_tree()
///     .pathspec(["src/", ":(exclude)src/generated"])
///     .context_lines(5)
///     .algorithm(DiffAlgorithm::Histogram)
///     .ignore_whitespace_change(true);
/// # let _ = options;
/// ```
#[derive(Debug, Clone)]
pub struct DiffOptions {
    sides: Sides,
    pathspec: Vec<BString>,
    renames: Option<bool>,
    copies: bool,
    rename_threshold: Option<u32>,
    rename_limit: Option<usize>,
    context: Option<usize>,
    interhunk: Option<usize>,
    algorithm: Option<DiffAlgorithm>,
    indent_heuristic: Option<bool>,
    whitespace: Whitespace,
    ignore_blank_lines: bool,
    text: bool,
    binary: bool,
    full_index: bool,
    prefixes: Option<(BString, BString)>,
    textconv: bool,
    abbrev: Option<usize>,
    nul: bool,
    word_diff: Option<WordDiff>,
    word_regex: Option<BString>,
    pub(crate) select: crate::diff_select::Selection,
    color: bool,
    color_moved: Option<ColorMoved>,
    color_moved_ws: Option<ColorMovedWs>,
    external: bool,
    submodules: crate::IgnoreSubmodules,
    refresh: bool,
    cancel: Option<Cancel>,
}

impl DiffOptions {
    fn with(sides: Sides) -> DiffOptions {
        DiffOptions {
            sides,
            pathspec: Vec::new(),
            renames: None,
            copies: false,
            rename_threshold: None,
            rename_limit: None,
            context: None,
            interhunk: None,
            algorithm: None,
            indent_heuristic: None,
            whitespace: Whitespace::default(),
            ignore_blank_lines: false,
            text: false,
            binary: false,
            full_index: false,
            prefixes: None,
            textconv: true,
            abbrev: None,
            nul: false,
            word_diff: None,
            word_regex: None,
            select: crate::diff_select::Selection::default(),
            color: false,
            color_moved: None,
            color_moved_ws: None,
            external: false,
            submodules: crate::IgnoreSubmodules::FromConfig,
            refresh: false,
            cancel: None,
        }
    }

    /// The index against the work tree: what is not staged (`git diff`).
    #[must_use]
    pub fn index_to_work_tree() -> DiffOptions {
        DiffOptions::with(Sides::IndexToWorkTree)
    }

    /// A tree against the index: what is staged (`git diff --cached
    /// <tree>`). `tree` may name a tree, a commit or a tag of either.
    #[must_use]
    pub fn tree_to_index(tree: ObjectId) -> DiffOptions {
        DiffOptions::with(Sides::TreeToIndex(tree))
    }

    /// A tree against the work tree (`git diff <tree>`). `tree` may name a
    /// tree, a commit or a tag of either.
    #[must_use]
    pub fn tree_to_work_tree(tree: ObjectId) -> DiffOptions {
        DiffOptions::with(Sides::TreeToWorkTree(tree))
    }

    /// Two trees (`git diff <old> <new>`); `None` stands for the empty
    /// tree (everything added or deleted). Each may name a tree, a commit
    /// or a tag of either.
    #[must_use]
    pub fn tree_to_tree(old: Option<ObjectId>, new: Option<ObjectId>) -> DiffOptions {
        DiffOptions::with(Sides::TreeToTree(old, new))
    }

    /// Only paths that match one of these pathspecs (relative to the top
    /// of the work tree, with git's magic such as `:(exclude)` and
    /// `:(glob)`; `attr:` is not supported).
    #[must_use]
    pub fn pathspec<I, S>(mut self, specs: I) -> DiffOptions
    where
        I: IntoIterator<Item = S>,
        S: AsRef<[u8]>,
    {
        self.pathspec = specs
            .into_iter()
            .map(|s| BString::from(s.as_ref()))
            .collect();
        self
    }

    /// Detect renames (`-M`, `--no-renames`); default `diff.renames`,
    /// which is on unless configured off.
    #[must_use]
    pub fn renames(mut self, on: bool) -> DiffOptions {
        self.renames = Some(on);
        self
    }

    /// Detect copies from modified files too (`-C`); implies renames.
    #[must_use]
    pub fn copies(mut self, on: bool) -> DiffOptions {
        self.copies = on;
        self
    }

    /// How similar two files must be to count as a rename or copy, in
    /// percent (`-M<n>%`; default 50).
    #[must_use]
    pub fn rename_threshold(mut self, percent: u32) -> DiffOptions {
        self.rename_threshold = Some(percent.min(100));
        self
    }

    /// At most this many files on each side are compared for inexact
    /// renames (`-l<n>`, `diff.renameLimit`; default 1000).
    #[must_use]
    pub fn rename_limit(mut self, files: usize) -> DiffOptions {
        self.rename_limit = Some(files);
        self
    }

    /// Lines of context around each change (`-U<n>`; default 3).
    #[must_use]
    pub fn context_lines(mut self, lines: usize) -> DiffOptions {
        self.context = Some(lines);
        self
    }

    /// Unchanged lines between two hunks that still join them
    /// (`--inter-hunk-context`; default 0).
    #[must_use]
    pub fn interhunk_context(mut self, lines: usize) -> DiffOptions {
        self.interhunk = Some(lines);
        self
    }

    /// The line-diff algorithm (`--diff-algorithm`).
    #[must_use]
    pub fn algorithm(mut self, algorithm: DiffAlgorithm) -> DiffOptions {
        self.algorithm = Some(algorithm);
        self
    }

    /// Shift hunks to where they read best (`--indent-heuristic`; on by
    /// default).
    #[must_use]
    pub fn indent_heuristic(mut self, on: bool) -> DiffOptions {
        self.indent_heuristic = Some(on);
        self
    }

    /// Ignore whitespace when comparing lines (`-w`).
    #[must_use]
    pub fn ignore_all_space(mut self, on: bool) -> DiffOptions {
        self.whitespace.all = on;
        self
    }

    /// Ignore changes in the amount of whitespace (`-b`).
    #[must_use]
    pub fn ignore_whitespace_change(mut self, on: bool) -> DiffOptions {
        self.whitespace.change = on;
        self
    }

    /// Ignore whitespace at the end of lines (`--ignore-space-at-eol`).
    #[must_use]
    pub fn ignore_space_at_eol(mut self, on: bool) -> DiffOptions {
        self.whitespace.at_eol = on;
        self
    }

    /// Ignore a carriage return at the end of lines
    /// (`--ignore-cr-at-eol`).
    #[must_use]
    pub fn ignore_cr_at_eol(mut self, on: bool) -> DiffOptions {
        self.whitespace.cr_at_eol = on;
        self
    }

    /// Ignore changes whose lines are all blank (`--ignore-blank-lines`).
    #[must_use]
    pub fn ignore_blank_lines(mut self, on: bool) -> DiffOptions {
        self.ignore_blank_lines = on;
        self
    }

    /// Treat every file as text (`-a`, `--text`): binary files get line
    /// hunks too.
    #[must_use]
    pub fn text(mut self, on: bool) -> DiffOptions {
        self.text = on;
        self
    }

    /// Write binary changes as `GIT binary patch` data that `git apply`
    /// can apply (`--binary`), instead of a `Binary files ... differ`
    /// line.
    #[must_use]
    pub fn binary_patch(mut self, on: bool) -> DiffOptions {
        self.binary = on;
        self
    }

    /// Full object names on the `index` lines (`--full-index`).
    #[must_use]
    pub fn full_index(mut self, on: bool) -> DiffOptions {
        self.full_index = on;
        self
    }

    /// The prefixes of the old and new names (`--src-prefix`,
    /// `--dst-prefix`; default `a/` and `b/`). Empty strings give
    /// `--no-prefix`.
    #[must_use]
    pub fn prefixes(mut self, old: impl AsRef<[u8]>, new: impl AsRef<[u8]>) -> DiffOptions {
        self.prefixes = Some((old.as_ref().into(), new.as_ref().into()));
        self
    }

    /// Run the textconv filters of `diff=<driver>` attributes
    /// (`diff.<driver>.textconv`) on both sides before writing a patch
    /// (`--[no-]textconv`; on by default, as for `git diff`). The
    /// statistics count the contents as stored.
    ///
    /// With `diff.<driver>.cachetextconv` the output for blobs of the
    /// object database is kept in `refs/notes/textconv/<driver>`, as git
    /// keeps it: read from there when the cache was made by the same
    /// command, and each new conversion is added (a new commit of the ref,
    /// reflog `update notes cache`). Writing the cache never fails the
    /// diff.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let head = repo.rev_parse("HEAD")?;
    /// let parent = repo.rev_parse("HEAD~1")?;
    /// // The stored bytes, without textconv filters.
    /// let diff = repo.diff(rgit::DiffOptions::tree_to_tree(Some(parent), Some(head)).textconv(false))?;
    /// diff.write_patch(&mut std::io::stdout().lock())?;
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn textconv(mut self, on: bool) -> DiffOptions {
        self.textconv = on;
        self
    }

    /// At least this many hex digits for object ids in
    /// [`Diff::write_raw`] and on `index` lines (`--abbrev=<n>`; default
    /// `core.abbrev`, else derived from the number of objects); 0 for
    /// full ids in raw lines.
    #[must_use]
    pub fn abbrev(mut self, digits: usize) -> DiffOptions {
        self.abbrev = Some(digits);
        self
    }

    /// `-z`: [`Diff::write_raw`], [`Diff::write_name_only`],
    /// [`Diff::write_name_status`] and [`Diff::write_numstat`] write paths
    /// unquoted, each field ended by NUL.
    #[must_use]
    pub fn nul_terminated(mut self, on: bool) -> DiffOptions {
        self.nul = on;
        self
    }

    /// Write patches as a word diff (`--word-diff=<mode>`): runs of
    /// changed lines diffed again word by word.
    #[must_use]
    pub fn word_diff(mut self, mode: WordDiff) -> DiffOptions {
        self.word_diff = Some(mode);
        self
    }

    /// What a word is for [`DiffOptions::word_diff`]
    /// (`--word-diff-regex`, a POSIX extended regular expression); default
    /// `diff.wordRegex`, the driver's `wordRegex`, else runs of
    /// non-whitespace.
    #[must_use]
    pub fn word_regex(mut self, pattern: impl AsRef<[u8]>) -> DiffOptions {
        self.word_regex = Some(pattern.as_ref().into());
        self
    }

    /// `--color`: colour the output of [`Diff::write_patch`] (also word
    /// diffs) and the graph of [`Diff::write_stat`] with the slots of
    /// `color.diff.<slot>` (git's defaults otherwise); whitespace errors
    /// (`core.whitespace`, the `whitespace` attribute) are highlighted on
    /// the lines `diff.wsErrorHighlight` names (added lines by default).
    /// Whether to colour at all (`color.diff`, `color.ui`, a terminal) is
    /// the caller's decision. Moved lines are marked as
    /// [`DiffOptions::color_moved`] says. The combined diffs of unmerged
    /// paths are coloured as git colours them (whole lines, without
    /// whitespace errors or moved lines).
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let diff = repo.diff(rgit::DiffOptions::index_to_work_tree().color(true))?;
    /// diff.write_patch(&mut std::io::stdout().lock())?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// [`Repository::diff`] fails with [`Error::Config`] for a colour or
    /// whitespace setting git would reject.
    #[must_use]
    pub fn color(mut self, color: bool) -> DiffOptions {
        self.color = color;
        self
    }

    /// `--color-moved[=<mode>]`: in a coloured patch
    /// ([`DiffOptions::color`]), mark lines removed in one place and added
    /// in another (across all files of [`Diff::write_patch`]) with the
    /// `color.diff.oldMoved*`/`newMoved*` slots. Default `diff.colorMoved`
    /// (`no` when unset); `--color-moved` without a mode is
    /// [`ColorMoved::Zebra`].
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// use rgit::{ColorMoved, ColorMovedWs, DiffOptions};
    ///
    /// let repo = rgit::Repository::open(".")?;
    /// let options = DiffOptions::tree_to_index(repo.rev_parse("HEAD")?)
    ///     .color(true)
    ///     .color_moved(ColorMoved::Zebra)
    ///     .color_moved_ws(ColorMovedWs::new().allow_indentation_change(true));
    /// repo.diff(options)?.write_patch(&mut std::io::stdout().lock())?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// [`Repository::diff`] fails with [`Error::Config`] for a
    /// `diff.colorMoved` or `diff.colorMovedWS` value git would reject.
    #[must_use]
    pub fn color_moved(mut self, mode: ColorMoved) -> DiffOptions {
        self.color_moved = Some(mode);
        self
    }

    /// `--color-moved-ws=<modes>`: the whitespace ignored when
    /// [`DiffOptions::color_moved`] compares lines. Default
    /// `diff.colorMovedWS` (none when unset).
    ///
    /// ```
    /// use rgit::{ColorMovedWs, DiffOptions};
    ///
    /// let options = DiffOptions::index_to_work_tree()
    ///     .color_moved_ws(ColorMovedWs::new().ignore_all_space(true));
    /// # let _ = options;
    /// ```
    ///
    /// [`Repository::diff`] fails with [`Error::InvalidArgument`] when
    /// `allow_indentation_change` comes with another mode.
    #[must_use]
    pub fn color_moved_ws(mut self, ws: ColorMovedWs) -> DiffOptions {
        self.color_moved_ws = Some(ws);
        self
    }

    /// `--ext-diff`: let [`Diff::write_patch`] run the external diff
    /// programs git would run instead of writing a patch: the `command`
    /// of the path's `diff.<driver>` first, else `GIT_EXTERNAL_DIFF` of
    /// the repository's environment, else `diff.external`. Off by
    /// default (the library starts no programs unless asked).
    ///
    /// The program runs at the top of the work tree with git's arguments
    /// (`<path> <old-file> <old-hex> <old-mode> <new-file> <new-hex>
    /// <new-mode>`, plus the new name and the extended header of a
    /// rename), `GIT_DIFF_PATH_COUNTER` and `GIT_DIFF_PATH_TOTAL`; what it
    /// prints goes to the writer of [`Diff::write_patch`]. A side that is
    /// not the work tree file is handed over as a temporary file in its
    /// work tree form.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let diff = repo.diff(rgit::DiffOptions::index_to_work_tree().external_diff(true))?;
    /// diff.write_patch(&mut std::io::stdout().lock())?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// [`Diff::write_patch`] fails with [`Error::Conversion`] (`external
    /// diff died, stopping at <path>`) when a program cannot run or exits
    /// with a code other than 0 (with `diff.<driver>.trustExitCode` or
    /// `diff.trustExitCode`, 1 is fine too).
    #[must_use]
    pub fn external_diff(mut self, on: bool) -> DiffOptions {
        self.external = on;
        self
    }

    /// `--ignore-submodules=<when>`: how much of the submodules' work
    /// trees counts (a submodule with new commits, modified or untracked
    /// content shows as `Subproject commit <id>-dirty`). The default,
    /// [`IgnoreSubmodules::FromConfig`](crate::IgnoreSubmodules::FromConfig),
    /// reads `submodule.<name>.ignore` (configuration, then
    /// `.gitmodules`), then `diff.ignoreSubmodules`, else ignores only
    /// untracked files, as `git diff` does.
    /// [`IgnoreSubmodules::All`](crate::IgnoreSubmodules::All) also
    /// leaves out changes between recorded commits.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// use rgit::{DiffOptions, IgnoreSubmodules};
    /// let repo = rgit::Repository::open(".")?;
    /// let options = DiffOptions::index_to_work_tree().ignore_submodules(IgnoreSubmodules::Dirty);
    /// for entry in repo.diff(options)?.entries() {
    ///     println!("{}", entry.new_path());
    /// }
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn ignore_submodules(mut self, when: crate::IgnoreSubmodules) -> DiffOptions {
        self.submodules = when;
        self
    }

    /// Refresh the index file before a diff against the work tree, as
    /// `git diff` does: files that were only touched get their new times
    /// recorded (see [`Repository::refresh_index`]). Off by default (the
    /// diff then only reads); skipped when `index.lock` is held. No
    /// effect on diffs without the work tree.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let diff = repo.diff(rgit::DiffOptions::index_to_work_tree().refresh_index(true))?;
    /// # let _ = diff;
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn refresh_index(mut self, refresh: bool) -> DiffOptions {
        self.refresh = refresh;
        self
    }

    /// Stop with [`Error::Cancelled`] once `cancel` is cancelled (checked
    /// between files).
    #[must_use]
    pub fn cancel(mut self, cancel: Cancel) -> DiffOptions {
        self.cancel = Some(cancel);
        self
    }

    fn check_cancel(&self) -> Result<()> {
        match &self.cancel {
            Some(c) => Ok(c.check()?),
            None => Ok(()),
        }
    }
}

/// How [`DiffOptions::color_moved`] marks moved lines
/// (`--color-moved=<mode>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ColorMoved {
    /// `no`: moved lines look like other removed and added lines.
    No,
    /// `plain`: every line that is removed in one place and added in
    /// another, in `oldMoved`/`newMoved`.
    Plain,
    /// `blocks`: runs of moved lines with at least 20 alphanumeric
    /// characters, in `oldMoved`/`newMoved`.
    Blocks,
    /// `zebra` (`default`): blocks, a block that directly follows another
    /// in `oldMovedAlternative`/`newMovedAlternative`.
    Zebra,
    /// `dimmed-zebra`: zebra with the lines inside a block dimmed
    /// (`...Dimmed` slots); only the lines where blocks meet stay bright.
    DimmedZebra,
}

impl ColorMoved {
    fn mode(self) -> rgit_porcelain::diff::moved::Mode {
        use rgit_porcelain::diff::moved::Mode;
        match self {
            ColorMoved::No => Mode::No,
            ColorMoved::Plain => Mode::Plain,
            ColorMoved::Blocks => Mode::Blocks,
            ColorMoved::Zebra => Mode::Zebra,
            ColorMoved::DimmedZebra => Mode::DimmedZebra,
        }
    }
}

/// The whitespace [`DiffOptions::color_moved`] ignores when it compares
/// lines (`--color-moved-ws=<modes>`); nothing by default.
///
/// ```
/// use rgit::ColorMovedWs;
///
/// let ws = ColorMovedWs::new().ignore_space_change(true).ignore_space_at_eol(true);
/// assert_ne!(ws, ColorMovedWs::default());
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct ColorMovedWs {
    at_eol: bool,
    change: bool,
    all: bool,
    indent: bool,
}

impl ColorMovedWs {
    /// No whitespace ignored (`no`).
    #[must_use]
    pub fn new() -> ColorMovedWs {
        ColorMovedWs::default()
    }

    /// `ignore-space-at-eol`: whitespace at the end of a line.
    #[must_use]
    pub fn ignore_space_at_eol(mut self, on: bool) -> ColorMovedWs {
        self.at_eol = on;
        self
    }

    /// `ignore-space-change`: changes in the amount of whitespace.
    #[must_use]
    pub fn ignore_space_change(mut self, on: bool) -> ColorMovedWs {
        self.change = on;
        self
    }

    /// `ignore-all-space`: all whitespace.
    #[must_use]
    pub fn ignore_all_space(mut self, on: bool) -> ColorMovedWs {
        self.all = on;
        self
    }

    /// `allow-indentation-change`: a block may be indented differently
    /// where it was added, by the same amount for all its lines. Not
    /// together with the other modes.
    #[must_use]
    pub fn allow_indentation_change(mut self, on: bool) -> ColorMovedWs {
        self.indent = on;
        self
    }

    fn moved_ws(self) -> rgit_porcelain::diff::moved::MovedWs {
        let mut m = rgit_porcelain::diff::moved::MovedWs::default();
        m.ws.at_eol = self.at_eol;
        m.ws.change = self.change;
        m.ws.all = self.all;
        m.indent = self.indent;
        m
    }
}

/// How [`DiffOptions::word_diff`] shows changed words.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum WordDiff {
    /// `plain`: `[-removed-]{+added+}` inside the line.
    Plain,
    /// `porcelain`: one piece per line with ` `, `-` or `+` in front,
    /// the end of a line as a `~` line.
    Porcelain,
}

/// The layout of [`Diff::write_stat`] (`--stat[=<width>[,<name-width>
/// [,<count>]]]`, `--stat-graph-width`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatOptions {
    /// The columns of a line (git: the terminal width, else 80; default
    /// 80).
    pub width: usize,
    /// At most this many columns for the name; default
    /// `diff.statNameWidth`, else as many as fit.
    pub name_width: Option<usize>,
    /// At most this many columns for the `+`/`-` graph; default
    /// `diff.statGraphWidth`, else as many as fit.
    pub graph_width: Option<usize>,
    /// Only the first this many files, then a ` ...` line.
    pub count: Option<usize>,
    /// `--compact-summary`: created and deleted files and mode changes
    /// as a note after the name (`(new)`, `(gone)`, `(mode +x)`, ...).
    pub compact_summary: bool,
}

impl Default for StatOptions {
    fn default() -> StatOptions {
        StatOptions {
            width: 80,
            name_width: None,
            graph_width: None,
            count: None,
            compact_summary: false,
        }
    }
}

/// How [`Diff::write_dirstat`] counts (`--dirstat=<param>,...`).
///
/// ```
/// let options = rgit::DirstatOptions::new().lines().cumulative(true).cutoff_permille(100);
/// assert!(rgit::DirstatOptions::new().parse("files,10").is_ok());
/// # let _ = options;
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DirstatOptions {
    params: rgit_porcelain::diff::dirstat::Params,
}

impl DirstatOptions {
    /// git's defaults: changed bytes (`changes`), not cumulative, a
    /// cut-off of 3 percent.
    #[must_use]
    pub fn new() -> DirstatOptions {
        DirstatOptions::default()
    }

    /// The defaults with `diff.dirstat` of `repo` applied, as `git diff
    /// --dirstat` starts.
    ///
    /// # Errors
    /// [`Error::Config`] for a parameter git does not know (git warns and
    /// goes on; its message is the error's).
    pub fn from_config(repo: &Repository) -> Result<DirstatOptions> {
        match repo.config.get("diff.dirstat") {
            Some(e) => {
                let v = e.value.as_ref().map(|v| v.to_string()).unwrap_or_default();
                let mut params = rgit_porcelain::diff::dirstat::Params::default();
                let errors = params.apply(&v);
                if errors.is_empty() {
                    Ok(DirstatOptions { params })
                } else {
                    Err(Error::Config {
                        message: errors.concat().trim_end().to_owned(),
                    })
                }
            }
            None => Ok(DirstatOptions::new()),
        }
    }

    /// Apply a comma-separated parameter list as `--dirstat=<list>`
    /// takes it (`changes`, `lines`, `files`, `cumulative`,
    /// `noncumulative`, a cut-off percentage such as `10` or `2.5`).
    ///
    /// # Errors
    /// [`Error::InvalidArgument`] naming the parameters git does not
    /// know.
    pub fn parse(mut self, params: &str) -> Result<DirstatOptions> {
        let errors = self.params.apply(params);
        if errors.is_empty() {
            Ok(self)
        } else {
            Err(Error::InvalidArgument {
                argument: params.to_owned(),
                message: errors.concat().trim_end().to_owned(),
            })
        }
    }

    /// Count changed bytes (the default).
    #[must_use]
    pub fn changes(mut self) -> DirstatOptions {
        self.params.measure = rgit_porcelain::diff::dirstat::Measure::Changes;
        self
    }

    /// Count added and removed lines (`--dirstat=lines`).
    #[must_use]
    pub fn lines(mut self) -> DirstatOptions {
        self.params.measure = rgit_porcelain::diff::dirstat::Measure::Lines;
        self
    }

    /// Count changed files (`--dirstat=files`, `--dirstat-by-file`).
    #[must_use]
    pub fn files(mut self) -> DirstatOptions {
        self.params.measure = rgit_porcelain::diff::dirstat::Measure::Files;
        self
    }

    /// `cumulative`: a directory also counts what its listed
    /// sub-directories have.
    #[must_use]
    pub fn cumulative(mut self, cumulative: bool) -> DirstatOptions {
        self.params.cumulative = cumulative;
        self
    }

    /// Directories with less than `permille` per mille of the total are
    /// not listed (git's default is 30, three percent).
    #[must_use]
    pub fn cutoff_permille(mut self, permille: u64) -> DirstatOptions {
        self.params.permille = permille;
        self
    }
}

/// How a path changed ([`DiffEntry::status`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum DiffStatus {
    /// `A`: the path is new.
    Added,
    /// `D`: the path is gone.
    Deleted,
    /// `M`: content or mode changed.
    Modified,
    /// `T`: a file became a symbolic link or a submodule, or the reverse.
    TypeChanged,
    /// `R`: the file was moved (and maybe changed).
    Renamed,
    /// `C`: the file was copied (and maybe changed).
    Copied,
    /// `U`: the path has conflicts in the index.
    Unmerged,
}

impl DiffStatus {
    /// The letter of `git diff --name-status`.
    #[must_use]
    pub fn letter(self) -> u8 {
        match self {
            DiffStatus::Added => b'A',
            DiffStatus::Deleted => b'D',
            DiffStatus::Modified => b'M',
            DiffStatus::TypeChanged => b'T',
            DiffStatus::Renamed => b'R',
            DiffStatus::Copied => b'C',
            DiffStatus::Unmerged => b'U',
        }
    }
}

/// One changed path of a [`Diff`].
#[derive(Debug, Clone)]
pub struct DiffEntry {
    pair: Pair,
    /// The contents read while building the diff (pairs with a work tree
    /// side, or all with whitespace options), else read on demand.
    loaded: Option<(Option<Contents>, Option<Contents>)>,
}

impl DiffEntry {
    /// How the path changed.
    #[must_use]
    pub fn status(&self) -> DiffStatus {
        match self.pair.status() {
            b'A' => DiffStatus::Added,
            b'D' => DiffStatus::Deleted,
            b'T' => DiffStatus::TypeChanged,
            b'R' => DiffStatus::Renamed,
            b'C' => DiffStatus::Copied,
            b'U' => DiffStatus::Unmerged,
            _ => DiffStatus::Modified,
        }
    }

    /// The path on the old side (the source of a rename or copy).
    #[must_use]
    pub fn old_path(&self) -> &BStr {
        self.pair.old_path.as_bstr()
    }

    /// The path on the new side; the same as [`DiffEntry::old_path`]
    /// unless the file was renamed or copied.
    #[must_use]
    pub fn new_path(&self) -> &BStr {
        self.pair.path.as_bstr()
    }

    /// The mode of the old side; `None` for an added path.
    #[must_use]
    pub fn old_mode(&self) -> Option<EntryMode> {
        self.pair.old.as_ref().map(|s| EntryMode::from_bits(s.mode))
    }

    /// The mode of the new side; `None` for a deleted path.
    #[must_use]
    pub fn new_mode(&self) -> Option<EntryMode> {
        self.pair.new.as_ref().map(|s| EntryMode::from_bits(s.mode))
    }

    /// The object of the old side; `None` for an added path.
    #[must_use]
    pub fn old_id(&self) -> Option<ObjectId> {
        self.side_id(true)
    }

    /// The object of the new side; `None` for a deleted path. For a work
    /// tree file the id of its contents in blob form, when it was read
    /// while building the diff, else `None` (as git's raw format shows
    /// zeros for it).
    #[must_use]
    pub fn new_id(&self) -> Option<ObjectId> {
        self.side_id(false)
    }

    fn side_id(&self, old: bool) -> Option<ObjectId> {
        let side = if old { &self.pair.old } else { &self.pair.new }.as_ref()?;
        if side.file.is_none() && !side.oid.is_null() {
            return Some(side.oid);
        }
        let loaded = self.loaded.as_ref()?;
        let c = if old { &loaded.0 } else { &loaded.1 }.as_ref()?;
        (!c.oid.is_null()).then_some(c.oid)
    }

    /// The similarity of a rename or copy in percent; `None` for other
    /// entries.
    #[must_use]
    pub fn similarity(&self) -> Option<u32> {
        self.pair.is_rename().then(|| self.pair.percent())
    }
}

/// The objects and the work tree content of one diff.
struct Source<'r> {
    repo: &'r Repository,
    filter: Option<Rc<Filter>>,
}

impl TreeSource for Source<'_> {
    fn tree_data(&self, id: &ObjectId) -> Option<Rc<[u8]>> {
        match self.repo.odb.read(id) {
            Ok(Some(raw)) if raw.kind == ObjectKind::Tree => Some(raw.data.into()),
            _ => None,
        }
    }

    fn max_tree_depth(&self) -> std::result::Result<i64, DiffError> {
        rgit_porcelain::diff::max_tree_depth(&self.repo.config)
    }
}

impl BlobSource for Source<'_> {
    fn hash(&self) -> rgit_hash::HashKind {
        self.repo.object_format()
    }

    fn blob(&self, id: &ObjectId) -> std::result::Result<Option<Vec<u8>>, DiffError> {
        match self.repo.odb.read(id) {
            Ok(Some(raw)) if raw.kind == ObjectKind::Blob => Ok(Some(raw.data)),
            Ok(_) => Ok(None),
            Err(e) => Err(DiffError::Fatal(e.to_string())),
        }
    }

    fn to_git(&self, path: &[u8], data: Vec<u8>) -> std::result::Result<Vec<u8>, DiffError> {
        Ok(match &self.filter {
            Some(f) => f.to_git(path, data),
            None => data,
        })
    }
}

fn diff_error(e: DiffError) -> Error {
    match e {
        DiffError::Fatal(m) | DiffError::Error(m, _) => Error::corrupt_message(m),
    }
}

/// The changes [`Repository::diff`] found.
///
/// Entries are in path order, as `git diff` shows them. The contents of
/// an entry are read when its patch or its statistics are asked for (work
/// tree files are read while the diff is built, to leave out files whose
/// stat data changed but whose contents did not). A `Diff` borrows the
/// repository and is used on the thread that made it.
pub struct Diff<'r> {
    source: Source<'r>,
    entries: Vec<DiffEntry>,
    pair_options: PairOptions,
    /// Digits of the ids on `index` lines (0: full); `None`: the default.
    abbrev: Option<usize>,
    /// Digits of the ids of raw lines (0: full); `None`: the default.
    raw_abbrev: Option<usize>,
    abbrev_len: OnceCell<usize>,
    rename_limit_needed: Option<usize>,
    cancel: Option<Cancel>,
    textconv: bool,
    nul: bool,
    /// `diff.statNameWidth` and `diff.statGraphWidth`.
    stat_widths: (Option<usize>, Option<usize>),
    /// Whitespace options that drop pairs: raw lines show the ids of the
    /// work tree files read.
    hashed: bool,
    /// `--word-diff`, with the word regex given or configured.
    word_diff: Option<(WordDiff, Option<rgit_diff::WordRegex>)>,
    /// The index the diff was made with, for `.gitattributes` copies.
    index: Option<Rc<Index>>,
    /// The `diff` attribute of paths, read when first asked.
    attrs: OnceCell<RefCell<DiffAttrs<'r>>>,
    /// Unmerged paths shown as combined diffs (`diff --cc`) by
    /// [`Diff::write_patch`].
    combined: Vec<combined::File>,
    /// The `--relative` directory cut off the paths (attributes are
    /// looked up with it).
    relative: Option<BString>,
    /// The colours of [`DiffOptions::color`].
    colors: Option<Box<Paint>>,
    /// The program of `GIT_EXTERNAL_DIFF` / `diff.external`
    /// ([`DiffOptions::external_diff`]; `None`: not allowed).
    external: Option<Option<external::Program>>,
    /// The textconv caches read (`diff.<driver>.cachetextconv`), by
    /// driver name.
    textconv_caches: RefCell<std::collections::HashMap<String, textconv_cache::Cache>>,
}

/// What a coloured patch needs: the colour slots, `core.whitespace` and
/// `diff.wsErrorHighlight`.
struct Paint {
    colors: color::DiffColors,
    base_rule: WsRule,
    highlight: u8,
    /// `--color-moved` (not [`moved::Mode::No`]) and `--color-moved-ws`.
    moved: Option<(moved::Mode, moved::MovedWs)>,
}

/// A coloured patch whose colouring waits until the moved lines of all
/// patches are known.
struct MovedPatch {
    /// Where it goes in the output.
    offset: usize,
    plain: Vec<u8>,
    rule: WsRule,
    old: Vec<u8>,
    new: Vec<u8>,
    old_symlink: bool,
    new_symlink: bool,
}

impl Paint {
    /// The colours and whitespace settings of `repo`'s configuration,
    /// moved lines as `options` or the configuration say.
    fn read(
        repo: &Repository,
        color_moved: Option<ColorMoved>,
        color_moved_ws: Option<ColorMovedWs>,
    ) -> Result<Paint> {
        let colors = color::DiffColors::from_config(&repo.config).map_err(|bad| Error::Config {
            message: rgit_porcelain::messages::pretty::invalid_color(&bad.value),
        })?;
        let value = |key: &str| {
            repo.config
                .get(key)
                .map(|e| e.value.as_ref().map(|v| v.to_string()).unwrap_or_default())
        };
        let base_rule = match value("core.whitespace") {
            Some(v) => WsRule::parse(&v).map_err(|_| Error::Config {
                message: rgit_porcelain::diff::messages::WS_RULE_CONFLICT.to_owned(),
            })?,
            None => WsRule::default(),
        };
        let highlight = match value("diff.wserrorhighlight") {
            Some(v) => color::parse_highlight(&v).ok_or_else(|| Error::Config {
                message: rgit_porcelain::diff::messages::unknown_config_value(
                    "diff.wserrorhighlight",
                    &v,
                ),
            })?,
            None => color::HIGHLIGHT_NEW,
        };
        let mode = match color_moved {
            Some(m) => m.mode(),
            None => match value("diff.colormoved") {
                Some(v) => moved::Mode::parse(&v, true).ok_or_else(|| Error::Config {
                    message: rgit_porcelain::diff::messages::COLOR_MOVED_MUST_BE.to_owned(),
                })?,
                None => moved::Mode::No,
            },
        };
        let ws = match color_moved_ws {
            Some(w) => {
                let w = w.moved_ws();
                if w.indent && w.ws.any() {
                    return Err(Error::InvalidArgument {
                        argument: "--color-moved-ws".to_owned(),
                        message: rgit_porcelain::diff::messages::COLOR_MOVED_WS_INDENT_COMBINED
                            .to_owned(),
                    });
                }
                w
            }
            None => match value("diff.colormovedws") {
                Some(v) => {
                    moved::MovedWs::parse(&v).map_err(|message| Error::Config { message })?
                }
                None => moved::MovedWs::default(),
            },
        };
        Ok(Paint {
            colors,
            base_rule,
            highlight,
            moved: (mode != moved::Mode::No).then_some((mode, ws)),
        })
    }
}

impl std::fmt::Debug for Diff<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Diff")
            .field("entries", &self.entries)
            .finish_non_exhaustive()
    }
}

/// The `diff` attribute of paths and the drivers it names.
struct DiffAttrs<'r> {
    attrs: rgit_attr::Attributes<'r>,
    id: rgit_attr::AttrId,
    /// The `whitespace` attribute (for coloured patches).
    ws_id: rgit_attr::AttrId,
    out: rgit_attr::Outcome,
    drivers: Drivers,
    /// The path asked for last and the answer (asked for both sides of a
    /// pair and for the patch options), with its `whitespace` state.
    last: Option<(Vec<u8>, DiffAttr, rgit_attr::State)>,
}

/// The line counts of one entry ([`Diff::stats`]), as `git diff
/// --numstat` shows them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct FileStats {
    /// Lines added.
    pub insertions: usize,
    /// Lines removed.
    pub deletions: usize,
    /// The file is binary: no line counts (`-` in `--numstat`).
    pub binary: bool,
}

/// The totals of a diff ([`Diff::stats`]), as `git diff --shortstat`
/// shows them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct DiffStats {
    /// Files with a change shown.
    pub files_changed: usize,
    /// Lines added in all files.
    pub insertions: usize,
    /// Lines removed in all files.
    pub deletions: usize,
}

impl std::fmt::Display for DiffStats {
    /// The line of `git diff --shortstat`, without the line feed:
    /// ` 2 files changed, 3 insertions(+), 1 deletion(-)`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&rgit_porcelain::diff::messages::stat_summary(
            self.files_changed,
            self.insertions,
            self.deletions,
        ))
    }
}

impl<'r> Diff<'r> {
    /// The changed paths, in path order.
    pub fn entries(&self) -> std::slice::Iter<'_, DiffEntry> {
        self.entries.iter()
    }

    /// The number of changed paths.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether nothing changed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// When inexact rename detection was skipped because there were too
    /// many files: the rename limit that would have been needed (git
    /// warns and suggests `diff.renameLimit`).
    #[must_use]
    pub fn rename_limit_needed(&self) -> Option<usize> {
        self.rename_limit_needed
    }

    /// `core.abbrev`, else derived from the number of objects (counted in
    /// the pack indexes, as git does).
    fn default_abbrev(&self) -> usize {
        *self.abbrev_len.get_or_init(|| {
            let repo = self.source.repo;
            rgit_porcelain::default_abbrev(&repo.config, repo.object_format(), || {
                repo.repo.approximate_object_count()
            })
        })
    }

    fn abbrev_to(&self, id: &ObjectId, len: usize) -> String {
        if len == 0 {
            return id.to_hex();
        }
        if id.is_null() {
            return "0".repeat(len.min(id.to_hex().len()));
        }
        rgit_porcelain::unique_abbrev(&self.source.repo.odb, id, len)
    }

    fn abbrev(&self, id: &ObjectId) -> String {
        let len = self.abbrev.unwrap_or_else(|| self.default_abbrev());
        self.abbrev_to(id, len)
    }

    /// What the `diff` attribute says about `path`.
    fn diff_attr(&self, path: &[u8]) -> Result<DiffAttr> {
        self.attrs_of(path).map(|(attr, _)| attr)
    }

    /// The `diff` attribute of `path` and its `whitespace` state.
    fn attrs_of(&self, path: &[u8]) -> Result<(DiffAttr, rgit_attr::State)> {
        let full;
        let path = match &self.relative {
            Some(prefix) => {
                full = [prefix.as_slice(), path].concat();
                full.as_slice()
            }
            None => path,
        };
        let repo = self.source.repo;
        let cell = self.attrs.get_or_init(|| {
            let odb: &'r rgit_odb::ObjectDatabase = &repo.odb;
            let source = match repo.attr_tree() {
                Some(tree) => rgit_attr::Source::Tree(tree, odb),
                None => rgit_attr::Source::Snapshot {
                    root: repo.work_dir().map(std::path::Path::to_path_buf),
                    index: self
                        .index
                        .as_deref()
                        .map(|i| rgit_attr::snapshot(i, odb))
                        .unwrap_or_default(),
                    order: rgit_attr::Order::WorkTreeFirst,
                },
            };
            let mut attrs = rgit_attr::Attributes::new(&repo.attribute_options(), source);
            let id = attrs.id(b"diff");
            let ws_id = attrs.id(b"whitespace");
            RefCell::new(DiffAttrs {
                attrs,
                id,
                ws_id,
                out: rgit_attr::Outcome::default(),
                drivers: Drivers::default(),
                last: None,
            })
        });
        let mut a = cell.borrow_mut();
        if let Some((p, attr, ws)) = &a.last {
            if p == path {
                return Ok((attr.clone(), ws.clone()));
            }
        }
        let DiffAttrs {
            attrs,
            id,
            ws_id,
            out,
            ..
        } = &mut *a;
        attrs.lookup_into(path, false, out);
        let state = out.get(*id).clone();
        let ws = out.get(*ws_id).clone();
        let warnings = attrs.take_warnings();
        if !warnings.is_empty() {
            repo.push_diagnostics(
                warnings
                    .into_iter()
                    .map(crate::worktree_content::attr_warning),
            );
        }
        let attr = a
            .drivers
            .resolve(&repo.config, &state)
            .map_err(Error::config)?;
        a.last = Some((path.to_vec(), attr.clone(), ws.clone()));
        Ok((attr, ws))
    }

    /// The whitespace rule of `path`: `core.whitespace` as changed by the
    /// `whitespace` attribute.
    fn ws_rule(&self, path: &[u8], base: WsRule) -> Result<WsRule> {
        let (_, ws) = self.attrs_of(path)?;
        Ok(match ws {
            rgit_attr::State::Set => WsRule {
                bits: rgit_diff::ws_rule::ATTRIBUTE_SET_RULES,
                tab_width: base.tab_width,
            },
            rgit_attr::State::Unset => WsRule::none(base.tab_width),
            rgit_attr::State::Value(v) => {
                WsRule::parse(&String::from_utf8_lossy(&v)).map_err(|_| Error::Config {
                    message: rgit_porcelain::diff::messages::WS_RULE_CONFLICT.to_owned(),
                })?
            }
            rgit_attr::State::Unspecified => base,
        })
    }

    /// `c` (the side at `path`) with what the `diff` attribute makes of
    /// it: the attribute's binary decision, and with `textconv` the
    /// output of the driver's textconv filter. Borrowed when the
    /// attribute changes nothing.
    fn with_attr<'c>(
        &self,
        c: Option<&'c Contents>,
        side: &Option<collect::Side>,
        path: &[u8],
        textconv: bool,
    ) -> Result<Option<Cow<'c, Contents>>> {
        let Some(c) = c else {
            return Ok(None);
        };
        // Trees, submodules and symbolic links ignore diff drivers; large
        // files are binary.
        if !patch::is_file_mode(c.mode) || c.mode & 0o170000 == 0o120000 || c.big {
            return Ok(Some(Cow::Borrowed(c)));
        }
        let attr = self.diff_attr(path)?;
        let conv = match attr.textconv().filter(|_| textconv) {
            Some(cmd) => {
                // `diff.<driver>.cachetextconv`: blobs of the object
                // database only.
                let from_odb = side.as_ref().is_some_and(|s| s.file.is_none()) && !c.oid.is_null();
                let cached = match attr.driver() {
                    Some(d) if d.cache_textconv && from_odb => Some(d.name.as_str()),
                    _ => None,
                };
                match cached.and_then(|name| self.cached_textconv(name, cmd, &c.oid)) {
                    Some(conv) => Some(conv),
                    None => {
                        let conv = driver::run_textconv_with(
                            cmd,
                            &c.data,
                            &self.tmp_dir(),
                            &self.source.repo.repo.child_env,
                        )
                        .map_err(|e| Error::Conversion {
                            path: path.into(),
                            message: e.to_string(),
                            diagnostics: Vec::new(),
                        })?;
                        if let Some(name) = cached {
                            self.cache_textconv(name, &c.oid, &conv);
                        }
                        Some(conv)
                    }
                }
            }
            None => None,
        };
        let binary = attr.binary();
        if conv.is_none() && binary.is_none() {
            return Ok(Some(Cow::Borrowed(c)));
        }
        let mut owned = c.clone();
        owned.conv = conv;
        owned.binary = binary;
        Ok(Some(Cow::Owned(owned)))
    }

    /// The text of blob `oid` in the textconv cache of driver `name`
    /// (read on first use, valid for `command`).
    fn cached_textconv(&self, name: &str, command: &str, oid: &ObjectId) -> Option<Vec<u8>> {
        let repo = self.source.repo;
        let mut caches = self.textconv_caches.borrow_mut();
        let cache = caches.entry(name.to_owned()).or_insert_with(|| {
            let tip = repo.ref_store().ok().and_then(|store| {
                rgit_refs::RefStore::resolve_oid(&store, &textconv_cache::ref_name(name))
                    .ok()
                    .flatten()
            });
            textconv_cache::Cache::open(&repo.odb, tip, command)
        });
        cache.get(&repo.odb, oid)
    }

    /// Adds the text of blob `oid` to the cache of driver `name` and moves
    /// its ref, as git does for every new entry. Failures are ignored (the
    /// cache only saves work).
    fn cache_textconv(&self, name: &str, oid: &ObjectId, conv: &[u8]) {
        let repo = self.source.repo;
        let mut caches = self.textconv_caches.borrow_mut();
        let Some(cache) = caches.get_mut(name) else {
            return;
        };
        if !cache.insert(&repo.odb, oid, conv) {
            return;
        }
        let ident = |role| textconv_cache::identity(&repo.config, &*repo.env, role);
        let (Some(author), Some(committer)) = (
            ident(rgit_ident::ident::Role::Author),
            ident(rgit_ident::ident::Role::Committer),
        ) else {
            return;
        };
        let Some(commit) = cache.commit(&repo.odb, repo.object_format(), &author, &committer)
        else {
            return;
        };
        let update = rgit_refs::RefUpdate::update(textconv_cache::ref_name(name), commit, None)
            .message(textconv_cache::REFLOG_MESSAGE);
        if let Ok(store) = repo.ref_store() {
            let _ = repo.run_updates(&store, vec![update], &[]);
        }
    }

    /// Where textconv filters get their temporary files: `$TMPDIR`, else
    /// the system's temporary directory.
    fn tmp_dir(&self) -> std::path::PathBuf {
        self.source.repo.temp_dir()
    }

    /// The contents of both sides of an entry: read while the diff was
    /// built, else now.
    fn contents<'e>(
        &self,
        entry: &'e DiffEntry,
    ) -> Result<Cow<'e, (Option<Contents>, Option<Contents>)>> {
        // `-a` and `--binary` read and judge large files like others.
        let whole = self.pair_options.patch.text || self.pair_options.patch.binary;
        let odb = &self.source.repo.odb;
        Ok(match &entry.loaded {
            Some(loaded) if whole => Cow::Borrowed(loaded),
            Some(loaded) => {
                let is_big =
                    |c: &Contents| c.mode & 0o170000 == 0o100000 && odb.is_big(c.data.len() as u64);
                let big = |c: &Option<Contents>| c.as_ref().is_some_and(is_big);
                if !big(&loaded.0) && !big(&loaded.1) {
                    return Ok(Cow::Borrowed(loaded));
                }
                let mark = |c: &Option<Contents>| {
                    c.clone().map(|mut c| {
                        if is_big(&c) {
                            c.binary = Some(true);
                            c.big = true;
                        }
                        c
                    })
                };
                Cow::Owned((mark(&loaded.0), mark(&loaded.1)))
            }
            None if whole => Cow::Owned(load_pair(&self.source, &entry.pair)?),
            None => {
                let hash = self.source.repo.object_format();
                let one = |side: &Option<collect::Side>, path: &[u8]| -> Result<Option<Contents>> {
                    let Some(side) = side else {
                        return Ok(None);
                    };
                    let converts = || {
                        self.source
                            .filter
                            .as_ref()
                            .is_some_and(|f| f.converts(path))
                    };
                    if let Some((oid, _)) = patch::big_side(odb, hash, side, converts) {
                        return Ok(Some(Contents::big(side.mode, oid)));
                    }
                    patch::load(&self.source, side, path)
                        .map(Some)
                        .map_err(diff_error)
                };
                let p = &entry.pair;
                Cow::Owned((one(&p.old, &p.old_path)?, one(&p.new, &p.path)?))
            }
        })
    }

    /// The patch options of a pair whose driver sets hunk-header patterns
    /// or an algorithm.
    fn driver_options(&self, attr: &DiffAttr) -> Option<PairOptions> {
        let d = attr.driver()?;
        if d.funcname.is_none() && d.algorithm.is_none() {
            return None;
        }
        let mut o = self.pair_options.clone();
        o.patch.diff.funcname = d.funcname.clone();
        if let Some((a, minimal)) = d.algorithm {
            o.patch.diff.algorithm = a;
            o.patch.diff.minimal = minimal;
        }
        Some(o)
    }

    /// Writes the patch of `entry`; a coloured patch with moved lines is
    /// left to [`Diff::finish_moved`] through `moved`.
    fn write_entry(
        &self,
        out: &mut Vec<u8>,
        entry: &DiffEntry,
        moved: &mut Vec<MovedPatch>,
    ) -> Result<()> {
        let abbrev = |id: &ObjectId| self.abbrev(id);
        let p = &entry.pair;
        if p.unmerged {
            if let Some(f) = self.combined.iter().find(|f| f.path == p.path) {
                return self.write_combined(out, f);
            }
            patch::write_pair(out, p, None, None, &self.pair_options, &abbrev);
            return Ok(());
        }
        let both = self.contents(entry)?;
        let o = self.with_attr(both.0.as_ref(), &p.old, &p.old_path, self.textconv)?;
        let n = self.with_attr(both.1.as_ref(), &p.new, &p.path, self.textconv)?;
        let attr = if o.is_some() || n.is_some() {
            self.diff_attr(&p.old_path)?
        } else {
            DiffAttr::Unspecified
        };
        let driver_options = self.driver_options(&attr);
        let options = driver_options.as_ref().unwrap_or(&self.pair_options);
        let Some((mode, regex)) = &self.word_diff else {
            let Some(paint) = &self.colors else {
                patch::write_pair(out, p, o.as_deref(), n.as_deref(), options, &abbrev);
                return Ok(());
            };
            let mut plain = Vec::new();
            patch::write_pair(&mut plain, p, o.as_deref(), n.as_deref(), options, &abbrev);
            let symlink = |c: &Option<Cow<'_, Contents>>| {
                c.as_ref().is_some_and(|c| c.mode & 0o170000 == 0o120000)
            };
            let rule = self.ws_rule(&p.path, paint.base_rule)?;
            if paint.moved.is_some() {
                moved.push(MovedPatch {
                    offset: out.len(),
                    plain,
                    rule,
                    old: o.as_ref().map(|c| c.data.to_vec()).unwrap_or_default(),
                    new: n.as_ref().map(|c| c.data.to_vec()).unwrap_or_default(),
                    old_symlink: symlink(&o),
                    new_symlink: symlink(&n),
                });
                return Ok(());
            }
            let ws = color::WsContext {
                rule,
                highlight: paint.highlight,
                old_data: o.as_ref().map_or(&[][..], |c| &c.data[..]),
                new_data: n.as_ref().map_or(&[][..], |c| &c.data[..]),
                new_symlink: symlink(&n),
                old_symlink: symlink(&o),
                indicators: *b"+- ",
            };
            color::patch(out, &paint.colors, &plain, &ws, &[]);
            return Ok(());
        };
        let mut plain = Vec::new();
        patch::write_pair(&mut plain, p, o.as_deref(), n.as_deref(), options, &abbrev);
        let regex = match (regex, attr.driver()) {
            (Some(r), _) => Some(r),
            (None, Some(d)) => d.word_regex.as_ref(),
            (None, None) => None,
        };
        let words = Words {
            mode: match mode {
                WordDiff::Plain => words::Mode::Plain,
                WordDiff::Porcelain => words::Mode::Porcelain,
            },
            regex,
            colors: self.colors.as_ref().map(|c| words::WordColors {
                context: &c.colors.context,
                meta: &c.colors.meta,
                frag: &c.colors.frag,
                func: &c.colors.func,
                old: &c.colors.old,
                new: &c.colors.new,
            }),
            diff: &options.patch.diff,
        };
        words.patch(out, &plain);
        Ok(())
    }

    /// The combined patch of an unmerged path (stages 2 and 3 against
    /// the work tree file), as `git diff` writes it.
    fn write_combined(&self, out: &mut Vec<u8>, f: &combined::File) -> Result<()> {
        let read = |s: Option<combined::Side>| -> Result<Vec<u8>> {
            let Some(s) = s else {
                return Ok(Vec::new());
            };
            if s.mode == collect::GITLINK_MODE {
                return Ok(format!("Subproject commit {}\n", s.oid.to_hex()).into_bytes());
            }
            Ok(self
                .source
                .blob(&s.oid)
                .map_err(diff_error)?
                .unwrap_or_default())
        };
        let mut result = match &f.result_data {
            Some(d) => d.clone(),
            None => read(f.result)?,
        };
        let mut parents = f
            .parents
            .iter()
            .map(|s| read(*s))
            .collect::<Result<Vec<_>>>()?;
        let mut binary =
            rgit_diff::is_binary(&result) || parents.iter().any(|p| rgit_diff::is_binary(p));
        // The path's diff attribute decides; textconv output is text.
        let attr = self.diff_attr(&f.path)?;
        let mut forced = attr.binary();
        if let Some(cmd) = attr.textconv().filter(|_| self.textconv) {
            for data in std::iter::once(&mut result).chain(parents.iter_mut()) {
                if let Ok(conv) = driver::run_textconv_with(
                    cmd,
                    data,
                    &self.tmp_dir(),
                    &self.source.repo.repo.child_env,
                ) {
                    *data = conv;
                    forced = Some(false);
                }
            }
        }
        if let Some(b) = forced {
            binary = b;
        }
        let null = ObjectId::null(self.source.repo.object_format());
        let len = match self.abbrev.unwrap_or_else(|| self.default_abbrev()) {
            0 => null.to_hex().len(),
            n => n,
        };
        let abbrev = |s: Option<combined::Side>| self.abbrev_to(&s.map_or(null, |s| s.oid), len);
        let options = combined::CombinedOptions {
            dense: true,
            all_paths: false,
            quote: self.pair_options.patch.quote_path,
            diff: &self.pair_options.patch.diff,
            prefixes: (
                &self.pair_options.patch.src_prefix,
                &self.pair_options.patch.dst_prefix,
            ),
        };
        match &self.colors {
            Some(paint) => {
                let mut plain = Vec::new();
                combined::write_file(&mut plain, f, &result, &parents, binary, &options, &abbrev);
                color::combined(out, &paint.colors, &plain);
            }
            None => combined::write_file(out, f, &result, &parents, binary, &options, &abbrev),
        }
        Ok(())
    }

    /// The patch of one entry: its header lines and hunks as `git diff`
    /// writes them (after textconv, with the hunk headers of the path's
    /// diff driver). Reads the contents and runs the line diff now. For
    /// an unmerged path whose work tree file differs from both sides, the
    /// combined diff (`diff --cc`).
    ///
    /// # Errors
    /// An object that cannot be read, a work tree file that cannot be
    /// read; [`Error::Conversion`] when a textconv filter fails;
    /// [`Error::Config`] for a diff driver whose settings are not valid.
    pub fn patch(&self, entry: &DiffEntry) -> Result<Patch> {
        let mut text = Vec::new();
        let mut moved = Vec::new();
        self.write_entry(&mut text, entry, &mut moved)?;
        Ok(Patch {
            text: self.finish_moved(text, &moved),
        })
    }

    /// The `--stat` count of one entry; `None` when it shows none.
    fn stat_kind(&self, entry: &DiffEntry) -> Result<Option<StatKind>> {
        let p = &entry.pair;
        if p.unmerged {
            return Ok(Some(StatKind::Unmerged));
        }
        let both = self.contents(entry)?;
        let o = self.with_attr(both.0.as_ref(), &p.old, &p.old_path, false)?;
        let n = self.with_attr(both.1.as_ref(), &p.new, &p.path, false)?;
        let (o, n) = (o.as_deref(), n.as_deref());
        if !patch::differs(p, o, n) {
            return Ok(None);
        }
        let is_file = |s: &Option<collect::Side>| s.as_ref().is_none_or(|s| s.mode != TREE_MODE);
        if !is_file(&p.old) || !is_file(&p.new) {
            return Ok(None);
        }
        let s = patch::pair_stats(p, o, n, &self.pair_options.patch);
        if s.binary {
            let same = matches!((o, n), (Some(o), Some(n)) if patch::same_contents(o, n));
            return Ok(Some(if same {
                StatKind::BinarySame
            } else {
                StatKind::Binary {
                    old_size: o.map_or(0, |c| c.data.len()),
                    new_size: n.map_or(0, |c| c.data.len()),
                }
            }));
        }
        // Only ignored differences (`-w`, `--ignore-blank-lines`).
        let same_mode = matches!((&p.old, &p.new), (Some(a), Some(b)) if a.mode == b.mode);
        if s.insertions == 0
            && s.deletions == 0
            && same_mode
            && !p.is_rename()
            && self.pair_options.patch.diff.ignores_changes()
        {
            return Ok(None);
        }
        Ok(Some(StatKind::Text {
            added: s.insertions,
            deleted: s.deletions,
        }))
    }

    /// The line counts of one entry; `None` for an unmerged path and for
    /// an entry whose differences are all ignored (whitespace options).
    /// A path the `diff` attribute makes binary (`-diff`, `binary`)
    /// counts as binary.
    ///
    /// # Errors
    /// As for [`Diff::patch`].
    pub fn file_stats(&self, entry: &DiffEntry) -> Result<Option<FileStats>> {
        Ok(match self.stat_kind(entry)? {
            None | Some(StatKind::Unmerged) => None,
            Some(StatKind::Text { added, deleted }) => Some(FileStats {
                insertions: added,
                deletions: deleted,
                binary: false,
            }),
            Some(StatKind::Binary { .. } | StatKind::BinarySame) => Some(FileStats {
                insertions: 0,
                deletions: 0,
                binary: true,
            }),
        })
    }

    /// The totals over all entries (`git diff --shortstat`).
    ///
    /// # Errors
    /// As for [`Diff::patch`]; [`Error::Cancelled`].
    pub fn stats(&self) -> Result<DiffStats> {
        let mut total = DiffStats::default();
        for entry in &self.entries {
            self.check_cancel()?;
            if let Some(s) = self.file_stats(entry)? {
                total.files_changed += 1;
                total.insertions += s.insertions;
                total.deletions += s.deletions;
            }
        }
        Ok(total)
    }

    fn check_cancel(&self) -> Result<()> {
        match &self.cancel {
            Some(c) => Ok(c.check()?),
            None => Ok(()),
        }
    }

    fn path_style(&self) -> PathStyle {
        PathStyle {
            nul: self.nul,
            quote: self.pair_options.patch.quote_path,
        }
    }

    /// The `--stat` lines of all entries with a count, and the names
    /// `--numstat` shows for them.
    fn stat_lines(&self, compact: bool) -> Result<(Vec<FileStat>, Vec<Vec<u8>>)> {
        let quote = self.pair_options.patch.quote_path;
        let mut files = Vec::new();
        let mut names = Vec::new();
        for entry in &self.entries {
            self.check_cancel()?;
            let Some(kind) = self.stat_kind(entry)? else {
                continue;
            };
            let p = &entry.pair;
            let mut name = format::display_name(p, quote);
            if compact && let Some(note) = format::compact_note(p.old.as_ref(), p.new.as_ref()) {
                name.extend_from_slice(format!(" ({note})").as_bytes());
            }
            names.push(if self.nul && p.is_rename() {
                let mut n = vec![0];
                n.extend_from_slice(&p.old_path);
                n.push(0);
                n.extend_from_slice(&p.path);
                n
            } else if self.nul {
                p.path.clone()
            } else {
                name.clone()
            });
            files.push(FileStat { name, kind });
        }
        Ok((files, names))
    }

    /// Writes what `git diff --stat` prints: a line per changed file with
    /// its count and `+`/`-` graph, then the summary line, laid out for
    /// `options` (git takes the width of the terminal; the library 80
    /// unless told).
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let diff = repo.diff(rgit::DiffOptions::index_to_work_tree())?;
    /// let options = rgit::StatOptions { width: 100, ..Default::default() };
    /// diff.write_stat(&mut std::io::stdout().lock(), &options)?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// As for [`Diff::patch`]; an error of `out` as [`Error::Io`];
    /// [`Error::Cancelled`].
    pub fn write_stat(&self, out: &mut impl Write, options: &StatOptions) -> Result<()> {
        let (files, _) = self.stat_lines(options.compact_summary)?;
        let layout = StatLayout {
            width: options.width,
            name_width: options.name_width.or(self.stat_widths.0),
            graph_width: options.graph_width.or(self.stat_widths.1),
            count: options.count,
        };
        let mut buf = Vec::new();
        let colors = self
            .colors
            .as_ref()
            .map(|c| (c.colors.new.as_str(), c.colors.old.as_str()));
        stat::write_stat(&mut buf, &files, &layout, colors);
        write_out(out, &buf)
    }

    /// Writes what `git diff --dirstat` prints: the share of the changes
    /// per directory, `%4d.%d%% <dir>/` per line, children before their
    /// parents.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let diff = repo.diff(rgit::DiffOptions::index_to_work_tree())?;
    /// let options = rgit::DirstatOptions::from_config(&repo)?.parse("lines,10")?;
    /// diff.write_dirstat(&mut std::io::stdout().lock(), &options)?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// As for [`Diff::write_stat`].
    pub fn write_dirstat(&self, out: &mut impl Write, options: &DirstatOptions) -> Result<()> {
        use rgit_porcelain::diff::dirstat::{self, Measure};
        let params = &options.params;
        let mut files: Vec<(Vec<u8>, u64)> = Vec::new();
        for entry in &self.entries {
            self.check_cancel()?;
            let p = &entry.pair;
            if p.unmerged {
                continue;
            }
            let both = self.contents(entry)?;
            let (o, n) = (both.0.as_ref(), both.1.as_ref());
            let same = matches!((o, n), (Some(o), Some(n)) if if o.oid.is_null() || n.oid.is_null() {
                o.data == n.data
            } else {
                o.oid == n.oid
            });
            if same && !p.is_rename() && o.map(|c| c.mode) == n.map(|c| c.mode) {
                continue;
            }
            let od = o.map_or(&[][..], |c| &c.data[..]);
            let nd = n.map_or(&[][..], |c| &c.data[..]);
            let dmg = if same {
                0
            } else {
                let lines = if rgit_diff::is_binary(od) || rgit_diff::is_binary(nd) {
                    None
                } else if params.measure == Measure::Lines {
                    self.file_stats(entry)?.map(|s| (s.insertions, s.deletions))
                } else {
                    Some((0, 0))
                };
                dirstat::damage(params.measure, od, nd, lines)
            };
            files.push((p.shown_path().to_vec(), dmg));
        }
        let mut buf = Vec::new();
        dirstat::write(&mut buf, &mut files, params);
        write_out(out, &buf)
    }

    /// Writes what `git diff --numstat` prints: added and removed lines
    /// (`-` for binary files) and the path, per changed file.
    ///
    /// # Errors
    /// As for [`Diff::write_stat`].
    pub fn write_numstat(&self, out: &mut impl Write) -> Result<()> {
        let (files, names) = self.stat_lines(false)?;
        let mut buf = Vec::new();
        stat::write_numstat(&mut buf, &files, &names, self.nul);
        write_out(out, &buf)
    }

    /// Writes what `git diff --summary` prints: renames, copies and
    /// rewrites with their similarity, created and deleted files with
    /// their mode, mode changes.
    ///
    /// # Errors
    /// As for [`Diff::write_stat`].
    pub fn write_summary(&self, out: &mut impl Write) -> Result<()> {
        let quote = self.pair_options.patch.quote_path;
        let mut buf = Vec::new();
        for entry in &self.entries {
            let p = &entry.pair;
            if p.unmerged {
                continue;
            }
            // Pairs read while the diff was built may turn out unchanged
            // (a type change of a submodule ...); the others differ.
            if let Some((o, n)) = &entry.loaded {
                if !patch::differs(p, o.as_ref(), n.as_ref()) {
                    continue;
                }
            }
            format::write_summary(&mut buf, p, &format::display_name(p, quote));
        }
        write_out(out, &buf)
    }

    /// Writes what `git diff --name-only` prints: the (new) path of every
    /// entry.
    ///
    /// # Errors
    /// An error of `out` as [`Error::Io`].
    pub fn write_name_only(&self, out: &mut impl Write) -> Result<()> {
        let style = self.path_style();
        let mut buf = Vec::new();
        for entry in &self.entries {
            style.write_path(&mut buf, &entry.pair.path);
        }
        write_out(out, &buf)
    }

    /// Writes what `git diff --name-status` prints: the status letter
    /// (with the similarity of renames and copies) and the path(s) of
    /// every entry.
    ///
    /// # Errors
    /// An error of `out` as [`Error::Io`].
    pub fn write_name_status(&self, out: &mut impl Write) -> Result<()> {
        let style = self.path_style();
        let mut buf = Vec::new();
        for entry in &self.entries {
            style.write_status(&mut buf, &entry.pair);
        }
        write_out(out, &buf)
    }

    /// Writes what `git diff --raw` prints: modes, abbreviated object ids
    /// ([`DiffOptions::abbrev`]), status and path(s) of every entry. Work
    /// tree files show zeros as their id (git does not hash them), unless
    /// whitespace options made the diff read them.
    ///
    /// # Errors
    /// An error of `out` as [`Error::Io`].
    pub fn write_raw(&self, out: &mut impl Write) -> Result<()> {
        let style = self.path_style();
        let null = ObjectId::null(self.source.repo.object_format());
        let len = self.raw_abbrev.unwrap_or_else(|| self.default_abbrev());
        let mut buf = Vec::new();
        for entry in &self.entries {
            let p = &entry.pair;
            let id = |s: &Option<collect::Side>, c: Option<&Option<Contents>>| match (s, c) {
                (None, _) => null,
                (Some(s), Some(Some(c))) if self.hashed && s.file.is_some() => c.oid,
                (Some(s), _) => s.oid,
            };
            let loaded = entry.loaded.as_ref();
            let old = id(&p.old, loaded.map(|l| &l.0));
            let new = id(&p.new, loaded.map(|l| &l.1));
            style.write_raw(
                &mut buf,
                p,
                &self.abbrev_to(&old, len),
                &self.abbrev_to(&new, len),
            );
        }
        write_out(out, &buf)
    }

    /// Writes the patch of every entry, as `git diff` (without colours)
    /// prints it: unmerged paths whose work tree file differs from both
    /// sides as combined diffs first (`diff --cc`), then the others in
    /// path order. One file at a time: the contents of one pair are in
    /// memory at once.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let diff = repo.diff(rgit::DiffOptions::index_to_work_tree())?;
    /// diff.write_patch(&mut std::io::stdout().lock())?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// As for [`Diff::patch`]; an error of `out` as [`Error::Io`];
    /// [`Error::Cancelled`].
    pub fn write_patch(&self, out: &mut impl Write) -> Result<()> {
        let mut buf = Vec::new();
        let programs = match &self.external {
            Some(_) => self
                .entries
                .iter()
                .map(|e| Ok(self.external_program(&self.diff_attr(&e.pair.old_path)?)))
                .collect::<Result<Vec<_>>>()?,
            None => Vec::new(),
        };
        let program = |k: usize| programs.get(k).and_then(Option::as_ref);
        // Moved lines are found among all patches: the output waits.
        let defer =
            self.colors.as_ref().is_some_and(|p| p.moved.is_some()) && self.word_diff.is_none();
        let mut moved = Vec::new();
        for f in &self.combined {
            self.check_cancel()?;
            let k = self.entries.iter().position(|e| e.pair.path == f.path);
            if k.is_some_and(|k| program(k).is_some()) {
                continue;
            }
            if !defer {
                buf.clear();
            }
            self.write_combined(&mut buf, f)?;
            if !defer {
                write_out(out, &buf)?;
            }
        }
        for (k, entry) in self.entries.iter().enumerate() {
            self.check_cancel()?;
            if !defer {
                buf.clear();
            }
            if let Some(prog) = program(k) {
                self.run_external(prog, entry, k, &mut buf)?;
            } else if !self.combined.is_empty()
                && self.combined.iter().any(|f| f.path == entry.pair.path)
            {
                continue;
            } else {
                self.write_entry(&mut buf, entry, &mut moved)?;
            }
            if !defer {
                write_out(out, &buf)?;
            }
        }
        if defer {
            write_out(out, &self.finish_moved(buf, &moved))?;
        }
        Ok(())
    }

    /// Colours the patches `moved` left out of `out`, with the moved
    /// lines among all of them marked.
    fn finish_moved(&self, out: Vec<u8>, moved: &[MovedPatch]) -> Vec<u8> {
        let (Some(paint), false) = (&self.colors, moved.is_empty()) else {
            return out;
        };
        let Some((mode, ws)) = &paint.moved else {
            return out;
        };
        let plains: Vec<&[u8]> = moved.iter().map(|m| &m.plain[..]).collect();
        let slots = moved::mark(&plains, *mode, ws);
        let mut done =
            Vec::with_capacity(out.len() + moved.iter().map(|m| m.plain.len() * 2).sum::<usize>());
        let mut at = 0;
        for (m, slots) in moved.iter().zip(&slots) {
            done.extend_from_slice(&out[at..m.offset]);
            at = m.offset;
            let ws = color::WsContext {
                rule: m.rule,
                highlight: paint.highlight,
                old_data: &m.old,
                new_data: &m.new,
                new_symlink: m.new_symlink,
                old_symlink: m.old_symlink,
                indicators: *b"+- ",
            };
            color::patch(&mut done, &paint.colors, &m.plain, &ws, slots);
        }
        done.extend_from_slice(&out[at..]);
        done
    }

    /// The external program for a path with `attr` (its driver's
    /// `command` first), when external programs are allowed.
    fn external_program(&self, attr: &DiffAttr) -> Option<external::Program> {
        let global = self.external.as_ref()?;
        if let Some(d) = attr.driver() {
            if let Some(cmd) = &d.command {
                return Some(external::Program {
                    cmd: cmd.clone(),
                    trust_exit_code: d.trust_exit_code,
                });
            }
        }
        global.clone()
    }

    /// Run `prog` for entry `k`, its output into `out`.
    fn run_external(
        &self,
        prog: &external::Program,
        entry: &DiffEntry,
        k: usize,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        let p = &entry.pair;
        let sides = if p.unmerged {
            None
        } else {
            // The whole contents, also of large files.
            let both = match &entry.loaded {
                Some(loaded) => Cow::Borrowed(loaded),
                None => Cow::Owned(load_pair(&self.source, p)?),
            };
            Some((
                self.external_side(p.old.as_ref(), both.0.as_ref(), &p.old_path)?,
                self.external_side(p.new.as_ref(), both.1.as_ref(), &p.path)?,
            ))
        };
        let quote = self.pair_options.patch.quote_path;
        let rename = match p.renamed {
            Some(_) => Some((
                &p.path[..],
                external::rename_header(
                    p,
                    |path| {
                        let mut v = Vec::new();
                        rgit_diff::quote_path(&mut v, path, quote);
                        String::from_utf8_lossy(&v).into_owned()
                    },
                    |id| self.abbrev(id),
                ),
            )),
            None if !p.unmerged && p.old_path != p.path => Some((&p.path[..], String::new())),
            None => None,
        };
        let call = external::Call {
            path: &p.old_path,
            sides,
            rename,
            counter: k + 1,
            total: self.entries.len(),
        };
        let repo = self.source.repo;
        external::run(
            prog,
            &call,
            repo.work_dir(),
            None,
            external::Output::Capture(out),
            &self.tmp_dir(),
            &repo.repo.child_env,
        )
        .map(|_| ())
        .map_err(|died| Error::Conversion {
            path: p.old_path.clone().into(),
            message: died.to_string(),
            diagnostics: Vec::new(),
        })
    }

    /// A side as the external program sees it: the work tree file when
    /// it holds the contents, else the contents in their work tree form.
    fn external_side<'x>(
        &self,
        side: Option<&collect::Side>,
        contents: Option<&Contents>,
        path: &'x [u8],
    ) -> Result<Option<external::ExtSide<'x>>> {
        let Some(side) = side else {
            return Ok(None);
        };
        let regular = patch::is_file_mode(side.mode) && side.mode & 0o170000 != 0o160000;
        let symlink = side.mode & 0o170000 == 0o120000;
        // The file as the program (run at the top) finds it.
        let file = match &self.relative {
            Some(prefix) => [prefix.as_slice(), path].concat(),
            None => path.to_vec(),
        };
        let data = contents.map(|c| c.data.clone()).unwrap_or_default();
        let repo = self.source.repo;
        let mut in_worktree = side.file.is_some() && regular;
        // git hands over the work tree file when its index entry (only
        // diffs that read the index) has the side's contents and the file
        // is unchanged by its stat data; a racily clean file only when its
        // contents still match.
        if let (false, true, false, Some(index), Some(top)) =
            (in_worktree, regular, symlink, &self.index, repo.work_dir())
            && let Some(e) = index.get(&file, rgit_index::Stage::MERGED)
            && e.id == side.oid
            && let Ok(meta) = std::fs::symlink_metadata(top.join(external::os(&file)))
            && meta.is_file()
        {
            let opts = crate::status::stat_options(repo);
            let mtime = index_mtime(&repo.repo.index_path()).ok().flatten();
            let mut checker = Checker::new(top, repo.object_format(), opts, mtime);
            if let Some(f) = &self.source.filter {
                checker = checker.with_filter(Rc::clone(f) as Rc<dyn ContentFilter>);
            }
            in_worktree = matches!(
                checker.check_with(e, &meta),
                Ok(rgit_worktree::stat::Status::Unchanged)
            );
        }
        let data = match (&self.source.filter, in_worktree || symlink || !regular) {
            (Some(f), false) => {
                let mut notes = Vec::new();
                let d = f.to_worktree(&file, &side.oid, data, &mut notes)?;
                repo.push_diagnostics(notes);
                d
            }
            _ => data,
        };
        Ok(Some(external::ExtSide {
            data,
            oid: side.oid,
            mode: side.mode,
            in_worktree,
            path,
            file,
        }))
    }
}

fn write_out(out: &mut impl Write, buf: &[u8]) -> Result<()> {
    out.write_all(buf).map_err(|e| Error::io("<output>", e))
}

/// The contents of both sides of `pair`.
fn load_pair(source: &Source<'_>, pair: &Pair) -> Result<(Option<Contents>, Option<Contents>)> {
    let one = |side: &Option<collect::Side>, path: &[u8]| {
        side.as_ref()
            .map(|s| patch::load(source, s, path))
            .transpose()
            .map_err(diff_error)
    };
    Ok((one(&pair.old, &pair.old_path)?, one(&pair.new, &pair.path)?))
}

/// The patch of one entry ([`Diff::patch`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Patch {
    text: Vec<u8>,
}

impl Patch {
    pub(crate) fn from_text(text: Vec<u8>) -> Patch {
        Patch { text }
    }

    /// The patch text: `diff --git` header, extended headers, `---`/`+++`
    /// lines and hunks (empty when the entry shows nothing, such as an
    /// entry whose differences are all ignored).
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.text
    }

    /// Whether the patch is a `Binary files ... differ` line or a
    /// `GIT binary patch`.
    #[must_use]
    pub fn is_binary(&self) -> bool {
        self.text
            .lines_with_terminator()
            .any(|l| l.starts_with(b"Binary files ") || l == b"GIT binary patch\n")
    }

    /// The hunks, in order.
    pub fn hunks(&self) -> Hunks<'_> {
        Hunks { rest: &self.text }
    }
}

/// The hunks of a [`Patch`].
#[derive(Debug, Clone)]
pub struct Hunks<'p> {
    rest: &'p [u8],
}

fn split_line(data: &[u8]) -> (&[u8], &[u8]) {
    match data.iter().position(|&c| c == b'\n') {
        Some(i) => data.split_at(i + 1),
        None => (data, &[]),
    }
}

/// `<start>[,<count>]`.
fn range(text: &[u8]) -> Option<(u32, u32)> {
    let text = std::str::from_utf8(text).ok()?;
    match text.split_once(',') {
        Some((s, n)) => Some((s.parse().ok()?, n.parse().ok()?)),
        None => Some((text.parse().ok()?, 1)),
    }
}

impl<'p> Iterator for Hunks<'p> {
    type Item = Hunk<'p>;

    fn next(&mut self) -> Option<Hunk<'p>> {
        loop {
            if self.rest.is_empty() {
                return None;
            }
            let (line, rest) = split_line(self.rest);
            self.rest = rest;
            let Some(spec) = line.strip_prefix(b"@@ -") else {
                continue;
            };
            let end = spec.find(b" @@")?;
            let (old, new) = spec[..end].split_once_str(b" +")?;
            let (old_start, old_lines) = range(old)?;
            let (new_start, new_lines) = range(new)?;
            let heading = spec[end + 3..].trim_end_with(|c| c == '\n');
            let heading = heading.strip_prefix(b" ").unwrap_or(heading);
            let mut len = 0;
            let mut scan = self.rest;
            while !scan.is_empty() && matches!(scan[0], b' ' | b'+' | b'-' | b'\\') {
                let (l, r) = split_line(scan);
                len += l.len();
                scan = r;
            }
            let body = &self.rest[..len];
            self.rest = scan;
            return Some(Hunk {
                old_start,
                old_lines,
                new_start,
                new_lines,
                heading: heading.as_bstr(),
                body,
            });
        }
    }
}

/// One hunk of a [`Patch`]: a run of changed lines with their context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hunk<'p> {
    old_start: u32,
    old_lines: u32,
    new_start: u32,
    new_lines: u32,
    heading: &'p BStr,
    body: &'p [u8],
}

impl<'p> Hunk<'p> {
    /// The first line of the old side (1-based; 0 for an empty side).
    #[must_use]
    pub fn old_start(&self) -> u32 {
        self.old_start
    }

    /// The number of lines of the old side.
    #[must_use]
    pub fn old_lines(&self) -> u32 {
        self.old_lines
    }

    /// The first line of the new side (1-based; 0 for an empty side).
    #[must_use]
    pub fn new_start(&self) -> u32 {
        self.new_start
    }

    /// The number of lines of the new side.
    #[must_use]
    pub fn new_lines(&self) -> u32 {
        self.new_lines
    }

    /// The function name after the `@@` line (git's hunk header), empty
    /// when there is none.
    #[must_use]
    pub fn heading(&self) -> &'p BStr {
        self.heading
    }

    /// The lines of the hunk.
    pub fn lines(&self) -> HunkLines<'p> {
        HunkLines { rest: self.body }
    }
}

/// What a line of a hunk is ([`DiffLine::origin`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum LineOrigin {
    /// ` `: on both sides.
    Context,
    /// `+`: only on the new side.
    Addition,
    /// `-`: only on the old side.
    Deletion,
    /// `\ No newline at end of file` after the line before.
    NoNewlineAtEnd,
}

/// One line of a [`Hunk`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiffLine<'p> {
    /// What the line is.
    pub origin: LineOrigin,
    /// The text without the sign and without the line feed.
    pub content: &'p BStr,
}

/// The lines of a [`Hunk`].
#[derive(Debug, Clone)]
pub struct HunkLines<'p> {
    rest: &'p [u8],
}

impl<'p> Iterator for HunkLines<'p> {
    type Item = DiffLine<'p>;

    fn next(&mut self) -> Option<DiffLine<'p>> {
        if self.rest.is_empty() {
            return None;
        }
        let (line, rest) = split_line(self.rest);
        self.rest = rest;
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        let (origin, content) = match line[0] {
            b'+' => (LineOrigin::Addition, &line[1..]),
            b'-' => (LineOrigin::Deletion, &line[1..]),
            b'\\' => (LineOrigin::NoNewlineAtEnd, &line[1..]),
            _ => (LineOrigin::Context, &line[1..]),
        };
        let content = if origin == LineOrigin::NoNewlineAtEnd {
            content.strip_prefix(b" ").unwrap_or(content)
        } else {
            content
        };
        Some(DiffLine {
            origin,
            content: content.as_bstr(),
        })
    }
}

/// A `diff.*` setting that is not valid, as [`Error::Config`].
fn settings_error(e: rgit_porcelain::Error) -> Error {
    Error::Config {
        message: e.to_string(),
    }
}

/// The settings of the patch and of rename detection: the repository's
/// configuration ([`Settings::read`], as the command line reads it), then
/// `options`.
#[allow(clippy::type_complexity)]
fn settings(
    repo: &Repository,
    options: &DiffOptions,
) -> Result<(
    PairOptions,
    diffcore::Options,
    (Option<usize>, Option<usize>),
)> {
    let settings = Settings::read(Some(&repo.config), true).map_err(settings_error)?;
    let mut diff = settings.diff.clone();
    if let Some(c) = options.context {
        diff.context = c;
    }
    if let Some(c) = options.interhunk {
        diff.interhunk_context = c;
    }
    if let Some(h) = options.indent_heuristic {
        diff.indent_heuristic = h;
    }
    if let Some(a) = options.algorithm {
        (diff.algorithm, diff.minimal) = match a {
            DiffAlgorithm::Myers => (rgit_diff::Algorithm::Myers, false),
            DiffAlgorithm::Minimal => (rgit_diff::Algorithm::Myers, true),
            DiffAlgorithm::Patience => (rgit_diff::Algorithm::Patience, false),
            DiffAlgorithm::Histogram => (rgit_diff::Algorithm::Histogram, false),
        };
    }
    diff.whitespace = options.whitespace;
    diff.ignore_blank_lines = options.ignore_blank_lines;

    let (mut src, mut dst) = settings.prefixes();
    // diff.mnemonicPrefix: the sides' letters (not for two trees).
    let mnemonic = match options.sides {
        Sides::IndexToWorkTree => Some((b"i/", b"w/")),
        Sides::TreeToIndex(_) => Some((b"c/", b"i/")),
        Sides::TreeToWorkTree(_) => Some((b"c/", b"w/")),
        Sides::TreeToTree(..) => None,
    };
    if let (Some((s, d)), true, false) = (mnemonic, settings.mnemonic_prefix, src.is_empty()) {
        src = s.to_vec();
        dst = d.to_vec();
    }
    if let Some((s, d)) = &options.prefixes {
        src = s.to_vec();
        dst = d.to_vec();
    }
    // `-R` shows the new side as the source.
    if options.select.is_reverse() {
        std::mem::swap(&mut src, &mut dst);
    }
    let quote_path = settings.quote_path;
    let pair_options = PairOptions {
        patch: PatchOptions {
            diff,
            abbrev: 7,
            quote_path,
            src_prefix: src,
            dst_prefix: dst,
            text: options.text,
            binary: options.binary,
        },
        irreversible_delete: false,
        suppress_blank_empty: settings.suppress_blank_empty,
    };

    let mut core = settings.core;
    match options.renames {
        Some(false) => core.detect = Detect::Off,
        Some(true) if core.detect == Detect::Off => core.detect = Detect::Renames,
        _ => {}
    }
    if options.copies {
        core.detect = Detect::Copies;
    }
    if let Some(p) = options.rename_threshold {
        core.rename_score = p * diffcore::MAX_SCORE / 100;
    }
    if let Some(l) = options.rename_limit {
        core.rename_limit = l;
    }
    let stat_widths = (settings.stat_name_width, settings.stat_graph_width);
    Ok((pair_options, core, stat_widths))
}

/// How the library's diff checks a populated submodule: by a status of
/// the submodule (opened with the same environment), as far as the
/// submodule's `ignore` setting lets it count.
struct Submodules<'r> {
    repo: &'r Repository,
    rules: crate::status::SubmoduleRules,
}

impl rgit_porcelain::diff::SubmoduleCheck for Submodules<'_> {
    fn state(
        &self,
        path: &[u8],
        dir: &std::path::Path,
        recorded: &ObjectId,
    ) -> std::result::Result<rgit_porcelain::diff::SubmoduleState, DiffError> {
        Ok(self
            .repo
            .submodule_state(dir, recorded, self.rules.for_path(path)))
    }
}

impl Repository {
    /// Leave out the pairs of submodules whose setting is `all` (also
    /// changes between recorded commits).
    fn drop_ignored_submodules(
        &self,
        pairs: &mut Vec<Pair>,
        rules: &crate::status::SubmoduleRules,
        options: &DiffOptions,
        index: Option<&Index>,
    ) -> Result<()> {
        use rgit_porcelain::diff::collect::{GITLINK_MODE, type_bits};
        let link = |p: &Pair| {
            p.old
                .iter()
                .chain(p.new.iter())
                .any(|s| type_bits(s.mode) == GITLINK_MODE)
        };
        if !pairs.iter().any(link) {
            return Ok(());
        }
        let loaded;
        let rules =
            if rules.is_loaded() || options.submodules != crate::IgnoreSubmodules::FromConfig {
                rules
            } else {
                loaded = self.submodule_rules(
                    options.submodules,
                    index,
                    true,
                    crate::IgnoreSubmodules::Untracked,
                )?;
                &loaded
            };
        pairs.retain(|p| !(link(p) && rules.for_path(&p.path) == crate::IgnoreSubmodules::All));
        Ok(())
    }

    /// Where textconv filters and external diff programs get their
    /// temporary files: `$TMPDIR` (`TEMP`, `TMP`) of the handle's
    /// environment, else the system's temporary directory.
    pub(crate) fn temp_dir(&self) -> std::path::PathBuf {
        let env = &self.env;
        let var = |name: &str| env.var(name).filter(|v| !v.is_empty());
        match var("TMPDIR").or_else(|| var("TEMP")).or_else(|| var("TMP")) {
            Some(v) => std::path::PathBuf::from(v),
            None if cfg!(windows) => self.git_dir().to_path_buf(),
            None => std::path::PathBuf::from("/tmp"),
        }
    }

    /// `data` of `path` through the textconv filter of its `diff`
    /// attribute, for the pickaxe (unchanged without a filter or when it
    /// fails).
    fn textconv_for<'a>(
        &'a self,
        checker: &RefCell<Option<crate::worktree_content::AttributeChecker<'a>>>,
        path: &[u8],
        data: Vec<u8>,
    ) -> Vec<u8> {
        let mut slot = checker.borrow_mut();
        if slot.is_none() {
            match self.attribute_checker(["diff"], crate::AttributeSource::WorkTree) {
                Ok(c) => *slot = Some(c),
                Err(_) => return data,
            }
        }
        let Some(checker) = slot.as_mut() else {
            return data;
        };
        let rgit_attr::State::Value(v) = checker.first_state(path) else {
            return data;
        };
        let name = String::from_utf8_lossy(v).into_owned();
        let Some(cmd) = driver::load(&self.config, &name)
            .ok()
            .and_then(|d| d.textconv)
        else {
            return data;
        };
        driver::run_textconv(&cmd, &data, &self.temp_dir()).unwrap_or(data)
    }

    /// The tree, commit or tag `id` peeled to its tree.
    fn tree_of(&self, id: &ObjectId) -> Result<ObjectId> {
        let mut id = *id;
        loop {
            let raw = match self.odb.read(&id) {
                Ok(Some(raw)) => raw,
                Ok(None) => return Err(Error::ObjectNotFound { id }),
                Err(e) => return Err(Error::corrupt(e)),
            };
            let hash = self.object_format();
            let bad = || Error::corrupt_message(crate::messages::not_a(&id, "tree"));
            id = match raw.kind {
                ObjectKind::Tree => return Ok(id),
                ObjectKind::Commit => rgit_object::Commit::parse(hash, &raw.data)
                    .and_then(|c| c.tree())
                    .map_err(|_| bad())?,
                ObjectKind::Tag => rgit_object::Tag::parse(hash, &raw.data)
                    .and_then(|t| t.object())
                    .map_err(|_| bad())?,
                ObjectKind::Blob => return Err(bad()),
            };
        }
    }

    /// Compare two sides of the repository as `git diff` does: the
    /// changed paths after rename detection, their patches and
    /// statistics.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// use rgit::{DiffOptions, DiffStatus};
    ///
    /// let repo = rgit::Repository::open(".")?;
    /// let head = repo.rev_parse("HEAD")?;
    /// let diff = repo.diff(DiffOptions::tree_to_index(head))?;
    /// for entry in diff.entries() {
    ///     match entry.status() {
    ///         DiffStatus::Renamed => println!("{} -> {}", entry.old_path(), entry.new_path()),
    ///         status => println!("{} {}", status.letter() as char, entry.new_path()),
    ///     }
    ///     for hunk in diff.patch(entry)?.hunks() {
    ///         println!("  -{},{} +{},{}", hunk.old_start(), hunk.old_lines(),
    ///             hunk.new_start(), hunk.new_lines());
    ///     }
    /// }
    /// println!("{}", diff.stats()?);
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// Unmerged paths are an [`DiffStatus::Unmerged`] entry followed by
    /// "ours" against the work tree; [`Diff::write_patch`] shows them as
    /// git's combined diff. The `diff` attribute (binary, textconv,
    /// hunk-header patterns) applies as in `git diff`.
    ///
    /// The textconv cache (`diff.<driver>.cachetextconv`),
    /// `diff.ignoreSubmodules` and `submodule.<name>.ignore`, changes
    /// inside submodules and `core.bigFileThreshold` apply as in `git
    /// diff`. Where git differs by default, the library asks: external
    /// diff programs run only with [`DiffOptions::external_diff`], the
    /// index is refreshed only with [`DiffOptions::refresh_index`], and
    /// colours only with [`DiffOptions::color`].
    ///
    /// # Errors
    /// [`Error::BareRepository`] for a comparison with the work tree of a
    /// bare repository; [`Error::ObjectNotFound`] or [`Error::Corrupt`]
    /// for objects that are missing or damaged, an index that cannot be
    /// read, an invalid pathspec; [`Error::Config`] for a diff setting
    /// that is not valid (also a colour or whitespace setting with
    /// [`DiffOptions::color`]); [`Error::InvalidArgument`] for a pickaxe
    /// that does not compile, an unknown [`DiffOptions::diff_filter`]
    /// letter, pickaxes that exclude each other or an order file that
    /// cannot be read; [`Error::Conversion`] when a `required` filter
    /// driver fails on a work tree file; [`Error::Cancelled`].
    pub fn diff(&self, options: DiffOptions) -> Result<Diff<'_>> {
        let (pair_options, mut core, stat_widths) = settings(self, &options)?;
        let select = crate::diff_select::Prepared::new(self, &options, &mut core)?;
        let work_tree = matches!(
            options.sides,
            Sides::IndexToWorkTree | Sides::TreeToWorkTree(_)
        );
        let top = if work_tree {
            Some(self.require_work_dir()?.to_path_buf())
        } else {
            None
        };
        if work_tree && options.refresh {
            self.refresh_index_gently()?;
        }
        let parse = ParseOptions {
            root: self
                .work_dir()
                .map(|w| w.as_os_str().as_encoded_bytes().to_vec()),
            implicit_base: ImplicitBase::Top,
            ..ParseOptions::default()
        };
        let pathspec = Pathspec::parse(&options.pathspec, &parse)
            .map_err(|e| Error::corrupt_message(e.to_string()))?;

        let index = match options.sides {
            Sides::TreeToTree(..) => None,
            _ => Some(Rc::new(self.read_index()?)),
        };
        let filter = match (&index, work_tree) {
            (Some(index), true) => Some(Rc::new(Filter::new(self, Rc::clone(index))?)),
            _ => None,
        };
        let source = Source { repo: self, filter };
        options.check_cancel()?;

        let hash = self.object_format();
        let checker = match (&top, &index, &source.filter) {
            (Some(top), Some(_), Some(filter)) => {
                let index_file = self.repo.index_path();
                Some(
                    Checker::new(
                        top,
                        hash,
                        crate::status::stat_options(self),
                        index_mtime(&index_file).map_err(|e| Error::io(&index_file, e))?,
                    )
                    .with_filter(Rc::clone(filter) as Rc<dyn ContentFilter>),
                )
            }
            _ => None,
        };
        let gitlinks = index
            .as_deref()
            .is_some_and(|i| i.entries().iter().any(|e| e.mode.is_gitlink()));
        let rules = self.submodule_rules(
            options.submodules,
            index.as_deref(),
            gitlinks,
            crate::IgnoreSubmodules::Untracked,
        )?;
        let submodules = Submodules { repo: self, rules };
        let wt = match (&top, &checker) {
            (Some(root), Some(checker)) => Some(WorkTree {
                root,
                checker,
                hash,
                submodules: &submodules,
                dirty: Default::default(),
                stat_only: Default::default(),
                preload: 1,
            }),
            _ => None,
        };
        let pairs = match options.sides {
            Sides::IndexToWorkTree => {
                let index: &Index = index.as_deref().expect("read above");
                collect::files(index, &pathspec, wt.as_ref().expect("work tree"), false)
            }
            Sides::TreeToIndex(tree) => {
                let tree = self.tree_of(&tree)?;
                let index: &Index = index.as_deref().expect("read above");
                collect::index(&source, &tree, index, &pathspec, None, true)
            }
            Sides::TreeToWorkTree(tree) => {
                let tree = self.tree_of(&tree)?;
                let index: &Index = index.as_deref().expect("read above");
                collect::index(&source, &tree, index, &pathspec, wt.as_ref(), true)
            }
            Sides::TreeToTree(old, new) => {
                let old = old.map(|t| self.tree_of(&t)).transpose()?;
                let new = new.map(|t| self.tree_of(&t)).transpose()?;
                let mut w = TreeDiff {
                    repo: &source,
                    pathspec: &pathspec,
                    recursive: true,
                    show_trees: false,
                    max_depth: None,
                    pairs: Vec::new(),
                };
                w.walk(old.as_ref(), new.as_ref(), b"").map(|()| w.pairs)
            }
        }
        .map_err(diff_error)?;
        // Unmerged paths whose work tree file differs from both sides:
        // the combined diffs of the patch.
        let combined_files = match (&options.sides, &index, &wt) {
            (Sides::IndexToWorkTree, Some(index), Some(wt)) => {
                let unmerged = collect::unmerged(index, &pathspec, wt).map_err(diff_error)?;
                let mut read = |side: &collect::Side, path: &[u8]| {
                    patch::load(&source, side, path).map(|c| c.data)
                };
                combined::worktree(&unmerged, Vec::new(), UnmergedAs::Combined, hash, &mut read)
                    .map_err(diff_error)?
                    .0
            }
            _ => Vec::new(),
        };
        drop(wt);
        let mut pairs = pairs;
        self.drop_ignored_submodules(&mut pairs, &submodules.rules, &options, index.as_deref())?;
        select.before(&mut pairs);
        options.check_cancel()?;

        // Break, rename and copy detection, the pickaxe, the filter, the
        // order.
        let contents = |s: &rgit_porcelain::diff::core::CoreSide| {
            patch::load(&source, &rgit_porcelain::diff::core::side_of(s), &s.path)
                .map(|c| c.data)
                .unwrap_or_default()
        };
        let textconv_checker = RefCell::new(None);
        let converted = |s: &rgit_porcelain::diff::core::CoreSide| {
            let data = contents(s);
            if !options.textconv || !patch::is_file_mode(s.mode) || s.mode & 0o170000 == 0o120000 {
                return data;
            }
            self.textconv_for(&textconv_checker, &s.path, data)
        };
        let (pairs, report) =
            select.transform(pairs, &core, hash, &contents, &converted, options.text);
        let rename_limit_needed = report.rename_limit_needed;

        // Work tree files are read now: a file whose stat data changed
        // but whose contents did not is left out, as are pairs whose
        // differences are all ignored.
        let diff_opts = &pair_options.patch.diff;
        let check = diff_opts.whitespace.any() || !diff_opts.ignore_regex.0.is_empty();
        let mut entries = Vec::with_capacity(pairs.len());
        for pair in pairs {
            let has_file = pair
                .old
                .iter()
                .chain(pair.new.iter())
                .any(|s| s.file.is_some());
            if pair.unmerged || !(has_file || check) {
                entries.push(DiffEntry { pair, loaded: None });
                continue;
            }
            options.check_cancel()?;
            let (o, n) = load_pair(&source, &pair)?;
            if patch::dropped(&pair, o.as_ref(), n.as_ref(), diff_opts, check) {
                continue;
            }
            entries.push(DiffEntry {
                pair,
                loaded: Some((o, n)),
            });
        }
        if let Some(filter) = source.filter.as_ref() {
            filter.finish(self)?;
        }
        let min = rgit_porcelain::MIN_ABBREV;
        let abbrev = if options.full_index {
            Some(0)
        } else {
            options.abbrev.filter(|&n| n > 0).map(|n| n.max(min))
        };
        let raw_abbrev = options.abbrev.map(|n| if n == 0 { 0 } else { n.max(min) });
        let word_diff = match options.word_diff {
            None => None,
            Some(mode) => {
                let pattern = match &options.word_regex {
                    Some(p) => Some(p.to_string()),
                    None => self
                        .config
                        .string("diff.wordregex")
                        .ok()
                        .flatten()
                        .map(|v| v.to_string()),
                };
                let regex = match pattern {
                    Some(p) => {
                        Some(driver::word_regex(&p).map_err(|e| Error::InvalidArgument {
                            argument: p.clone(),
                            message: e.to_string(),
                        })?)
                    }
                    None => None,
                };
                Some((mode, regex))
            }
        };
        let relative = select.relative().cloned();
        if let Some(prefix) = &relative {
            for e in &mut entries {
                crate::diff_select::strip_relative(&mut e.pair, prefix);
            }
        }
        let (color_moved, color_moved_ws) = (options.color_moved, options.color_moved_ws);
        Ok(Diff {
            source,
            entries,
            pair_options,
            abbrev,
            raw_abbrev,
            abbrev_len: OnceCell::new(),
            rename_limit_needed,
            cancel: options.cancel,
            textconv: options.textconv,
            nul: options.nul,
            stat_widths,
            hashed: check,
            word_diff,
            index,
            attrs: OnceCell::new(),
            combined: combined_files,
            relative,
            colors: if options.color {
                Some(Box::new(Paint::read(self, color_moved, color_moved_ws)?))
            } else {
                None
            },
            textconv_caches: RefCell::default(),
            external: options
                .external
                .then(|| external::global(Some(&self.config), &*self.env)),
        })
    }
}
